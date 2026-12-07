use super::*;

impl HwRtManager {
/// A procedural geometry as the build is given it, `None` if it cannot be.
pub fn prepare_aabbs(
    &self,
    list: &HostList,
    gflags: u32,
    count: u64,
    start_address: u64,
    stride: u64,
) -> Option<D3D12_RAYTRACING_GEOMETRY_DESC> {
    if start_address == 0 || count == 0 || stride < 24 {
        return None;
    }
    let bytes = count.saturating_mul(stride);
    let sh = crate::shadow::find(start_address, bytes)?;
    sh.refresh(list, start_address, bytes);
    list.keep(&sh.buffer);
    let host_aabb = sh.gpu(start_address);
    if host_aabb == 0 || !host_aabb.is_multiple_of(8) {
        return None;
    }
    Some(D3D12_RAYTRACING_GEOMETRY_DESC {
        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS,
        Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(gflags as i32),
        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
            AABBs: D3D12_RAYTRACING_GEOMETRY_AABBS_DESC {
                AABBCount: count,
                AABBs: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                    StartAddress: host_aabb,
                    StrideInBytes: stride,
                },
            },
        },
    })
}

/// A triangle geometry as the build is given it, and which of its
/// addresses are offsets into `stage` (bits: 1 vertices, 2 indices, 4
/// transform); `None` if it cannot be given. Indices are in range of the
/// vertex count given and positions sane whatever the title's buffers
/// hold: decoded on the CPU with [`sane_triangle`] / [`sane_position`],
/// else copied on the card (`clamp_ib`, `copy_vb`) at every build and
/// refit.
#[allow(clippy::too_many_arguments)]
pub fn prepare_triangles(
    &self,
    list: &HostList,
    list4: &ID3D12GraphicsCommandList4,
    bound: &mut bool,
    b: &OwnedBuild,
    g: &OwnedGeometry,
    stage: &mut Vec<u8>,
    work: &mut Work,
    was_update_req: bool,
) -> Option<(D3D12_RAYTRACING_GEOMETRY_DESC, u8)> {
    let OwnedGeometry::Triangles {
        flags: gflags,
        transform3x4,
        index_format,
        vertex_format,
        index_count,
        vertex_count,
        index_buffer,
        vertex_buffer,
        vertex_stride,
    } = *g
    else {
        return None;
    };
    if vertex_buffer == 0 || vertex_count == 0 {
        return None;
    }
    let mut staged = 0u8;
    // Bit 15 of StrideInBytes is title's winding-flip flag
    // for meshlet index buffers (`LoadTriangles`: `s14 >> 15`).
    let flip_winding = (vertex_stride & 0x8000) != 0;
    let actual_stride = vertex_stride & 0x7FFF;

    // Where the vertices come from: decoded into `stage` (sane already),
    // or the title's buffer on the card.
    let (mut vfmt, mut host_vb, mut vstride, vb_staged) = if vertex_format == TITLE_QUANT24_VFMT {
        let Some((vb_off, bias, scale, swizzle, first_pos)) =
            decode_title_quant24_vb(vertex_buffer, vertex_count, actual_stride, stage)
        else {
            static BAD_Q24: AtomicU64 = AtomicU64::new(0);
            if BAD_Q24.fetch_add(1, Ordering::Relaxed) < 16 {
                tracing::warn!(
                    rehydrate = b.is_rehydrate,
                    dest = format_args!("{:#x}", b.dest_va),
                    vb = format_args!("{vertex_buffer:#x}"),
                    vertex_count,
                    actual_stride,
                    "hwrt: failed to decode the title's quant24 VB; geometry given inactive"
                );
            }
            return None;
        };
        STATS[15].fetch_add(u64::from(vertex_count) * 12, Ordering::Relaxed);
        let qn = STATS[8].fetch_add(1, Ordering::Relaxed);
        if qn < 6 {
            tracing::debug!(
                idx = qn,
                rehydrate = b.is_rehydrate,
                dest = format_args!("{:#x}", b.dest_va),
                vcount = vertex_count,
                swizzle,
                bias = ?bias,
                scale = ?scale,
                v0 = ?first_pos,
                "hwrt: decoded the title's quant24 3D vertex buffer"
            );
        }
        staged |= 1;
        (DXGI_FORMAT_R32G32B32_FLOAT, vb_off, 12u64, true)
    } else {
        let vfmt = pc_vertex_format(vertex_format);
        let Some(valign) = dxr_vertex_align(vfmt) else {
            static BAD_FMT: AtomicU64 = AtomicU64::new(0);
            if BAD_FMT.fetch_add(1, Ordering::Relaxed) < 16 {
                tracing::warn!(
                    console_fmt = vertex_format,
                    pc_fmt = vfmt.0,
                    rehydrate = b.is_rehydrate,
                    "hwrt: unsupported BLAS vertex format; geometry given inactive"
                );
            }
            return None;
        };
        let fmt_sz = format_bytes(vfmt);
        let vstride = if actual_stride != 0 { actual_stride } else { fmt_sz };
        let vbytes = u64::from(vertex_count.saturating_sub(1))
            .saturating_mul(vstride)
            .saturating_add(fmt_sz.max(vstride))
            .max(16);
        let sh = crate::shadow::find(vertex_buffer, vbytes)?;
        sh.refresh(list, vertex_buffer, vbytes);
        list.keep(&sh.buffer);
        let host_vb = sh.gpu(vertex_buffer);
        if host_vb == 0 || !host_vb.is_multiple_of(valign) || !vstride.is_multiple_of(valign) {
            return None;
        }
        (vfmt, host_vb, vstride, false)
    };

    let (host_ib, icount, ifmt_eff, vcount_eff) = if index_format == TITLE_MESHLET_IFMT {
        if index_buffer == 0 || index_count < 3 {
            return None;
        }
        // Decoded on the CPU: triangles out of range are `0,0,0`
        // ([`sane_triangle`]).
        let decoded = if !b.is_rehydrate {
            // Dynamic/skinned BLASes rebuild every frame with the same
            // immutable meshlet IB: cache the decoded buffer once.
            self.cached_meshlet_ib(list, index_buffer, index_count, vertex_count, flip_winding)
        } else {
            // Static rehydrated BLASes are built once: pack into the
            // shared batch upload chunk without allocating per-mesh buffers.
            decode_title_meshlet_ib(index_buffer, index_count, vertex_count, flip_winding, stage).map(
                |(off, n)| {
                    STATS[9].fetch_add(1, Ordering::Relaxed);
                    STATS[15].fetch_add(u64::from(n) * 2, Ordering::Relaxed);
                    staged |= 2;
                    (off, n)
                },
            )
        };
        let Some((ib, decoded_icount)) = decoded else {
            static BAD_MIB: AtomicU64 = AtomicU64::new(0);
            if BAD_MIB.fetch_add(1, Ordering::Relaxed) < 16 {
                tracing::warn!(
                    rehydrate = b.is_rehydrate,
                    dest = format_args!("{:#x}", b.dest_va),
                    ib = format_args!("{index_buffer:#x}"),
                    index_count,
                    vertex_count,
                    "hwrt: failed to decode title meshlet IB; geometry given inactive"
                );
            }
            return None;
        };
        (ib, decoded_icount, DXGI_FORMAT_R16_UINT, vertex_count)
    } else {
        let ifmt = pc_index_format(index_format);
        if index_count > 0 || (index_buffer != 0 && ifmt != DXGI_FORMAT_UNKNOWN) {
            if index_buffer == 0
                || index_count < 3
                || !matches!(ifmt, DXGI_FORMAT_R16_UINT | DXGI_FORMAT_R32_UINT)
            {
                return None;
            }
            let icount = (index_count / 3) * 3;
            let isize = if ifmt == DXGI_FORMAT_R16_UINT { 2u64 } else { 4u64 };
            let ibytes = u64::from(icount).saturating_mul(isize).max(4);
            let sh = crate::shadow::find(index_buffer, ibytes)?;
            sh.refresh(list, index_buffer, ibytes);
            list.keep(&sh.buffer);
            let host_ib = sh.gpu(index_buffer);
            if host_ib == 0 || !host_ib.is_multiple_of(isize) {
                return None;
            }
            let mut eff_vc = vertex_count;
            // Shared terrain/patch pools sometimes pass a sub-patch
            // `vertex_count` smaller than `max_idx + 1`: widen the vertex
            // count when the same shadow buffer covers it. What the CPU
            // reads is a hint only (a buffer it cannot read, or one the
            // card writes, may hold other indices): the indices the build
            // reads are clamped on the card against the count given.
            let ib_key = (index_buffer, icount, ifmt.0);
            let cached_max = if was_update_req {
                self.validated_ibs.read().unwrap_or_else(|e| e.into_inner()).get(&ib_key).copied()
            } else {
                None
            };
            let scanned_max = if let Some(m) = cached_max {
                Some(m)
            } else if title_readable(index_buffer, ibytes) {
                let m: u32 = if ifmt == DXGI_FORMAT_R16_UINT {
                    // SAFETY: `title_readable` verified `ibytes`.
                    unsafe { std::slice::from_raw_parts(index_buffer as *const u16, icount as usize) }
                        .iter()
                        .copied()
                        .max()
                        .map_or(0, u32::from)
                } else {
                    // SAFETY: `title_readable` verified `ibytes`.
                    unsafe { std::slice::from_raw_parts(index_buffer as *const u32, icount as usize) }
                        .iter()
                        .copied()
                        .max()
                        .unwrap_or(0)
                };
                if !b.is_rehydrate {
                    self.validated_ibs.write().unwrap_or_else(|e| e.into_inner()).insert(ib_key, m);
                }
                Some(m)
            } else {
                None
            };
            if let Some(max_idx) = scanned_max
                && max_idx >= vertex_count
            {
                let exp_vc = max_idx.saturating_add(1);
                let exp_bytes = u64::from(max_idx)
                    .saturating_mul(vstride)
                    .saturating_add(format_bytes(vfmt).max(vstride));
                if !vb_staged
                    && let Some(sh_exp) = crate::shadow::find(vertex_buffer, exp_bytes)
                    && sh_exp.gpu(vertex_buffer) == host_vb
                {
                    sh_exp.refresh(list, vertex_buffer, exp_bytes);
                    list.keep(&sh_exp.buffer);
                    eff_vc = exp_vc;
                } else {
                    // Before, the whole geometry was left out (and those
                    // after it took its `GeometryIndex`): now only its
                    // triangles past the vertex count degenerate.
                    SANITY[3].fetch_add(1, Ordering::Relaxed);
                    static OOB_IB: AtomicU64 = AtomicU64::new(0);
                    if OOB_IB.fetch_add(1, Ordering::Relaxed) < 16 {
                        tracing::warn!(
                            rehydrate = b.is_rehydrate,
                            dest = format_args!("{:#x}", b.dest_va),
                            console_ifmt = index_format,
                            vertex_count,
                            icount,
                            max_idx,
                            "hwrt: BLAS index past the vertex count; those triangles degenerate"
                        );
                    }
                }
            }
            // The build's indices: the title's copied on the card, each
            // triangle naming a vertex at or past `eff_vc` made `0,0,0`.
            let tris = icount / 3;
            if tris > SANITIZE_MOST {
                return None;
            }
            let dst = self.work(list, work, u64::from(tris) * 12)?;
            #[cfg(feature = "diagnostics")]
            list.note_op(|| format!("hardware RT: index clamp, {tris} triangles, {eff_vc} vertices"));
            self.sanitize(list4, &self.clamp_ib_pso, host_ib, dst, tris, eff_vc, u32::from(isize == 4));
            *bound = true;
            SANITY[0].fetch_add(1, Ordering::Relaxed);
            (dst, icount, DXGI_FORMAT_R32_UINT, eff_vc)
        } else {
            let vc = (vertex_count / 3) * 3;
            if vc < 3 {
                return None;
            }
            (0, 0, DXGI_FORMAT_UNKNOWN, vc)
        }
    };

    // Float positions from the title's buffer: copied on the card with
    // those not finite or farther than 1e10 made NaN (an inactive
    // triangle). Packed formats cannot hold such values.
    if !vb_staged && matches!(vfmt, DXGI_FORMAT_R32G32B32_FLOAT | DXGI_FORMAT_R32G32_FLOAT) {
        if vcount_eff > SANITIZE_MOST {
            return None;
        }
        let dst = self.work(list, work, u64::from(vcount_eff) * 12)?;
        let components = if vfmt == DXGI_FORMAT_R32G32B32_FLOAT { 3 } else { 2 };
        #[cfg(feature = "diagnostics")]
        list.note_op(|| format!("hardware RT: vertex copy, {vcount_eff} vertices"));
        self.sanitize(list4, &self.copy_vb_pso, host_vb, dst, vcount_eff, vstride as u32, components);
        *bound = true;
        SANITY[1].fetch_add(1, Ordering::Relaxed);
        (vfmt, host_vb, vstride) = (DXGI_FORMAT_R32G32B32_FLOAT, dst, 12);
    }

    let host_tx = if transform3x4 != 0 {
        if let Some(sh) = crate::shadow::find(transform3x4, 48) {
            sh.refresh(list, transform3x4, 48);
            list.keep(&sh.buffer);
            let tx = sh.gpu(transform3x4);
            if tx.is_multiple_of(16) {
                tx
            } else if title_readable(transform3x4, 48) {
                let tx_off = align_stage(stage);
                // SAFETY: `title_readable(transform3x4, 48)` verified.
                let slice = unsafe { std::slice::from_raw_parts(transform3x4 as *const u8, 48) };
                stage.extend_from_slice(slice);
                staged |= 4;
                tx_off
            } else {
                0
            }
        } else {
            0
        }
    } else {
        0
    };

    Some((
        D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(gflags as i32),
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                    Transform3x4: host_tx,
                    IndexFormat: ifmt_eff,
                    VertexFormat: vfmt,
                    IndexCount: icount,
                    VertexCount: vcount_eff,
                    IndexBuffer: host_ib,
                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                        StartAddress: host_vb,
                        StrideInBytes: vstride,
                    },
                },
            },
        },
        staged,
    ))
}
}
