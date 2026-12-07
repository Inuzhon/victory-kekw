use super::*;

impl<'a> Lower<'a> {
/// LDS (thread-group shared memory) and `ds_swizzle`.
pub(crate) fn ds(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
    let Fields::Ds {
        dst,
        addr,
        data,
        offset0,
        offset1,
        gds,
    } = &inst.fields
    else {
        unreachable!()
    };
    if *gds {
        return Err("GDS");
    }
    let name = inst.name();
    if name == "ds_nop" {
        return Ok(());
    }
    // Lanes past a DispatchX count neither read nor write LDS; a swizzle or
    // permute moves registers only, under its own guard.
    let guard = if name == "ds_swizzle_b32" || name.contains("permute") {
        self.guard(b, i)?
    } else {
        self.effect_guard(b, i)?
    };
    let c = self.cur;
    let offset = u32::from(*offset0) | u32::from(*offset1) << 8;
    let dst_reg = match dst {
        Some(Operand::Vector { reg, .. }) => Some(*reg),
        _ => None,
    };
    if name == "ds_permute_b32" {
        // Each active lane sends `data` to the lane its address plus the
        // offset names in dwords, within its 32-lane half (RDNA2 ISA
        // section 10.4.4: in Wave64 mode the permute executes as two
        // independent 32-lane halves 0..31 and 32..63); 0 where no active
        // lane sends.
        self.cross_lane(false)?;
        let a = self.vgprs(inst, addr.as_ref().ok_or("a permute address")?, 1)?[0];
        let x = self.vgprs(inst, data.first().ok_or("a permute source")?, 1)?[0];
        let me = self.lane_index();
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let (o, two, k31, z) = (k(self, offset), k(self, 2), k(self, 31), k(self, 0));
        let at = self.s.m.bin(c, Bin::Add, a, o);
        let to = self.s.m.bin(c, Bin::LShr, at, two);
        let mut to = self.s.m.bin(c, Bin::And, to, k31);
        let host_wave64 = self.s.wave_size == Some(64);
        if host_wave64 {
            let hi = k(self, !31);
            let base = self.s.m.bin(c, Bin::And, me, hi);
            to = self.s.m.bin(c, Bin::Or, base, to);
        }
        let on = guard.unwrap_or_else(|| self.s.m.bool(true));
        let i32t = self.s.t.i32;
        let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
        let ballot = self
            .s
            .op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[on]);
        let (lo, hi) = (
            self.s.m.extract(c, ballot, 0),
            self.s.m.extract(c, ballot, 1),
        );
        let off = self.s.m.bool(false);
        let mut r = z;
        let lanes = if host_wave64 { 64 } else { 32 };
        for src in 0..lanes {
            let ks = k(self, src);
            let word = if src < 32 { lo } else { hi };
            let bit = k(self, 1u32 << (src & 31));
            let m = self.s.m.bin(c, Bin::And, word, bit);
            let running = self.s.m.cmp(c, pred::NE, m, z);
            let t = self.read_lane(to, ks);
            let v = self.read_lane(x, ks);
            let eq = self.s.m.cmp(c, pred::EQ, t, me);
            let hit = self.s.m.select(c, running, eq, off);
            r = self.s.m.select(c, hit, v, r);
        }
        let reg = dst_reg.ok_or("a permute result")?;
        self.write(inst, Reg::V(reg), r, guard);
        return Ok(());
    }
    if name == "ds_swizzle_b32" {
        // Bit 15 set: each lane of a quad picks a lane of it; else lanes
        // of each group of 32 combine their index with and/or/xor masks.
        let quad = offset & 0x8000 != 0
            || offset & 0x1C == 0x1C && offset & 0x380 == 0 && offset >> 10 & 0x1F < 4;
        // Mesh: host quads are threads 4n..4n+3 of a 1D group, as the
        // console's, so quad-local swizzles read through quad operations.
        let mesh_quad = self.s.mesh.is_some() && quad;
        if !mesh_quad {
            self.cross_lane(quad)?;
        }
        // The source sits in the address field.
        let x = self.vgprs(inst, addr.as_ref().ok_or("a swizzle source")?, 1)?[0];
        let lane = self.lane_index();
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let src = if offset & 0x8000 != 0 {
            let (three, one) = (k(self, 3), k(self, 1));
            let sel = self.s.m.bin(c, Bin::And, lane, three);
            let sh = self.s.m.bin(c, Bin::Shl, sel, one);
            let pattern = k(self, offset & 0xFF);
            let pick = self.s.m.bin(c, Bin::LShr, pattern, sh);
            let pick = self.s.m.bin(c, Bin::And, pick, three);
            let not3 = k(self, !3);
            let base = self.s.m.bin(c, Bin::And, lane, not3);
            self.s.m.bin(c, Bin::Or, base, pick)
        } else {
            let and = k(self, offset & 0x1F | !0x1F);
            let or = k(self, offset >> 5 & 0x1F);
            let xor = k(self, offset >> 10 & 0x1F);
            let t = self.s.m.bin(c, Bin::And, lane, and);
            let t = self.s.m.bin(c, Bin::Or, t, or);
            self.s.m.bin(c, Bin::Xor, t, xor)
        };
        let quad_lanes = self.helpers_read(quad).then(|| {
            if offset & 0x8000 != 0 {
                [0, 1, 2, 3].map(|i| (offset >> (2 * i) & 3) as u8)
            } else {
                [0, 1, 2, 3].map(|i| ((i & offset | offset >> 5 & 3) ^ offset >> 10 & 3) as u8 & 3)
            }
        });
        let src_ok = self.src_lane_active(src, guard, mesh_quad, quad_lanes);
        let mut r = if mesh_quad {
            self.quad_pick(x, src)
        } else if let Some(lanes) = quad_lanes {
            self.quad_read(x, lanes)
        } else {
            let safe_src = match src_ok {
                Some(ok) => self.s.m.select(c, ok, src, lane),
                None => src,
            };
            self.read_lane(x, safe_src)
        };
        if let Some(ok) = src_ok {
            let zero = k(self, 0);
            r = self.s.m.select(c, ok, r, zero);
        }
        let reg = dst_reg.ok_or("a swizzle result")?;
        self.write(inst, Reg::V(reg), r, guard);
        return Ok(());
    }
    if name == "ds_bpermute_b32" {
        // RDNA2 ISA section 10.4.4: gather within the caller's 32-lane half.
        // An inactive source yields zero.
        self.cross_lane(false)?;
        let at = self.vgprs(inst, addr.as_ref().ok_or("a permute address")?, 1)?[0];
        let x = self.vgprs(inst, data.first().ok_or("a permute source")?, 1)?[0];
        let o = self.s.m.i32(offset);
        let at = self.s.m.bin(c, Bin::Add, at, o);
        let two = self.s.m.i32(2);
        let src = self.s.m.bin(c, Bin::LShr, at, two);
        let mask = self.s.m.i32(31);
        let local = self.s.m.bin(c, Bin::And, src, mask);
        let lane = self.lane_index();
        let zero = self.s.m.i32(0);
        let live = guard.unwrap_or_else(|| self.s.m.bool(true));
        let four = self.s.m.named_struct("dx.types.fouri32", vec![self.s.t.i32; 4]);
        let ballot = self.s.op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[live]);
        let low = self.s.m.extract(c, ballot, 0);
        let (source, active) = if self.s.wave_size == Some(64) {
            let half_bit = self.s.m.i32(32);
            let half = self.s.m.bin(c, Bin::And, lane, half_bit);
            let upper = self.s.m.cmp(c, pred::NE, half, zero);
            let high = self.s.m.extract(c, ballot, 1);
            (
                self.s.m.bin(c, Bin::Or, local, half),
                self.s.m.select(c, upper, high, low),
            )
        } else {
            (local, low)
        };
        let one = self.s.m.i32(1);
        let bit = self.s.m.bin(c, Bin::Shl, one, local);
        let selected = self.s.m.bin(c, Bin::And, active, bit);
        let active = self.s.m.cmp(c, pred::NE, selected, zero);
        // WaveReadLaneAt requires an active source even when its result is discarded.
        let source = self.s.m.select(c, active, source, lane);
        let value = self.read_lane(x, source);
        let r = self.s.m.select(c, active, value, zero);
        let reg = dst_reg.ok_or("a permute result")?;
        self.write(inst, Reg::V(reg), r, guard);
        return Ok(());
    }
    if self.s.lds_dwords == 0 {
        return Err("LDS the program does not allocate");
    }
    let a = self.vgprs(inst, addr.as_ref().ok_or("an LDS address")?, 1)?[0];
    // shortcut: LDS addresses are taken as dword-aligned.
    // Outside the program's shared memory the console reads 0 and drops writes; group-shared
    // memory of the host is undefined there (and behind the program's dwords lie ours).
    // So: the dword's place, and whether it is inside (`None`: not asked; the place is then
    // taken as inside, as before 2026-11-27, `VICTORY_LDS_BOUNDS=0`). A place outside is
    // given as the last dword inside: reads of it are replaced by 0, writes left out.
    // Seen in `CS_SortRayTiles` (the cloud pass's sort of its ray tiles, 256 threads a group):
    // a counting sort over 256 bins in LDS, the bin a thread clears and reads addressed by
    // its number in the whole dispatch. Of the 32 groups dispatched only the first has
    // entries of its own to sort; the 31 others clear and read at up to 32 KiB behind their
    // 2.5 KiB.
    // (The squares of clear sky that show in clouds for a second or two after a cut are not
    // this: they were there with and without the bounds, captures cloud3 and cloud4 of
    // 2026-11-27. The list those captures hold, 7,200 dwords, is two lists of 3,600 one
    // behind the other, the tiles with cloud in them and those without; all 3,680 tiles of
    // the frame were in it once each in cloud4.)
    let limit = if lds_bounds() && !(self.s.mesh.is_some() && lds_mesh_free()) {
        CLAMPED.set(CLAMPED.get() + 1);
        CLAMPED_MESH.set(self.s.mesh.is_some());
        self.s.title_lds_dwords
    } else {
        0
    };
    let dword = |l: &mut Self, bytes: u32| -> (V, Option<V>) {
        let c = l.cur;
        let o = l.s.m.i32(bytes);
        let at = l.s.m.bin(c, Bin::Add, a, o);
        let two = l.s.m.i32(2);
        let index = l.s.m.bin(c, Bin::LShr, at, two);
        let lds = l.s.lds();
        if limit == 0 {
            return (l.s.m.element(c, lds, index), None);
        }
        let end = l.s.m.i32(limit);
        let inside = l.s.m.cmp(c, pred::IULT, index, end);
        let last = l.s.m.i32(limit - 1);
        let index = l.s.m.select(c, inside, index, last);
        (l.s.m.element(c, lds, index), Some(inside))
    };
    // (a guard and "inside" together; what a read gives outside)
    let both = |l: &mut Self, guard: Option<V>, inside: Option<V>| -> Option<V> {
        match (guard, inside) {
            (Some(g), Some(i)) => Some(l.s.m.bin(l.cur, Bin::And, g, i)),
            (g, None) => g,
            (None, i) => i,
        }
    };
    let read = |l: &mut Self, x: V, inside: Option<V>| -> V {
        match inside {
            Some(i) => {
                let zero = l.s.m.i32(0);
                l.s.m.select(l.cur, i, x, zero)
            }
            None => x,
        }
    };
    let width = |n: &str| match n.rsplit('_').next() {
        Some("b64") => 2,
        Some("b96") => 3,
        Some("b128") => 4,
        _ => 1,
    };
    // (byte offset, dwords) per element; read2/write2 scale their two
    // offsets by the element size (×64 for st64).
    let pair = |n: &str| -> Vec<(u32, u32)> {
        let w = width(n);
        let scale = 4 * w * if n.contains("st64") { 64 } else { 1 };
        vec![
            (u32::from(*offset0) * scale, w),
            (u32::from(*offset1) * scale, w),
        ]
    };
    // Bytes and halves: the dword holding them, and their bit position
    // in it (naturally aligned, so they never straddle dwords).
    // `_d16` reads fill a register's low half (`_d16_hi` its high half)
    // and keep the other; `_d16_hi` writes take the data's high half.
    let base = name.trim_end_matches("_hi").trim_end_matches("_d16");
    let sub = match base {
        "ds_read_u8" | "ds_read_i8" | "ds_write_b8" => Some(8u32),
        "ds_read_u16" | "ds_read_i16" | "ds_write_b16" => Some(16),
        _ => None,
    };
    let sub = sub.filter(|_| {
        base == name
            || name.ends_with("_d16") && base.starts_with("ds_read")
            || name.ends_with("_d16_hi")
    });
    if let Some(bits) = sub {
        let (p, inside) = dword(self, offset);
        let o = self.s.m.i32(offset);
        let at = self.s.m.bin(c, Bin::Add, a, o);
        let three = self.s.m.i32(3);
        let byte = self.s.m.bin(c, Bin::And, at, three);
        let sh = self.s.m.bin(c, Bin::Shl, byte, three);
        let mask = self.s.m.i32((1u32 << bits) - 1);
        if name.starts_with("ds_read") {
            let reg = dst_reg.ok_or("an LDS read result")?;
            let w = self.s.m.load(c, p);
            let w = read(self, w, inside);
            let x = self.s.m.bin(c, Bin::LShr, w, sh);
            let x = if base.contains("_i") {
                let k = self.s.m.i32(32 - bits);
                let x = self.s.m.bin(c, Bin::Shl, x, k);
                self.s.m.bin(c, Bin::AShr, x, k)
            } else {
                self.s.m.bin(c, Bin::And, x, mask)
            };
            let x = if base == name {
                x
            } else {
                let old = match inst.read(Reg::V(reg)) {
                    Some(v) => self.kept_half(v)?,
                    None => self.s.m.i32(0),
                };
                let half = self.s.m.i32(0xFFFF);
                let x = self.s.m.bin(c, Bin::And, x, half);
                let (x, keep) = if name.ends_with("_hi") {
                    let k16 = self.s.m.i32(16);
                    (self.s.m.bin(c, Bin::Shl, x, k16), half)
                } else {
                    (x, self.s.m.i32(0xFFFF_0000))
                };
                let old = self.s.m.bin(c, Bin::And, old, keep);
                self.s.m.bin(c, Bin::Or, old, x)
            };
            self.write(inst, Reg::V(reg), x, guard);
        } else {
            // Clear, then set: two atomics, so lanes writing other
            // bytes of the dword keep theirs.
            let mut x = self.vgprs(inst, data.first().ok_or("an LDS write")?, 1)?[0];
            if name != base {
                // The data's high half.
                let k16 = self.s.m.i32(16);
                x = self.s.m.bin(c, Bin::LShr, x, k16);
            }
            let x = self.s.m.bin(c, Bin::And, x, mask);
            let x = self.s.m.bin(c, Bin::Shl, x, sh);
            let m = self.s.m.bin(c, Bin::Shl, mask, sh);
            let ones = self.s.m.i32(u32::MAX);
            let keep = self.s.m.bin(c, Bin::Xor, m, ones);
            use super::super::bitcode::Rmw;
            let guard = both(self, guard, inside);
            let at = self.begin_guarded(guard);
            self.s.m.atomic(self.cur, Rmw::And, p, keep);
            self.s.m.atomic(self.cur, Rmw::Or, p, x);
            self.end_guarded(at, &[]);
        }
        return Ok(());
    }
    if let Some(rest) = name.strip_prefix("ds_read") {
        let elements = if rest.starts_with('2') {
            pair(name)
        } else if matches!(rest, "_b32" | "_b64" | "_b96" | "_b128") {
            vec![(offset, width(name))]
        } else {
            return Err("an LDS read of bytes or halves");
        };
        let reg = dst_reg.ok_or("an LDS read result")?;
        let mut n = 0;
        for (off, w) in elements {
            for k in 0..w {
                let (p, inside) = dword(self, off + 4 * k);
                let x = self.s.m.load(self.cur, p);
                let x = read(self, x, inside);
                self.write(inst, Reg::V(reg + n), x, guard);
                n += 1;
            }
        }
        return Ok(());
    }
    if let Some(rest) = name.strip_prefix("ds_write") {
        let elements = if rest.starts_with('2') {
            pair(name)
        } else if matches!(rest, "_b32" | "_b64" | "_b96" | "_b128") {
            vec![(offset, width(name))]
        } else {
            return Err("an LDS write of bytes or halves");
        };
        if let Some((first, constants)) = self.first_thread_init(b, i, addr.as_ref(), data, &elements) {
            // The group's first thread sets shared memory up, whether its lane runs or not.
            let at = self.begin_guarded(Some(first));
            for (bytes, x) in constants {
                let (index, x) = (self.s.m.i32(bytes / 4), self.s.m.i32(x));
                let lds = self.s.lds();
                let ptr = self.s.m.element(self.cur, lds, index);
                self.s.m.store(self.cur, ptr, x);
            }
            self.end_guarded(at, &[]);
            return Ok(());
        }
        let mut stores = Vec::new();
        for (e, (off, w)) in elements.into_iter().enumerate() {
            let vals = self.vgprs(inst, data.get(e).ok_or("an LDS write")?, w as u8)?;
            for (k, x) in vals.into_iter().enumerate() {
                stores.push((off + 4 * k as u32, x));
            }
        }
        let at = self.begin_guarded(guard);
        for (off, x) in stores {
            let (p, inside) = dword(self, off);
            let here = self.begin_guarded(inside);
            self.s.m.store(self.cur, p, x);
            self.end_guarded(here, &[]);
        }
        self.end_guarded(at, &[]);
        return Ok(());
    }
    // Atomics: the old value returns with `_rtn`.
    let op = name
        .strip_prefix("ds_")
        .map(|n| n.replace("_rtn", ""))
        .ok_or("an LDS operation")?;
    use super::super::bitcode::Rmw;
    let rmw = match op.as_str() {
        "add_u32" => Some(Rmw::Add),
        // (a compare-exchange loop below: the card's compiler refuses an atomic
        // subtraction on LDS, and an addition of the negated data too)
        "sub_u32" => None,
        "and_b32" => Some(Rmw::And),
        "or_b32" => Some(Rmw::Or),
        "xor_b32" => Some(Rmw::Xor),
        "min_i32" => Some(Rmw::Min),
        "max_i32" => Some(Rmw::Max),
        "min_u32" => Some(Rmw::UMin),
        "max_u32" => Some(Rmw::UMax),
        "wrxchg_b32" => Some(Rmw::Xchg),
        "cmpst_b32" | "max_f32" | "min_f32" => None,
        _ => return Err("an LDS operation"),
    };
    let v0 = self.vgprs(inst, data.first().ok_or("an LDS atomic")?, 1)?[0];
    let v1 = match data.get(1) {
        Some(d) => Some(self.vgprs(inst, d, 1)?[0]),
        None => None,
    };
    let old_reg = dst_reg.and_then(|r| inst.read(Reg::V(r)).map(|v| (r, v)));
    let outside = match old_reg {
        Some((_, v)) => self.i32_of(v).unwrap_or(self.s.m.i32(0)),
        None => self.s.m.i32(0),
    };
    let (p, inside) = dword(self, offset);
    // (outside the memory nothing is done; a lane that runs gets 0 back, as a read does)
    let outside = match inside {
        Some(i) => {
            let zero = self.s.m.i32(0);
            let missed = match guard {
                Some(g) => self.s.m.select(self.cur, g, zero, outside),
                None => zero,
            };
            self.s.m.select(self.cur, i, outside, missed)
        }
        None => outside,
    };
    let guard = both(self, guard, inside);
    if let Some(max) = match op.as_str() {
        "max_f32" => Some(true),
        "min_f32" => Some(false),
        _ => None,
    } {
        let at = self.begin_guarded(guard);
        let r = self.lds_float_min_max(p, v0, max);
        let r = self.end_guarded(at, &[(r, outside)])[0];
        if let Some(reg) = dst_reg {
            self.write(inst, Reg::V(reg), r, None);
        }
        return Ok(());
    }
    let at = self.begin_guarded(guard);
    let r = match rmw {
        None if op == "sub_u32" => self.lds_sub(p, v0),
        Some(op) => self.s.m.atomic(self.cur, op, p, v0),
        // Compare with data0, store data1.
        None => self
            .s
            .m
            .cmpxchg(self.cur, p, v0, v1.ok_or("an LDS compare")?),
    };
    let r = self.end_guarded(at, &[(r, outside)])[0];
    if let Some(reg) = dst_reg {
        self.write(inst, Reg::V(reg), r, None);
    }
    Ok(())
}
}
