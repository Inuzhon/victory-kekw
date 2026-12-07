use super::*;

impl<'a> Lower<'a> {
pub(super) fn image(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
    let Fields::Image {
        data,
        addr,
        dmask,
        dim,
        unorm,
        a16,
        d16,
        tfe,
        lwe,
        ..
    } = &inst.fields
    else {
        unreachable!()
    };
    if *tfe || *lwe {
        return Err("an image access with tfe or lwe");
    }
    let name = inst.name();
    // A load or sample with no channel enabled returns the first.
    let dmask = if *dmask == 0 { &1 } else { dmask };
    let site = (b, i);
    let guard = self.effect_guard(b, i)?;
    let c = self.cur;
    let (kind, coords) = match dim {
        0 => (1, 1),
        1 => (2, 2),
        2 => (4, 3),
        // Sampled (face coordinates and face, see `cube_direction`) or
        // sized only; `TextureCubeArray` (kind 9) when the program uses
        // the cube slice.
        3 if name.starts_with("image_sample")
            || name.starts_with("image_gather")
            || name == "image_get_resinfo" =>
        {
            (
                if self.cube_arrays.contains(&site) {
                    9
                } else {
                    5
                },
                3,
            )
        }
        4 => (6, 2),
        5 => (7, 3),
        _ => return Err("an image dimension (cube loads or MSAA)"),
    };
    // Address VGPRs in order.
    let mut regs = Vec::new();
    for a in addr {
        if let Operand::Vector { reg, dwords } = *a {
            regs.extend((0..dwords).map(|k| reg + u16::from(k)));
        }
    }
    // Full 32-bit address VGPR at `reg_idx` (offset, bias, z-compare).
    let addr_u32 = |l: &mut Self, reg_idx: usize| -> Result<V, Why> {
        let r = *regs.get(reg_idx).ok_or("an image address")?;
        let v = inst.read(Reg::V(r)).ok_or("an image address")?;
        l.i32_of(v)
    };
    // With a16, two 16-bit components per VGPR starting at `base_reg`, low half first.
    let addr_packed = |l: &mut Self, base_reg: usize, k: usize| -> Result<V, Why> {
        let x = addr_u32(l, base_reg + if *a16 { k / 2 } else { k })?;
        if !*a16 {
            return Ok(x);
        }
        let c = l.cur;
        let (sh, mask) = (l.s.m.i32(16 * (k as u32 % 2)), l.s.m.i32(0xFFFF));
        let x = l.s.m.bin(c, Bin::LShr, x, sh);
        Ok(l.s.m.bin(c, Bin::And, x, mask))
    };
    let addr_val = |l: &mut Self, k: usize| -> Result<V, Why> { addr_packed(l, 0, k) };
    let src = self
        .descriptors
        .get(&(site, false))
        .copied()
        .ok_or("an untracked image")?;
    let store = name.starts_with("image_store");
    let uav = store
        || self
            .used_kind(src)
            .is_some_and(|u| u.kind == ResourceType::Uav);
    // A UAV inside an ordered section is a rasterizer ordered view.
    let ordered = uav && self.ordered.contains(&site);
    if ordered {
        self.s.flags |= flags::ROVS;
    }
    let rov = if ordered { 0x2000 } else { 0 };
    let props = (kind | if uav { 0x1000 } else { 0 } | rov, 0x409);
    if let Some(op) = name.strip_prefix("image_atomic_") {
        // GLC returns the old value. DXIL implements subtraction by adding
        // the two's complement of the operand at the same width.
        let code = match op {
            "add" | "sub" => 0,
            "and" => 1,
            "or" => 2,
            "xor" => 3,
            "smin" => 4,
            "smax" => 5,
            "umin" => 6,
            "umax" => 7,
            "swap" => 8,
            "cmpswap" => u32::MAX,
            _ => return Err(name),
        };
        let Fields::Image { cache, .. } = &inst.fields else {
            unreachable!()
        };
        // 16-bit coordinates (a16) are read as `addr_val` reads them.
        if *d16 {
            return Err("a 16-bit image atomic");
        }
        // Compare-exchange consumes a replacement followed by a comparand.
        let compare = code == u32::MAX;
        let wide = match (compare, *dmask) {
            (false, 1) | (true, 3) => false,
            (false, 3) | (true, 15) => true,
            _ => return Err("an image atomic data mask"),
        };
        let iu = self.s.m.undef(self.s.t.i32);
        let mut cs = vec![iu; 3];
        for (k, slot) in cs.iter_mut().enumerate().take(coords) {
            *slot = addr_val(self, k)?;
        }
        let Operand::Vector { reg, .. } = *data else {
            return Err("image atomic data");
        };
        let width = if wide { 2 } else { 1 };
        let vals = self.vgprs(inst, data, if compare { 2 * width } else { width })?;
        let (ty, component) = if wide {
            self.s.flags |= flags::INT64 | flags::ATOMIC_TYPED64 | flags::ATOMIC_HEAP64;
            (self.s.m.int(64), 0x107) // one uint64_t in an R32G32_UINT view
        } else {
            (self.s.t.i32, 0x105)
        };
        let original = if wide {
            self.join64(vals[0], vals[1])
        } else {
            vals[0]
        };
        let value = if op == "sub" {
            let zero = self.s.m.int_const(ty, 0);
            self.s.m.bin(c, Bin::Sub, zero, original)
        } else {
            original
        };
        let h = self.handle(site, src, false, (kind | 0x1000 | rov, component))?;
        let mut args = vec![h];
        let (intrinsic, opcode) = if compare {
            let comparand = if wide {
                self.join64(vals[2], vals[3])
            } else {
                vals[1]
            };
            args.extend(cs);
            args.extend([comparand, value]);
            let intrinsic = if wide {
                "atomicCompareExchange.i64"
            } else {
                "atomicCompareExchange.i32"
            };
            (intrinsic, 79)
        } else {
            args.push(self.s.m.i32(code));
            args.extend(cs);
            args.push(value);
            (
                if wide {
                    "atomicBinOp.i64"
                } else {
                    "atomicBinOp.i32"
                },
                78,
            )
        };
        let at = self.begin_guarded(guard);
        let r = self
            .s
            .op(self.cur, intrinsic, Attr::NoUnwind, ty, opcode, &args);
        if cache.glc {
            let old = self.end_guarded(at, &[(r, original)])[0];
            if wide {
                let (lo, hi) = self.split64(old);
                self.write(inst, Reg::V(reg), lo, None);
                self.write(inst, Reg::V(reg + 1), hi, None);
            } else {
                self.write(inst, Reg::V(reg), old, None);
            }
        } else {
            self.end_guarded(at, &[]);
        }
        return Ok(());
    }
    if store {
        if name != "image_store" {
            return Err("an image store to a mip level");
        }
        // shortcut: stores are taken to write all four channels of a
        // float format (the console converts by the view's format).
        // One channel goes into a view the program also counts in.
        let counter = *dmask == 1 && self.is_counter(src);
        if *dmask != 0xF && !counter {
            return Err("an image store of some channels");
        }
        let iu = self.s.m.undef(self.s.t.i32);
        let mut cs = vec![iu; 3];
        for (k, slot) in cs.iter_mut().enumerate().take(coords) {
            *slot = addr_val(self, k)?;
        }
        let Operand::Vector { reg, .. } = *data else {
            return Err("image store data");
        };
        if counter {
            let v = inst.read(Reg::V(reg)).ok_or("image store data")?;
            let x = self.i32_of(v)?;
            // A 16-bit integer, extended by the view's sign: the same
            // number either way only if it is known to be small.
            if *d16 && !self.s.m.int_k(x).is_some_and(|(_, k)| k < 0x8000) {
                return Err("a 16-bit image store of one channel");
            }
            let h = self.handle(site, src, false, (kind | 0x1000 | rov, 0x105))?;
            let at = self.begin_guarded(guard);
            // All four channels are written (the validator wants them
            // all): the view has the first alone.
            let mut args = vec![h];
            args.extend(cs);
            args.extend([x; 4]);
            args.push(self.s.m.i8(0xF));
            let void = self.s.t.void;
            self.s.op(
                self.cur,
                "textureStore.i32",
                Attr::NoUnwind,
                void,
                67,
                &args,
            );
            self.end_guarded(at, &[]);
            return Ok(());
        }
        // One word put together from bit fields and written to all four
        // channels is a packed texel for a 32-bit integer view (the TAA
        // resolve's R9G9B9E5 into R32_UINT): the console writes its bits.
        // Through the float store, words whose bits read as a NaN came out
        // 0 on NVIDIA (black splotches on a hoodie in the opening, and the
        // depth of field spread them, 2026-11-30).
        if !*d16 && let Some(word) = self.packed_word(inst, reg) {
            let x = self.i32_of(word)?;
            let h = self.handle(site, src, false, (kind | 0x1000 | rov, 0x405))?;
            let at = self.begin_guarded(guard);
            let mut args = vec![h];
            args.extend(cs);
            args.extend([x; 4]);
            args.push(self.s.m.i8(0xF));
            let void = self.s.t.void;
            self.s.op(self.cur, "textureStore.i32", Attr::NoUnwind, void, 67, &args);
            self.end_guarded(at, &[]);
            return Ok(());
        }
        let mut vals = Vec::new();
        for k in 0..4u8 {
            // d16: two f16 channels per VGPR, low half first.
            let r = if *d16 { k / 2 } else { k };
            let v = inst.read(Reg::V(reg + u16::from(r))).ok_or("image store data")?;
            vals.push(if *d16 {
                let mut x = self.i32_of(v)?;
                if k % 2 == 1 {
                    let k16 = self.s.m.i32(16);
                    x = self.s.m.bin(self.cur, Bin::LShr, x, k16);
                }
                let f32t = self.s.t.f32;
                self.s
                    .op(self.cur, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x])
            } else {
                self.float_of(v)?
            });
        }
        // `VICTORY_NAN_SCRUB=1` (see `scrub_nan`).
        for v in &mut vals {
            *v = self.scrub_nan(*v);
        }
        // Initialise the alpha layer's missed samples before the screen-space resolve.
        // The title still selects which pixels to write, and water keeps its sky colour.
        if let Some(param) = self.glass_miss_surface && let Val::I32(layer) = self.user(param, 0) {
            let alpha = self.s.m.i32(1);
            let clear = self.s.m.cmp(c, pred::EQ, layer, alpha);
            let zero = self.s.m.f32(0);
            for v in &mut vals {
                *v = self.s.m.select(c, clear, zero, *v);
            }
        }
        let h = self.handle(site, src, false, props)?;
        let at = self.begin_guarded(guard);
        let mut args = vec![h];
        args.extend(cs);
        args.extend(vals);
        args.push(self.s.m.i8(0xF));
        let void = self.s.t.void;
        self.s.op(
            self.cur,
            "textureStore.f32",
            Attr::NoUnwind,
            void,
            67,
            &args,
        );
        self.end_guarded(at, &[]);
        return Ok(());
    }
    let has_cl = name.ends_with("_cl");
    let (op, sample) = match name {
        "image_sample" | "image_sample_o" | "image_sample_cl" => (60, true),
        "image_sample_lz" | "image_sample_l" | "image_sample_lz_o" => (62, true),
        "image_sample_b" | "image_sample_b_cl" => (61, true),
        "image_sample_c_lz" => (65, true),
        "image_sample_d" | "image_sample_d_cl" => (63, true),
        "image_get_lod" if self.s.pixel => (81, true),
        // Implicit derivatives: pixel shaders only.
        "image_sample_c" if self.s.pixel => (64, true),
        "image_sample_c_cl" if self.s.pixel => (64, true),
        "image_gather4" | "image_gather4_lz" | "image_gather4_lz_o" | "image_gather4_l" | "image_gather4_l_o" => (73, true),
        "image_load" | "image_load_mip" => (66, false),
        "image_get_resinfo" => (72, false),
        _ => return Err(name),
    };
    if op == 72 {
        // Width, height, depth or layers, levels (per dmask) of the level
        // in the first address: DXIL's dimensions; a channel DXIL leaves
        // out reads 1 (UAVs: one level).
        let h = self.handle(site, src, false, props)?;
        let mip = if uav {
            self.s.m.undef(self.s.t.i32)
        } else {
            addr_val(self, 0)?
        };
        let i32t = self.s.t.i32;
        let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
        let d = self
            .s
            .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, mip]);
        let one = self.s.m.i32(1);
        let present = match kind {
            1 => [true, false, false, true],
            2 | 5 | 6 => [true, true, false, true],
            _ => [true, true, true, true],
        };
        let Operand::Vector { reg, .. } = *data else {
            return Err("an image result");
        };
        for (k, ch) in (0..4u32).filter(|ch| dmask >> ch & 1 != 0).enumerate() {
            let mut x = if ch == 3 && uav || !present[ch as usize] {
                one
            } else {
                self.s.m.extract(c, d, ch)
            };
            if kind == 9 && ch == 2 {
                // D3D reports cubes; the console's `resinfo` counts faces.
                let six = self.s.m.i32(6);
                x = self.s.m.bin(c, Bin::Mul, x, six);
            }
            self.write(inst, Reg::V(reg + k as u16), x, guard);
        }
        return Ok(());
    }
    if uav && op != 66 {
        return Err("sampling a UAV");
    }
    let h = self.handle(site, src, false, props)?;
    if !uav {
        self.pending_marks.push(h);
    }
    let fu = self.s.m.undef(self.s.t.f32);
    let iu = self.s.m.undef(self.s.t.i32);
    // A gather at a named level, done as four texel reads (below).
    let mut gathered: Option<[V; 4]> = None;
    let r = if sample {
        let ss = self
            .descriptors
            .get(&(site, true))
            .copied()
            .ok_or("an untracked sampler")?;
        // Comparison: the reference value is the first address after
        // the bias, and the sampler is a comparison sampler.
        let cmp = matches!(op, 64 | 65);
        if cmp && (*a16 || dmask.count_ones() != 1) {
            return Err("a comparison sample of 16-bit coordinates or several channels");
        }
        let mut sampler_choice: Option<(V, Vec<u32>)> = None;
        let sh = match ss {
            Source::Phi { block, args } => {
                match self.sampler_phi_choice(*block, args, cmp, 8) {
                    Ok((None, regs)) => self.s.sampler_handle(self.cur, regs[0]),
                    Ok((Some(idx), regs)) => {
                        let first = self.s.sampler_handle(self.cur, regs[0]);
                        sampler_choice = Some((idx, regs));
                        first
                    }
                    Err(_) => {
                        self.handle(site, ss, true, (14 | if cmp { 0x8000 } else { 0 }, 0))?
                    }
                }
            }
            _ => self.handle(site, ss, true, (14 | if cmp { 0x8000 } else { 0 }, 0))?,
        };
        // Texel offsets (`_o`) come first: signed six-bit x/y/z in
        // bits 0-5, 8-13 and 16-21 of one whole VGPR, even with a16.
        let offset_word = name.ends_with("_o");
        let first = usize::from(offset_word)
            + usize::from(name.starts_with("image_sample_b"))
            + usize::from(cmp);
        // Coordinates the size divides (not the array slice); explicit
        // gradients (x then y) come before the coordinates.
        let spatial = coords - usize::from(kind == 6 || kind == 7);
        // A cube's gradients are the two of its face coordinates.
        let grads = if matches!(kind, 5 | 9) { 2 } else { spatial };
        let deriv_regs = if op == 63 {
            if *a16 {
                grads.div_ceil(2)
            } else {
                grads
            }
        } else {
            0
        };
        let coord_base = first + 2 * deriv_regs;
        let mut cs = vec![fu; 4];
        // With a16, sampling coordinates, gradients, LOD and clamp are f16.
        let to_float = |l: &mut Self, x: V| {
            if *a16 {
                let f = l.s.t.f32;
                l.s.op(l.cur, "legacyF16ToF32", Attr::ReadNone, f, 131, &[x])
            } else {
                l.as_float(x)
            }
        };
        if matches!(kind, 5 | 9) && (*unorm || op == 81) {
            return Err("a cube sample with texel coordinates or a level query");
        }
        // A level query takes no array slice (the code may pass anything
        // there, e.g. an unwritten register; DXIL wants it undefined):
        // arrays failed validation. After coasting (GPL-3.0).
        let read = if op == 81 { spatial } else { coords };
        for (k, slot) in cs.iter_mut().enumerate().take(read) {
            let x = addr_packed(self, coord_base, k)?;
            *slot = to_float(self, x);
        }
        if matches!(kind, 5 | 9) {
            let (dir, slice) = self.cube_direction(cs[0], cs[1], cs[2], kind == 9);
            cs[..3].copy_from_slice(&dir);
            if let Some(slice) = slice {
                cs[3] = slice;
            }
        }
        if *unorm {
            // Texel coordinates: divided by the size of level 0.
            let i32t = self.s.t.i32;
            let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
            let z = self.s.m.i32(0);
            let d = self
                .s
                .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, z]);
            for (k, slot) in cs.iter_mut().enumerate().take(spatial) {
                let n = self.s.m.extract(c, d, k as u32);
                let n = self.s.m.cast(c, Cast::UiToFp, n, self.s.t.f32);
                *slot = self.s.m.bin(c, Bin::SDiv, *slot, n);
            }
        }
        if op == 81 {
            // The clamped then the unclamped level of detail. An array's
            // slice is not part of the coordinates here: the host's
            // `calculateLOD` wants it undef (a 2D array's third
            // coordinate, a 1D array's second and third).
            let (x0, x1, x2) = match kind {
                6 => (cs[0], fu, fu),
                7 => (cs[0], cs[1], fu),
                _ => (cs[0], cs[1], cs[2]),
            };
            let Operand::Vector { reg, .. } = *data else {
                return Err("an image result");
            };
            let f32t = self.s.t.f32;
            for (k, ch) in (0..2u32).filter(|ch| dmask >> ch & 1 != 0).enumerate() {
                let clamped = self.s.m.bool(ch == 0);
                let lod = self.s.op(
                    c,
                    "calculateLOD.f32",
                    Attr::ReadOnly,
                    f32t,
                    81,
                    &[h, sh, x0, x1, x2, clamped],
                );
                let x = self.as_int(lod);
                self.write(inst, Reg::V(reg + k as u16), x, guard);
            }
            return Ok(());
        }
        let offsets = if matches!(kind, 5 | 9) {
            0
        } else {
            (coords - usize::from(kind == 6 || kind == 7)).min(3)
        };
        let zero = self.s.m.i32(0);
        let mut os = vec![iu; 3];
        for o in os.iter_mut().take(offsets) {
            *o = zero;
        }
        if offset_word && offsets > 0 {
            let w = addr_u32(self, 0)?;
            for (k, at) in [(0, 26), (1, 18), (2, 10)].into_iter().take(offsets) {
                // Bits at..at+5 sign-extended: shift up, then down.
                let left = self.s.m.i32(at);
                let t = self.s.m.bin(c, Bin::Shl, w, left);
                let k26 = self.s.m.i32(26);
                os[k] = self.s.m.bin(c, Bin::AShr, t, k26);
            }
        }
        let mut args = vec![h, sh];
        args.extend(&cs);
        let clamp = if has_cl {
            let x = addr_packed(self, coord_base, coords)?;
            to_float(self, x)
        } else {
            fu
        };
        let call_sample = |l: &mut Self,
                               intrinsic: &str,
                               opcode: u32,
                               args: &[V],
                               gathered: &mut Option<[V; 4]>|
         -> V {
            let Some((idx, ref regs)) = sampler_choice else {
                return l
                    .s
                    .op(c, intrinsic, Attr::ReadOnly, l.s.t.res_ret, opcode, args);
            };
            let merge = l.s.m.new_block();
            let mut cur_test = c;
            let mut per_ch: [Vec<(V, usize)>; 4] = Default::default();
            let mut last_r = args[0];
            for (i, &reg) in regs.iter().enumerate() {
                let arm = if i + 1 == regs.len() {
                    cur_test
                } else {
                    let arm = l.s.m.new_block();
                    let next = l.s.m.new_block();
                    let k = l.s.m.i32(i as u32);
                    let cond = l.s.m.cmp(cur_test, pred::EQ, idx, k);
                    l.s.m.terminate(cur_test, Term::CondBr(cond, arm, next));
                    cur_test = next;
                    arm
                };
                let mut arm_args = args.to_vec();
                arm_args[1] = l.s.sampler_handle(arm, reg);
                let r_i = l.s.op(
                    arm,
                    intrinsic,
                    Attr::ReadOnly,
                    l.s.t.res_ret,
                    opcode,
                    &arm_args,
                );
                for (ch, slot) in per_ch.iter_mut().enumerate() {
                    let v = l.s.m.extract(arm, r_i, ch as u32);
                    slot.push((v, arm));
                }
                l.s.m.terminate(arm, Term::Br(merge));
                last_r = r_i;
            }
            let mut phis = [fu; 4];
            for (ch, incoming) in per_ch.into_iter().enumerate() {
                let phi = l.s.m.phi(merge, l.s.t.f32);
                l.s.m.set_phi(phi, incoming);
                phis[ch] = phi;
            }
            *gathered = Some(phis);
            l.cur = merge;
            last_r
        };
        match op {
            // Outside a pixel shader there are no screen derivatives:
            // the validator refuses `sample` there ("features
            // incompatible with the shader stage": 730 compute programs,
            // among them the G-buffer resolves and the sky), and what a
            // driver does with it is its own affair.
            // shortcut: such a sample reads level 0 (a bias: that
            // level). The console takes derivatives from neighbouring
            // lanes there; compute them from the lanes if a resolve
            // shows the wrong mip.
            60 if !self.s.pixel => {
                args.extend(&os);
                args.push(self.s.m.f32(0));
                call_sample(self, "sampleLevel.f32", 62, &args, &mut gathered)
            }
            60 => {
                if offset_word {
                    // DXIL wants immediate offsets in -8..=7 here; the
                    // console's are 6-bit and may be computed. A
                    // constant word in range becomes immediates
                    // (upstream PR #634); anything else keeps the
                    // offsets computed above (upstream refuses those).
                    let w = addr_u32(self, 0)?;
                    if let Some(w) = self.s.m.int_value(w) {
                        let w = w as u32;
                        let field = |k: usize| {
                            let x = (w >> (8 * k) & 0x3F) as i32;
                            if x >= 32 { x - 64 } else { x }
                        };
                        let n = offsets;
                        if (0..n).all(|k| (-8..=7).contains(&field(k))) {
                            for (k, o) in os.iter_mut().enumerate().take(n) {
                                *o = self.s.m.i32(field(k) as u32);
                            }
                        }
                    }
                }
                args.extend(&os);
                args.push(clamp);
                call_sample(self, "sample.f32", 60, &args, &mut gathered)
            }
            61 => {
                // With a16 the bias is an f16 in the low half of its
                // word (the word is whole, the value is not).
                let bias = addr_u32(self, usize::from(offset_word))?;
                let bias = if *a16 {
                    let low = self.s.m.i32(0xFFFF);
                    let bias = self.s.m.bin(c, Bin::And, bias, low);
                    to_float(self, bias)
                } else {
                    self.as_float(bias)
                };
                args.extend(&os);
                if self.s.pixel {
                    args.extend([bias, clamp]);
                    call_sample(self, "sampleBias.f32", 61, &args, &mut gathered)
                } else {
                    // As above: the bias is the level.
                    args.push(bias);
                    call_sample(self, "sampleLevel.f32", 62, &args, &mut gathered)
                }
            }
            63 if matches!(kind, 5 | 9) => {
                // A cube with explicit gradients: the host wants them
                // as changes of the direction, the console gives the
                // changes of the face coordinates (the face is one
                // unit wide). The level they select is taken from the
                // longer of the two, in texels, and sampled directly.
                // shortcut: no anisotropic filtering for these samples
                // (the longer axis alone decides the level).
                let mut len = [fu; 2];
                for (axis, slot) in len.iter_mut().enumerate() {
                    let mut sum = self.s.m.f32(0);
                    for k in 0..2 {
                        let x = addr_packed(self, first + axis * deriv_regs, k)?;
                        let x = to_float(self, x);
                        let sq = self.s.m.bin(c, Bin::Mul, x, x);
                        sum = self.s.m.bin(c, Bin::Add, sum, sq);
                    }
                    *slot = self.unary(24, sum); // square root
                }
                let longer = self.binary(35, len[0], len[1]); // maximum
                let i32t = self.s.t.i32;
                let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
                let z = self.s.m.i32(0);
                let d = self
                    .s
                    .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, z]);
                let width = self.s.m.extract(c, d, 0);
                let width = self.s.m.cast(c, Cast::UiToFp, width, self.s.t.f32);
                let texels = self.s.m.bin(c, Bin::Mul, longer, width);
                // DXIL's logarithm is the one to base 2 (it was taken for
                // the natural one: every level came out 1.44 times too
                // high; DexNom/VIctory 921d8d3b). A length of 0 gives
                // minus infinity, which the sampler clamps to level 0.
                // SampleLevel takes no clamp: the instruction's least
                // level is applied here.
                let lod = self.unary(23, texels);
                let lod = if has_cl { self.binary(35, lod, clamp) } else { lod };
                args.extend(&os);
                args.push(lod);
                call_sample(self, "sampleLevel.f32", 62, &args, &mut gathered)
            }
            63 => {
                let mut g = vec![fu; 6];
                for k in 0..spatial {
                    let x = addr_packed(self, first, k)?;
                    g[k] = to_float(self, x);
                    let y = addr_packed(self, first + deriv_regs, k)?;
                    g[3 + k] = to_float(self, y);
                }
                args.extend(&os);
                args.extend(g);
                args.push(clamp);
                call_sample(self, "sampleGrad.f32", 63, &args, &mut gathered)
            }
            64 | 65 => {
                let reference = addr_u32(self, first - 1)?;
                let reference = self.as_float(reference);
                args.extend(&os);
                args.push(reference);
                let name = if op == 64 {
                    args.push(clamp);
                    "sampleCmp.f32"
                } else {
                    "sampleCmpLevelZero.f32"
                };
                call_sample(self, name, op, &args, &mut gathered)
            }
            62 if kind == 4
                && name == "image_sample_lz"
                && filter_3d_on()
                && sampler_choice.is_none()
                && matches!(ss, Source::Constant(words) if linear_clamp_sampler(words)) =>
            {
                // Trilinear by hand at level 0 ([`filter_3d_on`]): the
                // texel centres around the point, their indices clamped
                // to the texture (the sampler clamps), weighted by the
                // point's place between them.
                let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
                let level = self.s.m.i32(0);
                let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
                let d = self
                    .s
                    .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, level]);
                let half = self.s.m.f32(0.5f32.to_bits());
                let one = self.s.m.f32(1.0f32.to_bits());
                let zero = self.s.m.f32(0);
                let (mut lo, mut hi, mut part) = ([iu; 3], [iu; 3], [fu; 3]);
                for k in 0..3 {
                    let n = self.s.m.extract(c, d, k as u32);
                    let n = self.s.m.cast(c, Cast::UiToFp, n, f32t);
                    let last = self.s.m.bin(c, Bin::Sub, n, one);
                    let t = self.s.m.bin(c, Bin::Mul, cs[k], n);
                    let t = self.s.m.bin(c, Bin::Sub, t, half);
                    let first = self.unary(27, t); // round down
                    part[k] = self.s.m.bin(c, Bin::Sub, t, first);
                    let next = self.s.m.bin(c, Bin::Add, first, one);
                    for (slot, x) in [(&mut lo[k], first), (&mut hi[k], next)] {
                        let x = self.binary(35, x, zero); // maximum
                        let x = self.binary(36, x, last); // minimum
                        *slot = self.s.m.cast(c, Cast::FpToSi, x, i32t);
                    }
                }
                // The eight texels, x fastest.
                let mut texels = Vec::with_capacity(8);
                for n in 0..8 {
                    let pick = |k: usize| if n >> k & 1 == 0 { lo[k] } else { hi[k] };
                    let r = self.s.op(
                        c,
                        "textureLoad.f32",
                        Attr::ReadOnly,
                        self.s.t.res_ret,
                        66,
                        &[h, level, pick(0), pick(1), pick(2), iu, iu, iu],
                    );
                    texels.push(r);
                }
                let lerp = |l: &mut Self, a: V, b: V, t: V| {
                    let d = l.s.m.bin(c, Bin::Sub, b, a);
                    let d = l.s.m.bin(c, Bin::Mul, d, t);
                    l.s.m.bin(c, Bin::Add, a, d)
                };
                let mut g = [fu; 4];
                for (ch, slot) in g.iter_mut().enumerate() {
                    let mut v: Vec<V> = texels
                        .iter()
                        .map(|&r| self.s.m.extract(c, r, ch as u32))
                        .collect();
                    // Along x, then y, then z.
                    for (k, &t) in part.iter().enumerate() {
                        let step = 1 << k;
                        for i in (0..8).step_by(2 * step) {
                            v[i] = lerp(self, v[i], v[i + step], t);
                        }
                    }
                    *slot = v[0];
                }
                gathered = Some(g);
                texels[0]
            }
            62 => {
                let lod = if name == "image_sample_l" {
                    let x = addr_packed(self, coord_base, coords)?;
                    to_float(self, x)
                } else {
                    self.s.m.f32(0)
                };
                args.extend(&os);
                args.push(lod);
                call_sample(self, "sampleLevel.f32", 62, &args, &mut gathered)
            }
            _ => {
                if name == "image_gather4" {
                    return Err("a gather with implicit level");
                }
                if dmask.count_ones() != 1 {
                    return Err("a gather of several channels");
                }
                if offset_word && matches!(kind, 5 | 9) {
                    return Err("a cube gather with an offset");
                }
                if matches!(name, "image_gather4_l" | "image_gather4_l_o")
                    && coords == 2
                    && spatial == 2
                {
                    // The host's gather has no level: it read level 0
                    // where the title names one (the depth pyramid its
                    // occlusion tests read: most of the world was
                    // culled against the wrong depths). The four texels
                    // are read at the level instead, in the gather's
                    // order: (u0,v1) (u1,v1) (u1,v0) (u0,v0).
                    // With an offset too (`image_gather4_l_o`): the
                    // offset is in texels of that level.
                    // The title's meshlet culling takes a 4x4 block of
                    // the pyramid as one gather and three offset ones
                    // ((2,0), (0,2), (2,2)); the three read level 0,
                    // two texels beside the first one's place, so a
                    // meshlet three or four texels wide was tested
                    // against a quarter of what it covers.
                    // shortcut: the level is rounded to a whole one and
                    // coordinates past the edge are clamped, whatever
                    // the sampler says.
                    let lod = addr_packed(self, coord_base, coords)?;
                    let lod = to_float(self, lod);
                    let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
                    let zero = self.s.m.f32(0);
                    let lod = self.binary(35, lod, zero); // maximum
                    let lod = self.unary(26, lod); // round to nearest
                    let mip = self.s.m.cast(c, Cast::FpToUi, lod, i32t);
                    let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
                    let d = self
                        .s
                        .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, mip]);
                    let half = self.s.m.f32(0.5f32.to_bits());
                    let one = self.s.m.f32(1.0f32.to_bits());
                    let (mut lo, mut hi) = ([iu; 2], [iu; 2]);
                    for k in 0..2 {
                        let n = self.s.m.extract(c, d, k as u32);
                        let n = self.s.m.cast(c, Cast::UiToFp, n, f32t);
                        let last = self.s.m.bin(c, Bin::Sub, n, one);
                        let t = self.s.m.bin(c, Bin::Mul, cs[k], n);
                        let t = self.s.m.bin(c, Bin::Sub, t, half);
                        let first = self.unary(27, t); // round down
                        // The offset word's field (0 without one).
                        let by = self.s.m.cast(c, Cast::SiToFp, os[k], f32t);
                        let first = self.s.m.bin(c, Bin::Add, first, by);
                        let next = self.s.m.bin(c, Bin::Add, first, one);
                        for (slot, x) in [(&mut lo[k], first), (&mut hi[k], next)] {
                            let x = self.binary(35, x, zero); // maximum
                            let x = self.binary(36, x, last); // minimum
                            *slot = self.s.m.cast(c, Cast::FpToSi, x, i32t);
                        }
                    }
                    let ch = dmask.trailing_zeros();
                    let mut g = [fu; 4];
                    let mut read = None;
                    let texels = [(lo[0], hi[1]), (hi[0], hi[1]), (hi[0], lo[1]), (lo[0], lo[1])];
                    for (slot, (x, y)) in g.iter_mut().zip(texels) {
                        let r = self.s.op(
                            c,
                            "textureLoad.f32",
                            Attr::ReadOnly,
                            self.s.t.res_ret,
                            66,
                            &[h, mip, x, y, iu, iu, iu, iu],
                        );
                        *slot = self.s.m.extract(c, r, ch);
                        read = Some(r);
                    }
                    gathered = Some(g);
                    read.expect("four reads")
                } else {
                    args.extend(&os[..2]);
                    args.push(self.s.m.i32(dmask.trailing_zeros()));
                    call_sample(self, "textureGather.f32", 73, &args, &mut gathered)
                }
            }
        }
    } else {
        let mut cs = vec![iu; 3];
        for (k, slot) in cs.iter_mut().enumerate().take(coords) {
            *slot = addr_val(self, k)?;
        }
        let mip = if name == "image_load_mip" {
            addr_val(self, coords)?
        } else if uav {
            // Our declarations have four channels.
            self.s.flags |= flags::TYPED_UAV_LOADS;
            iu
        } else {
            self.s.m.i32(0)
        };
        let mut args = vec![h, mip];
        args.extend(&cs);
        args.extend([iu, iu, iu]);
        self.s.op(
            c,
            "textureLoad.f32",
            Attr::ReadOnly,
            self.s.t.res_ret,
            66,
            &args,
        )
    };
    let Operand::Vector { reg, .. } = *data else {
        return Err("an image result");
    };
    let channels: Vec<u32> = if op == 73 {
        vec![0, 1, 2, 3]
    } else {
        (0..4).filter(|ch| dmask >> ch & 1 != 0).collect()
    };
    let mut xs = Vec::new();
    for ch in channels {
        let x = match gathered {
            Some(g) => g[ch as usize],
            None => self.s.m.extract(c, r, ch),
        };
        xs.push(if *d16 {
            // shortcut: d16 results are taken as floats (rounded to
            // nearest even); integer formats would keep 16 bits.
            let i32t = self.s.t.i32;
            self.s
                .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[x])
        } else {
            self.as_int(x)
        });
    }
    if *d16 {
        // Two channels per VGPR, low half first (an odd last high half 0).
        let k16 = self.s.m.i32(16);
        xs = xs
            .chunks(2)
            .map(|p| match *p {
                [lo, hi] => {
                    let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                    self.s.m.bin(c, Bin::Or, lo, hi)
                }
                _ => p[0],
            })
            .collect();
    }
    for (k, x) in xs.into_iter().enumerate() {
        self.write(inst, Reg::V(reg + k as u16), x, guard);
    }
    Ok(())
}

/// The direction (and, for `array`, the cube slice) a cube sample's face
/// coordinates stand for: the console takes s and t in [1, 2]
/// (`v_cubesc`/`v_cubetc` over `|v_cubema|`, plus 1.5) and `8 * slice +
/// face` (`v_cubeid`), clamping face ids 6 and 7 to face 5 (-z), which
/// the host's cube sampling turns back into the same texel.
pub(super) fn cube_direction(&mut self, s: V, t: V, face: V, array: bool) -> ([V; 3], Option<V>) {
    let c = self.cur;
    let k = |l: &mut Self, v: f32| l.s.m.f32(v.to_bits());
    let (two, three) = (k(self, 2.0), k(self, 3.0));
    let u = self.s.m.bin(c, Bin::Mul, s, two);
    let u = self.s.m.bin(c, Bin::Sub, u, three);
    let v = self.s.m.bin(c, Bin::Mul, t, two);
    let v = self.s.m.bin(c, Bin::Sub, v, three);
    let z = self.s.m.f32(0x8000_0000);
    let (nu, nv) = (
        self.s.m.bin(c, Bin::Sub, z, u),
        self.s.m.bin(c, Bin::Sub, z, v),
    );
    let (one, mone) = (k(self, 1.0), k(self, -1.0));
    let idx = self.s.m.cast(c, Cast::FpToUi, face, self.s.t.i32);
    let seven = self.s.m.i32(7);
    let f = self.s.m.bin(c, Bin::And, idx, seven);
    let slice = array.then(|| {
        let k3 = self.s.m.i32(3);
        let s = self.s.m.bin(c, Bin::LShr, idx, k3);
        self.s.m.cast(c, Cast::UiToFp, s, self.s.t.f32)
    });
    // Per face +x, -x, +y, -y, +z, -z (6 and 7 clamp to -z on RDNA2).
    let table = [
        [one, mone, u, u, u, nu],
        [nv, nv, one, mone, nv, nv],
        [nu, u, v, nv, one, mone],
    ];
    let dir = table.map(|row| {
        let mut r = row[0];
        for (n, &x) in row.iter().enumerate().skip(1) {
            let kn = self.s.m.i32(n as u32);
            let p = if n == 5 { pred::IUGE } else { pred::EQ };
            let is = self.s.m.cmp(c, p, f, kn);
            r = self.s.m.select(c, is, x, r);
        }
        r
    });
    (dir, slice)
}

pub(super) fn buffer(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
    self.root_copy = None;
    let Fields::Buffer {
        data,
        addr,
        soffset,
        offset,
        offen,
        idxen,
        format,
        lds,
        tfe,
        ..
    } = &inst.fields
    else {
        unreachable!()
    };
    let name = inst.name();
    if name == "buffer_gl0_inv" || name == "buffer_gl1_inv" {
        // The host has no console buffer cache to invalidate.
        return Ok(());
    }
    if *lds || *tfe {
        return Err("a buffer access to LDS or with tfe");
    }
    if format.is_some() && !name.starts_with("tbuffer_load_format_") {
        return Err(name);
    }
    let site = (b, i);
    let guard = self.effect_guard(b, i)?;
    let c = self.cur;
    let store = name.starts_with("buffer_store_");
    // DXIL atomic operations: add, and, or, xor, signed and unsigned
    // min and max, exchange; compare-exchange apart.
    let atomic = match name.strip_prefix("buffer_atomic_") {
        None => None,
        Some("add") => Some(0),
        Some("and") => Some(1),
        Some("or") => Some(2),
        Some("xor") => Some(3),
        Some("smin") => Some(4),
        Some("smax") => Some(5),
        Some("umin") => Some(6),
        Some("umax") => Some(7),
        Some("swap") => Some(8),
        Some("cmpswap") => Some(u32::MAX),
        Some(_) => return Err(name),
    };
    // Byte and 16-bit accesses: bits, and whether a load sign-extends.
    let narrow = match name {
        "buffer_load_ubyte" | "buffer_store_byte" => Some((8, false)),
        "buffer_load_sbyte" => Some((8, true)),
        "buffer_load_ushort" | "buffer_store_short" => Some((16, false)),
        "buffer_load_sshort" => Some((16, true)),
        _ => None,
    };
    // d16: two 16-bit channels per VGPR, low half first (buffer and
    // tbuffer formats alike).
    let d16 = name.contains("_format_d16_");
    let plain = name.replace("_format_d16_", "_format_");
    let (typed, count) = match plain
        .strip_prefix("buffer_load_")
        .or(plain.strip_prefix("buffer_store_"))
        .or(plain.strip_prefix("tbuffer_load_"))
    {
        _ if atomic.is_some() || narrow.is_some() => (false, 1),
        Some("dword") => (false, 1),
        Some("dwordx2") => (false, 2),
        Some("dwordx3") => (false, 3),
        Some("dwordx4") => (false, 4),
        Some("format_x") => (true, 1),
        Some("format_xy") => (true, 2),
        Some("format_xyz") => (true, 3),
        Some("format_xyzw") => (true, 4),
        _ => return Err(name),
    };
    let Operand::Vector { reg: areg, .. } = *addr else {
        return Err("a buffer address");
    };
    let vaddr = |l: &mut Self, k: u8| -> Result<V, Why> {
        let v = inst.read(Reg::V(areg + u16::from(k))).ok_or("a buffer address")?;
        l.i32_of(v)
    };
    let index = if *idxen { Some(vaddr(self, 0)?) } else { None };
    let mut off = self.s.m.i32(u32::from(*offset));
    if *offen {
        let o = vaddr(self, u8::from(*idxen))?;
        off = self.s.m.bin(c, Bin::Add, off, o);
    }
    if !matches!(
        soffset,
        Operand::Scalar { code: NULL, .. } | Operand::Const(128)
    ) {
        let so = self.operand(inst, soffset)?;
        off = self.s.m.bin(c, Bin::Add, off, so);
    }
    let src = self
        .descriptors
        .get(&(site, false))
        .copied()
        .ok_or("an untracked buffer")?;
    let used = self.used_kind(src);
    // The element the console's range check sees, before the host's
    // byte offset is made from it.
    let asked = index;
    let (base, extra) = self.built_offset(src)?;
    if base != 0 {
        let b = self.s.m.i32(base);
        off = self.s.m.bin(c, Bin::Add, off, b);
    }
    if let Some(x) = extra {
        off = self.s.m.bin(c, Bin::Add, off, x);
    }
    // A buffer the program picks from the view heap by an index it
    // computes: no used-resource entry gives its stride, the host's
    // table by heap slot does; the access becomes a raw one at the
    // element's byte. (Also tells the host this shader reads such
    // buffers.)
    let mut index = index;
    if let Some(stride) = self.slot_stride(src)?
        && let Some(element) = index
        && !typed
        && used.is_none()
    {
        let at = self.s.m.bin(c, Bin::Mul, element, stride);
        off = self.s.m.bin(c, Bin::Add, at, off);
        index = None;
    }
    // A structured buffer by its used-resource entry's stride: raw
    // bytes too. The host makes its buffer views raw (a raw read
    // through a structured view gives zeros on NVIDIA), and one kind
    // of view can then serve every shader that reads the buffer.
    if let (Some(element), Some(u)) = (index, used)
        && !typed
        && u.kind != ResourceType::Cbv
        && u.stride >= 4
        && u.stride.is_multiple_of(4)
    {
        let k = self.s.m.i32(u.stride);
        let at = self.s.m.bin(c, Bin::Mul, element, k);
        off = self.s.m.bin(c, Bin::Add, at, off);
        index = None;
    }
    if used.is_some_and(|u| u.kind == ResourceType::Cbv) && !typed {
        if store || atomic.is_some() {
            return Err("a write through a constant buffer view");
        }
        // A constant buffer read per lane (a dynamically indexed array).
        // shortcut: the console's CBV descriptor is taken to have a 16-byte
        // stride, as the vector loads of whole rows suggest.
        let raw = self.constants_raw(site, src)?;
        let h = match raw {
            Some(h) => h,
            None => self.handle(site, src, false, (13, 0x1_0000))?,
        };
        let byte = match index {
            Some(i) => {
                let sixteen = self.s.m.i32(16);
                let rows = self.s.m.bin(c, Bin::Mul, i, sixteen);
                self.s.m.bin(c, Bin::Add, rows, off)
            }
            None => off,
        };
        let Some(Operand::Vector { reg, .. }) = *data else {
            return Err("a buffer result");
        };
        if let Some((bits, signed)) = narrow {
            let x = self.load_subword(byte, bits, signed, |l, at| l.cbuffer_dword(h, at));
            self.write(inst, Reg::V(reg), x, guard);
            return Ok(());
        }
        for k in 0..count {
            let four = self.s.m.i32(4 * k);
            let a = self.s.m.bin(c, Bin::Add, byte, four);
            let x = match raw {
                Some(_) => self.raw_dwords(h, a, 1)[0],
                None => self.cbuffer_dword(h, a),
            };
            self.write(inst, Reg::V(reg + k as u16), x, guard);
        }
        return Ok(());
    }
    if self.root_address(src).is_some() {
        // Title memory by address: the byte in the host copy from here on.
        if let Some(element) = index {
            if used.is_none_or(|u| u.stride != 1) {
                return Err("an indexed access through a root view by address");
            }
            off = self.s.m.bin(c, Bin::Add, element, off);
            index = None;
        }
        // RDNA2 range checking with dword 3's OOB_SELECT 1 (structured,
        // element only): an element at or past num_records touches
        // nothing. Other modes go unchecked, as before; check them once
        // their offsets and strides are known exactly.
        let inside = match (&src, asked) {
            (Source::Built { words, .. }, Some(element)) if (words[1] >> 28) & 3 == 1 => {
                let n = self.s.m.i32(words[0]);
                Some(self.s.m.cmp(c, pred::IULT, element, n))
            }
            _ => None,
        };
        let written = store || atomic.is_some();
        if let Some((_, byte)) = self.root_memory(src, off, guard, written, inside) {
            off = byte;
        }
    }
    let c = self.cur;
    let uav = store || atomic.is_some() || used.is_some_and(|u| u.kind == ResourceType::Uav);
    let mut u = if uav { 0x1000 } else { 0 };
    if uav && !typed && self.entry(src).is_some_and(|e| self.coherent.contains(&e)) {
        u |= 0x4000;
    }
    let iu = self.s.m.undef(self.s.t.i32);
    if let Some((bits, signed)) = narrow {
        // Below a dword: raw buffers are read and written in dwords on
        // 4 bytes, so the dword that holds the value is read and
        // shifted, or changed with two atomic operations that touch
        // only the value's own bits (other lanes may write the rest of
        // the dword at the same time). A 16-bit value at a dword's
        // last byte continues in the next dword.
        let byte = match index {
            None => off,
            Some(index) if used.is_some_and(|u| u.stride == 1) => {
                self.s.m.bin(c, Bin::Add, index, off)
            }
            Some(_) => return Err("a byte or 16-bit buffer access by index"),
        };
        let h = self.handle(site, src, false, (11 | u, 0))?;
        if !store {
            let mask = self.s.m.i8(1);
            let align = self.s.m.i32(4);
            let dword = |l: &mut Self, at: V| {
                let r = l.s.op(
                    c,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    l.s.t.res_ret,
                    139,
                    &[h, at, iu, mask, align],
                );
                let f = l.s.m.extract(c, r, 0);
                l.as_int(f)
            };
            let x = self.load_subword(byte, bits, signed, dword);
            let Some(Operand::Vector { reg, .. }) = *data else {
                return Err("a buffer result");
            };
            self.write(inst, Reg::V(reg), x, guard);
            return Ok(());
        }
        let d = data.as_ref().ok_or("buffer store data")?;
        let k3 = self.s.m.i32(3);
        let within = self.s.m.bin(c, Bin::And, byte, k3);
        let aligned = self.s.m.bin(c, Bin::Sub, byte, within);
        let shift = self.s.m.bin(c, Bin::Shl, within, k3);
        let four = self.s.m.i32(4);
        let next = self.s.m.bin(c, Bin::Add, aligned, four);
        let ones = self.s.m.i32(if bits == 8 { 0xff } else { 0xffff });
        let k8 = self.s.m.i32(8);
        let straddles = self.s.m.cmp(c, pred::EQ, within, k3);
        let v = self.vgprs(inst, d, 1)?[0];
        let v = self.s.m.bin(c, Bin::And, v, ones);
        let all = self.s.m.i32(u32::MAX);
        let clear = self.s.m.bin(c, Bin::Shl, ones, shift);
        let keep = self.s.m.bin(c, Bin::Xor, clear, all);
        let set = self.s.m.bin(c, Bin::Shl, v, shift);
        let keep_next = self.s.m.i32(0xffff_ff00);
        let set_next = self.s.m.bin(c, Bin::LShr, v, k8);
        let (and, or) = (self.s.m.i32(1), self.s.m.i32(2));
        let i32t = self.s.t.i32;
        let at = self.begin_guarded(guard);
        for (op, x) in [(and, keep), (or, set)] {
            let args = [h, op, aligned, iu, iu, x];
            self.s
                .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args);
        }
        if bits == 16 {
            let second = self.begin_guarded(Some(straddles));
            for (op, x) in [(and, keep_next), (or, set_next)] {
                let args = [h, op, next, iu, iu, x];
                self.s
                    .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args);
            }
            self.end_guarded(second, &[]);
        }
        self.end_guarded(at, &[]);
        return Ok(());
    }
    if let Some(op) = atomic {
        let d = data.as_ref().ok_or("buffer atomic data")?;
        let vals = self.vgprs(inst, d, if op == u32::MAX { 2 } else { 1 })?;
        let (h, coords) = match index {
            // A raw buffer (stride 1) read by index: the index is the byte.
            Some(index) if used.is_some_and(|u| u.stride == 1) => {
                let byte = self.s.m.bin(c, Bin::Add, index, off);
                (self.handle(site, src, false, (11 | u, 0))?, [byte, iu, iu])
            }
            Some(index) => {
                let stride = used.map_or(0, |u| u.stride);
                if stride < 4 || !stride.is_multiple_of(4) {
                    return Err("a structured buffer of unknown stride");
                }
                let h = self.handle(site, src, false, (12 | u, stride))?;
                (h, [index, off, iu])
            }
            None => (self.handle(site, src, false, (11 | u, 0))?, [off, iu, iu]),
        };
        let Operand::Vector { reg, .. } = *d else {
            return Err("buffer atomic data");
        };
        let returns = matches!(inst.fields, Fields::Buffer { cache, .. } if cache.glc);
        let old = match inst.read(Reg::V(reg)) {
            Some(v) if returns => self.i32_of(v)?,
            _ => self.s.m.i32(0),
        };
        let at = self.begin_guarded(guard);
        let i32t = self.s.t.i32;
        let r = if op == u32::MAX {
            // cmpswap: data is (new, compare).
            let mut args = vec![h];
            args.extend(coords);
            args.extend([vals[1], vals[0]]);
            self.s.op(
                self.cur,
                "atomicCompareExchange.i32",
                Attr::NoUnwind,
                i32t,
                79,
                &args,
            )
        } else {
            let mut args = vec![h, self.s.m.i32(op)];
            args.extend(coords);
            args.push(vals[0]);
            self.s
                .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args)
        };
        let r = self.end_guarded(at, &[(r, old)])[0];
        if returns {
            self.write(inst, Reg::V(reg), r, None);
        }
        return Ok(());
    }
    if !typed && format.is_none() && vmem_align4() {
        // A dword or wider access in DWORD alignment mode drops the two
        // low bits of the final byte address (ISA 8.1.7): the sum of a
        // raw buffer's index and offset, or the offset of a structured
        // one (its stride is a multiple of 4).
        if let Some(i) = index
            && used.is_some_and(|u| u.stride == 1)
        {
            off = self.s.m.bin(self.cur, Bin::Add, i, off);
            index = None;
        }
        off = self.align4(off);
    }
    if store {
        let regs = if d16 { count.div_ceil(2) } else { count };
        let mut vals =
            self.vgprs(inst, data.as_ref().ok_or("buffer store data")?, regs as u8)?;
        if d16 {
            // d16 data is taken as f16, widened for the 32-bit float
            // store; through a view of an integer format it is a 16-bit
            // integer, zero- or sign-extended (VIctory 4243a96a: the face
            // network keeps its halves in UINT views; its output was
            // noise). Both `ResourceHeap` (`SLOT_STRIDES`) and `Table`
            // (`SLOT_TABLE_STRIDES`, dynamic table snapshots included)
            // populate the view-kind bits, while the handle stays a float
            // one (`0x409`), whose raw bits RTX and WARP pass bit-exact
            // without extra CFG blocks or touching non-d16 shaders.
            let integer = if typed { self.integer_view(src)? } else { None };
            let mut wide = Vec::new();
            for k in 0..count {
                let mut x = vals[(k / 2) as usize];
                if k % 2 == 1 {
                    let k16 = self.s.m.i32(16);
                    x = self.s.m.bin(c, Bin::LShr, x, k16);
                }
                let f32t = self.s.t.f32;
                let f = self
                    .s
                    .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x]);
                let mut w = self.as_int(f);
                if let Some((int, signed)) = integer {
                    let (k16, low) = (self.s.m.i32(16), self.s.m.i32(0xFFFF));
                    let zero_ext = self.s.m.bin(c, Bin::And, x, low);
                    let up = self.s.m.bin(c, Bin::Shl, x, k16);
                    let sign_ext = self.s.m.bin(c, Bin::AShr, up, k16);
                    let n = self.s.m.select(c, signed, sign_ext, zero_ext);
                    w = self.s.m.select(c, int, n, w);
                }
                wide.push(w);
            }
            vals = wide;
        }
        let mut args = Vec::new();
        let (op, name) = if typed {
            // shortcut: typed stores are taken to write all four channels
            // of a float format.
            if count != 4 || *offen || *offset != 0 {
                return Err("a typed buffer store of some channels or at an offset");
            }
            args.push(self.handle(site, src, false, (10 | u, 0x409))?);
            args.extend([index.unwrap_or(self.s.m.i32(0)), iu]);
            for x in vals {
                args.push(self.as_float(x));
            }
            (69, "bufferStore.f32")
        } else {
            match index {
                // A raw buffer (stride 1) written by index: the index is the byte.
                Some(index) if used.is_some_and(|u| u.stride == 1) => {
                    let byte = self.s.m.bin(c, Bin::Add, index, off);
                    args.push(self.handle(site, src, false, (11 | u, 0))?);
                    args.extend([byte, iu]);
                }
                Some(index) => {
                    let stride = used.map_or(0, |u| u.stride);
                    if stride < 4 || !stride.is_multiple_of(4) {
                        return Err("a structured buffer of unknown stride");
                    }
                    args.push(self.handle(site, src, false, (12 | u, stride))?);
                    args.extend([index, off]);
                }
                None => {
                    args.push(self.handle(site, src, false, (11 | u, 0))?);
                    args.extend([off, iu]);
                }
            }
            args.extend(&vals);
            args.resize(3 + 4, iu);
            (140, "rawBufferStore.i32")
        };
        args.push(self.s.m.i8(if typed { 0xF } else { (1u8 << count) - 1 }));
        if !typed {
            args.push(self.s.m.i32(4));
        }
        let at = self.begin_guarded(guard);
        let void = self.s.t.void;
        self.s.op(self.cur, name, Attr::NoUnwind, void, op, &args);
        self.end_guarded(at, &[]);
        return Ok(());
    }
    if let Some(f) = *format {
        if index.is_some() {
            return Err("a typed-format load by index");
        }
        let h = self.handle(site, src, false, (11 | u, 0))?;
        let Some(Operand::Vector { reg, .. }) = *data else {
            return Err("a buffer result");
        };
        let mut xs = self.format_load(h, off, f, count)?;
        if d16 {
            xs = self.d16_channels(f, xs)?;
        }
        for (k, x) in xs.into_iter().enumerate() {
            self.write(inst, Reg::V(reg + k as u16), x, guard);
        }
        return Ok(());
    }
    let r = if typed {
        if *offen || matches!(off, V::Inst(_)) || *offset != 0 {
            return Err("a typed buffer load at an offset");
        }
        if uav {
            self.s.flags |= flags::TYPED_UAV_LOADS;
        }
        let h = self.handle(site, src, false, (10 | u, 0x409))?;
        let index = index.unwrap_or(self.s.m.i32(0));
        self.s.op(
            c,
            "bufferLoad.f32",
            Attr::ReadOnly,
            self.s.t.res_ret,
            68,
            &[h, index, iu],
        )
    } else {
        let mask = self.s.m.i8((1u8 << count) - 1);
        let align = self.s.m.i32(4);
        match index {
            // A raw buffer (stride 1) read by index: the index is the byte.
            Some(index) if used.is_some_and(|u| u.stride == 1) => {
                let byte = self.s.m.bin(c, Bin::Add, index, off);
                let h = self.handle(site, src, false, (11 | u, 0))?;
                self.s.op(
                    c,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    self.s.t.res_ret,
                    139,
                    &[h, byte, iu, mask, align],
                )
            }
            Some(index) => {
                let stride = used.map_or(0, |u| u.stride);
                if stride < 4 || !stride.is_multiple_of(4) {
                    return Err("a structured buffer of unknown stride");
                }
                let h = self.handle(site, src, false, (12 | u, stride))?;
                self.s.op(
                    c,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    self.s.t.res_ret,
                    139,
                    &[h, index, off, mask, align],
                )
            }
            None => {
                let h = self.handle(site, src, false, (11 | u, 0))?;
                self.s.op(
                    c,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    self.s.t.res_ret,
                    139,
                    &[h, off, iu, mask, align],
                )
            }
        }
    };
    let Some(Operand::Vector { reg, .. }) = *data else {
        return Err("a buffer result");
    };
    if d16 {
        // Two f16 channels per VGPR (an odd last high half 0); the low
        // 16 bits of an integer view's (see the stores above).
        let integer = if typed { self.integer_view(src)? } else { None };
        let k16 = self.s.m.i32(16);
        let i32t = self.s.t.i32;
        for k in 0..count.div_ceil(2) {
            let mut x = None;
            for ch in (2 * k..(2 * k + 2).min(count)).rev() {
                let f = self.s.m.extract(c, r, ch);
                let mut h = self
                    .s
                    .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f]);
                if let Some((int, _)) = integer {
                    let bits = self.as_int(f);
                    let low = self.s.m.i32(0xFFFF);
                    let low = self.s.m.bin(c, Bin::And, bits, low);
                    h = self.s.m.select(c, int, low, h);
                }
                x = Some(match x {
                    Some(hi) => {
                        let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                        self.s.m.bin(c, Bin::Or, h, hi)
                    }
                    None => h,
                });
            }
            self.write(inst, Reg::V(reg + k as u16), x.expect("a channel"), guard);
        }
        return Ok(());
    }
    for k in 0..count {
        let x = self.s.m.extract(c, r, k);
        let x = self.as_int(x);
        self.write(inst, Reg::V(reg + k as u16), x, guard);
    }
    Ok(())
}

/// Measure the primitive before the title's divergent discard paths. The
/// Jacobian of two barycentric coordinates estimates the reciprocal area
/// of the billboard in screen pixels (exact for a camera-facing quad).
pub(super) fn particle_footprint(&mut self) -> Result<V, Why> {
    let Val::I32(i) = self.barycentric(Barycentric::PerspectiveCenter, 0) else { return Err("particle barycentric i"); };
    let Val::I32(j) = self.barycentric(Barycentric::PerspectiveCenter, 1) else { return Err("particle barycentric j"); };
    let (i, j) = (self.as_float(i), self.as_float(j));
    let (ix, iy) = (self.unary(83, i), self.unary(84, i));
    let (jx, jy) = (self.unary(83, j), self.unary(84, j));
    let c = self.cur;
    let a = self.s.m.bin(c, Bin::Mul, ix, jy);
    let b = self.s.m.bin(c, Bin::Mul, iy, jx);
    let det = self.s.m.bin(c, Bin::Sub, a, b);
    let inv_area = self.unary(6, det);
    // Full weight below 16 pixels, fading to zero by 64 pixels.
    let wide = self.s.m.f32((1.0_f32 / 64.0).to_bits());
    let ramp = self.s.m.f32((64.0_f32 / 3.0).to_bits());
    let distance = self.s.m.bin(c, Bin::Sub, inv_area, wide);
    let weight = self.s.m.bin(c, Bin::Mul, distance, ramp);
    Ok(self.unary(7, weight))
}

/// Compute one hue-preserving scale from the bright tail of the source.
pub(super) fn particle_light_scale(&mut self, rgb: [Value; 3], knee: f32, weight: V) -> Result<V, Why> {
    let (r, g, b) = (self.float_of(rgb[0])?, self.float_of(rgb[1])?, self.float_of(rgb[2])?);
    let rg = self.binary(35, r, g);
    let peak = self.binary(35, rg, b);
    let c = self.cur;
    let one = self.s.m.f32(1.0_f32.to_bits());
    let knee = self.s.m.f32(knee.to_bits());
    let safe_peak = self.binary(35, peak, knee);
    // For peak > knee the curve is 2*knee - knee*knee/peak, with
    // value and slope continuous at knee. A dim particle has scale 1.
    let ratio = self.s.m.bin(c, Bin::SDiv, knee, safe_peak);
    let lost = self.s.m.bin(c, Bin::Sub, one, ratio);
    let lost_squared = self.s.m.bin(c, Bin::Mul, lost, lost);
    let loss = self.s.m.bin(c, Bin::Mul, weight, lost_squared);
    Ok(self.s.m.bin(c, Bin::Sub, one, loss))
}

pub(super) fn export(&mut self, b: usize, i: usize) -> Result<(), Why> {
    let e = *self
        .exports
        .get(&(b, i))
        .ok_or("an export I/O raising did not see")?;
    if e.compressed {
        return Err("a compressed export");
    }
    let guard = self.guard(b, i)?;
    let mesh = self.s.mesh.is_some();
    let c = self.cur;
    if let Some(g) = guard
        && !mesh
    {
        if !(e.done && self.s.pixel) {
            return Err("a conditional export");
        }
        let t = self.s.m.bool(true);
        let kill = self.s.m.bin(c, Bin::Xor, g, t);
        self.s
            .op(c, "discard", Attr::NoUnwind, self.s.t.void, 82, &[kill]);
    }
    if mesh && e.target == Target::Primitive {
        return self.emit_indices(e, guard);
    }
    let param_row = |usage: Usage, row: u8| match usage {
        // The 2020 compiler leaves a mesh program's first entry zeroed
        // (usage "position"): its row is the one no other entry names.
        Usage::Other(0) if mesh => self.unnamed_row(),
        _ => Some(row),
    };
    // (output element, channel) per exported channel; per-primitive
    // outputs are elements of `prims`.
    let mut stores = Vec::new();
    let primitive = matches!(e.target, Target::PrimitiveParam { .. });
    let outputs = if primitive {
        &self.s.prims
    } else {
        &self.s.outputs
    };
    let by_kind = |kind: u8| outputs.iter().position(|o| o.kind == kind);
    // 16-bit vertex outputs: the halves each dword carries, as (output
    // element, channel, high half) per channel.
    let halves = match e.target {
        Target::Param { usage, row } => {
            param_row(usage, row).and_then(|r| self.half_outputs.get(&r).map(|&h| (r, h)))
        }
        _ => None,
    };
    if let Some((row, (pack2, _))) = halves {
        let packs: Vec<(u8, Option<u8>)> = self
            .half_outputs
            .iter()
            .filter(|(_, h)| h.0)
            .map(|(&r, h)| (r, h.1))
            .collect();
        for ch in 0..4u8 {
            let Some(value) = e.values[usize::from(ch)] else {
                continue;
            };
            for high in [false, true] {
                let h = 2 * ch + u8::from(high);
                let src = if pack2 {
                    packed_half(outputs, &packs, row, h)
                } else {
                    (!high).then_some((row, ch))
                };
                let found = src.and_then(|(r, c)| {
                    outputs.iter().position(|o| {
                        o.row == Some(u32::from(r)) && c >= o.col && c < o.col + o.cols
                    })
                });
                if let Some(id) = found {
                    let col = src.expect("found").1 - outputs[id].col;
                    stores.push((id, col, value, Some(high)));
                }
            }
        }
    }
    for ch in 0..4u8 {
        let Some(value) = e.values[usize::from(ch)] else {
            continue;
        };
        if halves.is_some() {
            break;
        }
        let found = match e.target {
            Target::Color(n) => outputs
                .iter()
                .position(|o| o.kind == 16 && o.row == Some(u32::from(n)))
                .map(|id| (id, ch)),
            Target::Position(0) => by_kind(3).map(|id| (id, ch)),
            Target::Depth => match ch {
                0 => by_kind(17)
                    .or(by_kind(18))
                    .or(by_kind(19))
                    .map(|id| (id, 0)),
                1 => by_kind(20).map(|id| (id, 0)),
                2 => by_kind(14).map(|id| (id, 0)),
                _ => None,
            },
            Target::Param { usage, row } | Target::PrimitiveParam { usage, row } => {
                let row = param_row(usage, row);
                outputs
                    .iter()
                    .position(|o| {
                        row.is_some_and(|r| o.row == Some(u32::from(r)))
                            && ch >= o.col
                            && ch < o.col + o.cols
                    })
                    .map(|id| (id, ch - outputs[id].col))
            }
            Target::Null | Target::Unread => None,
            Target::Position(n @ 1..=2) => {
                // shortcut: without the misc vector (point size, render
                // target or viewport index) pos1 and pos2 carry the clip
                // then cull distances, in semantic order.
                if outputs.iter().any(|o| matches!(o.kind, 4 | 5)) {
                    return Err("render-target or viewport index exports");
                }
                let mut dists: Vec<usize> = (0..outputs.len())
                    .filter(|&i| matches!(outputs[i].kind, 6 | 7))
                    .collect();
                dists.sort_by_key(|&i| (outputs[i].kind, outputs[i].index));
                let flat: Vec<(usize, u8)> = dists
                    .iter()
                    .flat_map(|&i| (0..outputs[i].cols).map(move |c| (i, c)))
                    .collect();
                // Channels past the distances the signature declares are
                // ones the clipper does not enable (`PA_CL_VS_OUT_CNTL`).
                let k = usize::from(n - 1) * 4 + usize::from(ch);
                flat.get(k).copied()
            }
            Target::Position(_) => return Err("clip, cull or point-size exports"),
            Target::Primitive => return Err("a primitive export"),
        };
        if let Some((id, col)) = found {
            stores.push((id, col, value, None));
        }
    }
    fn elements<'l>(l: &'l mut Lower, primitive: bool) -> &'l mut Vec<SigElement> {
        if primitive {
            &mut l.s.prims
        } else {
            &mut l.s.outputs
        }
    }
    if stores
        .iter()
        .any(|s| s.3.is_none() && elements(self, primitive)[s.0].half)
    {
        return Err("a 16-bit output the stage data does not mark");
    }
    // A mesh lane writes its own vertex or primitive, where it exports.
    let at = if mesh {
        let flat = self.mesh_thread();
        let limit = if let Some(m) = self.s.mesh {
            if primitive {
                m.max_primitives
            } else {
                m.max_vertices
            }
        } else {
            0
        };
        let threads = self.s.threads.map(|t| t[0]).unwrap_or(u32::MAX);
        let mesh_guard = if limit > 0 && threads > limit {
            let lim = self.s.m.i32(limit);
            let in_bounds = self.s.m.cmp(self.cur, pred::IULT, flat, lim);
            match guard {
                Some(g) => Some(self.s.m.bin(self.cur, Bin::And, g, in_bounds)),
                None => Some(in_bounds),
            }
        } else {
            guard
        };
        self.begin_guarded(mesh_guard)
    } else {
        None
    };
    let (name, opcode) = match (mesh, primitive) {
        (false, _) => ("storeOutput", 5),
        (true, false) => ("storeVertexOutput", 171),
        (true, true) => ("storePrimitiveOutput", 172),
    };
    let particle_scale = match (e.target, self.particle_knee, self.small_particle_weight, e.values) {
        (Target::Color(0), Some(knee), Some(weight), [Some(r), Some(g), Some(b), _]) => {
            Some(self.particle_light_scale([r, g, b], knee, weight)?)
        }
        _ => None,
    };
    if let Some(scale) = particle_scale {
        self.particle_source_scale = Some((b, scale));
    }
    let transmission_loss = if e.target == Target::Color(1) {
        self.particle_source_scale.filter(|(source, _)| *source == b).map(|(_, scale)| {
            let one = self.s.m.f32(1.0_f32.to_bits());
            self.s.m.bin(self.cur, Bin::Sub, one, scale)
        })
    } else { None };
    for (id, col, value, half) in stores {
        let mut x = self.i32_of(value)?;
        if let Some(high) = half {
            // An f16 half, declared a 32-bit float on the host.
            let c = self.cur;
            if high {
                let k16 = self.s.m.i32(16);
                x = self.s.m.bin(c, Bin::LShr, x, k16);
            }
            let f32t = self.s.t.f32;
            let f = self
                .s
                .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x]);
            x = self.as_int(f);
        }
        let is_ps = !mesh && matches!(self.x.native.stage, HwStage::Ps);
        let el = &mut elements(self, primitive)[id];
        el.usage |= 1 << col;
        let colour = is_ps && el.kind == 16;
        let (suffix, x) = match el.comp {
            9 if half.is_some() => {
                let f = self.as_float(x);
                (".f32", if colour { { let f = self.scrub_nan(f); self.clamp_hdr(f) } } else { f })
            }
            9 => {
                let f = match self.floats.get(&value) {
                    Some(&f) => f,
                    None => self.as_float(x),
                };
                // `VICTORY_NAN_SCRUB=1`: a colour a pixel shader writes is
                // 0 where it is NaN, so one bad value does not spread
                // through the title's blur and temporal passes.
                let f = if colour { let f = self.scrub_nan(f); self.clamp_hdr(f) } else { f };
                (".f32", f)
            }
            _ => (".i32", x),
        };
        let x = if let Some(scale) = particle_scale.filter(|_| col < 3 && suffix == ".f32") {
            self.s.m.bin(self.cur, Bin::Mul, x, scale)
        } else if let Some(loss) = transmission_loss.filter(|_| col < 3 && suffix == ".f32") {
            // Original dual-source blend is S + T*background. Scale the
            // contribution as a whole: S' = w*S, T' = T+(1-w)*(1-T).
            // This keeps a faint mote from cutting a dark hole in a window.
            let one = self.s.m.f32(1.0_f32.to_bits());
            let absorbed = self.s.m.bin(self.cur, Bin::Sub, one, x);
            let restored = self.s.m.bin(self.cur, Bin::Mul, loss, absorbed);
            self.s.m.bin(self.cur, Bin::Add, x, restored)
        } else { x };
        let mut args = vec![
            self.s.m.i32(id as u32),
            self.s.m.i32(0),
            self.s.m.i8(col),
            x,
        ];
        if mesh {
            args.push(self.mesh_thread());
        }
        let void = self.s.t.void;
        self.s.op(
            self.cur,
            &format!("{name}{suffix}"),
            Attr::NoUnwind,
            void,
            opcode,
            &args,
        );
    }
    self.end_guarded(at, &[]);
    Ok(())
}

/// Mesh: `exp prim` as the lane's primitive. Each corner takes ten
/// bits: a 9-bit vertex index and, above it, its edge flag (bits 9, 19
/// and 29), which only the console's edge-flag rasterisation reads and
/// which is no part of the index. Bit 31 culls it (all indices 0: no
/// area).
pub(super) fn emit_indices(&mut self, e: &Export, guard: Option<V>) -> Result<(), Why> {
    let v = e.values[0].ok_or("a primitive export without its indices")?;
    let x = self.i32_of(v)?;
    let flat = self.mesh_thread();
    let guard = if let Some(mesh) = self.s.mesh {
        let threads = self.s.threads.map(|t| t[0]).unwrap_or(u32::MAX);
        if threads > mesh.max_primitives {
            let p = self.s.m.i32(mesh.max_primitives);
            let in_bounds = self.s.m.cmp(self.cur, pred::IULT, flat, p);
            match guard {
                Some(g) => Some(self.s.m.bin(self.cur, Bin::And, g, in_bounds)),
                None => Some(in_bounds),
            }
        } else {
            guard
        }
    } else {
        guard
    };
    let at = self.begin_guarded(guard);
    let c = self.cur;
    let z = self.s.m.i32(0);
    let mut culled = self.s.m.cmp(c, pred::SLT, x, z);
    // A primitive that names a vertex past the declared count, or one
    // no lane writes (lane n writes vertex n alone), is culled too: the
    // host would read a vertex nothing set, at any position.
    let written = self.s.mesh.map(|m| {
        m.max_vertices
            .min(self.s.threads.map_or(u32::MAX, |t| t[0]))
    });
    let mut indices = [z; 3];
    for (k, slot) in indices.iter_mut().enumerate() {
        let (shift, mask) = (self.s.m.i32(10 * k as u32), self.s.m.i32(0x1FF));
        let i = self.s.m.bin(c, Bin::LShr, x, shift);
        let i = self.s.m.bin(c, Bin::And, i, mask);
        if let Some(n) = written {
            let n = self.s.m.i32(n);
            let past = self.s.m.cmp(c, pred::IUGE, i, n);
            culled = self.s.m.bin(c, Bin::Or, culled, past);
        }
        *slot = i;
    }
    let mut args = vec![flat];
    for i in indices {
        args.push(self.s.m.select(c, culled, z, i));
    }
    let void = self.s.t.void;
    self.s
        .op(c, "emitIndices", Attr::NoUnwind, void, 169, &args);
    self.end_guarded(at, &[]);
    Ok(())
}

/// The per-vertex arbitrary row no mesh output entry names but one
/// (the 2020 compiler's zeroed entry).
pub(super) fn unnamed_row(&self) -> Option<u8> {
    let StageIo::Ms(ms) = &self.x.native.io else {
        return None;
    };
    let named = |r: u32| {
        ms.outputs
            .iter()
            .any(|o| o.param & 0x80 == 0 && o.usage != Usage::Other(0) && u32::from(o.row) == r)
    };
    let free: std::collections::BTreeSet<u32> = self
        .s
        .outputs
        .iter()
        .filter(|o| o.kind == 0)
        .filter_map(|o| o.row)
        .filter(|&r| !named(r))
        .collect();
    match free.into_iter().collect::<Vec<_>>()[..] {
        [r] => u8::try_from(r).ok(),
        _ => None,
    }
}
}
