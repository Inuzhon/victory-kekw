use super::*;

impl<'a> Lower<'a> {
/// Emits DXIL `RayQuery` state getter(s) for `kind` on `rq` in `self.cur`,
/// returning the 1, 3, or 4 `i32` words to store into `dst..dst+N`.
pub(crate) fn emit_rq_attr_words(&mut self, rq: V, candidate: bool, kind: AttrKind) -> Vec<V> {
    let c = self.cur;
    match kind {
        AttrKind::InstanceId => {
            let op = if candidate {
                rq_op::CANDIDATE_INSTANCE_ID
            } else {
                rq_op::COMMITTED_INSTANCE_ID
            };
            vec![self.s.ray_query_state_i32(c, rq, op)]
        }
        AttrKind::InstanceContribution => {
            let op = if candidate {
                rq_op::CANDIDATE_INSTANCE_CONTRIBUTION
            } else {
                rq_op::COMMITTED_INSTANCE_CONTRIBUTION
            };
            vec![self.s.ray_query_state_i32(c, rq, op)]
        }
        AttrKind::InstanceIndex => {
            let op = if candidate {
                rq_op::CANDIDATE_INSTANCE_INDEX
            } else {
                rq_op::COMMITTED_INSTANCE_INDEX
            };
            vec![self.s.ray_query_state_i32(c, rq, op)]
        }
        AttrKind::GeometryIndexShl8 => {
            let op = if candidate {
                rq_op::CANDIDATE_GEOMETRY_INDEX
            } else {
                rq_op::COMMITTED_GEOMETRY_INDEX
            };
            let g = self.s.ray_query_state_i32(c, rq, op);
            let k8 = self.s.m.i32(8);
            vec![self.s.m.bin(c, Bin::Shl, g, k8)]
        }
        AttrKind::PrimitiveIndex => {
            let op = if candidate {
                rq_op::CANDIDATE_PRIMITIVE_INDEX
            } else {
                rq_op::COMMITTED_PRIMITIVE_INDEX
            };
            vec![self.s.ray_query_state_i32(c, rq, op)]
        }
        AttrKind::ObjToWorldRow(row) => {
            let op = if candidate {
                rq_op::CANDIDATE_OBJ_TO_WORLD_3X4
            } else {
                rq_op::COMMITTED_OBJ_TO_WORLD_3X4
            };
            (0..4u8)
                .map(|col| {
                    let f = self.s.ray_query_state_matrix_f32(c, rq, op, row, col);
                    self.as_int(f)
                })
                .collect()
        }
        AttrKind::ConstU32(k) => vec![self.s.m.i32(k)],
        AttrKind::SynthTriVertex(0) => {
            let z = self.s.m.i32(0);
            vec![z, z, z]
        }
        AttrKind::SynthTriVertex(idx) => {
            // Build a branchless Duff orthonormal basis `(t1, t2)` whose cross product
            // equals `n = -normalize(ObjectRayDir) * (FrontFace ? 1 : -1)` so downstream
            // `ObjectToWorld3x3 * n * (FrontFace ? 1 : -1)` yields `-normalize(WorldRayDir)`.
            let (dir_op, ff_op) = if candidate {
                (rq_op::CANDIDATE_OBJECT_RAY_DIR, rq_op::CANDIDATE_TRIANGLE_FRONT_FACE)
            } else {
                (rq_op::COMMITTED_OBJECT_RAY_DIR, rq_op::COMMITTED_TRIANGLE_FRONT_FACE)
            };
            let dx = self.s.ray_query_state_vec_f32(c, rq, dir_op, 0);
            let dy = self.s.ray_query_state_vec_f32(c, rq, dir_op, 1);
            let dz = self.s.ray_query_state_vec_f32(c, rq, dir_op, 2);
            let ff = self.s.ray_query_state_i1(c, rq, ff_op);

            let xx = self.s.m.bin(c, Bin::Mul, dx, dx);
            let yy = self.s.m.bin(c, Bin::Mul, dy, dy);
            let zz = self.s.m.bin(c, Bin::Mul, dz, dz);
            let xy = self.s.m.bin(c, Bin::Add, xx, yy);
            let len_sq = self.s.m.bin(c, Bin::Add, xy, zz);
            let eps = self.s.m.f32(1e-12f32.to_bits());
            let k_one = self.s.m.f32(1.0f32.to_bits());
            let k_neg1 = self.s.m.f32((-1.0f32).to_bits());
            let k_zero = self.s.m.f32(0.0f32.to_bits());
            let ok_len = self.s.m.cmp(c, pred::OGE, len_sq, eps);
            let safe_len_sq = self.s.m.select(c, ok_len, len_sq, k_one);
            let inv_len = self.unary(25, safe_len_sq);
            let flip = self.s.m.select(c, ff, k_neg1, k_one);
            let scale = self.s.m.bin(c, Bin::Mul, inv_len, flip);
            let nx = self.s.m.bin(c, Bin::Mul, dx, scale);
            let ny = self.s.m.bin(c, Bin::Mul, dy, scale);
            let nz = self.s.m.bin(c, Bin::Mul, dz, scale);

            let nz_ge0 = self.s.m.cmp(c, pred::OGE, nz, k_zero);
            let s = self.s.m.select(c, nz_ge0, k_one, k_neg1);
            let s_plus_nz = self.s.m.bin(c, Bin::Add, s, nz);
            let a = self.s.m.bin(c, Bin::SDiv, k_neg1, s_plus_nz);
            let nxy = self.s.m.bin(c, Bin::Mul, nx, ny);
            let b = self.s.m.bin(c, Bin::Mul, nxy, a);

            let (vx, vy, vz) = if idx == 1 {
                let nx2 = self.s.m.bin(c, Bin::Mul, nx, nx);
                let snx2 = self.s.m.bin(c, Bin::Mul, s, nx2);
                let snx2a = self.s.m.bin(c, Bin::Mul, snx2, a);
                let x = self.s.m.bin(c, Bin::Add, k_one, snx2a);
                let y = self.s.m.bin(c, Bin::Mul, s, b);
                let snx = self.s.m.bin(c, Bin::Mul, s, nx);
                let z = self.s.m.bin(c, Bin::Sub, k_zero, snx);
                (x, y, z)
            } else {
                let ny2 = self.s.m.bin(c, Bin::Mul, ny, ny);
                let ny2a = self.s.m.bin(c, Bin::Mul, ny2, a);
                let y = self.s.m.bin(c, Bin::Add, s, ny2a);
                let z = self.s.m.bin(c, Bin::Sub, k_zero, ny);
                (b, y, z)
            };
            vec![self.as_int(vx), self.as_int(vy), self.as_int(vz)]
        }
    }
}

/// Emits a DXIL `RayQuery` attribute state getter in place of a
/// `global_load_dword*` reading an instance or BLAS triangle node.
pub(crate) fn emit_rq_attr_load(&mut self, b: usize, i: usize) -> Result<(), Why> {
    let al = self.rq.attr_loads[&(b, i)];
    let inst = &self.x.p.blocks[b].insts[i];
    let Fields::Flat { dst: Some(Operand::Vector { reg, .. }), .. } = inst.fields else {
        return Err("attr load without vector dst");
    };
    let guard = self.guard(b, i)?;

    // Handle query-independent constant attributes directly without branching.
    match al.kind {
        AttrKind::ConstU32(k) => {
            let v = self.s.m.i32(k);
            self.write(inst, Reg::V(reg), v, guard);
            return Ok(());
        }
        AttrKind::SynthTriVertex(0) => {
            let z = self.s.m.i32(0);
            for comp in 0..3u8 {
                self.write(inst, Reg::V(reg + u16::from(comp)), z, guard);
            }
            return Ok(());
        }
        _ => {}
    }

    match al.source {
        AttrSource::Single(qidx) => {
            let rq = *self
                .rq_handles
                .get(&qidx)
                .ok_or("RayQuery handle not yet allocated for attribute load")?;
            let words = self.emit_rq_attr_words(rq, al.candidate, al.kind);
            for (comp, w) in words.into_iter().enumerate() {
                self.write(inst, Reg::V(reg + comp as u16), w, guard);
            }
        }
        AttrSource::Merged(midx) => {
            let sel_phi = *self
                .rq_merge_phis
                .get(&midx)
                .ok_or("RayQuery merge selector PHI not yet created")?;
            let queries = self.rq.merged_queries[midx].queries.clone();
            let has_none = self.rq.merged_queries[midx]
                .pred_query
                .iter()
                .any(|x| x.is_none());
            let word_count = match al.kind {
                AttrKind::ObjToWorldRow(_) => 4,
                AttrKind::SynthTriVertex(_) => 3,
                _ => 1,
            };
            let zero = self.s.m.i32(0);
            let join_blk = self.s.m.new_block();
            let mut incoming: Vec<Vec<(V, usize)>> = vec![Vec::new(); word_count];

            // Guard the query-handle dispatch so inactive lanes never call
            // `Committed*()` on a `RayQuery` handle that wasn't traced.
            if let Some(g) = guard {
                let pre_blk = self.cur;
                let dispatch_blk = self.s.m.new_block();
                self.s
                    .m
                    .terminate(pre_blk, Term::CondBr(g, dispatch_blk, join_blk));
                for inc in &mut incoming {
                    inc.push((zero, pre_blk));
                }
                self.cur = dispatch_blk;
            }

            for (pos, &qidx) in queries.iter().enumerate() {
                let rq = *self
                    .rq_handles
                    .get(&qidx)
                    .ok_or("RayQuery handle not yet allocated for merged attribute load")?;
                let is_last = pos + 1 == queries.len() && !has_none;
                if is_last {
                    let words = self.emit_rq_attr_words(rq, false, al.kind);
                    let end_blk = self.cur;
                    self.s.m.terminate(end_blk, Term::Br(join_blk));
                    for (c, w) in words.into_iter().enumerate() {
                        incoming[c].push((w, end_blk));
                    }
                } else {
                    let cur_blk = self.cur;
                    let hit_blk = self.s.m.new_block();
                    let next_blk = self.s.m.new_block();
                    let tag = self.s.m.i32(qidx as u32);
                    let eq = self.s.m.cmp(cur_blk, pred::EQ, sel_phi, tag);
                    self.s
                        .m
                        .terminate(cur_blk, Term::CondBr(eq, hit_blk, next_blk));
                    self.cur = hit_blk;
                    let words = self.emit_rq_attr_words(rq, false, al.kind);
                    let end_blk = self.cur;
                    self.s.m.terminate(end_blk, Term::Br(join_blk));
                    for (c, w) in words.into_iter().enumerate() {
                        incoming[c].push((w, end_blk));
                    }
                    self.cur = next_blk;
                }
            }
            if has_none {
                let end_blk = self.cur;
                self.s.m.terminate(end_blk, Term::Br(join_blk));
                for inc in &mut incoming {
                    inc.push((zero, end_blk));
                }
            }

            self.cur = join_blk;
            // Emit ALL PHIs at the top of `join_blk` before any `select` from `self.write`.
            let mut phis = Vec::with_capacity(word_count);
            for inc in incoming {
                let phi = self.s.m.phi(join_blk, self.s.t.i32);
                self.s.m.set_phi(phi, inc);
                phis.push(phi);
            }
            for (comp, phi) in phis.into_iter().enumerate() {
                self.write(inst, Reg::V(reg + comp as u16), phi, guard);
            }
        }
    }
    Ok(())
}
}
