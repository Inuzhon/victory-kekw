use super::*;

impl<'a> Lower<'a> {
pub(crate) fn inst(&mut self, b: usize, i: usize) -> Result<(), Stop> {
    let inst: &'a Inst = &self.x.p.blocks[b].insts[i];
    let offset = inst.machine.offset;
    if self.geometry.is_some() {
        match inst.fields {
            Fields::Ds { .. } => {
                return self.geometry_lds(inst).map_err(|why| unsupported(offset, why));
            }
            Fields::Sopp { imm } if inst.name() == "s_sendmsg" => {
                return self.geometry_message(imm).map_err(|why| unsupported(offset, why));
            }
            _ => {}
        }
    }
    // A lifted query's leftovers: a constant, or one of its getters.
    if let Some(&val) = self.rq.dead_sites.get(&(b, i)) {
        let k = self.s.m.i32(val);
        for &(r, w) in &inst.writes {
            if !matches!(r, Reg::S(c) if c == EXEC || c == EXEC + 1) && r != Reg::Scc {
                self.vals.insert(w, Val::I32(k));
            }
        }
        return Ok(());
    }
    if self.rq.attr_loads.contains_key(&(b, i)) {
        return self.emit_rq_attr_load(b, i).map_err(|w| unsupported(offset, w));
    }
    let name = inst.name();
    self.local_ok = name.starts_with("s_bcnt1_i32_")
        || name.starts_with("s_ff1_i32_")
        || name.starts_with("v_mbcnt_");
    self.mask_ok = match self.mask_data {
        MaskData::Console => true,
        MaskData::Host => {
            name.starts_with("s_bcnt1_i32_")
                || name.starts_with("s_ff1_i32_")
                || name.starts_with("v_mbcnt_")
                || matches!(
                    name,
                    "s_cmp_eq_u32" | "s_cmp_lg_u32" | "s_cmp_eq_u64" | "s_cmp_lg_u64"
                )
        }
        // Mesh: only "do all lanes hold the first lane's value?" (`uniform_test`), which
        // each host wave answers for itself.
        MaskData::None => self.uniform_test(inst),
    };
    if self.pairs.is_some() && self.mask_ok && reads_mask_as_data(self.x.st, inst) {
        self.exchange_first(inst);
    }
    let effect = has_memory_or_export_side_effect(inst) || name == "s_barrier";
    if self.split_lds
        && matches!(inst.fields, Fields::Ds { .. })
        && !(name.starts_with("ds_swizzle") || name.contains("permute") || name == "ds_nop")
        && !self.lds_unordered.contains(&(b, i))
    {
        if self.lds_looped.contains(&(b, i)) {
            // (in a loop the host waves take each on its own: a fence, no wait)
            let (fence, void) = (self.s.m.i32(8), self.s.t.void);
            self.s.op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[fence]);
        } else if self.lds_meet.as_ref().is_none_or(|(all, _)| all[b]) {
            if self.half_meet {
                // The face-relocation group meets each console wave on its own.
                // Consecutive reads in one block already saw those writes at the first read.
                // A write still meets: the original wave finished the previous access on every
                // lane before the next one, and two writes may name the same dword.
                let write = !name.starts_with("ds_read");
                let owed = write || self.lds_run != Some(false);
                if owed {
                    if !self.reached_by_group() && self.both_halves(self.cur_ir) {
                        if write {
                            self.lds_writes += 1;
                        } else {
                            self.lds_reads += 1;
                        }
                    }
                    self.cur = self.order_waves(self.cur, self.reached_by_group());
                }
                self.lds_run = Some(write);
            } else {
                // the two host waves of a console wave meet before each LDS access: what the
                // other half wrote is visible, and what it still reads is not overwritten
                self.meet();
            }
        }
    }
    let uav_barrier_emitted = if self.uav_before_inst.contains(&(b, i)) {
        self.uav_sync();
        true
    } else if self.uav_fence_before_inst.contains(&(b, i)) {
        self.memory_fence();
        true
    } else {
        false
    };
    // The structure builder's threads take turns through atomics (a tree
    // built from its leaves up): what one wrote before its atomic is
    // seen by the thread that comes after it. The console's program
    // waits for its writes there, and those waits are not in the code
    // here (after beloooo's 72e748ea, VIctory-Belobug-AMD).
    let ordered = (name.starts_with("buffer_atomic") || name.starts_with("global_atomic"))
        && crate::spill::is_spilled(self.x.native)
        && super::super::builder_fences();
    if ordered && !uav_barrier_emitted {
        self.memory_fence();
    }
    let r = match &inst.fields {
        Fields::Sop { .. } => self.sop(inst),
        Fields::Sopp { .. } if name == "s_barrier" && self.no_barrier.contains(&b) => Ok(()),
        Fields::Sopp { .. } if name == "s_barrier" => {
            // Thread-group sync with a shared-memory fence, and a UAV
            // fence when the program writes UAVs (the waits before an
            // s_barrier make those writes visible on the console).
            let mut mode = if self.writes_uavs { 1 | 2 | 8 } else { 1 | 8 };
            // Without the wait for the group (bit 0) where not every
            // lane arrives, or where the switch says so.
            let waits = match super::super::group_sync() {
                0 => false,
                1 => !self.fence_only.contains(&b),
                _ => true,
            };
            if !waits {
                mode &= !1;
            }
            if waits && self.half_meet && !self.reached_by_group() {
                if self.writes_uavs {
                    self.memory_fence();
                }
                self.cur = self.order_waves(self.cur, false);
            } else {
                let mode = self.s.m.i32(mode);
                let void = self.s.t.void;
                self.s
                    .op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
                if waits {
                    #[cfg(test)]
                    {
                        self.group_barriers += 1;
                    }
                }
            }
            Ok(())
        }
        Fields::Sopp { .. } => Ok(()),
        Fields::Smem { .. } => self.smem(inst, (b, i)),
        Fields::Valu(_) if name.starts_with("v_interp_") => self.interp(inst, (b, i)),
        Fields::Valu(_) => self.valu(inst, b, i),
        Fields::Vintrp { .. } => self.interp(inst, (b, i)),
        // The ray and node test. A failure is a refusal at once: an
        // instruction without a side effect otherwise only stops the
        // program where its results are needed, and two trace programs
        // came out without their test that way.
        Fields::Image { .. } if name.starts_with("image_bvh") => {
            return self
                .bvh(inst, b, i)
                .map_err(|why| unsupported(offset, why));
        }
        Fields::Image { .. } => {
            let done = self.image(inst, b, i);
            // After the instruction: `image` emits into the block it
            // began in, and a mark branches.
            for h in std::mem::take(&mut self.pending_marks) {
                self.mark_sampled(h);
            }
            done
        }
        Fields::Buffer { .. } => self.buffer(inst, b, i),
        Fields::Exp { .. } => self.export(b, i),
        Fields::Ds { .. } => self.ds(inst, b, i),
        Fields::Flat { .. } if name.starts_with("global_") => self.flat(inst, b, i),
        Fields::Flat { .. } => Err("flat memory"),
    };
    if ordered && r.is_ok() {
        self.memory_fence();
    }
    match r {
        Ok(()) => Ok(()),
        Err(why) if effect => Err(unsupported(offset, why)),
        Err(why) => {
            for &(_, v) in &inst.writes {
                self.vals.insert(v, Val::Missing(why));
            }
            Ok(())
        }
    }
}
}
