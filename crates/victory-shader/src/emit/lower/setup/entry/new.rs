use super::*;

impl<'a> Lower<'a> {
#[cfg(test)]
pub(crate) fn new(x: &'a Parts<'a>, bad: &'a HashMap<Value, Why>) -> Self {
    Self::new_with(x, bad, rayquery::Plan::default(), None)
}

/// With `rq` the ray queries lifted to `RayQuery` ([`rayquery::analyze`]):
/// the analyses below leave out what the lifted loops were (their LDS
/// stack, their lane reads), which the program no longer runs.
pub(crate) fn new_with(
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
        s.geometry = Some(super::super::super::shader::Geometry { max_vertices: 3 });
        geometry::Stream::new(&s.outputs, masks)
    });
    // The console's early depth test, where it asks for one and the
    // switch is on (`VICTORY_EARLY_DEPTH`).
    if let StageIo::Ps { db_shader_control, .. } = &x.native.io
        && super::super::super::early_depth_of(*db_shader_control, &s.outputs, super::super::super::early_depth())
            == super::super::super::EarlyDepth::Given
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
                    let mut lds_refusal: Option<super::super::super::lds::Refusal> = None;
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
        s.mesh = Some(super::super::super::shader::Mesh {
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
                lane_uniform(p, x.st, all, split_lds && super::super::super::group_sync() != 0, &lds_order.unstable)
            }
            _ => HashSet::new(),
        },
        own_bits: match &exchange {
            Some((_, false, _)) if !LOCAL_WAVES.get() && own_bits_on() => {
                super::super::super::own_bits::find(p, x.st, std::env::var_os("VICTORY_WAVE_WHY").is_some())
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
}
