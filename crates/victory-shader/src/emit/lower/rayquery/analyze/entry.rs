use super::*;

/// Whether diagnostic lifting logs are enabled (`VICTORY_HW_RT_WHY=1`).
pub(crate) fn why_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_RT_WHY").is_some_and(|v| v != "0"))
}

/// Why a program whose lifted form the lowering refused keeps its software
/// walk: the lowering's reason, short.
pub(crate) fn lowering_refused(e: &crate::ShaderError) -> String {
    let mut s = format!("lowering: {e}");
    s.truncate(96);
    s
}

/// Analyzes `parts` and builds a [`Plan`] lifting every fully-verified BVH
/// traversal loop into DXIL `RayQuery`.
pub(crate) fn analyze(parts: &Parts<'_>) -> Plan {
    let mut plan = Plan::default();
    if !super::super::super::super::hw_rt()
        || parts.native.stage != HwStage::Cs
        || parts.res.bvh.is_empty()
    {
        return plan;
    }

    let ir = IrIndex::build(parts.p);
    let why = why_enabled();

    // Collect all `image_bvh64_intersect_ray` and `image_bvh_intersect_ray` sites.
    let mut bvh64_sites: Vec<Site> = Vec::new();
    let mut bvh32_sites: Vec<Site> = Vec::new();
    for (b, block) in parts.p.blocks.iter().enumerate() {
        for (i, inst) in block.insts.iter().enumerate() {
            match inst.name() {
                "image_bvh64_intersect_ray" => bvh64_sites.push((b, i)),
                "image_bvh_intersect_ray" => bvh32_sites.push((b, i)),
                _ => {}
            }
        }
    }

    plan.found[0] = u16::try_from(bvh64_sites.len()).unwrap_or(u16::MAX);

    // Phase 1: Run structural analysis (Steps 1..7) on every `bvh64` site AND
    // every outer `bvh32` loop pair to collect all non-overlapping candidate loops!
    let mut candidates: Vec<LoopCandidate> = Vec::new();
    let mut claimed_blocks: HashSet<usize> = HashSet::new();
    for bvh_site in bvh64_sites {
        match analyze_bvh64_structure(parts, &ir, bvh_site, &claimed_blocks) {
            Ok(cand) => {
                claimed_blocks.extend(cand.loop_blocks.iter().copied());
                candidates.push(cand);
            }
            Err(reason) => {
                plan.skipped("bvh64", &reason);
                if why {
                    let off = parts.p.blocks[bvh_site.0].insts[bvh_site.1].machine.offset;
                    eprintln!(
                        "HWRT-SKIP bvh64 at B{}:{} ({off:#x}): {reason}",
                        bvh_site.0, bvh_site.1
                    );
                }
            }
        }
    }

    // For Template B (`image_bvh_intersect_ray`), first process every outer loop
    // (whose innermost natural loop contains exactly 2 `image_bvh_intersect_ray` sites).
    let mut bvh32_outer_candidates: Vec<(Site, usize, HashSet<usize>)> = Vec::new();
    let mut bvh32_other: Vec<Site> = Vec::new();
    for bvh_site in bvh32_sites {
        if let Some((h, body)) = ir.innermost_loop_containing(bvh_site.0) {
            let cnt = body
                .iter()
                .flat_map(|&b| parts.p.blocks[b].insts.iter())
                .filter(|i| i.name().starts_with("image_bvh"))
                .count();
            if cnt == 2 {
                bvh32_outer_candidates.push((bvh_site, h, body));
                continue;
            }
        }
        bvh32_other.push(bvh_site);
    }
    plan.found[1] = u16::try_from(bvh32_outer_candidates.len()).unwrap_or(u16::MAX);
    for (outer_bvh, outer_header, outer_blocks) in bvh32_outer_candidates {
        match analyze_bvh32_structure(
            parts,
            &ir,
            outer_bvh,
            outer_header,
            outer_blocks,
            &claimed_blocks,
        ) {
            Ok(cand) => {
                claimed_blocks.extend(cand.loop_blocks.iter().copied());
                candidates.push(cand);
            }
            Err(reason) => {
                plan.skipped("bvh32", &reason);
                if why {
                    let off = parts.p.blocks[outer_bvh.0].insts[outer_bvh.1].machine.offset;
                    eprintln!(
                        "HWRT-SKIP bvh32 at B{}:{} ({off:#x}): {reason}",
                        outer_bvh.0, outer_bvh.1
                    );
                }
            }
        }
    }
    for bvh_site in bvh32_other {
        if !claimed_blocks.contains(&bvh_site.0) {
            plan.found[1] = plan.found[1].saturating_add(1);
            plan.skipped("bvh32", "orphan inner/unpaired bvh32");
            if why {
                let off = parts.p.blocks[bvh_site.0].insts[bvh_site.1].machine.offset;
                eprintln!(
                    "HWRT-SKIP bvh32 at B{}:{} ({off:#x}): orphan inner/unpaired bvh32",
                    bvh_site.0, bvh_site.1
                );
            }
        }
    }

    // `VICTORY_HW_RT_LIFT=0` (`hw_rt_lift`): the loops found stay counted, none
    // is lifted, so every one keeps the software walk, whose node test misses
    // with hardware ray tracing (`intersect::bvh_miss`).
    if !super::super::super::super::hw_rt_lift() {
        plan.first_skip = Some("VICTORY_HW_RT_LIFT=0: no loop lifted".to_owned());
        return plan;
    }

    // Phase 2: Fixed-point live-out & attribute verification (Steps 8..9) across
    // all active candidates simultaneously!
    // Analyzing sequentially when Q0 feeds into Q1's software loop caused Q1's
    // own dead `kind != 4` merge PHIs to falsely flag scratch VGPRs as live out
    // of Q0. By ignoring OTHER active candidates' non-callback loop blocks
    // (while still seeding their actual lifted inputs!) and dropping any
    // candidate that fails verification until fixed-point, we stay 100% sound
    // AND lift multi-query shaders completely!
    let mut active: Vec<bool> = vec![true; candidates.len()];
    let mut final_results: Vec<Option<FinalizedCandidate>> = (0..candidates.len()).map(|_| None).collect();
    let mut skip_reasons: Vec<Option<String>> = vec![None; candidates.len()];

    loop {
        let mut dropped_any = false;
        for idx in 0..candidates.len() {
            if !active[idx] {
                continue;
            }
            // Build `other_skipped`, `other_dead_sites`, and `other_seeds` from all OTHER active candidates.
            let mut other_skipped: HashSet<usize> = HashSet::new();
            let mut other_dead_sites: HashSet<Site> = HashSet::new();
            let mut other_seeds: Vec<(Value, usize)> = Vec::new();
            let mut all_active_blocks: HashSet<usize> = HashSet::new();
            for (j, other) in candidates.iter().enumerate() {
                if active[j] {
                    all_active_blocks.extend(other.loop_blocks.iter().copied());
                }
            }
            for (j, other) in candidates.iter().enumerate() {
                if j == idx || !active[j] {
                    continue;
                }
                let cb_blocks: HashSet<usize> = match &other.tri_info.callback {
                    Some(cb) => match &cb.kind {
                        CallbackKind::Blocks { blocks, .. } => blocks.iter().copied().collect(),
                        CallbackKind::Inline { .. } => HashSet::new(),
                    },
                    None => HashSet::new(),
                };
                for &b in &other.loop_blocks {
                    if !cb_blocks.contains(&b) {
                        other_skipped.insert(b);
                    }
                }
                // Include other active candidates' dead pre-loop `v_writelane_b32` stack-init sites
                // (so Q1's `v_writelane_b32 v_stack, 0, 12/13/14` doesn't falsely mark Q0's stack VGPR live!).
                for &ds in &other.bvh32_preloop_dead {
                    other_dead_sites.insert(ds);
                }
                // Seed every entry input `other` actually reads when lifted!
                let seed_input = |other_seeds: &mut Vec<(Value, usize)>, v: Value| {
                    if ir.def_phi.get(&v).is_some_and(|&(b, _)| b == other.header) {
                        if let Some(ev) = ir.header_phi_entry_val(v, &other.loop_blocks) {
                            other_seeds.push((ev, other.header));
                        } else {
                            for &ep in &other.entry_preds {
                                if let Some(pos) = parts.p.blocks[other.header].preds.iter().position(|&x| x == ep)
                                    && let Some(&(_, pi)) = ir.def_phi.get(&v)
                                {
                                    other_seeds.push((parts.p.blocks[other.header].phis[pi].args[pos], ep));
                                }
                            }
                        }
                    } else {
                        other_seeds.push((v, other.header));
                    }
                };
                for c in 0..3 {
                    seed_input(&mut other_seeds, other.origin_vals[c]);
                    seed_input(&mut other_seeds, other.dir_vals[c]);
                }
                seed_input(&mut other_seeds, other.tmax_val);
                if let TMin::Value(v) = other.tri_info.tmin {
                    other_seeds.push((v, other.header));
                }
                match other.inst_block_info.mask {
                    InstanceMask::Const(_) => {}
                    InstanceMask::Value(v) | InstanceMask::ValueShr24(v) => {
                        other_seeds.push((v, other.header));
                    }
                }
                if let Some(df) = other.inst_block_info.dyn_ray_flags {
                    other_seeds.push((df, other.header));
                }
                if let TlasKind::Heap { dynamic: Some(v), .. } = other.tlas_info.kind {
                    other_seeds.push((v, other.header));
                }
                // Also seed all header PHIs explicitly read inside `other`'s callback (user accumulators or invariants)!
                if let Some(cb) = &other.tri_info.callback {
                    let cb_sites_set: HashSet<Site> = callback_sites(parts.p, cb).into_iter().collect();
                    for phi in &parts.p.blocks[other.header].phis {
                        if matches!(phi.reg, Reg::V(_))
                            && other.tri_info.flags_phi != Some(phi.value)
                        {
                            let expanded = expand_forward_in_loop(&ir, phi.value, other.header, &other.loop_blocks);
                            let explicitly_read_in_cb = expanded.iter().any(|&v| {
                                ir.inst_uses.get(&v).is_some_and(|us| {
                                    us.iter().any(|&u| {
                                        cb_sites_set.contains(&u)
                                            && ir.inst(u).reads.iter().any(|&(reg, rv)| {
                                                rv == v && is_explicit_read(ir.inst(u), reg)
                                            })
                                    })
                                })
                            });
                            if explicitly_read_in_cb {
                                seed_input(&mut other_seeds, phi.value);
                            }
                        }
                    }
                    for &(_, src_v) in &cb.forwarded_in_loop_vals {
                        seed_input(&mut other_seeds, src_v);
                    }
                }
                // Also seed pre-loop initial values for active_mask inactive-lane preservation!
                if other.active_mask.is_some() {
                    for hp in [
                        other.tri_info.hit_tri_phi,
                        other.tri_info.hit_inst_phi,
                        other.tri_info.hit_u_phi,
                        other.tri_info.hit_v_phi,
                        other.tri_info.hit_ff_phi,
                    ]
                    .into_iter()
                    .flatten()
                    {
                        seed_input(&mut other_seeds, hp);
                    }
                }
            }
            let _ = &all_active_blocks;

            match finalize_candidate(
                parts,
                &ir,
                &candidates[idx],
                &other_skipped,
                &other_dead_sites,
                &other_seeds,
            ) {
                Ok(fin) => {
                    final_results[idx] = Some(fin);
                }
                Err(reason) => {
                    active[idx] = false;
                    final_results[idx] = None;
                    skip_reasons[idx] = Some(reason);
                    dropped_any = true;
                }
            }
        }
        if !dropped_any {
            break;
        }
    }

    // Phase 3: Assign TLAS root SRV slots & populate `Plan` for all surviving candidates.
    let mut tlas_slot_map: BTreeMap<(u8, u32), u8> = BTreeMap::new();
    let mut next_tlas_slot = SLOT_TLAS_BASE;
    let mut all_lifted_blocks: HashSet<usize> = HashSet::new();
    let mut surviving_bvh32: Vec<(usize, Option<Site>, Vec<Value>)> = Vec::new();
    let mut surviving_meta: Vec<SurvivingMeta> = Vec::new();

    for (idx, cand) in candidates.into_iter().enumerate() {
        let tag = if cand.is_bvh32 { "bvh32" } else { "bvh64" };
        let Some(mut fin) = final_results[idx].take() else {
            plan.skipped(tag, skip_reasons[idx].as_deref().unwrap_or("skipped"));
            if why {
                let off = parts.p.blocks[cand.bvh_site.0].insts[cand.bvh_site.1].machine.offset;
                let reason = skip_reasons[idx].as_deref().unwrap_or("skipped");
                eprintln!(
                    "HWRT-SKIP {tag} at B{}:{} ({off:#x}): {reason}",
                    cand.bvh_site.0, cand.bvh_site.1
                );
            }
            continue;
        };

        let tlas = match cand.tlas_info.kind {
            TlasKind::Table(table) => {
                let tlas_slot = if let Some(&slot) = tlas_slot_map.get(&table) {
                    slot
                } else {
                    if next_tlas_slot > SLOT_TLAS_MAX {
                        plan.skipped(tag, "more than 12 TLAS root SRV slots");
                        if why {
                            let off = parts.p.blocks[cand.bvh_site.0].insts[cand.bvh_site.1].machine.offset;
                            eprintln!(
                                "HWRT-SKIP {tag} at B{}:{} ({off:#x}): exceeded maximum TLAS root SRV slots (12)",
                                cand.bvh_site.0, cand.bvh_site.1
                            );
                        }
                        continue;
                    }
                    let slot = next_tlas_slot;
                    next_tlas_slot += 1;
                    tlas_slot_map.insert(table, slot);
                    slot
                };
                TlasSource::RootTable { tlas_slot }
            }
            TlasKind::Heap { const_off, dynamic } => {
                fin.dead_sites.push((cand.tlas_info.load_site, 0));
                TlasSource::Heap { const_off, dynamic }
            }
        };

        let qidx = plan.query_list.len();
        let kind = usize::from(cand.is_bvh32);
        plan.lifted[kind] = plan.lifted[kind].saturating_add(1);
        all_lifted_blocks.extend(cand.loop_blocks.iter().copied());
        if cand.is_bvh32 {
            surviving_bvh32.push((cand.header, cand.tlas_root_load, cand.bvh32_preloop_regs));
        }

        let query = Query {
            header: cand.header,
            latch: cand.latch,
            exit: cand.exit,
            loop_blocks: cand.loop_blocks,
            entry_preds: cand.entry_preds,
            tlas,
            origin_vals: cand.origin_vals,
            dir_vals: cand.dir_vals,
            tmax_val: cand.tmax_val,
            active_mask: cand.active_mask,
            tmin: cand.tri_info.tmin,
            instance_mask: cand.inst_block_info.mask,
            const_ray_flags: cand.const_ray_flags,
            dyn_ray_flags: cand.inst_block_info.dyn_ray_flags,
            callback: cand.tri_info.callback,
            accumulators: fin.accumulators,
            live_outs: fin.live_outs,
        };

        if why {
            eprintln!(
                "HWRT-LIFT {tag} Q{qidx}: header=B{} latch=B{} exit=B{} tlas={:?} flags={:#x} mask={:?} active={} cb={} live_outs={} attrs={} dead={}",
                query.header,
                query.latch,
                query.exit,
                query.tlas,
                query.const_ray_flags,
                query.instance_mask,
                query.active_mask.is_some(),
                query.callback.is_some(),
                query.live_outs.len(),
                fin.attr_loads.len(),
                fin.dead_sites.len(),
            );
        }

        plan.by_header.insert(query.header, qidx);
        for &b in &query.loop_blocks {
            if b != query.header {
                plan.skipped_blocks.insert(b);
            }
        }
        if let Some(cb) = &query.callback {
            match &cb.kind {
                CallbackKind::Blocks { blocks, .. } => {
                    plan.callback_blocks.extend(blocks.iter().copied());
                }
                CallbackKind::Inline { .. } => {}
            }
        }
        for (site, val) in fin.dead_sites {
            plan.dead_sites.insert(site, val);
        }
        for (site, mut al) in fin.attr_loads {
            al.source = AttrSource::Single(qidx);
            plan.attr_loads.insert(site, al);
        }
        surviving_meta.push(SurvivingMeta {
            tlas_shr8_lo_vals: cand.tlas_info.tlas_shr8_lo_vals,
            tlas_lo_vals: cand.tlas_info.tlas_lo_vals,
            committed_inst_vals: fin.committed_inst_vals,
            committed_tri_vals: fin.committed_tri_vals,
        });
        plan.query_list.push(query);
    }

    // Phase 4: Cross-query merged post-loop committed attribute loads
    // (e.g. Near + Far TLAS queries converging at a shared merge block `B_merge`).
    if plan.query_list.len() >= 2 {
        find_merged_attr_loads(parts, &ir, &surviving_meta, &mut plan, why);
    }

    // Final cross-query pre-loop cleanup for Template B (`s_load_dword [TLAS+48]` -> 1,
    // plus pre-loop `v_writelane_b32` and `v_mbcnt` shared across multiple lifted queries!).
    for (_hdr, root_load, preloop_regs) in surviving_bvh32 {
        if let Some(rl) = root_load {
            plan.dead_sites.insert(rl, 1);
        }
        collect_dead_preloop_bvh32_sites(&ir, &preloop_regs, &all_lifted_blocks, &mut plan.dead_sites);
    }

    plan.tlas_bindings = tlas_slot_map
        .into_iter()
        .map(|((table_slot, table_dword), tlas_slot)| (tlas_slot, table_slot, table_dword))
        .collect();
    plan.tlas_bindings.sort_unstable();
    plan
}
