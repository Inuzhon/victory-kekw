use super::*;

mod entry;
mod bvh64;

pub(crate) use entry::*;
pub(crate) use bvh64::*;

/// Steps 8..10: Verifies live-outs, attribute loads, and dead pre-loop setup
/// for `cand`, ignoring `other_skipped` (non-callback blocks of other active
/// candidates) and `other_dead_sites` (their dead pre-loop stack-init chains)
/// while still seeding `other_seeds` (their lifted entry inputs).
pub(crate) fn finalize_candidate(
    parts: &Parts<'_>,
    ir: &IrIndex<'_>,
    cand: &LoopCandidate,
    other_skipped: &HashSet<usize>,
    other_dead_sites: &HashSet<Site>,
    other_seeds: &[(Value, usize)],
) -> Result<FinalizedCandidate, String> {
    let p = parts.p;
    let st = parts.st;

    // 8. Identify EVERY genuinely live-out SSA value defined in `loop_blocks` and
    //    used outside `loop_blocks`, and verify every single one is accounted for!
    let (live_outs, accumulators, committed_inst_vals, committed_tri_vals) = classify_live_outs(
        ir,
        st,
        cand.header,
        cand.latch,
        cand.exit,
        &cand.loop_blocks,
        other_skipped,
        other_dead_sites,
        other_seeds,
        cand.tmax_phi,
        &cand.tri_info,
    )?;

    // 9. Identify ALL `global_load_dword*` attribute loads (both candidate loads
    //    inside `callback` and committed loads outside `loop_blocks`), and verify
    //    there are ZERO unrecognized BVH memory loads (e.g. vertex position fetch
    //    `0x43312210`)!
    let mut attr_loads = Vec::new();
    let mut dead_sites_raw = Vec::new();

    // 9a. Candidate attribute loads inside callback (if any).
    if let Some(cb) = &cand.tri_info.callback {
        let cb_sites = callback_sites(p, cb);
        let cand_inst_set: HashSet<Value> = cb.cand_insts.iter().copied().collect();
        let cand_tri_set: HashSet<Value> = cb.cand_tris.iter().copied().collect();
        find_attr_loads(
            ir,
            st,
            &cb_sites,
            &cand.tlas_info,
            &cand_inst_set,
            &cand_tri_set,
            true,
            &mut attr_loads,
            &mut dead_sites_raw,
        )?;
    }

    // 9b. Committed attribute loads outside `loop_blocks` (ignoring other skipped loops).
    let post_sites: Vec<Site> = (0..p.blocks.len())
        .filter(|b| !cand.loop_blocks.contains(b) && !other_skipped.contains(b))
        .flat_map(|b| (0..p.blocks[b].insts.len()).map(move |i| (b, i)))
        .collect();
    find_attr_loads(
        ir,
        st,
        &post_sites,
        &cand.tlas_info,
        &committed_inst_vals,
        &committed_tri_vals,
        false,
        &mut attr_loads,
        &mut dead_sites_raw,
    )?;

    // 10. Find dead pre-loop setup instructions (TLAS+48 root load, LDS stack init `ds_write_b32` + `v_mbcnt`).
    if !cand.is_bvh32 {
        collect_dead_preloop_sites(ir, &cand.tlas_info, cand.header, &cand.loop_blocks, &mut dead_sites_raw);
    }

    let dead_sites = dead_sites_raw.into_iter().map(|s| (s, 0u32)).collect();
    Ok(FinalizedCandidate {
        live_outs,
        accumulators,
        attr_loads,
        dead_sites,
        committed_inst_vals,
        committed_tri_vals,
    })
}
