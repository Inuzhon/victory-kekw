use super::*;

/// Allocates a boxed fixed-size array directly on the heap without placing `[T; N]` on the stack.
pub(crate) fn alloc_boxed_array<T: Default, const N: usize>() -> Box<[T; N]> {
    let mut v = Vec::with_capacity(N);
    v.resize_with(N, T::default);
    match v.into_boxed_slice().try_into() {
        Ok(boxed) => boxed,
        Err(_) => unreachable!(),
    }
}

#[inline]
pub(crate) fn pack_quad_table(rank: &[u8; 256]) -> [u16; 256] {
    let mut out = [0u16; 256];
    for i in 0..256 {
        let v = rank[i];
        out[i] = u16::from(v & 0x0f) | (u16::from(v & 0xf0) << 4);
    }
    out
}

#[inline]
pub(crate) fn pack_pair_table(rank: &[u8; 64]) -> [u8; 64] {
    let mut out = [0u8; 64];
    for i in 0..64 {
        let v = rank[i];
        out[i] = (v & 7) | ((v >> 4 & 7) << 3);
    }
    out
}

#[inline]
pub(crate) fn pack_ix2(ix: &[u8]) -> u32 {
    let mut out = 0u32;
    for (p, &v) in ix.iter().take(16).enumerate() {
        out |= u32::from(v & 3) << (2 * p);
    }
    out
}

#[inline]
pub(crate) fn pack_ix3(ix: &[u8]) -> u64 {
    let mut out = 0u64;
    for (p, &v) in ix.iter().take(16).enumerate() {
        out |= u64::from(v & 7) << (3 * p);
    }
    out
}

pub(crate) fn build_ctrl7_meta(ctrl: u16) -> Ctrl7Meta {
    if ctrl == 0 {
        return Ctrl7Meta::default();
    }
    let mode = ctrl & 7;
    let subsets = (ctrl & 0xff) >> 6;
    let part = usize::from((ctrl >> 8) & 63);
    let rot = rotation(ctrl);
    let prec = bc7_precision(ctrl);
    let columns = if prec[3] > 0 { 8 } else { 6 };
    let mut order = [0u8, 1, 2, 3];
    if rot != 0 {
        order.swap(3, rot - 1);
    }
    let anchor_mask = match subsets {
        2 => 1u16 | (1u16 << ANCHOR2[part]),
        3 => 1u16 | (1u16 << ANCHOR3A[part]) | (1u16 << ANCHOR3B[part]),
        _ => 1u16,
    };
    let mut header_bits = 1u16 << mode;
    let mut header_len = (mode + 1) as u8;
    match mode {
        0 => {
            header_bits |= ((part as u16) & 0xf) << header_len;
            header_len += 4;
        }
        1 | 2 | 3 | 7 => {
            header_bits |= ((part as u16) & 0x3f) << header_len;
            header_len += 6;
        }
        4 => {
            header_bits |= ((rot as u16) & 3) << header_len;
            header_len += 2;
            header_bits |= ((ctrl >> 5) & 1) << header_len;
            header_len += 1;
        }
        5 => {
            header_bits |= ((rot as u16) & 3) << header_len;
            header_len += 2;
        }
        _ => {}
    }
    Ctrl7Meta {
        ctrl,
        header_bits,
        anchor_mask,
        header_len,
        mode: mode as u8,
        subsets: subsets as u8,
        columns,
        has_pbits: pbits(mode),
        idx_bits: BC7_INDEX[usize::from(mode)],
        prec,
        order,
    }
}


impl Reader<'_> {
pub(crate) fn bytes<const N: usize>(&mut self) -> [u8; N] {
    let (head, rest) = self.0.split_at(N);
    self.0 = rest;
    head.try_into().unwrap_or([0; N])
}

pub(crate) fn u8(&mut self) -> u8 {
    self.bytes::<1>()[0]
}

pub(crate) fn u16(&mut self) -> u16 {
    u16::from_le_bytes(self.bytes())
}
}


impl Tables {
/// The tables VIctory ships with.
pub fn builtin() -> Result<Tables, Error> {
    Tables::parse(include_bytes!("../bcpack-tables.bin"))
}

/// Reads the table file: 128 x 9 u16 model frequencies (per bucket, the
/// frequency of each of its symbols), the rank tables (BC1 256 B, BC3
/// alpha 64 B and colour 256 B, BC4 64 B, BC5 64 B), 512 u16 BC7 control
/// words, then 255 dictionary entries per format in format order: BC1
/// 6 + 16 B, BC3 8 + 32 B, BC4 2 + 16 B, BC5 4 + 32 B, BC6H (u8 mode,
/// 12 u16, u8 mode, 16 i16), BC7 (u16 control, 24 u16, 2 u8, 2 B,
/// 16 + 15 i16). Little-endian, no padding. Every model must tile 65536.
pub fn parse(bytes: &[u8]) -> Result<Tables, Error> {
    if bytes.len() != TABLES_SIZE {
        return Err(Error("table file has the wrong size"));
    }
    let mut r = Reader(bytes);
    let mut models = alloc_boxed_array::<ModelTable, MODELS>();

    for m in 0..MODELS {
        let mut f = [0u32; BUCKETS];
        for v in &mut f {
            *v = u32::from(r.u16());
        }
        // Model 16 g + shape has g + 2 buckets; bucket b > 0 holds 2^(b-1) symbols.
        let used = m / 16 + 2;
        let mut st = [0u32; BUCKETS + 1];
        let mut rec = [0u64; BUCKETS];
        let mut at = 0u32;
        for b in 0..used {
            if f[b] == 0 {
                return Err(Error("a model has an empty bucket"));
            }
            st[b] = at;
            rec[b] = (1u64 << 32).div_ceil(u64::from(f[b]));
            at += f[b] << b.saturating_sub(1);
        }
        if at != 1 << 16 {
            return Err(Error("a model does not tile 65536"));
        }
        st[used..].fill(1 << 16);

        let mt = &mut models[m];
        // Bucket 0: branchless fold (`eff_start = 1`, `eff_freq = f[0] - 1`, `recip = 0`).
        mt.buckets[0] = BucketEntry {
            recip: 0,
            eff_start: 1,
            eff_freq: (f[0] - 1) as u16,
            last_slot: (st[1] - 1) as u16,
            base_sym: 0,
            _pad: 0,
        };
        for b in 1..used {
            mt.buckets[b] = BucketEntry {
                recip: rec[b],
                eff_start: st[b] as u16,
                eff_freq: f[b] as u16,
                last_slot: (st[b + 1] - 1) as u16,
                base_sym: (1u32 << (b - 1)) as u8,
                _pad: 0,
            };
        }
        for b in used..16 {
            mt.buckets[b].last_slot = u16::MAX;
        }
        for (window, b) in mt.window.iter_mut().enumerate() {
            let first = (window as u32) << 8;
            *b = st[1..].iter().filter(|&&s| s <= first).count() as u8;
        }
    }

    let rank1_quad = pack_quad_table(&r.bytes());
    let rank3a_pair = pack_pair_table(&r.bytes());
    let rank3c_quad = pack_quad_table(&r.bytes());
    let rank4_pair = pack_pair_table(&r.bytes());
    let rank5_pair = pack_pair_table(&r.bytes());

    let mut ctrl7_meta = alloc_boxed_array::<Ctrl7Meta, 512>();
    for meta in ctrl7_meta.iter_mut() {
        *meta = build_ctrl7_meta(r.u16());
    }

    let mut bc1 = Vec::with_capacity(DICTIONARY);
    for _ in 0..DICTIONARY {
        let ep: [u8; 6] = r.bytes();
        let ix: [u8; 16] = r.bytes();
        bc1.push(Bc1Entry {
            ep,
            ix: pack_ix2(&ix),
        });
    }

    let mut bc3 = Vec::with_capacity(DICTIONARY);
    for _ in 0..DICTIONARY {
        let ep: [u8; 8] = r.bytes();
        let ix: [u8; 32] = r.bytes();
        bc3.push(Bc3Entry {
            ep,
            ix_a: pack_ix3(&ix[..16]),
            ix_c: pack_ix2(&ix[16..]),
        });
    }

    let mut bc4 = Vec::with_capacity(DICTIONARY);
    for _ in 0..DICTIONARY {
        let ep: [u8; 2] = r.bytes();
        let ix: [u8; 16] = r.bytes();
        bc4.push(Bc4Entry {
            ep,
            ix: pack_ix3(&ix),
        });
    }

    let mut bc5 = Vec::with_capacity(DICTIONARY);
    for _ in 0..DICTIONARY {
        let ep: [u8; 4] = r.bytes();
        let ix: [u8; 32] = r.bytes();
        bc5.push(Bc5Entry {
            ep,
            ix0: pack_ix3(&ix[..16]),
            ix1: pack_ix3(&ix[16..]),
        });
    }

    let bc6 = (0..DICTIONARY)
        .map(|_| {
            // The endpoint entry's mode byte plays no part in decoding.
            r.u8();
            let mut ep = Bc6Ep::default();
            for v in ep.e.as_flattened_mut() {
                *v = r.u16();
            }
            let mut ix = Bc6Ix {
                mode: r.u8(),
                ..Default::default()
            };
            for v in &mut ix.ix {
                *v = r.u16() as i16;
            }
            (ep, ix)
        })
        .collect();

    let bc7 = (0..DICTIONARY)
        .map(|_| {
            let mut ep = Bc7Ep {
                ctrl: r.u16(),
                ..Default::default()
            };
            for v in ep.rows.as_flattened_mut() {
                *v = r.u16();
            }
            let mut ix = Bc7Ix {
                bits: [r.u8(), r.u8()],
                ..Default::default()
            };
            // Microsoft's decoder takes the word after the widths (the
            // widths again in all entries but the first) as pixel 0's
            // index, so the stored indices land one pixel late and the
            // last spills into set 1, which no entry uses (0 bits).
            for v in ix.ix.as_flattened_mut() {
                *v = r.u16() as i16;
            }
            (ep, ix)
        })
        .collect();

    Ok(Tables {
        models,
        rank1_quad,
        rank3a_pair,
        rank3c_quad,
        rank4_pair,
        rank5_pair,
        ctrl7_meta,
        bc1,
        bc3,
        bc4,
        bc5,
        bc6,
        bc7,
    })
}
}


impl Lane {
pub(crate) const fn new(target: usize) -> Self {
    Self {
        phase: 0,
        model: 0,
        x: 0,
        left: 0,
        remaining: target,
        reset: false,
        long: false,
        zeros: 0,
        latch: NONE,
        out: NONE,
    }
}

/// Branchless rANS symbol decode for `x > LOW`.
#[inline(always)]
pub(crate) fn decode_symbol(model: &ModelTable, x: u32) -> (u8, u32) {
    let slot16 = x as u16;
    let mut b = usize::from(model.window[(slot16 >> 8) as usize]) & 15;
    while model.buckets[b].last_slot < slot16 {
        b = (b + 1) & 15;
    }
    let entry = &model.buckets[b];
    let offset = u32::from(slot16).wrapping_sub(u32::from(entry.eff_start));
    let q = ((u64::from(offset) * entry.recip) >> 32) as u32;
    let sym = (u32::from(entry.base_sym) + q) as u8;
    let f = u32::from(entry.eff_freq);
    (
        sym,
        (x >> 16)
            .wrapping_sub(q)
            .wrapping_mul(f)
            .wrapping_add(offset),
    )
}

#[inline]
pub(crate) fn step_slow(&mut self, width: u8, t: &Tables) -> Result<(), Error> {
    if self.phase < 3 {
        if self.latch < 0 {
            return Ok(());
        }
        let b = self.latch as u8;
        self.latch = NONE;
        match self.phase {
            0 => {
                let group = width
                    .checked_sub(b >> 6)
                    .filter(|&g| g < 8)
                    .ok_or(Error("invalid lane alphabet"))?;
                self.model = group * 16 + (b & 15);
                self.reset = b & 0x10 != 0;
                self.long = b & 0x20 != 0;
                self.zeros = 0;
                self.left = 0;
                self.phase = 1;
            }
            1 if self.long => {
                self.left = b.into();
                self.phase = 2;
            }
            1 => {
                self.left = u32::from(b) + 1;
                self.phase = 3;
            }
            _ => {
                self.left = (u32::from(b) << 8 | self.left) + 257;
                self.phase = 3;
            }
        }
        return Ok(());
    }
    if self.phase == 5 {
        return Ok(());
    }
    if self.phase == 3
        && self.x < LOW
        && self.left > 0
        && self.latch >= 0
    {
        self.x = self.x << 8 | self.latch as u32;
        self.latch = NONE;
        self.left -= 1;
    }
    // A flushed fragment can omit up to two terminal zero bytes.
    // These restore the state without consuming the next lane's input.
    if self.reset && self.left == 0 {
        while self.x != 0 && self.x < LOW && self.zeros < 2 {
            self.x <<= 8;
            self.zeros += 1;
        }
    }
    let before = self.x;
    if before > LOW && self.remaining > 0 {
        if before as u16 == 0 {
            return Err(Error("unused rANS slot"));
        }
        let (sym, next) = Self::decode_symbol(&t.models[usize::from(self.model)], before);
        self.x = next;
        self.out = i16::from(sym);
        self.remaining -= 1;
    }
    if self.phase == 3 && self.left == 0 {
        if self.remaining == 0 {
            self.phase = 5;
        } else if before == LOW {
            self.phase = 0;
            self.zeros = 0;
            if self.reset {
                self.x = 0;
            }
        } else {
            self.phase = 4;
        }
    } else if self.phase == 4 && before <= LOW {
        if self.remaining == 0 {
            self.phase = 5;
        } else {
            if self.reset && before != LOW {
                return Err(Error("invalid flushed fragment"));
            }
            self.phase = 0;
            self.zeros = 0;
            if self.reset {
                self.x = 0;
            }
        }
    }
    Ok(())
}
}


impl Bits {
#[inline(always)]
pub(crate) fn put(&mut self, value: u64, n: u32) {
    if n > 0 {
        let masked = value & ((1u64 << n) - 1);
        self.put_unmasked(masked, n);
    }
}

/// Writes `value` assuming all bits at and above `n` are already zero (`n < 64`).
#[inline(always)]
pub(crate) fn put_unmasked(&mut self, value: u64, n: u32) {
    let at = self.at;
    if at < 64 {
        self.lo |= value << at;
        self.hi |= (value >> 1) >> (63 - at);
    } else if at < 128 {
        self.hi |= value << (at - 64);
    }
    self.at = at + n;
}

#[inline(always)]
pub(crate) fn write_to(&self, out: &mut [u8]) {
    out[..8].copy_from_slice(&self.lo.to_le_bytes());
    out[8..16].copy_from_slice(&self.hi.to_le_bytes());
}

#[cfg(test)]
pub(crate) fn to_le_bytes(&self) -> [u8; 16] {
    let mut out = [0u8; 16];
    self.write_to(&mut out);
    out
}
}
