use super::*;

/// Allows the write-only retry for one known shader on the current thread.
/// The scope ends before the next translation starts.
pub(crate) fn with_known_write_only_retry<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            KNOWN_WRITE_ONLY_RETRY.set(self.0);
        }
    }
    let _guard = Reset(KNOWN_WRITE_ONLY_RETRY.replace(true));
    f()
}

#[cfg(test)]
pub(crate) fn with_test_write_only_ok<T>(enabled: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_LDS_WRITE_ONLY_OK.set(self.0);
        }
    }
    let _guard = Reset(TEST_LDS_WRITE_ONLY_OK.replace(Some(enabled)));
    f()
}

/// Runs `f` (a translation) with the write-only shortcut on, as `VICTORY_LDS_WRITE_ONLY_OK=1`
/// has it: what a wave64 compute program falls back to on a 32-lane host when the proof the
/// analysis asks for is missing and the program would otherwise be dropped (issue #1435).
pub(crate) fn with_last_resort<T>(f: impl FnOnce() -> T) -> T {
    let before = LAST_RESORT.replace(true);
    let out = f();
    LAST_RESORT.set(before);
    out
}

/// Opt-in 32-lane host compatibility switch (`VICTORY_LDS_WRITE_ONLY_OK=1`) that restores the
/// legacy write-only shortcut for `!all` regions with no plain `ds_read*` (including non-plain-read
/// LDS atomics and shared-base write-only regions). Always disabled on non-32-lane hosts.
pub(crate) fn lds_write_only_ok() -> bool {
    if super::super::lower::host_max_wave() != 32 {
        return false;
    }
    if LAST_RESORT.get() {
        return true;
    }
    #[cfg(test)]
    if let Some(enabled) = TEST_LDS_WRITE_ONLY_OK.get() {
        return enabled;
    }
    std::env::var_os("VICTORY_LDS_WRITE_ONLY_OK").is_some_and(|v| v == "1")
}

/// Computes per-block `(meet_before, meet_before_exit)` barrier placements for LDS regions in a
/// `WaveSize(64)` shader lowered to 32-lane waves, or `None` if any `!all` region may have an
/// inter-half LDS hazard.
#[cfg(test)]
pub(crate) fn meetings(
    p: &Program,
    st: &Structured,
    io: &Io,
    res: &Resources,
    cs: ComputeIo,
    all: &[bool],
) -> Option<Vec<(bool, bool)>> {
    analyze(p, st, io, res, cs, all, &HashSet::new()).ok()
}

/// Computes per-block `(meet_before, meet_before_exit)` barrier placements for LDS regions in a
/// `WaveSize(64)` shader lowered to 32-lane waves, or returns the specific [`Refusal`] reason
/// explaining why a `!all` region kept Wave64.
pub(crate) fn analyze(
    p: &Program,
    st: &Structured,
    io: &Io,
    res: &Resources,
    cs: ComputeIo,
    all: &[bool],
    unordered: &HashSet<(usize, usize)>,
) -> Result<Vec<(bool, bool)>, Refusal> {
    let n = st.exits.len();
    let succ = |b: usize| -> Vec<usize> {
        match st.exits[b] {
            LaneExit::Jump(t) => vec![t],
            LaneExit::Branch {
                taken, not_taken, ..
            } => vec![taken, not_taken],
            LaneExit::End | LaneExit::Indirect => Vec::new(),
        }
    };

    let mut region: Vec<usize> = (0..n).collect();
    fn find(region: &mut [usize], mut b: usize) -> usize {
        while region[b] != b {
            region[b] = region[region[b]];
            b = region[b];
        }
        b
    }
    for b in 0..n {
        for t in succ(b) {
            if !all[b] && !all[t] {
                let (x, y) = (find(&mut region, b), find(&mut region, t));
                region[x] = y;
            }
        }
    }

    let mut region_has_cycle = vec![false; n];
    // Detect internal cycles strictly within `!all` blocks (`!all[b] && !all[t]`).
    let mut color = vec![0u8; n];
    for start in 0..n {
        if all[start] || color[start] != 0 {
            continue;
        }
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        color[start] = 1;
        while let Some((u, idx)) = stack.pop() {
            let nexts = succ(u);
            if idx < nexts.len() {
                stack.push((u, idx + 1));
                let t = nexts[idx];
                if !all[t] {
                    if color[t] == 1 {
                        let r = find(&mut region, u);
                        region_has_cycle[r] = true;
                    } else if color[t] == 0 {
                        color[t] = 1;
                        stack.push((t, 0));
                    }
                }
            } else {
                color[u] = 2;
            }
        }
    }

    let ctx = AddrCtx::new(p, st, io, res, cs, all);
    let mut region_accesses: Vec<Vec<Access>> = vec![Vec::new(); n];
    let mut reads = vec![false; n];
    let mut writes = vec![false; n];
    let mut has_plain_read = vec![false; n];
    let mut has_rmw = vec![false; n];
    let mut has_unknown = vec![false; n];
    let mut has_barrier = vec![false; n];
    for (b, block) in p.blocks.iter().enumerate().take(n) {
        if all[b] {
            continue;
        }
        let r = find(&mut region, b);
        for (k, inst) in block.insts.iter().enumerate() {
            if inst.name() == "s_barrier" {
                has_barrier[r] = true;
                continue;
            }
            if !matches!(inst.fields, Fields::Ds { .. }) {
                continue;
            }
            if unordered.contains(&(b, k)) {
                continue; // (no meeting: [`super::super::lower::LdsOrder`])
            }
            ctx.use_lanes
                .set(Some(st.guards[b][k].unwrap_or(st.reach[b])));
            match classify_ds(inst) {
                DsClass::Skip => continue,
                DsClass::Unknown => {
                    has_unknown[r] = true;
                    writes[r] = true;
                    reads[r] = true;
                }
                DsClass::One { kind, off, width } => {
                    record_kind(
                        &mut reads[r],
                        &mut writes[r],
                        &mut has_plain_read[r],
                        &mut has_rmw[r],
                        kind,
                    );
                    let expr = ctx.resolve_ds_addr(inst, b, off, width);
                    let uniform_data = kind == Kind::Write && ctx.ds_write_data_uniform(inst, b, 0);
                    let data_const = if kind == Kind::Write && width == 4 {
                        ctx.ds_write_data_const(inst, b, 0)
                    } else {
                        None
                    };
                    region_accesses[r].push(Access {
                        kind,
                        width,
                        expr,
                        uniform_data,
                        data_const,
                        strided: ctx.strided_addr(inst, b),
                        ds_off: off,
                    });
                }
                DsClass::Two {
                    kind,
                    off0,
                    off1,
                    width,
                } => {
                    record_kind(
                        &mut reads[r],
                        &mut writes[r],
                        &mut has_plain_read[r],
                        &mut has_rmw[r],
                        kind,
                    );
                    let e0 = ctx.resolve_ds_addr(inst, b, off0, width);
                    let e1 = ctx.resolve_ds_addr(inst, b, off1, width);
                    let u0 = kind == Kind::Write && ctx.ds_write_data_uniform(inst, b, 0);
                    let u1 = kind == Kind::Write && ctx.ds_write_data_uniform(inst, b, 1);
                    let (c0, c1) = if kind == Kind::Write && width == 4 {
                        (
                            ctx.ds_write_data_const(inst, b, 0),
                            ctx.ds_write_data_const(inst, b, 1),
                        )
                    } else {
                        (None, None)
                    };
                    region_accesses[r].push(Access {
                        kind,
                        width,
                        expr: e0,
                        uniform_data: u0,
                        data_const: c0,
                        strided: ctx.strided_addr(inst, b),
                        ds_off: off0,
                    });
                    region_accesses[r].push(Access {
                        kind,
                        width,
                        expr: e1,
                        uniform_data: u1,
                        data_const: c1,
                        strided: ctx.strided_addr(inst, b),
                        ds_off: off1,
                    });
                }
            }
        }
    }

    let write_only_ok = lds_write_only_ok();
    let known_retry = KNOWN_WRITE_ONLY_RETRY.get() && super::super::lower::host_max_wave() == 32;
    for r in 0..n {
        if region[r] != r {
            continue;
        }
        if has_barrier[r] {
            return Err(Refusal::DivergentBarrier);
        }
        if has_unknown[r] {
            return Err(Refusal::UnknownDs);
        }
        if reads[r] && writes[r] {
            // Cyclic `!all` regions lack an in-loop barrier, so Refinement A cannot prevent
            // cross-iteration RAW/WAR/WAW between host halves; only lane-private slots are safe.
            let disjoint_ok = !region_has_cycle[r] && region_disjoint_ranges(&region_accesses[r]);
            let safe = disjoint_ok
                || region_lane_private(&region_accesses[r], cs.threads)
                || region_strided_private(&region_accesses[r], cs.threads);
            if !safe {
                if !has_plain_read[r]
                    && (write_only_ok || known_retry && !has_provable_shared_waw(&region_accesses[r]))
                {
                    continue;
                }
                return Err(if has_plain_read[r] {
                    Refusal::ReadWriteOverlap
                } else {
                    Refusal::AtomicWithoutPlainRead
                });
            }
        } else if writes[r] && !has_rmw[r] {
            // Pure write-only `!all` regions require positive proof (Refinement A with
            // group-uniform stored data, or Refinement B lane-private slots) by default;
            // the legacy write-only shortcut stays strictly behind `VICTORY_LDS_WRITE_ONLY_OK=1`.
            let disjoint_ok = !region_has_cycle[r] && region_disjoint_ranges(&region_accesses[r]);
            let safe = disjoint_ok
                || region_lane_private(&region_accesses[r], cs.threads)
                || region_strided_private(&region_accesses[r], cs.threads);
            if !safe && region_same_constants(&region_accesses[r]) {
                continue;
            }
            if !safe {
                if write_only_ok {
                    continue;
                }
                if has_provable_shared_waw(&region_accesses[r]) {
                    return Err(Refusal::WriteWriteOverlap);
                }
                if known_retry {
                    continue;
                }
                if region_has_cycle[r] {
                    return Err(Refusal::CyclicSharedWrite);
                }
                return Err(Refusal::UnprovenWrite);
            }
        }
    }

    let mut meet = vec![(false, false); n];
    for b in 0..n {
        for t in succ(b) {
            if all[b] && !all[t] {
                let r = find(&mut region, t);
                meet[b].1 |= reads[r] || writes[r];
            } else if !all[b] && all[t] {
                let r = find(&mut region, b);
                meet[t].0 |= reads[r] || writes[r];
            }
        }
    }
    Ok(meet)
}

pub(crate) fn record_kind(
    reads: &mut bool,
    writes: &mut bool,
    has_plain_read: &mut bool,
    has_rmw: &mut bool,
    kind: Kind,
) {
    match kind {
        Kind::Read => {
            *reads = true;
            *has_plain_read = true;
        }
        Kind::Write => *writes = true,
        Kind::Rmw => {
            *reads = true;
            *writes = true;
            *has_rmw = true;
        }
    }
}

pub(crate) fn classify_ds(inst: &Inst) -> DsClass {
    let Fields::Ds {
        addr,
        offset0,
        offset1,
        gds,
        ..
    } = &inst.fields
    else {
        return DsClass::Skip;
    };
    let name = inst.name();
    if name.starts_with("ds_swizzle") || name.contains("permute") {
        return DsClass::Skip;
    }
    if *gds
        || addr.is_none()
        || matches!(name, "ds_nop" | "ds_append" | "ds_consume" | "ds_ordered_count")
        || name.starts_with("ds_gws")
        || name.contains("addtid")
        || name.contains("src2")
    {
        return DsClass::Unknown;
    }

    if let Some((kind, width, st64)) = match name {
        "ds_read2_b32" => Some((Kind::Read, 4, false)),
        "ds_read2st64_b32" => Some((Kind::Read, 4, true)),
        "ds_read2_b64" => Some((Kind::Read, 8, false)),
        "ds_read2st64_b64" => Some((Kind::Read, 8, true)),
        "ds_write2_b32" => Some((Kind::Write, 4, false)),
        "ds_write2st64_b32" => Some((Kind::Write, 4, true)),
        "ds_write2_b64" => Some((Kind::Write, 8, false)),
        "ds_write2st64_b64" => Some((Kind::Write, 8, true)),
        "ds_wrxchg2_rtn_b32" => Some((Kind::Rmw, 4, false)),
        "ds_wrxchg2st64_rtn_b32" => Some((Kind::Rmw, 4, true)),
        "ds_wrxchg2_rtn_b64" => Some((Kind::Rmw, 8, false)),
        "ds_wrxchg2st64_rtn_b64" => Some((Kind::Rmw, 8, true)),
        _ => None,
    } {
        let scale = width * if st64 { 64 } else { 1 };
        return DsClass::Two {
            kind,
            off0: u64::from(*offset0) * scale,
            off1: u64::from(*offset1) * scale,
            width,
        };
    }

    let off = u64::from(*offset0) | (u64::from(*offset1) << 8);
    if let Some(width) = match name {
        "ds_read_i8"
        | "ds_read_u8"
        | "ds_read_u8_d16"
        | "ds_read_u8_d16_hi"
        | "ds_read_i8_d16"
        | "ds_read_i8_d16_hi" => Some(1),
        "ds_read_i16" | "ds_read_u16" | "ds_read_u16_d16" | "ds_read_u16_d16_hi" => Some(2),
        "ds_read_b32" => Some(4),
        "ds_read_b64" => Some(8),
        "ds_read_b96" => Some(12),
        "ds_read_b128" => Some(16),
        _ => None,
    } {
        return DsClass::One {
            kind: Kind::Read,
            off,
            width,
        };
    }

    if let Some(width) = match name {
        "ds_write_b8" | "ds_write_b8_d16_hi" => Some(1),
        "ds_write_b16" | "ds_write_b16_d16_hi" => Some(2),
        "ds_write_b32" => Some(4),
        "ds_write_b64" => Some(8),
        "ds_write_b96" => Some(12),
        "ds_write_b128" => Some(16),
        _ => None,
    } {
        return DsClass::One {
            kind: Kind::Write,
            off,
            width,
        };
    }

    if let Some(rest) = name.strip_prefix("ds_") {
        let stem = rest.replace("_rtn", "");
        let width = match stem.as_str() {
            "add_u32" | "sub_u32" | "rsub_u32" | "inc_u32" | "dec_u32" | "min_i32"
            | "max_i32" | "min_u32" | "max_u32" | "and_b32" | "or_b32" | "xor_b32"
            | "mskor_b32" | "wrxchg_b32" | "cmpst_b32" | "cmpst_f32" | "cmpswap_b32"
            | "cmpswap_f32" | "min_f32" | "max_f32" | "add_f32" | "wrap_b32" => Some(4),
            "add_u64" | "sub_u64" | "rsub_u64" | "inc_u64" | "dec_u64" | "min_i64"
            | "max_i64" | "min_u64" | "max_u64" | "and_b64" | "or_b64" | "xor_b64"
            | "mskor_b64" | "wrxchg_b64" | "cmpst_b64" | "cmpst_f64" | "cmpswap_b64"
            | "cmpswap_f64" | "min_f64" | "max_f64" | "condxchg32_b64" => Some(8),
            _ => None,
        };
        if let Some(width) = width {
            return DsClass::One {
                kind: Kind::Rmw,
                off,
                width,
            };
        }
    }

    DsClass::Unknown
}
