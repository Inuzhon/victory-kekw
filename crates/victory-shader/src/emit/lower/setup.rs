use super::*;

impl<'a> Lower<'a> {
#[cfg(test)]
pub(super) fn new(x: &'a Parts<'a>, bad: &'a HashMap<Value, Why>) -> Self {
    Self::new_with(x, bad, rayquery::Plan::default(), None)
}

/// With `rq` the ray queries lifted to `RayQuery` ([`rayquery::analyze`]):
/// the analyses below leave out what the lifted loops were (their LDS
/// stack, their lane reads), which the program no longer runs.
pub(super) fn new_with(
    x: &'a Parts<'a>,
    bad: &'a HashMap<Value, Why>,
    rq: rayquery::Plan,
    primitive_masks: Option<[Value; 2]>,
) -> Self {
    let p = x.p;
    let mut phi_at = HashMap::new();
    for (b, block) in p.blocks.iter().enumerate() {
        for (i, phi) in block.phis.iter().enumerate() {
            phi_at.insert(phi.value, (b, i));
        }
    }
    let mut s = Shader::new(x.native.stage == HwStage::Ps);
    s.inputs = x.inputs.clone();
    s.outputs = x.outputs.clone();
    let geometry = primitive_masks.map(|masks| {
        s.geometry = Some(super::shader::Geometry { max_vertices: 3 });
        geometry::Stream::new(&s.outputs, masks)
    });
    // The console's early depth test, where it asks for one and the
    // switch is on (`VICTORY_EARLY_DEPTH`).
    if let StageIo::Ps { db_shader_control, .. } = &x.native.io
        && super::early_depth_of(*db_shader_control, &s.outputs, super::early_depth())
            == super::EarlyDepth::Given
    {
        s.flags |= flags::EARLY_DEPTH_STENCIL;
    }
    // (with ray queries lifted: what the program still runs, not the
    // traversal loops it no longer has, [`rayquery::Plan::is_eliminated`])
    let rq_ref = &rq;
    let insts = || {
        p.blocks.iter().enumerate().flat_map(move |(b, blk)| {
            blk.insts
                .iter()
                .enumerate()
                .filter(move |&(i, _)| !rq_ref.is_eliminated(b, i))
                .map(|(_, inst)| inst)
        })
    };
    // (a lifted program's masks that stay constant per lane were the traversal's)
    let lane_constant_masks = |st: &Structured| !rq.is_active() && lane_constant_masks(st);
    let writes_uavs = insts().any(|i| match i.fields {
        Fields::Image { .. } | Fields::Buffer { .. } => {
            i.name().contains("store") || i.name().contains("atomic")
        }
        Fields::Flat { .. } => {
            i.name().starts_with("global_") && !i.name().starts_with("global_load_")
        }
        _ => false,
    });
    let mut console_lanes = false;
    // LDS accesses get a group barrier each (a console wave split in two host waves)
    let mut split_lds = false;
    // with `split_lds`, LDS accesses in lane branches: the blocks every lane runs, and
    // where the host waves meet around those branches (`lds_analyze`)
    let mut lds_meet: Option<(Vec<bool>, Vec<(bool, bool)>)> = None;
    // a console wave64 program in two host waves of 32 (`exchange`)
    let mut exchange: Option<(u32, bool, Vec<bool>)> = None;
    // a console wave64 program in host waves of 32: the LDS dword of `wave_base`'s counter
    let mut halves: Option<u32> = None;
    // console lanes in a group of several host waves: the LDS dword of `wave_base`'s counter
    let mut ticket: Option<u32> = None;
    // its host waves meet per console wave (`with_pair_meetings`): the first counter's dword
    let mut pairs: Option<u32> = None;
    let mut pair_waves = 0;
    // (and only around the LDS accesses whose order counts)
    let lds_order = {
        let all = if PAIR_MEETINGS.get() || loop_atomics_on() { lds_order(p, x.st) } else { LdsOrder::default() };
        let looped = if loop_atomics_on() { all.looped } else { HashSet::new() };
        if PAIR_MEETINGS.get() {
            LdsOrder { looped, unordered: all.unordered, unstable: all.unstable }
        } else {
            LdsOrder { looped, ..LdsOrder::default() }
        }
    };
    let mut lds_no_meeting: HashSet<(usize, usize)> =
        lds_order.unordered.union(&lds_order.looped).copied().collect();
    // The LDS accesses of lifted loops (their stack) are gone: no meeting for them.
    if rq.is_active() {
        for (b, blk) in p.blocks.iter().enumerate() {
            for (k, inst) in blk.insts.iter().enumerate() {
                if matches!(inst.fields, Fields::Ds { .. }) && rq.is_eliminated(b, k) {
                    lds_no_meeting.insert((b, k));
                }
            }
        }
    }
    if let StageIo::Cs(cs) = x.native.io {
        s.threads = Some(cs.threads);
        // (a lifted program whose only LDS was the traversal's stack has none)
        let live_lds = !rq.is_active()
            || insts().any(|i| {
                matches!(i.fields, Fields::Ds { .. })
                    && !(i.name().starts_with("ds_swizzle") || i.name().contains("permute"))
            });
        s.lds_dwords = if live_lds { cs.lds_bytes() / 4 } else { 0 };
        s.title_lds_dwords = s.lds_dwords;
        // Code reading other lanes needs the console's wave size and
        // lane order; so do lane masks read as numbers, and LDS shared
        // within one wave, where the console compiler leaves out barriers.
        console_lanes = insts().any(|i| {
            let n = i.name();
            n.starts_with("ds_swizzle")
                || n.contains("permute")
                || n.starts_with("v_permlane")
                || n.starts_with("v_mbcnt")
                || matches!(n, "v_readlane_b32" | "v_writelane_b32")
                || matches!(&i.fields, Fields::Valu(v) if v.dpp.is_some())
                || reads_mask_as_data(x.st, i)
                || selects_on_mask_data(x.st, i)
        }) || lane_constant_masks(x.st)
            // (a branch the wave takes together asks the wave)
            || !x.st.wide.is_empty();
        let mut wave = if x.native.wave64 { 64 } else { 32 };
        let group = cs.threads.iter().product::<u32>();
        let one_wave = group <= wave;
        // Half-wave operations can run on independent Wave32s. Cross-half operations
        // and LDS sharing across halves need explicit coordination.
        if wave == 64 && host_max_wave() == 32 && (console_lanes || one_wave && s.lds_dwords > 0) {
            let crosses = insts().any(|i| {
                let n = i.name();
                n.starts_with("v_mbcnt")
                    || matches!(n, "v_readlane_b32" | "v_writelane_b32")
                    || n.starts_with("ds_permute")
                    || reads_mask_as_data(x.st, i)
            }) || lane_constant_masks(x.st)
                || !x.st.wide.is_empty();
            if !crosses && (s.lds_dwords == 0 || group <= 32) {
                wave = 32;
            } else {
                // (Groups of several console waves too: each console wave is two host
                // waves, which exchange through their own pair of dwords.)
                // LDS the console shares within its one wave without barriers: split into
                // two waves of 32, a group barrier before every LDS access keeps their order
                // – where every thread of the group gets there (no lane branch around it,
                // no guard), else a barrier would hang the group
                // (with console waves meeting on their own, only the accesses whose order
                // counts: [`LdsOrder`])
                let lds = |b: usize, k: usize, i: &Inst| {
                    matches!(i.fields, Fields::Ds { .. })
                        && !(i.name().starts_with("ds_swizzle") || i.name().contains("permute"))
                        && !lds_no_meeting.contains(&(b, k))
                };
                if let Some(all) = all_lane_blocks(x.st) {
                    let ok = p.blocks.iter().enumerate().all(|(b, blk)| {
                        blk.insts.iter().enumerate().all(|(k, inst)| {
                            !lds(b, k, inst) || all.get(b).copied().unwrap_or(false)
                        })
                    });
                    let mut lds_ok = !(s.lds_dwords > 0 && group > 32) || ok;
                    let mut lds_refusal: Option<super::lds::Refusal> = None;
                    if !lds_ok {
                        match lds_analyze(p, x.st, x.io, x.res, cs, &all, &lds_no_meeting) {
                            Ok(meet) => {
                                lds_meet = Some((all.clone(), meet));
                                lds_ok = true;
                            }
                            Err(reason) => {
                                lds_refusal = Some(reason);
                            }
                        }
                    }
                    if !lds_ok {
                        // (the blocks whose LDS accesses not every lane runs: with the
                        // branches around them taken wave-wide they get their barriers)
                        for (b, blk) in p.blocks.iter().enumerate() {
                            if !all.get(b).copied().unwrap_or(false)
                                && blk.insts.iter().enumerate().any(|(k, inst)| lds(b, k, inst))
                            {
                                need(b);
                            }
                        }
                    }
                    if lds_ok {
                        wave = 32;
                        split_lds = s.lds_dwords > 0 && group > 32;
                        if crosses {
                            // lanes 32..63 are the other host wave: masks, lane reads and lane
                            // numbers go through two exchange dwords past the program's LDS
                            exchange = Some((s.lds_dwords, group <= 32, all));
                            s.lds_dwords += 2 * group.div_ceil(64);
                        }
                    }
                    // `VICTORY_WAVE_WHY=1`: why a program keeps 64-lane waves (one line per reason)
                    if wave == 64 && std::env::var_os("VICTORY_WAVE_WHY").is_some() {
                        log_wave64_why(p, x.st, group, s.lds_dwords > 0, false, lds_refusal);
                    }
                } else if wave == 64 && std::env::var_os("VICTORY_WAVE_WHY").is_some() {
                    log_wave64_why(p, x.st, group, s.lds_dwords > 0, true, None);
                }
            }
        }
        if wave == 32 && x.native.wave64 {
            // console threads go to host waves in the order the waves take them (`wave_base`)
            halves = Some(s.lds_dwords);
            s.lds_dwords += 1;
            if PAIR_MEETINGS.get() && group > 64 && group % 64 == 0 && (split_lds || exchange.is_some()) {
                // a counter per console wave, then two exchange buffers of four dwords each,
                // then the dwords of [pair]'s area
                pairs = Some(s.lds_dwords);
                pair_waves = group / 64;
                s.lds_dwords += (9 + pair::AREA_DWORDS) * pair_waves;
            }
        } else if console_lanes
            && group > wave
            && ticket_on()
            && (s.lds_dwords < HOST_LDS_DWORDS || cs.threads[1] * cs.threads[2] != 1)
        {
            // the flat id rounded down is not a host wave's base on every host (#1243: NVIDIA
            // fills 2-D groups from 16 x 2 tiles). A group in one dimension whose LDS has no
            // dword left for the counter (`CS_CollectTriangles_Meshlets` folded: 8,192 of its
            // own) does without: its host waves hold 32-aligned runs of flat ids. A 2-D one
            // takes it and is refused past the host's 32 KiB (`run`).
            ticket = Some(s.lds_dwords);
            s.lds_dwords += 1;
        }
        if console_lanes || one_wave && s.lds_dwords > 0 {
            s.wave_size = Some(wave);
        }
    }
    // Room for one dword pair per console wave per meet, behind the program's LDS.
    // A site that does not fit is refused rather than declared past the host's 32 KiB.
    let half_meet = HALF_MEETS.get() && s.wave_size == Some(32);
    let (meet_base, meet_cap, meet_waves, meet_tally, wave_all, group_all) = if half_meet {
        let group = s.threads.map(|t| t.into_iter().product::<u32>()).unwrap_or(0);
        let waves = group.div_ceil(64).max(1);
        // Three dwords past the table count meetings, wait polls and wait atomics.
        let spare = HOST_LDS_DWORDS.saturating_sub(s.lds_dwords).saturating_sub(3);
        let per = 2 * waves;
        let cap = spare.checked_div(per).unwrap_or(0);
        let base = s.lds_dwords;
        s.lds_dwords += cap * per;
        let tally = s.lds_dwords;
        s.lds_dwords += 3;
        (
            base,
            cap,
            waves,
            tally,
            all_lane_blocks(x.st).unwrap_or_default(),
            every_thread_blocks(x.st).unwrap_or_default(),
        )
    } else {
        (0, 0, 0, 0, Vec::new(), Vec::new())
    };
    // The title's barriers a thread of the group may never reach, which
    // leaves the others waiting on the host: those in blocks some lanes
    // do not run, and all of them in a program with a loop closed by a
    // plain jump (a lane still in it at the iteration limit leaves the
    // program there, `abort_block`).
    // A loop closed by a plain jump: a lane still in it at the iteration limit leaves the
    // program there (`abort_block`), so no block is sure to see every thread of the group.
    let cut_short = {
        let order = crate::ir::reverse_postorder(&p.blocks);
        let mut place = vec![usize::MAX; p.blocks.len()];
        for (n, &b) in order.iter().enumerate() {
            place[b] = n;
        }
        let back = |from: usize, to: usize| {
            let at = |b: usize| place.get(b).copied().unwrap_or(usize::MAX);
            at(from) != usize::MAX && at(to) <= at(from)
        };
        x.st.exits.iter().enumerate().any(|(b, e)| matches!(*e, LaneExit::Jump(t) if back(b, t)))
    };
    // With console waves meeting on their own: the IR blocks every thread of the group runs
    // once, where a group barrier waits for no one who does not come (as the title's own
    // `s_barrier` there).
    let group_blocks = if pairs.is_some() && !cut_short {
        all_lane_blocks_of(x.st, true)
            .zip(once_per_thread(x.st))
            .map(|(all, once)| all.iter().zip(&once).map(|(&a, &o)| a && o).collect())
    } else {
        None
    };
    let fence_only: HashSet<usize> = if insts().any(|i| i.name() == "s_barrier") {
        // (with console waves meeting on their own, a branch one takes wave-wide may be
        // taken another way by the others)
        let all = all_lane_blocks_of(x.st, pairs.is_some());
        (0..p.blocks.len())
            .filter(|&b| p.blocks[b].insts.iter().any(|i| i.name() == "s_barrier"))
            .filter(|&b| {
                cut_short
                    || all
                        .as_ref()
                        .is_none_or(|all| !all.get(b).copied().unwrap_or(false))
            })
            .collect()
    } else {
        HashSet::new()
    };
    let uav_ord = match x.native.io {
        StageIo::Cs(cs) if writes_uavs && x.native.wave64 && uav_order_on() => {
            let group = cs.threads.iter().product::<u32>();
            let host = host_max_wave();
            if group > 32 && (host >= 64 || host == 32) {
                let conv = if host == 32 && !cut_short {
                    if group <= 64 {
                        all_lane_blocks(x.st).unwrap_or_default()
                    } else {
                        every_thread_blocks(x.st).unwrap_or_default()
                    }
                } else {
                    Vec::new()
                };
                let ord = uav_order(p, x.st, x.native, x.res, &conv, &fence_only);
                if ord.needed && host >= 64 {
                    s.wave_size = Some(64);
                    UavOrder::default()
                } else if host == 32 {
                    ord
                } else {
                    UavOrder::default()
                }
            } else {
                UavOrder::default()
            }
        }
        _ => UavOrder::default(),
    };
    let mut no_barrier = HashSet::new();
    if let StageIo::Ms(ms) = &x.native.io {
        s.prims = x.prims.clone();
        // The group in whole console waves: a wave64 program sets all
        // its lanes on (`s_mov_b64 exec, -1`) and newer compilers give
        // the upper half of a 32-thread group vertices and primitives
        // to export, while the stage data holds the HLSL count.
        let wave = if x.native.wave64 { 64 } else { 32 };
        s.threads = Some([ms.threads.next_multiple_of(wave), 1, 1]);
        s.lds_dwords = ms.lds_bytes.div_ceil(4);
        s.title_lds_dwords = s.lds_dwords;
        s.mesh = Some(super::shader::Mesh {
            max_vertices: ms.max_vertices,
            max_primitives: ms.max_primitives,
            topology: ms.topology,
        });
        // Barriers order the lanes' LDS accesses; the console's
        // allocation request needs them too, but the host does not. One
        // lane sends that request, and what it dominates (the path for
        // counts out of range) runs in that lane alone, so its barrier
        // would hang the host.
        let order = crate::ir::reverse_postorder(&p.blocks);
        let mut index = vec![usize::MAX; p.blocks.len()];
        for (n, &b) in order.iter().enumerate() {
            index[b] = n;
        }
        let idom = crate::ir::idoms(&p.blocks, &order, &index);
        let alloc: Vec<usize> = (0..p.blocks.len())
            .filter(|&b| {
                p.blocks[b].insts.iter().any(|i| {
                    i.name() == "s_sendmsg"
                        && matches!(i.fields, Fields::Sopp { imm } if imm & 0xF == GS_ALLOC_REQ)
                })
            })
            .collect();
        for &b in &order {
            let mut d = b;
            let dominated = loop {
                if alloc.contains(&d) {
                    break true;
                }
                if idom[d] == d || idom[d] == usize::MAX {
                    break false;
                }
                d = idom[d];
            };
            if ms.lds_bytes == 0 || dominated {
                no_barrier.insert(b);
            }
        }
    }
    Lower {
        s,
        geometry,
        x,
        bad,
        lane_fail: HashMap::new(),
        vals: HashMap::new(),
        floats: HashMap::new(),
        block: vec![None; p.blocks.len()],
        cur: 0,
        bools: HashMap::new(),
        lane_bits: HashMap::new(),
        phi_at,
        mask_phis: HashMap::new(),
        pending_masks: Vec::new(),
        data_phis: Vec::new(),
        read_phis: HashSet::new(),
        stale: HashSet::new(),
        coherent: HashSet::new(),
        root_copy: None,
        page_there: None,
        looks: Vec::new(),
        idom: None,
        ordered: if x.native.stage == HwStage::Ps {
            ordered_section(p)
        } else {
            HashSet::new()
        },
        params: x.res.params.iter().map(|&(v, p, d)| (v, (p, d))).collect(),
        user_data: None,
        user_reads: BTreeMap::new(),
        samplers: Vec::new(),
        descriptors: x
            .res
            .descriptors
            .iter()
            .map(|d| ((d.site, d.role == Role::Sampler), &d.source))
            .collect(),
        scalar: x.res.scalar.iter().copied().collect(),
        numbers: OnceCell::new(),
        readers: OnceCell::new(),
        exports: x.io.exports.iter().map(|e| (e.site, e)).collect(),
        interps: {
            let mut m: HashMap<Site, &Interp> = x.io.interps.iter().map(|(s, i)| (*s, i)).collect();
            // A first half whose result is also read as data (an f16 second half keeps
            // the other half of its dst, PS_DeferredTextured): evaluated as the pair it
            // starts. Approximate for those other bits (P0 + i P10 on the console); a
            // first half only the second half reads is gone before lowering.
            // Only in the second translation of a program the first
            // one refused for it ([`with_first_half_pairs`]).
            if FIRST_HALF_PAIRS.get() && std::env::var_os("VICTORY_FIRST_HALF").is_none_or(|v| v != "0") {
                for (_, i) in &x.io.interps {
                    if let Interp::Interpolated { first, .. } = i {
                        for s in first {
                            m.entry(*s).or_insert(i);
                        }
                    }
                }
            }
            m
        },
        centroid_inputs: HashSet::new(),
        handles: HashMap::new(),
        heap_indices: HashMap::new(),
        marked_slots: HashMap::new(),
        pending_marks: Vec::new(),
        strides: HashMap::new(),
        edges: HashMap::new(),
        exported: vec![false; p.blocks.len()],
        rpo: vec![usize::MAX; p.blocks.len()],
        tail: vec![None; p.blocks.len()],
        writes_uavs,
        src0: None,
        console_lanes,
        split_lds,
        lds_meet,
        uav_before_inst: uav_ord.before_inst,
        uav_before_exit: uav_ord.before_exit,
        uav_fence_before_inst: uav_ord.fence_before_inst,
        local: exchange.is_some() && LOCAL_WAVES.get(),
        local_ok: false,
        local_any: LOCAL_ANY.get(),
        uniform: match &exchange {
            Some((_, false, all)) if !LOCAL_WAVES.get() => {
                lane_uniform(p, x.st, all, split_lds && super::group_sync() != 0, &lds_order.unstable)
            }
            _ => HashSet::new(),
        },
        own_bits: match &exchange {
            Some((_, false, _)) if !LOCAL_WAVES.get() && own_bits_on() => {
                super::own_bits::find(p, x.st, std::env::var_os("VICTORY_WAVE_WHY").is_some())
            }
            _ => Default::default(),
        },
        exchange,
        private_exchange_dwords: 0,
        clane: None,
        every_lane: if FOLDED.get() { all_lane_blocks(x.st) } else { None },
        pair: None,
        halves,
        ticket,
        wave_base: None,
        wave_rank: None,
        pairs,
        meeting: None,
        lds_unordered: lds_order.unordered.clone(),
        lds_looped: lds_order.looped.clone(),
        pair_waves,
        pair_base: None,
        group_blocks,
        pair_safe: true,
        flat: None,
        no_barrier,
        fence_only,
        half_outputs: half_outputs(&x.native.io, &x.outputs),
        mask_data: match x.native.stage {
            HwStage::Cs => MaskData::Console,
            HwStage::Ps | HwStage::Vs => MaskData::Host,
            _ => MaskData::None,
        },
        mask_ok: false,
        number_of_mask: false,
        ballots: HashMap::new(),
        balloting: HashSet::new(),
        def_block: p
            .blocks
            .iter()
            .enumerate()
            .flat_map(|(b, block)| {
                block
                    .insts
                    .iter()
                    .flat_map(move |i| i.writes.iter().map(move |w| (w.1, b)))
                    .chain(block.phis.iter().map(move |phi| (phi.value, b)))
            })
            .collect(),
        cur_ir: 0,
        sections: HashMap::new(),
        section_out: HashSet::new(),
        mode16: round16::Mode::Default,
        code_table: None,
        particle_knee: None,
        glass_miss_surface: None,
        small_particle_weight: None,
        particle_source_scale: None,
        counters: HashMap::new(),
        trips: HashMap::new(),
        abort: None,
        exit_caps: HashMap::new(),
        half_meet,
        meet_base,
        meet_cap,
        meet_waves,
        meet_tally,
        meets: 0,
        lds_reads: 0,
        lds_writes: 0,
        meet_uav: None,
        lds_run: None,
        meet_refuse: None,
        wave_all,
        group_all,
        sync_block: 0,
        #[cfg(test)]
        group_barriers: 0,
        #[cfg(test)]
        half_meet_count: 0,
        tlas_srvs: rq.tlas_bindings.clone(),
        rq,
        rq_handles: HashMap::new(),
        rq_merge_phis: HashMap::new(),
        #[cfg(test)]
        group_sync_blocks: Vec::new(),
        partial_active: None,
        cube_arrays: cube_arrays(p, x.res),
    }
}

/// The dword of the program's code at byte `byte` (a constant table
/// the compiler appends to the code), as an internal constant array.
// shortcut: an index outside the table reads its last dword (the
// console would read whatever memory follows the code).
pub(super) fn code_dword(&mut self, byte: V) -> Result<V, Why> {
    let (g, base, len) = match self.code_table {
        Some(t) => t,
        None => {
            let addresses: Vec<&Address> = self
                .x
                .res
                .scalar
                .iter()
                .map(|s| &s.1)
                .chain(self.x.res.descriptors.iter().flat_map(|d| {
                    d.source.leaves().into_iter().filter_map(|l| match l {
                        Source::Built { address, .. } => Some(address),
                        _ => None,
                    })
                }))
                .filter(|a| a.param == CODE)
                .collect();
            let lowest = addresses.iter().map(|a| a.offset & !3).min().ok_or("a code table")?;
            // (A computed index below the start wraps in the unsigned
            // compare below and reads the last dword, like one past the end.)
            let first = if code_table_after() { code_table_start(self.x.p, &addresses, lowest) } else { lowest };
            let code = &self.x.native.code;
            let words: Vec<u32> = code
                .get(first as usize..)
                .ok_or("a code table past the code")?
                .chunks(4)
                .map(|c| {
                    let mut w = [0u8; 4];
                    w[..c.len()].copy_from_slice(c);
                    u32::from_le_bytes(w)
                })
                .collect();
            if words.is_empty() {
                return Err("a code table past the code");
            }
            let elems: Vec<V> = words.iter().map(|&w| self.s.m.i32(w)).collect();
            let arr = self.s.m.array(words.len() as u32, self.s.t.i32);
            let init = self.s.m.aggregate(arr, &elems);
            let g = self.s.m.constant_global("code", init);
            let t = (g, first, words.len() as u32);
            self.code_table = Some(t);
            t
        }
    };
    let c = self.cur;
    let k = self.s.m.i32(base);
    let rel = self.s.m.bin(c, Bin::Sub, byte, k);
    let two = self.s.m.i32(2);
    let index = self.s.m.bin(c, Bin::LShr, rel, two);
    let last = self.s.m.i32(len - 1);
    let over = self.s.m.cmp(c, pred::IUGT, index, last);
    let index = self.s.m.select(c, over, last, index);
    let at = self.s.m.element(c, g, index);
    Ok(self.s.m.load(c, at))
}

/// A global memory load (`global_load_*`): from the program's constant
/// table, or from a root SRV at the address the title sets.
pub(super) fn flat(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
    let Fields::Flat { dst, .. } = &inst.fields else {
        unreachable!()
    };
    self.root_copy = None;
    let name = inst.name();
    if self.scalar.get(&(b, i)).is_some_and(|a| a.param == MEMORY) {
        return self.memory_flat(inst, b, i);
    }
    let rest = name
        .strip_prefix("global_load_")
        .ok_or("a global memory write")?;
    let (n, sub) = match rest {
        "dword" => (1, None),
        "dwordx2" => (2, None),
        "dwordx3" => (3, None),
        "dwordx4" => (4, None),
        "ubyte" => (1, Some((8, false))),
        "sbyte" => (1, Some((8, true))),
        "ushort" => (1, Some((16, false))),
        "sshort" => (1, Some((16, true))),
        _ => return Err(name),
    };
    let a = *self
        .scalar
        .get(&(b, i))
        .ok_or("an untracked global address")?;
    let guard = self.effect_guard(b, i)?;
    let Some(Operand::Vector { reg, .. }) = *dst else {
        return Err("a global load result");
    };
    let c = self.cur;
    let mut off = self.s.m.i32(a.offset);
    for d in [a.dynamic, a.dynamic2].into_iter().flatten() {
        let d = self.i32_of(d)?;
        off = self.s.m.bin(c, Bin::Add, off, d);
    }
    let h = if a.param == CODE {
        None
    } else {
        let src = Source::Built {
            address: a,
            bits: 0,
            words: [0, 0],
        };
        if let Some(bias) = self.root_bias(a.param) {
            off = self.s.m.bin(c, Bin::Add, off, bias);
        }
        match self.root_memory(&src, off, guard, false, None) {
            Some((h, byte)) => {
                off = byte;
                Some(h)
            }
            None => Some(self.handle((b, i), &src, false, (11, 0))?),
        }
    };
    let c = self.cur;
    let dword = |l: &mut Self, byte: V| -> Result<V, Why> {
        match h {
            None => l.code_dword(byte),
            Some(h) => {
                let c = l.cur;
                let (u, mask, al) = (l.s.m.undef(l.s.t.i32), l.s.m.i8(1), l.s.m.i32(4));
                let r = l.s.op(
                    c,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    l.s.t.res_ret,
                    139,
                    &[h, byte, u, mask, al],
                );
                let x = l.s.m.extract(c, r, 0);
                Ok(l.as_int(x))
            }
        }
    };
    for k in 0..n {
        let x = match sub {
            None => {
                let four = self.s.m.i32(4 * k);
                let at = self.s.m.bin(c, Bin::Add, off, four);
                dword(self, at)?
            }
            Some((width, signed)) => {
                // shortcut: the field is taken not to cross a dword.
                let (not3, three) = (self.s.m.i32(!3), self.s.m.i32(3));
                let at = self.s.m.bin(c, Bin::And, off, not3);
                let w = dword(self, at)?;
                let byte = self.s.m.bin(c, Bin::And, off, three);
                let sh = self.s.m.bin(c, Bin::Shl, byte, three);
                let x = self.s.m.bin(c, Bin::LShr, w, sh);
                let left = self.s.m.i32(32 - width);
                let x = self.s.m.bin(c, Bin::Shl, x, left);
                self.s
                    .m
                    .bin(c, if signed { Bin::AShr } else { Bin::LShr }, x, left)
            }
        };
        self.write(inst, Reg::V(reg + k as u16), x, guard);
    }
    Ok(())
}

/// Finds the whole-wave sections and the values they leave.
pub(super) fn find_sections(&mut self) {
    let p = self.x.p;
    let mut inside: HashMap<Value, (usize, usize, usize)> = HashMap::new();
    for b in 0..p.blocks.len() {
        let found = super::wave::sections(p, b);
        for (&start, sec) in &found {
            for i in start + 1..sec.end {
                for &(_, w) in &p.blocks[b].insts[i].writes {
                    inside.insert(w, (b, start, sec.end));
                }
            }
        }
        if !found.is_empty() {
            self.sections.insert(b, found);
        }
    }
    if inside.is_empty() {
        return;
    }
    for (b, block) in p.blocks.iter().enumerate() {
        for phi in &block.phis {
            self.section_out
                .extend(phi.args.iter().filter(|a| inside.contains_key(a)));
        }
        for (i, inst) in block.insts.iter().enumerate() {
            for &(_, r) in &inst.reads {
                if let Some(&(sb, start, end)) = inside.get(&r)
                    && !(sb == b && i > start && i < end)
                {
                    self.section_out.insert(r);
                }
            }
        }
    }
}

/// An instruction inside a whole-wave section: the values that leave
/// the section are made from what the simulation found them to be.
pub(super) fn section_inst(&mut self, b: usize, i: usize, start: usize) {
    const UNKNOWN: Why = "a whole-wave section step the simulation does not follow";
    let inst = &self.x.p.blocks[b].insts[i];
    for &(_, w) in &inst.writes {
        let val = if self.section_out.contains(&w) {
            let shape = self.sections[&b][&start].shapes.get(&w).copied();
            let own = self.own_bits.totals.contains(&w);
            match shape.ok_or(UNKNOWN).and_then(|sh| self.shape(sh, own)) {
                Ok(x) => Val::I32(x),
                Err(why) => Val::Missing(why),
            }
        } else {
            Val::Missing(UNKNOWN)
        };
        self.vals.insert(w, val);
    }
}

/// A value a whole-wave section leaves, as DXIL wave operations over the
/// host's active lanes: the console's result with console lanes; on
/// another wave size, what the HLSL wave operation the console compiler
/// expanded gives on that wave.
///
/// `own`: a wave OR that only steers a loop over each lane's own bits
/// ([`super::own_bits`]); where two host waves cannot exchange their halves' ORs it is
/// this host wave's.
pub(super) fn shape(&mut self, shape: super::wave::Shape, own: bool) -> Result<V, Why> {
    use super::wave::{Op, Shape};
    let (op, src, mask, ident, prefix) = match shape {
        Shape::K(k) => return Ok(self.s.m.i32(k)),
        Shape::Value(v) => return self.i32_of(v),
        Shape::Active(op, src, mask, ident) => (op, src, mask, ident, None),
        Shape::ActiveF64(lo, hi, mask, high) => {
            return self.active_f64_sum(lo, hi, mask, high);
        }
        Shape::Masked(src, mask, ident) => {
            let c = self.cur;
            let &m = self
                .x
                .st
                .masks
                .get(&mask)
                .ok_or("a wave reduction's untracked mask")?;
            let on = self.boolean(m, c)?;
            let on = self.launched_mask(c, on, mask);
            let x = self.i32_of(src)?;
            let id = self.s.m.i32(ident);
            return Ok(self.s.m.select(c, on, x, id));
        }
        Shape::Prefix(op, src, mask, ident, inclusive) => {
            (op, src, mask, ident, Some(inclusive))
        }
    };
    // Mesh: no host wave size can be declared, so a reduction is over this host wave
    // only. A minimum or maximum is taken that way: the compiler's "next distinct
    // value" loop (the wave's minimum, then the lanes that hold it) serves every
    // lane however the lanes are divided into waves. A sum, a bit reduction or a
    // prefix would be of part of a console wave: still refused.
    if self.mask_data == MaskData::None
        && (prefix.is_some()
            || !matches!(
                op,
                Op::MinU | Op::MaxU | Op::MinI | Op::MaxI | Op::MinF | Op::MaxF
            ))
    {
        return Err("a wave reduction in a mesh shader");
    }
    let c = self.cur;
    let &m = self
        .x
        .st
        .masks
        .get(&mask)
        .ok_or("a wave reduction's untracked mask")?;
    let on = self.boolean(m, c)?;
    let on = self.launched_mask(c, on, mask);
    let x = self.i32_of(src)?;
    let id = self.s.m.i32(ident);
    let x = self.s.m.select(c, on, x, id);
    self.s.flags |= flags::WAVE_OPS;
    if op == Op::AddH {
        return match prefix {
            Some(_) => Err("a wave prefix of an operation other than a sum"),
            None => self.half_sum(x),
        };
    }
    let float = matches!(op, Op::AddF | Op::MinF | Op::MaxF);
    let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
    let arg = if float { self.as_float(x) } else { x };
    let ty = if float { f32t } else { i32t };
    let sfx = if float { "f32" } else { "i32" };
    let r = match (op, prefix) {
        (Op::AddU | Op::AddF, Some(inclusive)) => {
            let (k0, k1) = (self.s.m.i8(0), self.s.m.i8(1));
            let r = self.s.op(
                c,
                &format!("wavePrefixOp.{sfx}"),
                Attr::NoUnwind,
                ty,
                121,
                &[arg, k0, k1],
            );
            if inclusive {
                self.s.m.bin(c, Bin::Add, r, arg)
            } else {
                r
            }
        }
        (_, Some(_)) => return Err("a wave prefix of an operation other than a sum"),
        (Op::Or | Op::And | Op::Xor, None) => {
            let k = self.s.m.i8(match op {
                Op::And => 0,
                Op::Or => 1,
                _ => 2,
            });
            self.s
                .op(c, "waveActiveBit.i32", Attr::NoUnwind, i32t, 120, &[arg, k])
        }
        (_, None) => {
            let (code, unsigned) = match op {
                Op::AddU => (0, 1),
                Op::AddF => (0, 0),
                Op::MinU => (2, 1),
                Op::MaxU => (3, 1),
                Op::MinI | Op::MinF => (2, 0),
                _ => (3, 0),
            };
            let (k, u) = (self.s.m.i8(code), self.s.m.i8(unsigned));
            self.s.op(
                c,
                &format!("waveActiveOp.{sfx}"),
                Attr::NoUnwind,
                ty,
                119,
                &[arg, k, u],
            )
        }
    };
    // two host waves of 32 hold the console's 64 lanes: their results combine
    let r = if self.local || self.exchange.as_ref().is_some_and(|e| e.1) {
        // this host wave's own result (and prefix): each wave on its own, or a group of
        // 32 threads or fewer, which one host wave holds whole (combining with the 0 a
        // missing half "gives" broke AND, MIN and signed MAX)
        r
    } else if own && prefix.is_none() && op == Op::Or && !self.all_lanes(self.cur_ir) {
        // each thread walks the bits of this value and works only at its own, which the
        // host wave's OR holds: the same run as with the console wave's OR
        r
    } else if self.exchange.is_some() {
        if !self.all_lanes(self.cur_ir) {
            need(self.cur_ir);
            return Err("a wave reduction where not every lane runs");
        }
        let bits = |l: &mut Self, v: V| if float { l.as_int(v) } else { v };
        let back = |l: &mut Self, v: V| if float { l.as_float(v) } else { v };
        match prefix {
            Some(_) => {
                // the upper half adds the lower half's total to its prefix
                let (k0, ku) = (self.s.m.i8(0), self.s.m.i8(u8::from(!float)));
                let total = self.s.op(c, &format!("waveActiveOp.{sfx}"), Attr::NoUnwind, ty, 119, &[arg, k0, ku]);
                let tb = bits(self, total);
                let c = self.cur;
                let (lo, _) = self.exchange_halves(c, tb)?;
                let c = self.cur;
                let lo = back(self, lo);
                let cl = self.console_lane();
                let k32 = self.s.m.i32(32);
                let upper = self.s.m.cmp(c, pred::IUGE, cl, k32);
                let zero = if float { self.s.m.f32(0) } else { self.s.m.i32(0) };
                let add = self.s.m.select(c, upper, lo, zero);
                self.s.m.bin(c, Bin::Add, r, add)
            }
            None => {
                let rb = bits(self, r);
                let c = self.cur;
                let (lo, hi) = self.exchange_halves(c, rb)?;
                let c = self.cur;
                let (lo, hi) = (back(self, lo), back(self, hi));
                match op {
                    Op::AddU | Op::AddF => self.s.m.bin(c, Bin::Add, lo, hi),
                    Op::Or => self.s.m.bin(c, Bin::Or, lo, hi),
                    Op::And => self.s.m.bin(c, Bin::And, lo, hi),
                    Op::Xor => self.s.m.bin(c, Bin::Xor, lo, hi),
                    _ => {
                        // FMax 35, FMin 36, IMax 37, IMin 38, UMax 39, UMin 40
                        let code = match op {
                            Op::MaxF => 35,
                            Op::MinF => 36,
                            Op::MinU => 40,
                            Op::MaxU => 39,
                            Op::MinI => 38,
                            _ => 37,
                        };
                        self.s.op(c, &format!("binary.{sfx}"), Attr::ReadNone, ty, code, &[lo, hi])
                    }
                }
            }
        }
    } else {
        r
    };
    Ok(if float { self.as_int(r) } else { r })
}

/// `WaveActiveSum` of 64-bit floats (`f64(lo, hi)` in active lanes, `+0.0` elsewhere),
/// returning the low (`!high`) or high (`high`) 32-bit word.
pub(super) fn active_f64_sum(
    &mut self,
    lo: Value,
    hi: Value,
    mask: Value,
    high: bool,
) -> Result<V, Why> {
    if self.mask_data == MaskData::None {
        return Err("a wave reduction in a mesh shader");
    }
    let c = self.cur;
    let &m = self
        .x
        .st
        .masks
        .get(&mask)
        .ok_or("a wave reduction's untracked mask")?;
    let on = self.boolean(m, c)?;
    let on = self.launched_mask(c, on, mask);
    let lo = self.i32_of(lo)?;
    let hi = self.i32_of(hi)?;
    let z = self.s.m.i32(0);
    let lo = self.s.m.select(c, on, lo, z);
    let hi = self.s.m.select(c, on, hi, z);
    self.s.flags |= flags::WAVE_OPS | flags::DOUBLES;
    let f64t = self.s.m.double();
    let i32t = self.s.t.i32;
    let split_ty = self
        .s
        .m
        .named_struct("dx.types.splitdouble", vec![i32t, i32t]);
    let arg = self
        .s
        .op(c, "makeDouble.f64", Attr::ReadNone, f64t, 101, &[lo, hi]);
    let (k0, k0b) = (self.s.m.i8(0), self.s.m.i8(0));
    let sum = self
        .s
        .op(c, "waveActiveOp.f64", Attr::NoUnwind, f64t, 119, &[arg, k0, k0b]);
    let split = self
        .s
        .op(c, "splitDouble.f64", Attr::ReadNone, split_ty, 102, &[sum]);
    let mut r_lo = self.s.m.extract(c, split, 0);
    let mut r_hi = self.s.m.extract(c, split, 1);
    if self.exchange.is_some() {
        if !self.all_lanes(self.cur_ir) {
            need(self.cur_ir);
            return Err("a wave reduction where not every lane runs");
        }
        let (lo0, lo1) = self.exchange_halves(self.cur, r_lo)?;
        let (hi0, hi1) = self.exchange_halves(self.cur, r_hi)?;
        let c = self.cur;
        let d0 = self
            .s
            .op(c, "makeDouble.f64", Attr::ReadNone, f64t, 101, &[lo0, hi0]);
        let d1 = self
            .s
            .op(c, "makeDouble.f64", Attr::ReadNone, f64t, 101, &[lo1, hi1]);
        let total = self.s.m.bin(c, Bin::Add, d0, d1);
        let split = self
            .s
            .op(c, "splitDouble.f64", Attr::ReadNone, split_ty, 102, &[total]);
        r_lo = self.s.m.extract(c, split, 0);
        r_hi = self.s.m.extract(c, split, 1);
    }
    Ok(if high { r_hi } else { r_lo })
}

/// The sum of two 16-bit floats (the low halves of `a` and `b`) as the console's
/// `v_add_f16` gives it: added in f32 and rounded to 16 bits, to nearest
/// ([`Self::f16_nearest`]).
pub(super) fn add_halves(&mut self, a: V, b: V) -> V {
    let c = self.cur;
    let f32t = self.s.t.f32;
    let low = self.s.m.i32(0xFFFF);
    let wide = |l: &mut Self, x: V| {
        let h = l.s.m.bin(c, Bin::And, x, low);
        l.s.op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h])
    };
    let (fa, fb) = (wide(self, a), wide(self, b));
    let f = self.s.m.bin(c, Bin::Add, fa, fb);
    self.f16_nearest(f)
}

/// `WaveActiveSum` of 16-bit floats (`x`: each lane's term in its low half, +0 in the
/// lanes outside the mask), bit for bit as the console adds it: every addition rounds to
/// 16 bits, so the order counts, and the compiler's is the balanced tree over the lanes
/// in their order (lanes 2k and 2k+1, then pairs, ... then the wave's two halves;
/// [`super::wave::buddies`]). Each lane adds its partner's partial sum, read from the
/// lane whose number differs in one bit, step by step; two host waves of 32 then exchange
/// their halves' sums for the last addition. The high half of the result is lane 0's,
/// which no `v_add_f16` writes.
/// On a host wave of 64 lanes where not every lane runs, the lanes that are elsewhere
/// count as the console's do (it masks them to +0): a partner's partial sum is read from
/// the first lane there is of the partner's run of lanes, and is +0 without one. Two host
/// waves of 32 can only exchange where every lane runs: refused elsewhere, in a thread
/// group that does not fill its waves, and for each half-wave on its own (half a sum is
/// no sum).
pub(super) fn half_sum(&mut self, x: V) -> Result<V, Why> {
    const WHERE: Why = "a wave sum of 16-bit floats where not every lane runs";
    let threads = self.s.threads.ok_or("a wave sum of 16-bit floats outside compute")?;
    if threads.iter().product::<u32>() % 64 != 0 {
        return Err("a wave sum of 16-bit floats in a wave that is not full");
    }
    if self.local {
        return Err("a wave sum of 16-bit floats in a half-wave");
    }
    // two host waves of 32 that exchange, or one host wave of 64 lanes
    let halves = match (&self.exchange, self.s.wave_size) {
        (Some((_, false, _)), _) => true,
        (None, Some(64)) if self.x.p.wave64 => false,
        _ => return Err("a wave sum of 16-bit floats on these waves"),
    };
    let every = if halves {
        self.all_lanes(self.cur_ir)
    } else {
        all_lane_blocks(self.x.st).is_some_and(|all| all.get(self.cur_ir).copied().unwrap_or(false))
    };
    if !every && halves {
        need(self.cur_ir);
        return Err(WHERE);
    }
    let c = self.cur;
    let i32t = self.s.t.i32;
    let lane = self.s.op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
    let (high, low, zero) = (self.s.m.i32(0xFFFF_0000), self.s.m.i32(0xFFFF), self.s.m.i32(0));
    // the lanes that are here, when not all are
    let here = (!every).then(|| {
        self.s.flags |= flags::WAVE_OPS;
        let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
        let yes = self.s.m.bool(true);
        let r = self.s.op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[yes]);
        (self.s.m.extract(c, r, 0), self.s.m.extract(c, r, 1))
    });
    // `v` of the first lane here of the `n` (a power of two) lanes from `base`: +0 of none
    let first_of = |l: &mut Self, v: V, base: V, n: u32| {
        let Some((lo, hi)) = here else {
            return l.read_lane(v, base);
        };
        let (k31, k32) = (l.s.m.i32(31), l.s.m.i32(32));
        let lower = l.s.m.cmp(c, pred::IULT, base, k32);
        let word = l.s.m.select(c, lower, lo, hi);
        let shift = l.s.m.bin(c, Bin::And, base, k31);
        let word = l.s.m.bin(c, Bin::LShr, word, shift);
        let run = l.s.m.i32(u32::MAX >> (32 - n));
        let word = l.s.m.bin(c, Bin::And, word, run);
        let any = l.s.m.cmp(c, pred::NE, word, zero);
        let nth = l.s.op(c, "unaryBits.i32", Attr::ReadNone, i32t, 32, &[word]);
        let from = l.s.m.bin(c, Bin::Add, base, nth);
        // (no lane there: this one, which is here; the read is not used)
        let from = l.s.m.select(c, any, from, lane);
        let got = l.read_lane(v, from);
        l.s.m.select(c, any, got, zero)
    };
    let mut sum = x;
    for step in 0..if halves { 5 } else { 6 } {
        let bit = self.s.m.i32(1 << step);
        let mut partner = self.s.m.bin(c, Bin::Xor, lane, bit);
        if !every {
            let run = self.s.m.i32(!((1 << step) - 1));
            partner = self.s.m.bin(c, Bin::And, partner, run);
        }
        let theirs = first_of(self, sum, partner, 1 << step);
        sum = self.add_halves(sum, theirs);
    }
    let first = first_of(self, x, zero, 1);
    let first = self.s.m.bin(c, Bin::And, first, high);
    let sum = self.s.m.bin(c, Bin::And, sum, low);
    let mine = self.s.m.bin(c, Bin::Or, first, sum);
    if !halves {
        return Ok(mine);
    }
    let (lo, hi) = self.exchange_halves(c, mine)?;
    let c = self.cur;
    let total = self.add_halves(lo, hi);
    let total = self.s.m.bin(c, Bin::And, total, low);
    let first = self.s.m.bin(c, Bin::And, lo, high);
    Ok(self.s.m.bin(c, Bin::Or, first, total))
}

pub(super) fn run(mut self, counted: bool) -> Result<Lowered, Stop> {
    let p = self.x.p;
    let round_modes = round16::block_entries(p);
    self.pair_safe = !counted;
    // A host group has 32 KiB of LDS (D3D12): the program's LDS with the meetings' and
    // exchanges' dwords past it must fit (`CS_CollectTriangles_Meshlets` uses all 32 KiB).
    if self.s.lds_dwords > HOST_LDS_DWORDS && std::env::var_os("VICTORY_WAVE_WHY").is_some() {
        // (the program's own LDS, then what the translation adds past it)
        let own = match &self.x.native.io {
            StageIo::Cs(cs) => cs.lds_bytes() / 4,
            _ => 0,
        };
        eprintln!(
            "WAVE64-LDS {} dwords of the host's {HOST_LDS_DWORDS}: the program's own {own}, the translation's {} (exchange {:?}, counter {:?}, meetings {:?})",
            self.s.lds_dwords,
            self.s.lds_dwords.saturating_sub(own),
            self.exchange.as_ref().map(|e| e.0),
            self.halves.or(self.ticket),
            self.pairs,
        );
    }
    if self.pairs.is_some() && self.s.lds_dwords > HOST_LDS_DWORDS {
        return Err(unsupported(0, "LDS for the console waves' meetings past the host's 32 KiB"));
    }
    // Nor any other dword the translation adds (a wave counter, exchange dwords): a module
    // declaring more than 32 KiB of group-shared memory does not validate.
    if self.s.lds_dwords > HOST_LDS_DWORDS {
        return Err(unsupported(0, "LDS past the host's 32 KiB"));
    }
    if self.half_meet {
        // The meet slots start at zero, then the wave counter, both before any thread leaves.
        self.zero_meet_slots();
        let _ = self.wave_base();
        self.meet_uav = Some(self.s.root_uav_handle(super::shader::SLOT_MEET));
    }
    let order = crate::ir::reverse_postorder(&p.blocks);
    if counted {
        // Before anything else, so that wave counts, reads of the first
        // lane and stores know only the lanes that run (or with barriers,
        // two-wave exchanges, or an entry loop header, threads past the
        // count stay under `partial_active`).
        let original = self.s.entry;
        let width = self.s.threads.expect("compute thread count")[0];
        let limit = self.host_word(RootType::Other(super::shader::USER_DISPATCH_THREADS_X), 0, width);
        let Val::I32(group) = self.compute_id("groupId.i32", 94, 0) else {
            unreachable!()
        };
        let Val::I32(thread) = self.thread_id(0) else {
            unreachable!()
        };
        let width = self.s.m.i32(width);
        let first = self.s.m.bin(original, Bin::Mul, group, width);
        let x = self.s.m.bin(original, Bin::Add, first, thread);
        let zero = self.s.m.i32(0);
        let all = self.s.m.cmp(original, pred::EQ, limit, zero);
        let inside = self.s.m.cmp(original, pred::IULT, x, limit);
        let runs = self.s.m.bin(original, Bin::Or, all, inside);
        let barrier = p.blocks.iter().enumerate().any(|(b, blk)| {
            !self.no_barrier.contains(&b) && blk.insts.iter().any(|i| i.name() == "s_barrier")
        });
        let leave = self.exchange.is_none()
            && self.halves.is_none()
            && self.ticket.is_none()
            && !self.split_lds
            && !barrier
            && p.blocks[order[0]].preds.is_empty();
        if leave {
            let (body, done) = (self.s.m.new_block(), self.s.m.new_block());
            self.s.m.terminate(original, Term::CondBr(runs, body, done));
            self.s.m.terminate(done, Term::Ret);
            self.s.entry = body;
        } else {
            self.partial_active = Some(runs);
        }
    }
    self.find_coherent();
    for (n, &b) in order.iter().enumerate() {
        self.rpo[b] = n;
    }
    for (n, &b) in order.iter().enumerate() {
        self.block[b] = Some(if n == 0 {
            self.s.entry
        } else {
            self.s.m.new_block()
        });
    }
    // Loop headers count iterations (`LOOP_LIMIT`). Not those of lifted
    // ray queries (no longer loops) nor blocks inside them (a callback's
    // own loops get their counters in `emit_ray_query`).
    for &b in &order {
        if self.rq.by_header.contains_key(&b) || self.rq.skipped_blocks.contains(&b) {
            continue;
        }
        let header = p.blocks[b]
            .preds
            .iter()
            .any(|&q| self.block[q].is_some() && self.rpo[b] <= self.rpo[q]);
        if header {
            let blk = self.block[b].expect("reachable");
            let phi = self.s.m.phi(blk, self.s.t.i32);
            self.counters.insert(b, (phi, Vec::new()));
        }
    }
    self.find_trips();
    if self.s.mesh.is_some() {
        self.find_exit_caps(&order);
    }
    self.cur = self.s.entry;
    self.hoist_lds_inits();
    self.find_sections();
    self.plan_interp_modes();
    self.inputs()?;
    if self.s.pixel && PIXEL_MASK.get() {
        self.pixel_mask().map_err(|w| unsupported(0, w))?;
    }
    if let Some(mesh) = self.s.mesh {
        self.mesh_prologue(mesh).map_err(|w| unsupported(0, w))?;
        self.block[order[0]] = Some(self.cur);
    }
    for &b in &order {
        if self.rq.skipped_blocks.contains(&b) {
            continue;
        }
        self.cur = self.block[b].expect("reachable");
        self.cur_ir = b;
        self.lds_run = None;
        let preds: Vec<usize> = p.blocks[b]
            .preds
            .iter()
            .copied()
            .filter(|&q| self.block[q].is_some())
            .collect();
        self.exported[b] = !preds.is_empty() && preds.iter().all(|&q| self.exported_out(q));
        if self.rq.by_header.contains_key(&b) {
            self.emit_ray_query(b)?;
            continue;
        }
        if let Some(mids) = self.rq.merged_by_block.get(&b).cloned() {
            for midx in mids {
                let v = self.s.m.phi(self.cur, self.s.t.i32);
                self.rq_merge_phis.insert(midx, v);
            }
        }
        for (i, phi) in p.blocks[b].phis.iter().enumerate() {
            let val = match phi.reg {
                Reg::S(c) if c == EXEC || c == EXEC + 1 => Val::Missing("a lane mask"),
                _ if self.bad.contains_key(&phi.value) => Val::Missing(self.bad[&phi.value]),
                Reg::Scc => {
                    let v = self.s.m.phi(self.cur, self.s.t.i1);
                    self.data_phis.push((v, b, i));
                    Val::Bit(v)
                }
                _ => {
                    let v = self.s.m.phi(self.cur, self.s.t.i32);
                    self.data_phis.push((v, b, i));
                    Val::I32(v)
                }
            };
            self.vals.insert(phi.value, val);
        }
        if self.lds_meet.as_ref().is_some_and(|(_, meet)| meet[b].0) {
            self.lds_meeting();
        }
        self.mode16 = round_modes.as_ref().map_or(round16::Mode::Default, |modes| modes[b]);
        let mut i = 0;
        while i < p.blocks[b].insts.len() {
            self.inst(b, i)?;
            if round_modes.is_some() {
                self.mode16 = round16::after(&p.blocks[b].insts[i], self.mode16);
            }
            if let Some(end) = self.sections.get(&b).and_then(|s| s.get(&i)).map(|s| s.end) {
                for j in i + 1..end {
                    let inst = &p.blocks[b].insts[j];
                    if whole_wave_side_effect(inst) {
                        return Err(unsupported(inst.machine.offset, "a side effect in a whole-wave section"));
                    }
                    self.section_inst(b, j, i);
                    if round_modes.is_some() {
                        self.mode16 = round16::after(&p.blocks[b].insts[j], self.mode16);
                    }
                }
                i = end;
                continue;
            }
            i += 1;
        }
        self.mask_ok = self.mask_data == MaskData::Console;
        if self.lds_meet.as_ref().is_some_and(|(_, meet)| meet[b].1) {
            self.lds_meeting();
        }
        if self.uav_before_exit.get(b).copied().unwrap_or(false) {
            self.uav_sync();
        }
        self.exit(b)?;
        // After the exit: a meet while the branch is emitted moves the terminator
        // into the continuation, and the joins name that block.
        self.tail[b] = Some(self.cur);
    }
    self.fill_phis()?;
    #[cfg(test)]
    if let Some(inspect) = tests::INSPECT_OFFSETS.take() {
        inspect(&self.s.m);
    }
    let user_data = self.user_reads.values().copied().collect();
    self.s.samplers = self.samplers.len() as u32;
    let root_cbvs = self.s.root_cbvs.iter().map(|r| r.0).collect();
    // (the lifted queries' structures are root SRVs too, [`SLOT_TLAS_BASE`])
    let root_srvs = self.s.root_srvs.iter().chain(&self.s.root_tlas).map(|r| r.0).collect();
    let root_uavs = self.s.root_uavs.iter().map(|r| r.0).collect();
    let tlas_srvs = std::mem::take(&mut self.tlas_srvs);
    let cmp_samplers = self.s.cmp_samplers;
    let wave_size = self.s.wave_size;
    if let Some(what) = self.meet_refuse {
        return Err(Stop::Fail(ShaderError::Unsupported { offset: 0, what }));
    }
    if self.half_meet {
        MEET_SITES.store(self.meets, std::sync::atomic::Ordering::Relaxed);
        MEET_LDS_READS.store(self.lds_reads, std::sync::atomic::Ordering::Relaxed);
        MEET_LDS_WRITES.store(self.lds_writes, std::sync::atomic::Ordering::Relaxed);
    }
    super::mesh_link::apply(&mut self.s);
    Ok(Lowered {
        wave_size,
        cmp_samplers,
        root_cbvs,
        root_srvs,
        root_uavs,
        #[cfg(test)]
        nonuniform_handles: self.s.nonuniform_handles,
        #[cfg(test)]
        wave_ops: self.s.flags & flags::WAVE_OPS != 0,
        #[cfg(test)]
        early_depth: self.s.flags & flags::EARLY_DEPTH_STENCIL != 0,
        #[cfg(test)]
        group_barriers: self.group_barriers,
        #[cfg(test)]
        half_meets: self.half_meet_count,
        #[cfg(test)]
        group_sync_blocks: self.group_sync_blocks,
        #[cfg(test)]
        cmp_preds: self.s.m.cmp_preds(),
        #[cfg(test)]
        selects: self.s.m.select_count(),
        dxil: self.s.finish(),
        user_data,
        samplers: self.samplers,
        tlas_srvs,
        ray_queries: super::RayQueries::default(),
    })
}

pub(super) fn exported_out(&self, b: usize) -> bool {
    self.exported[b] || self.has_done_export(b)
}

pub(super) fn has_done_export(&self, b: usize) -> bool {
    (0..self.x.p.blocks[b].insts.len())
        .any(|i| self.exports.get(&(b, i)).is_some_and(|e| e.done))
}

/// Values of the program's input registers.
pub(super) fn inputs(&mut self) -> Result<(), Stop> {
    let io_inputs: HashMap<Value, Input> = self.x.io.inputs.iter().copied().collect();
    for &(reg, v) in &self.x.p.inputs {
        if self.geometry.is_some() && let Some(n) = geometry::input(reg, self.x.native.wave64) {
            self.vals.insert(v, Val::I32(self.s.m.i32(n)));
            continue;
        }
        let val = match reg {
            Reg::S(_) if self.params.contains_key(&v) => continue, // loaded on first use
            // Most programs only interpolate with them: loaded on first
            // use as a value (`get`).
            Reg::V(_) if matches!(io_inputs.get(&v), Some(Input::Barycentric { .. })) => {
                continue;
            }
            Reg::S(n) => match io_inputs.get(&v) {
                Some(&input) => self.input(input),
                // Above the SGPRs the hardware initializes, a register
                // holds what the last wave left, so no program depends
                // on it: a read the paths only seem to allow (a branch
                // past the write, taken only with one past the read)
                // reads zero, as VGPRs do.
                None if n <= 105 && self.x.io.initialized_sgprs.is_some_and(|k| n >= k) => {
                    Val::I32(self.s.m.i32(0))
                }
                // A scalar parked in a VGPR lane (`ir::unspill`), read where the
                // paths only seem to allow it before any save: the lane of a VGPR
                // nobody wrote, and VGPRs nobody set read as zero.
                None if n >= crate::ir::PARKED => Val::I32(self.s.m.i32(0)),
                // The ordered section's collision id (overlap bit 31 clear,
                // wave id 1 in bits 16..25, collision id 0 in bits 0..9)
                // and (`operand`) the exiting wave id (0): wave id !=
                // collision id so `wave_id + ~collision_id` is 0 rather
                // than 0xffff_ffff and the wrap-around wait test
                // (`s_cmp_lt_u32 s5, s0`) exits immediately even if an
                // inactive lane falls through `s_cbranch_vccnz`; the host's
                // rasterizer-ordered views order the accesses instead
                // (see `ordered_section`).
                None if self.pops_collision(v) => Val::I32(self.s.m.i32(1 << 16)),
                None => Val::Missing("a hardware SGPR input"),
            },
            Reg::Scc => Val::Missing("SCC on entry"),
            Reg::V(_) => match io_inputs.get(&v) {
                Some(&input) => self.input(input),
                // Registers no one set read as zero (the validator
                // refuses reads of undef).
                None => Val::I32(self.s.m.i32(0)),
            },
        };
        self.vals.insert(v, val);
    }
    if self.particle_knee.is_some() {
        self.small_particle_weight = Some(self.particle_footprint().map_err(|why| unsupported(0, why))?);
    }
    Ok(())
}

/// Whether the input SGPR `v` is the POPS collision wave id: a program
/// with an ordered section only takes its fields apart (bit 31 says
/// that the wave overlaps another, the others which packer and waves).
pub(super) fn pops_collision(&self, v: Value) -> bool {
    if self.ordered.is_empty() {
        return false;
    }
    let mut packer = false;
    for block in &self.x.p.blocks {
        if block.phis.iter().any(|p| p.args.contains(&v)) {
            return false;
        }
        for i in &block.insts {
            if !i.reads.iter().any(|r| r.1 == v) {
                continue;
            }
            let Fields::Sop { src, .. } = &i.fields else {
                return false;
            };
            match (i.name(), src.get(1)) {
                // bits 28 and 29: the packer
                ("s_bfe_u32", Some(Operand::Literal(0x0002_001C))) => packer = true,
                ("s_bfe_u32" | "s_lshr_b32", _) => {}
                _ => return false,
            }
        }
    }
    packer
}

pub(super) fn input(&mut self, input: Input) -> Val {
    let (kind, col) = match input {
        Input::VertexId => (1, 0),
        Input::InstanceId => (2, 0),
        Input::Position(c) => (3, c),
        Input::Attribute { row, channel } => {
            return match self.find_input(row, channel) {
                Some((id, col)) => self.load_input(id, col),
                None => Val::Missing("a vertex input the signature lacks"),
            };
        }
        Input::Barycentric { kind, index } => return self.barycentric(kind, index),
        Input::PrimitiveId => return Val::Missing("the primitive id"),
        // The console code tests it against 0 (`v_cmp_ne_u32`), as the
        // host's value can be.
        Input::FrontFace => (13, 0),
        Input::ThreadIdInGroup(c) => return self.thread_id(c),
        Input::GroupId(c) => return self.compute_id("groupId.i32", 94, c),
        Input::GroupInfo => return Val::Missing("the thread-group info SGPR"),
        Input::MeshGroup => {
            let Val::I32(g) = self.compute_id("groupId.i32", 94, 0) else {
                unreachable!()
            };
            let n = self.s.m.i32(self.x.mesh_stride);
            return Val::I32(self.s.m.bin(self.s.entry, Bin::Mul, g, n));
        }
        Input::MergedWaveInfo => {
            // shortcut: only the wave index (bits 24-27) is set; the
            // console's other bits (lane counts) are read by no program.
            let f = self.mesh_thread();
            let shift = self.s.m.i32(self.wave().trailing_zeros());
            let w = self.s.m.bin(self.s.entry, Bin::LShr, f, shift);
            let k24 = self.s.m.i32(24);
            return Val::I32(self.s.m.bin(self.s.entry, Bin::Shl, w, k24));
        }
        _ => return Val::Missing("a pixel system input"),
    };
    let free = self
        .s
        .inputs
        .iter()
        .filter_map(|e| e.row)
        .map(|r| r + 1)
        .max()
        .unwrap_or(0);
    let id = match self.s.inputs.iter().position(|e| e.kind == kind) {
        Some(id) => {
            if kind != 3 {
                self.s.inputs[id].row.get_or_insert(free);
            }
            id
        }
        None if kind >= 3 => return Val::Missing("a pixel system input the signature lacks"),
        None => {
            // The console signature leaves out vertex and instance ids; PC
            // gives them a row after the others.
            let row = self
                .s
                .inputs
                .iter()
                .filter_map(|e| e.row)
                .map(|r| r + 1)
                .max()
                .unwrap_or(0);
            self.s.inputs.push(SigElement {
                name: ["", "SV_VertexID", "SV_InstanceID"][kind as usize].into(),
                index: 0,
                kind,
                comp: 5,
                interp: 0,
                row: Some(row),
                col: 0,
                cols: 1,
                usage: 0,
                half: false,
            });
            self.s.inputs.len() - 1
        }
    };
    self.load_input(id, col)
}

/// The sample mask's test at entry ([`with_pixel_mask`]): the pixel's
/// place in its quad from `SV_Position` (an input the program is given
/// when its signature lacks one), its bit in the host's dword, and a
/// discard when it is clear.
pub(super) fn pixel_mask(&mut self) -> Result<(), Why> {
    self.s.flags &= !flags::EARLY_DEPTH_STENCIL;
    if !self.s.inputs.iter().any(|e| e.kind == 3) {
        let row = self
            .s
            .inputs
            .iter()
            .filter_map(|e| e.row)
            .map(|r| r + 1)
            .max()
            .unwrap_or(0);
        self.s.inputs.push(SigElement {
            name: "SV_Position".into(),
            index: 0,
            kind: 3,
            comp: 9,
            interp: 4,
            row: Some(row),
            col: 0,
            cols: 4,
            usage: 0,
            half: false,
        });
    }
    let entry = self.s.entry;
    let mut quad = Vec::new();
    for c in 0..2 {
        let Val::I32(bits) = self.input(Input::Position(c)) else {
            return Err("the pixel position for the sample mask");
        };
        let f = self.s.m.cast(entry, Cast::Bitcast, bits, self.s.t.f32);
        let i = self.s.m.cast(entry, Cast::FpToUi, f, self.s.t.i32);
        let one = self.s.m.i32(1);
        quad.push(self.s.m.bin(entry, Bin::And, i, one));
    }
    let one = self.s.m.i32(1);
    let y = self.s.m.bin(entry, Bin::Shl, quad[1], one);
    let place = self.s.m.bin(entry, Bin::Or, quad[0], y);
    let mask = self.host_word(RootType::Other(super::shader::USER_PIXEL_MASK), 0, 0);
    let bit = self.s.m.bin(entry, Bin::LShr, mask, place);
    let bit = self.s.m.bin(entry, Bin::And, bit, one);
    let zero = self.s.m.i32(0);
    let kill = self.s.m.cmp(entry, pred::EQ, bit, zero);
    self.s.op(entry, "discard", Attr::NoUnwind, self.s.t.void, 82, &[kill]);
    Ok(())
}

/// A component of a compute thread or group id, read in the entry block.
pub(super) fn compute_id(&mut self, name: &str, opcode: u32, c: u8) -> Val {
    let (entry, c) = (self.s.entry, self.s.m.i32(u32::from(c)));
    Val::I32(
        self.s
            .op(entry, name, Attr::ReadNone, self.s.t.i32, opcode, &[c]),
    )
}
}
