use super::*;

impl<'a> Lower<'a> {
pub(crate) fn run(mut self, counted: bool) -> Result<Lowered, Stop> {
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
        self.meet_uav = Some(self.s.root_uav_handle(super::super::super::shader::SLOT_MEET));
    }
    let order = crate::ir::reverse_postorder(&p.blocks);
    if counted {
        // Before anything else, so that wave counts, reads of the first
        // lane and stores know only the lanes that run (or with barriers,
        // two-wave exchanges, or an entry loop header, threads past the
        // count stay under `partial_active`).
        let original = self.s.entry;
        let width = self.s.threads.expect("compute thread count")[0];
        let limit = self.host_word(RootType::Other(super::super::super::shader::USER_DISPATCH_THREADS_X), 0, width);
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
    super::super::super::mesh_link::apply(&mut self.s);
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
        ray_queries: super::super::super::RayQueries::default(),
    })
}
}
