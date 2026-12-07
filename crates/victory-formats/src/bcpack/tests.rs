use super::*;

// Scalar test oracle: independent division-based rANS and full-request
// records, compared with the packed strip decoder and independent goldens.
mod ref_oracle {
    use super::*;

    #[derive(Clone, Copy, Default)]
    pub(super) struct Plain {
        pub(super) ep: [u8; 8],
        pub(super) ix: [u8; 32],
    }

    pub(super) struct RefTables {
        pub(super) freq: [[u32; BUCKETS]; MODELS],
        pub(super) start: [[u32; BUCKETS + 1]; MODELS],
        pub(super) bucket: Box<[[u8; 256]; MODELS]>,
        pub(super) rank1: [u8; 256],
        pub(super) rank3a: [u8; 64],
        pub(super) rank3c: [u8; 256],
        pub(super) rank4: [u8; 64],
        pub(super) rank5: [u8; 64],
        pub(super) ctrl7: [u16; 512],
        pub(super) bc1: Vec<Plain>,
        pub(super) bc3: Vec<Plain>,
        pub(super) bc4: Vec<Plain>,
        pub(super) bc5: Vec<Plain>,
        pub(super) bc6: Vec<(Bc6Ep, Bc6Ix)>,
        pub(super) bc7: Vec<(Bc7Ep, Bc7Ix)>,
    }

    fn plain_dict(r: &mut Reader<'_>, ep_len: usize, ix_len: usize) -> Vec<Plain> {
        (0..DICTIONARY)
            .map(|_| {
                let mut p = Plain::default();
                let (ep, rest) = r.0.split_at(ep_len);
                let (ix, rest) = rest.split_at(ix_len);
                r.0 = rest;
                p.ep[..ep_len].copy_from_slice(ep);
                p.ix[..ix_len].copy_from_slice(ix);
                p
            })
            .collect()
    }

    impl RefTables {
        pub(super) fn builtin() -> Result<RefTables, Error> {
            RefTables::parse(include_bytes!("../bcpack-tables.bin"))
        }

        pub(super) fn parse(bytes: &[u8]) -> Result<RefTables, Error> {
            if bytes.len() != TABLES_SIZE {
                return Err(Error("table file has the wrong size"));
            }
            let mut r = Reader(bytes);
            let mut freq = [[0u32; BUCKETS]; MODELS];
            let mut start = [[0u32; BUCKETS + 1]; MODELS];
            let mut bucket: Box<[[u8; 256]; MODELS]> = vec![[0u8; 256]; MODELS]
                .into_boxed_slice()
                .try_into()
                .unwrap();
            for m in 0..MODELS {
                for f in &mut freq[m] {
                    *f = u32::from(r.u16());
                }
                let used = m / 16 + 2;
                let mut at = 0u32;
                for b in 0..used {
                    if freq[m][b] == 0 {
                        return Err(Error("a model has an empty bucket"));
                    }
                    start[m][b] = at;
                    at += freq[m][b] << b.saturating_sub(1);
                }
                if at != 1 << 16 {
                    return Err(Error("a model does not tile 65536"));
                }
                start[m][used..].fill(1 << 16);
                for (window, b) in bucket[m].iter_mut().enumerate() {
                    let first = (window as u32) << 8;
                    *b = start[m][1..].iter().filter(|&&s| s <= first).count() as u8;
                }
            }
            let rank1 = r.bytes();
            let rank3a = r.bytes();
            let rank3c = r.bytes();
            let rank4 = r.bytes();
            let rank5 = r.bytes();
            let mut ctrl7 = [0u16; 512];
            for c in &mut ctrl7 {
                *c = r.u16();
            }
            let bc1 = plain_dict(&mut r, 6, 16);
            let bc3 = plain_dict(&mut r, 8, 32);
            let bc4 = plain_dict(&mut r, 2, 16);
            let bc5 = plain_dict(&mut r, 4, 32);
            let bc6 = (0..DICTIONARY)
                .map(|_| {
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
            Ok(RefTables {
                freq,
                start,
                bucket,
                rank1,
                rank3a,
                rank3c,
                rank4,
                rank5,
                ctrl7,
                bc1,
                bc3,
                bc4,
                bc5,
                bc6,
                bc7,
            })
        }
    }

    #[derive(Clone, Copy, Default)]
    struct RefLane {
        phase: u8, // 0/1/2 header, 3 payload, 4 drain, 5 finished
        model: u8,
        x: u32,
        left: u32,
        remaining: usize,
        written: usize,
        reset: bool,
        long: bool,
        zeros: u8,
        latch: Option<u8>,
        out: Option<u8>,
        final_state: u32,
    }

    impl RefLane {
        fn step(&mut self, t: &RefTables, width: u8) -> Result<(), Error> {
            if self.phase < 3 {
                let Some(b) = self.latch.take() else {
                    return Ok(());
                };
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
                && let Some(b) = self.latch.take()
            {
                self.x = self.x << 8 | u32::from(b);
                self.left -= 1;
            }
            if self.reset && self.left == 0 {
                while self.x != 0 && self.x < LOW && self.zeros < 2 {
                    self.x <<= 8;
                    self.zeros += 1;
                }
            }
            let before = self.x;
            if before > LOW && self.remaining > 0 {
                let model = usize::from(self.model);
                let slot = before & 0xffff;
                if slot == 0 {
                    return Err(Error("unused rANS slot"));
                }
                let b = bucket_of(t, self.model, slot);
                let (sym, freq, rem) = if b == 0 {
                    (0, t.freq[model][0] - 1, slot - 1)
                } else {
                    let offset = slot - t.start[model][b];
                    let q = offset / t.freq[model][b];
                    (
                        (1u32 << (b - 1)) + q,
                        t.freq[model][b],
                        offset - q * t.freq[model][b],
                    )
                };
                if sym >= 1u32 << (u32::from(self.model / 16) + 1) {
                    return Err(Error("symbol outside lane alphabet"));
                }
                self.x = (before >> 16).wrapping_mul(freq).wrapping_add(rem);
                self.out = Some(sym as u8);
                self.remaining -= 1;
            }
            if self.phase == 3 && self.left == 0 {
                if self.remaining == 0 {
                    self.phase = 5;
                    self.final_state = self.x;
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
                    self.final_state = self.x;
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

    pub(super) fn bucket_of(t: &RefTables, model: u8, slot: u32) -> usize {
        let start = &t.start[usize::from(model)];
        let mut b = usize::from(t.bucket[usize::from(model)][(slot >> 8) as usize]);
        while start[b + 1] <= slot {
            b += 1;
        }
        b
    }

    pub(super) fn lanes(
        t: &RefTables,
        widths: &[u8],
        per: usize,
        blocks: usize,
        mut fetch: impl FnMut(usize) -> Option<u8>,
        records: &mut [u8],
    ) -> Result<(), Error> {
        let target = blocks
            .checked_mul(per)
            .ok_or(Error("symbol count overflow"))?;
        if target == 0
            || widths.is_empty()
            || widths.len() > 16
            || records.len()
                != target
                    .checked_mul(widths.len())
                    .ok_or(Error("symbol count overflow"))?
        {
            return Err(Error("invalid lane dimensions"));
        }
        let mut state = [RefLane::default(); 16];
        let state = &mut state[..widths.len()];
        for lane in state.iter_mut() {
            lane.remaining = target;
        }
        let mut slots = 0u32;
        let mut exhausted = 0u32;
        let mut idle = 0;
        loop {
            let mut taken = 0;
            let mut stalled = 0u32;
            let mut progress = false;
            for (j, lane) in state.iter_mut().enumerate() {
                let bit = 1u32 << j;
                let blocked = lane.out.is_some() && slots & bit != 0;
                let need = lane.latch.is_none() && (lane.phase < 3 || lane.phase == 3 && lane.left > 0);
                let byte = if need && !blocked && taken < ROUND_BYTES && exhausted & bit == 0 {
                    let b = fetch(j);
                    if b.is_none() {
                        exhausted |= bit;
                    }
                    b
                } else {
                    None
                };
                if blocked || need && byte.is_none() {
                    stalled |= bit;
                    continue;
                }
                if let Some(b) = byte {
                    lane.latch = Some(b);
                    taken += 1;
                    progress = true;
                }
                if let Some(sym) = lane.out.take() {
                    let pos = lane.written;
                    records[(pos / per) * widths.len() * per + j * per + pos % per] = sym;
                    lane.written += 1;
                    slots |= bit;
                    progress = true;
                }
            }
            let mut active = 0u32;
            let mut finished = true;
            for (j, (lane, &width)) in state.iter_mut().zip(widths).enumerate() {
                if stalled & (1 << j) == 0 {
                    let phase = lane.phase;
                    lane.step(t, width)?;
                    progress |= phase != lane.phase;
                }
                if !(lane.phase == 5 && lane.out.is_none() && slots & (1 << j) == 0) {
                    active |= 1 << j;
                }
                finished &= lane.phase == 5 && lane.out.is_none();
            }
            if slots != 0 && slots & active == active {
                slots = 0;
            }
            if finished {
                if state.iter().any(|lane| {
                    !matches!(lane.final_state, LOW | 0x10000 | 0x100) || lane.written != target
                }) {
                    return Err(Error("invalid lane terminal state"));
                }
                return Ok(());
            }
            idle = if progress { 0 } else { idle + 1 };
            if idle > 64 {
                return Err(Error("the stream ends early or is corrupt"));
            }
        }
    }



    fn interleave_ref(a: u8, b: u8) -> u8 {
        let spread = |v: u8| (0..4).fold(0, |acc, k| acc | (v >> k & 1) << (2 * k));
        spread(a) | spread(b) << 1
    }

    fn references(s: &[u8], paired: bool) -> (usize, usize) {
        let (d, ix) = if paired {
            (interleave_ref(s[0], s[1]), interleave_ref(s[2], s[3]))
        } else {
            (s[0], s[1])
        };
        let delta = (d >> 1) ^ (d & 1).wrapping_neg();
        (usize::from(ix.wrapping_add(delta)), usize::from(ix))
    }

    fn pick_ref<'a, T>(
        i: usize,
        r: usize,
        history: &'a [T],
        dictionary: &'a [T],
        zero: &'a T,
    ) -> &'a T {
        match r {
            0 => zero,
            r if r <= i => &history[(i - r) % HISTORY],
            r => &dictionary[r - i - 1],
        }
    }

    fn zz(v: u8, bits: u32) -> u8 {
        let mask = ((1u32 << bits) - 1) as u8;
        ((v >> 1) ^ if v & 1 != 0 { mask } else { 0 }) & mask
    }

    struct Widths {
        ep: [u8; 8],
        ix: [u8; 32],
        paired: bool,
    }

    const fn widths(ep: [u8; 8], ix3: usize, ix2: usize, paired: bool) -> Widths {
        let mut ix = [0; 32];
        let mut k = 0;
        while k < ix3 + ix2 {
            ix[k] = if k < ix3 { 3 } else { 2 };
            k += 1;
        }
        Widths { ep, ix, paired }
    }

    const BC1: Widths = widths([5, 6, 5, 5, 6, 5, 0, 0], 0, 16, false);
    const BC3: Widths = widths([5, 6, 5, 5, 6, 5, 8, 8], 16, 16, true);
    const BC4: Widths = widths([8, 8, 0, 0, 0, 0, 0, 0], 16, 0, false);
    const BC5: Widths = widths([8, 8, 8, 8, 0, 0, 0, 0], 32, 0, true);

    const BC1_CODE: [u32; 4] = [0, 2, 3, 1];
    pub(super) const BC4_CODE: [u64; 8] = [0, 2, 3, 4, 5, 6, 7, 1];

    fn plain<'a>(
        records: impl Iterator<Item = &'a [u8]>,
        out: impl Iterator<Item = &'a mut [u8]>,
        dictionary: &[Plain],
        w: &Widths,
        residual: impl Fn(&[u8]) -> Plain,
        pack: fn(&Plain, &mut [u8]),
    ) -> Result<(), Error> {
        let mut history = vec![Plain::default(); HISTORY];
        let zero = Plain::default();
        for (i, (s, block)) in records.zip(out).enumerate() {
            let (ep_ref, ix_ref) = references(s, w.paired);
            let ep_ref = &pick_ref(i, ep_ref, &history, dictionary, &zero).ep;
            let ix_ref = &pick_ref(i, ix_ref, &history, dictionary, &zero).ix;
            let mut v = residual(s);
            for ((v, r), bits) in v.ep.iter_mut().zip(ep_ref).zip(w.ep) {
                *v = v.wrapping_add(*r) & ((1u16 << bits) - 1) as u8;
            }
            for ((v, r), bits) in v.ix.iter_mut().zip(ix_ref).zip(w.ix) {
                *v = v.wrapping_add(*r) & ((1u8 << bits) - 1);
            }
            history[i % HISTORY] = v;
            pack(&v, block);
        }
        Ok(())
    }

    fn quads(rank: &[u8; 256], s: &[u8], ix: &mut [u8]) {
        for (q, &sym) in s.iter().enumerate() {
            let v = rank[usize::from(sym)];
            let base = (q >> 1) * 8 + (q & 1) * 2;
            for (k, p) in [0, 1, 4, 5].into_iter().enumerate() {
                ix[base + p] = v >> (2 * k) & 3;
            }
        }
    }

    fn pairs(rank: &[u8; 64], s: &[u8], ix: &mut [u8]) {
        for (k, &sym) in s.iter().enumerate() {
            let v = rank[usize::from(sym & 63)];
            ix[2 * k] = v & 7;
            ix[2 * k + 1] = v >> 4 & 7;
        }
    }

    fn bc1_residual(t: &RefTables, s: &[u8]) -> Plain {
        let mut v = Plain::default();
        for (k, bits) in [5, 6, 5, 5, 6, 5].into_iter().enumerate() {
            v.ep[k] = zz(s[2 + k], bits);
        }
        quads(&t.rank1, &s[8..12], &mut v.ix);
        v
    }

    fn bc3_residual(t: &RefTables, s: &[u8]) -> Plain {
        let mut v = Plain {
            ep: [
                zz(s[14], 5),
                zz(s[16], 6),
                zz(s[18], 5),
                zz(s[15], 5),
                zz(s[17], 6),
                zz(s[19], 5),
                zz(s[4], 8),
                zz(s[5], 8),
            ],
            ..Default::default()
        };
        pairs(&t.rank3a, &s[6..14], &mut v.ix[..16]);
        quads(&t.rank3c, &s[20..24], &mut v.ix[16..]);
        v
    }

    fn bc4_residual(t: &RefTables, s: &[u8]) -> Plain {
        let mut v = Plain::default();
        v.ep[..2].copy_from_slice(&[zz(s[2], 8), zz(s[3], 8)]);
        pairs(&t.rank4, &s[4..12], &mut v.ix[..16]);
        v
    }

    fn bc5_residual(t: &RefTables, s: &[u8]) -> Plain {
        let mut v = Plain::default();
        for k in 0..4 {
            v.ep[k] = zz(s[4 + k], 8);
        }
        pairs(&t.rank5, &s[8..24], &mut v.ix);
        v
    }

    fn bc1_color(ep: &[u8], ix: &[u8], out: &mut [u8]) {
        let c0 = u16::from(ep[0]) << 11 | u16::from(ep[1]) << 5 | u16::from(ep[2]);
        let c1 = u16::from(ep[3]) << 11 | u16::from(ep[4]) << 5 | u16::from(ep[5]);
        let bits = (0..16).fold(0, |acc, p| {
            acc | BC1_CODE[usize::from(ix[p] & 3)] << (2 * p)
        });
        out[..2].copy_from_slice(&c0.to_le_bytes());
        out[2..4].copy_from_slice(&c1.to_le_bytes());
        out[4..8].copy_from_slice(&bits.to_le_bytes());
    }

    fn bc4_alpha(e0: u8, e1: u8, ix: &[u8], out: &mut [u8]) {
        let bits = (0..16).fold(0u64, |acc, p| {
            acc | BC4_CODE[usize::from(ix[p] & 7)] << (16 + 3 * p)
        });
        let v = u64::from(e0 ^ 0x80) | u64::from(e1 ^ 0x80) << 8 | bits;
        out[..8].copy_from_slice(&v.to_le_bytes());
    }

    fn bc1_pack(v: &Plain, out: &mut [u8]) {
        bc1_color(&v.ep, &v.ix, out);
    }

    fn bc3_pack(v: &Plain, out: &mut [u8]) {
        bc4_alpha(v.ep[6], v.ep[7], &v.ix[..16], &mut out[..8]);
        bc1_color(&v.ep, &v.ix[16..], &mut out[8..]);
    }

    fn bc4_pack(v: &Plain, out: &mut [u8]) {
        bc4_alpha(v.ep[0], v.ep[1], &v.ix, out);
    }

    fn bc5_pack(v: &Plain, out: &mut [u8]) {
        bc4_alpha(v.ep[0], v.ep[1], &v.ix[..16], &mut out[..8]);
        bc4_alpha(v.ep[2], v.ep[3], &v.ix[16..], &mut out[8..]);
    }

    fn nibbles(b: u8, odd_first: bool) -> [i16; 2] {
        let half = |v: u8| (0..4).fold(0u8, |acc, k| acc | (v >> (2 * k) & 1) << k);
        let z = |u: u8| i16::from(u >> 1) ^ -i16::from(u & 1);
        let (even, odd) = (z(half(b)), z(half(b >> 1)));
        if odd_first { [odd, even] } else { [even, odd] }
    }

    fn add_index(cur: i16, bits: u8, refv: i16, ref_bits: u8) -> i16 {
        let up = |v: i16, b: u8| {
            if b == 0 || b > 16 {
                0
            } else {
                (v as u16) << (16 - b)
            }
        };
        let sum = up(cur, bits).wrapping_add(up(refv, ref_bits)) as i16;
        if bits == 0 { 0 } else { sum >> (16 - bits) }
    }

    #[derive(Default)]
    struct RefBits {
        v: u128,
        at: u32,
    }

    impl RefBits {
        fn put(&mut self, value: u64, n: u32) {
            if n > 0 && self.at < 128 {
                self.v |= (u128::from(value) & ((1u128 << n) - 1)) << self.at;
            }
            self.at += n;
        }
    }

    fn bc7<'a>(
        records: impl Iterator<Item = &'a [u8]>,
        out: impl Iterator<Item = &'a mut [u8]>,
        t: &RefTables,
    ) -> Result<(), Error> {
        let mut history = vec![(Bc7Ep::default(), Bc7Ix::default()); HISTORY];
        let zero = (Bc7Ep::default(), Bc7Ix::default());
        for (i, (s, block)) in records.zip(out).enumerate() {
            let (ep_ref, ix_ref) = references(s, true);
            let ctrl = t.ctrl7[usize::from(s[31] & 15) << 5 | usize::from(s[30] & 31)];
            if ctrl == 0 {
                return Err(Error("unused BC7 control code"));
            }
            let mode = usize::from(ctrl & 7);
            let subsets = usize::from((ctrl & 0xff) >> 6);
            let prec = bc7_precision(ctrl);
            let three = subsets == 3;
            let or0 = |v: u8| if three { 0 } else { v };
            let if3 = |v: u8| if three { v } else { 0 };
            let stored = [
                [s[4], s[5], s[6], s[7], s[8], s[9], or0(s[10]), or0(s[11])],
                [
                    s[12],
                    s[13],
                    s[14],
                    s[15],
                    s[16],
                    s[17],
                    or0(s[18]),
                    or0(s[19]),
                ],
                [
                    s[20],
                    s[21],
                    if3(s[10]),
                    if3(s[11]),
                    if3(s[18]),
                    if3(s[19]),
                    0,
                    0,
                ],
            ];
            let r = &pick_ref(i, ep_ref, &history, &t.bc7, &zero).0;
            let mut ep = Bc7Ep {
                ctrl,
                ..Default::default()
            };
            let common = subsets.min(usize::from((r.ctrl & 0xff) >> 6));
            let columns = if prec[3] > 0 { 8 } else { 6 };
            for c in 0..columns {
                let p = prec[c / 2];
                if p == 0 {
                    continue;
                }
                let mask = 0xffffu16 << (16 - p);
                for (row, st) in stored.iter().enumerate().take(subsets) {
                    let v = st[c];
                    let residual =
                        (u16::from(v >> 1) ^ (v & 1).wrapping_neg() as i8 as u16) << (16 - p);
                    let base = r.rows[if row < common { row } else { 0 }][c] & mask;
                    ep.rows[row][c] = base.wrapping_add(residual);
                }
            }
            let bits = BC7_INDEX[mode];
            let rx = &pick_ref(i, ix_ref, &history, &t.bc7, &zero).1;
            let mut ix = Bc7Ix {
                bits,
                ..Default::default()
            };
            for (set, offsets) in [[22, 24, 26, 28], [12, 14, 16, 20]].into_iter().enumerate() {
                if bits[set] == 0 {
                    continue;
                }
                for (k, o) in offsets.into_iter().enumerate() {
                    for (b, &byte) in s[o..o + 2].iter().enumerate() {
                        let pair = nibbles(byte, k < 3);
                        for (h, &v) in pair.iter().enumerate() {
                            let p = 4 * k + 2 * b + h;
                            ix.ix[set][p] =
                                add_index(v, bits[set], rx.ix[set][p], rx.bits[set]);
                        }
                    }
                }
            }
            history[i % HISTORY] = (ep, ix);
            bc7_pack(&ep, &ix, prec, block);
        }
        Ok(())
    }

    fn bc7_pack(ep: &Bc7Ep, ix: &Bc7Ix, prec: [u8; 4], out: &mut [u8]) {
        let ctrl = ep.ctrl;
        let mode = ctrl & 7;
        let subsets = usize::from((ctrl & 0xff) >> 6);
        let part = usize::from(ctrl >> 8 & 63);
        let rot = rotation(ctrl);
        let mut w = RefBits::default();
        w.put(1 << mode, u32::from(mode) + 1);
        match mode {
            0 => w.put(part as u64, 4),
            1 | 2 | 3 | 7 => w.put(part as u64, 6),
            4 => {
                w.put(rot as u64, 2);
                w.put(u64::from(ctrl >> 5 & 1), 1);
            }
            5 => w.put(rot as u64, 2),
            _ => {}
        }
        let ends = 2 * subsets;
        let field = |row: usize, col: usize, p: u8| u64::from(ep.rows[row][col] >> (16 - p));
        let mut order = [0, 1, 2, 3];
        if rot != 0 {
            order.swap(3, rot - 1);
        }
        for ch in order {
            let p = prec[ch];
            if p == 0 {
                continue;
            }
            let drop = u32::from(ch == 0 && pbits(mode));
            for e in 0..ends {
                w.put(field(e / 2, 2 * ch + e % 2, p) >> drop, u32::from(p) - drop);
            }
        }
        match mode {
            1 => (0..subsets).for_each(|row| w.put(field(row, 0, prec[0]) & 1, 1)),
            m if pbits(m) => (0..ends).for_each(|e| w.put(field(e / 2, e % 2, prec[0]) & 1, 1)),
            _ => {}
        }
        let anchors: &[u8] = match subsets {
            2 => &[0, ANCHOR2[part]],
            3 => &[0, ANCHOR3A[part], ANCHOR3B[part]],
            _ => &[0],
        };
        let mut indices = |set: usize| {
            let bits = ix.bits[set];
            for (p, &v) in ix.ix[set].iter().enumerate() {
                let n = u32::from(bits) - u32::from(anchors.contains(&(p as u8)));
                w.put(u64::from(v as u16), n);
            }
        };
        match mode {
            4 => {
                indices(1);
                indices(0);
            }
            5 => {
                indices(0);
                indices(1);
            }
            _ => indices(0),
        }
        out.copy_from_slice(&w.v.to_le_bytes());
    }

    fn bc6<'a>(
        records: impl Iterator<Item = &'a [u8]>,
        out: impl Iterator<Item = &'a mut [u8]>,
        dictionary: &[(Bc6Ep, Bc6Ix)],
    ) -> Result<(), Error> {
        let mut history = vec![(Bc6Ep::default(), Bc6Ix::default()); HISTORY];
        let zero = (
            Bc6Ep::default(),
            Bc6Ix {
                mode: 11,
                ..Default::default()
            },
        );
        let z = |v: u16| (v >> 1) ^ (v & 1).wrapping_neg();
        let wide_ref = |a: u8, b: u8| {
            (0..8).fold(0u16, |acc, k| {
                acc | u16::from(a >> k & 1) << (2 * k) | u16::from(b >> k & 1) << (2 * k + 1)
            })
        };
        for (i, (s, block)) in records.zip(out).enumerate() {
            let (ep_ref, ix_ref) = references(s, true);
            let mode = s[30].wrapping_add(1);
            if !(1..=14).contains(&mode) {
                return Err(Error("BC6H mode out of range"));
            }
            let two = mode < 11;
            let shift = BC6_BITS[usize::from(mode)].map(|b| 16 - u32::from(b));
            let e0 = [
                wide_ref(s[4], s[5]),
                wide_ref(s[6], s[7]),
                wide_ref(s[8], s[9]),
            ]
            .map(z);
            let e1 = [
                wide_ref(s[10], s[11]),
                wide_ref(s[12], s[13]),
                wide_ref(s[14], s[15]),
            ]
            .map(z);
            let (e2, e3) = if two {
                (
                    [s[16], s[18], s[20]].map(|v| z(v.into())),
                    [s[17], s[19], s[21]].map(|v| z(v.into())),
                )
            } else {
                (e0, e1)
            };
            let r = &pick_ref(i, ep_ref, &history, dictionary, &zero).0;
            let mut ep = Bc6Ep::default();
            let mask = |sh: u32| 0xffffu16 << sh;
            for ((e, &r), res) in ep.e[0].iter_mut().zip(&r.e[0]).zip(e0) {
                *e = r.wrapping_add(res << shift[0]) & mask(shift[0]);
            }
            for (k, res) in [e1, e2, e3]
                .iter()
                .enumerate()
                .take(if two { 3 } else { 1 })
            {
                for c in 0..3 {
                    ep.e[k + 1][c] =
                        r.e[k + 1][c].wrapping_add(res[c] << shift[1 + c]) & mask(shift[1 + c]);
                }
            }
            if !two {
                for c in 0..3 {
                    ep.e[2][c] = (ep.e[0][c] >> shift[0]) << shift[1];
                }
                ep.e[3] = ep.e[1];
            }
            let rx = &pick_ref(i, ix_ref, &history, dictionary, &zero).1;
            let bits = bc6_index_bits(mode);
            let mut ix = Bc6Ix {
                mode,
                ..Default::default()
            };
            for k in 0..8 {
                for (h, v) in nibbles(s[22 + k], k < 6).into_iter().enumerate() {
                    let p = 2 * k + h;
                    ix.ix[p] = add_index(v, bits, rx.ix[p], bc6_index_bits(rx.mode));
                }
            }
            history[i % HISTORY] = (ep, ix);
            let field = |k: usize, c: usize| {
                let sh = if k == 0 { shift[0] } else { shift[1 + c] };
                u64::from((ep.e[k][c] ^ 0x8000) >> sh)
            };
            let mut w = RefBits::default();
            let (code, n) = BC6_CODE[usize::from(mode)];
            w.put(code, n);
            let part = s[31] & 31;
            for run in BC6_LAYOUT[usize::from(mode)] {
                if run.ch == 3 {
                    w.put(part.into(), 5);
                } else {
                    w.put(
                        field(run.ep.into(), run.ch.into()) >> run.first,
                        run.len.into(),
                    );
                }
            }
            let anchor = if two { ANCHOR2[usize::from(part)] } else { 0 };
            for (p, &v) in ix.ix.iter().enumerate() {
                let short = p == 0 || p == usize::from(anchor);
                let v = (v as u16).wrapping_add(1 << (bits - 1));
                w.put(v.into(), u32::from(bits) - u32::from(short));
            }
            block.copy_from_slice(&w.v.to_le_bytes());
        }
        Ok(())
    }

    pub(super) fn decode(
        bc: u8,
        src: &[u8],
        dst: &mut [u8],
        tables: &RefTables,
    ) -> Result<(), Error> {
        let block = match bc {
            1 | 4 => 8,
            3 | 5 | 6 | 7 => 16,
            _ => return Err(Error("unsupported BC format")),
        };
        if dst.is_empty() || !dst.len().is_multiple_of(block) {
            return Err(Error("destination is not a whole number of blocks"));
        }
        let blocks = dst.len() / block;
        let (widths, per): (&[u8], usize) = match bc {
            1 => (&BC1_WIDTHS, 1),
            3 => (&BC3_WIDTHS, 2),
            4 => (&BC4_WIDTHS, 1),
            5 => (&BC5_WIDTHS, 2),
            6 => (&BC6_WIDTHS, 2),
            _ => (&BC7_WIDTHS, 2),
        };
        let stride = widths.len() * per;
        let mut records = vec![0u8; blocks * stride];
        let mut next = src.iter().copied();
        lanes(tables, widths, per, blocks, |_| next.next(), &mut records)?;
        if next.any(|b| b != 0) {
            return Err(Error("nonzero data after the stream"));
        }
        let records = records.chunks_exact(stride);
        let out = dst.chunks_exact_mut(block);
        let t = tables;
        match bc {
            1 => plain(records, out, &t.bc1, &BC1, |s| bc1_residual(t, s), bc1_pack),
            3 => plain(records, out, &t.bc3, &BC3, |s| bc3_residual(t, s), bc3_pack),
            4 => plain(records, out, &t.bc4, &BC4, |s| bc4_residual(t, s), bc4_pack),
            5 => plain(records, out, &t.bc5, &BC5, |s| bc5_residual(t, s), bc5_pack),
            6 => bc6(records, out, &t.bc6),
            _ => bc7(records, out, t),
        }
    }
}

#[test]
fn the_shipped_tables_parse() {
    assert!(Tables::builtin().is_ok());
}

/// Tables we made: uniform models, identity ranks, a BC7 code per mode,
/// empty dictionaries.
fn tables() -> Vec<u8> {
    let mut t = Vec::new();
    for m in 0..MODELS {
        let g = m / 16;
        for b in 0..BUCKETS {
            let f: u16 = if b < g + 2 { 1 << (15 - g) } else { 0 };
            t.extend_from_slice(&f.to_le_bytes());
        }
    }
    t.extend((0..=255u8).map(|v| v & 0x77)); // rank1 (unused by the tests beyond 2-bit fields)
    t.extend(0..64u8); // rank3a
    t.extend(0..=255u8); // rank3c
    t.extend((0..64u8).map(|v| (v & 7) | (v >> 3) << 4)); // rank4: low 3 bits, next 3 bits
    t.extend(0..64u8); // rank5
    for code in 0..512u16 {
        // Code c: mode 6 (one subset), the only one the tests use.
        let ctrl: u16 = if code == 0 { 0x46 } else { 0 };
        t.extend_from_slice(&ctrl.to_le_bytes());
    }
    t.resize(TABLES_SIZE, 0);
    t
}

/// Encodes one fragment for any model in `t` (`model = (width - shrink) * 16 + shape`),
/// ending at state `LOW` with optional `reset`.
fn encode_fragment(
    t: &ref_oracle::RefTables,
    width: u8,
    shrink: u8,
    shape: u8,
    reset: bool,
    symbols: &[u8],
) -> Vec<u8> {
    let group = width - shrink;
    let model = usize::from(group * 16 + (shape & 15));
    let freqs = &t.freq[model];
    let starts = &t.start[model];
    let mut x = LOW;
    let mut bytes = Vec::new();
    for &s in symbols.iter().rev() {
        let (freq, start) = if s == 0 {
            (freqs[0] - 1, 1u32)
        } else {
            let k = (8 - s.leading_zeros()) as usize;
            let f = freqs[k];
            (f, starts[k] + (u32::from(s) - (1u32 << (k - 1))) * f)
        };
        while x >= (freq << 16) {
            bytes.push(x as u8);
            x >>= 8;
        }
        x = ((x / freq) << 16) + x % freq + start;
    }
    bytes.extend_from_slice(&x.to_le_bytes());
    bytes.reverse();
    let mut header = (shrink << 6) | (shape & 15);
    if reset {
        header |= 0x10;
    }
    let mut out = vec![header];
    if bytes.len() > 256 {
        out[0] |= 0x20;
        let n = bytes.len() - 257;
        out.extend_from_slice(&[n as u8, (n >> 8) as u8]);
    } else {
        out.push((bytes.len() - 1) as u8);
    }
    out.extend(bytes);
    out
}

/// A lane's symbols as one fragment: uniform model, rANS from 2^24, no
/// reset, so the lane keeps 2^24 when it ends.
fn fragment(width: u8, symbols: &[u8]) -> Vec<u8> {
    let f = 1u32 << (15 - width);
    let mut x = LOW;
    let mut bytes = Vec::new();
    for &s in symbols.iter().rev() {
        let (freq, start) = if s == 0 {
            (f - 1, 1)
        } else {
            (f, u32::from(s) * f)
        };
        while x >= (freq << 16) {
            bytes.push(x as u8);
            x >>= 8;
        }
        x = ((x / freq) << 16) + x % freq + start;
    }
    bytes.extend_from_slice(&x.to_le_bytes());
    bytes.reverse();
    let mut out = vec![0];
    if bytes.len() > 256 {
        out[0] |= 0x20;
        let n = bytes.len() - 257;
        out.extend_from_slice(&[n as u8, (n >> 8) as u8]);
    } else {
        out.push((bytes.len() - 1) as u8);
    }
    out.extend(bytes);
    out
}

/// Interleaves complete per-lane fragments using the scalar test scheduler.
/// No filler fragments are needed: finished lanes stop taking bytes.
fn stream(
    t: &ref_oracle::RefTables,
    widths: &[u8],
    per: usize,
    records: &[Vec<u8>],
) -> Vec<u8> {
    if records.is_empty() { return Vec::new(); }
    let stride = widths.len() * per;
    let mut queues: Vec<std::collections::VecDeque<u8>> = (0..widths.len())
        .map(|j| {
            let syms: Vec<u8> = records
                .iter()
                .flat_map(|r| r[j * per..j * per + per].to_vec())
                .collect();
            fragment(widths[j], &syms).into()
        })
        .collect();
    let mut out = Vec::new();
    let mut check = vec![0; records.len() * stride];
    let fetch = |j: usize| {
        let b = queues[j].pop_front()?;
        out.push(b);
        Some(b)
    };
    ref_oracle::lanes(t, widths, per, records.len(), fetch, &mut check).unwrap();
    assert_eq!(check, records.concat());
    out
}

/// Interleaves multi-fragment per-lane streams using any `Tables` (including
/// `Tables::builtin()`), splitting each lane into chunks of `chunk_syms` symbols
/// with `reset = true` between chunks and varying model shapes.
fn stream_multi_fragment(
    t: &ref_oracle::RefTables,
    widths: &[u8],
    per: usize,
    records: &[Vec<u8>],
    chunk_syms: usize,
) -> Vec<u8> {
    if records.is_empty() { return Vec::new(); }
    let stride = widths.len() * per;
    let mut queues: Vec<std::collections::VecDeque<u8>> = (0..widths.len())
        .map(|j| {
            let syms: Vec<u8> = records
                .iter()
                .flat_map(|r| r[j * per..j * per + per].to_vec())
                .collect();
            let mut bytes = Vec::new();
            if syms.is_empty() {
                bytes.extend(encode_fragment(t, widths[j], 0, 0, true, &[]));
            } else {
                for (ci, chunk) in syms.chunks(chunk_syms).enumerate() {
                    let shape = ((j + ci * 3) & 15) as u8;
                    // Shrink when all symbols in this chunk fit a smaller alphabet.
                    let max_sym = chunk.iter().copied().max().unwrap_or(0);
                    let shrink = if ci % 3 == 1 && max_sym < (1u8 << (widths[j] - 1)) {
                        1
                    } else {
                        0
                    };
                    bytes.extend(encode_fragment(t, widths[j], shrink, shape, true, chunk));
                }
            }
            bytes.into()
        })
        .collect();
    let mut out = Vec::new();
    let mut check = vec![0; records.len() * stride];
    let fetch = |j: usize| {
        let b = queues[j].pop_front()?;
        out.push(b);
        Some(b)
    };
    ref_oracle::lanes(t, widths, per, records.len(), fetch, &mut check).unwrap();
    assert_eq!(check, records.concat());
    out
}

const BC4_LANES: [u8; 12] = BC4_WIDTHS;

fn zigzag(v: i32) -> u8 {
    if v >= 0 {
        (2 * v) as u8
    } else {
        (-2 * v - 1) as u8
    }
}

#[test]
fn bc4_blocks_with_and_without_references() {
    let raw = tables();
    let t = Tables::parse(&raw).unwrap();
    let rt = ref_oracle::RefTables::parse(&raw).unwrap();
    // Block 0: endpoints 10, -3 (+128 stored), indices p -> p & 7.
    let mut b0 = vec![0, 0, zigzag(10), zigzag(-3)];
    b0.extend((0..8).map(|k| ((2 * k) & 7) | ((2 * k + 1) & 7) << 3));
    // Block 1 refers to block 0 for both: residual endpoints +1, +1; indices +1.
    let mut b1 = vec![0, 1, zigzag(1), zigzag(1)];
    b1.extend((0..8).map(|_| 1 | 1 << 3));
    let src = stream(&rt, &BC4_LANES, 1, &[b0, b1]);
    let mut dst = [0u8; 16];
    decode(4, &src, &mut dst, &t).unwrap();
    let block = |e0: u8, e1: u8, ix: &dyn Fn(usize) -> usize| {
        let bits = (0..16).fold(0u64, |a, p| a | ref_oracle::BC4_CODE[ix(p)] << (16 + 3 * p));
        (u64::from(e0) | u64::from(e1) << 8 | bits).to_le_bytes()
    };
    assert_eq!(dst[..8], block(138, 125, &|p| p & 7));
    assert_eq!(dst[8..], block(139, 126, &|p| (p + 1) & 7));
}

#[test]
fn lanes_take_bytes_in_schedule_order_and_long_fragments() {
    let raw = tables();
    let t = Tables::parse(&raw).unwrap();
    let rt = ref_oracle::RefTables::parse(&raw).unwrap();
    // Many blocks: long fragments (over 256 payload bytes) on the wide lanes.
    let records: Vec<Vec<u8>> = (0..400u32)
        .map(|i| {
            let mut r = vec![0, 0, (i * 7) as u8, (i * 13) as u8];
            r.extend((0..8).map(|k| ((i + k) * 5 % 64) as u8));
            r
        })
        .collect();
    let src = stream(&rt, &BC4_LANES, 1, &records);
    let mut got = vec![[0u8; 12]; records.len()];
    let mut lanes = [Lane::new(records.len()); 12];
    let mut src_pos = 0;
    lanes_strip::<12, 1, 12>(&t, &BC4_LANES, &mut lanes, &src, &mut src_pos, &mut got).unwrap();
    assert_eq!(got.as_flattened(), records.concat());
}

#[test]
fn bc7_mode6_block() {
    let raw = tables();
    let t = Tables::parse(&raw).unwrap();
    let rt = ref_oracle::RefTables::parse(&raw).unwrap();
    // Control code 0 -> mode 6; endpoints R 8 bits (p-bit low), G B A 7 bits.
    let mut s = vec![0u8; 32];
    s[4] = zigzag(0x55); // R0 = 0x55: field 0x2a, p-bit 1
    s[5] = zigzag(-1); // R1 = 0xff (8 bits)
    s[6] = zigzag(3);
    s[10] = zigzag(0x7f >> 1);
    let src = stream(&rt, &BC7_WIDTHS, 2, &[s]);
    let mut dst = [0u8; 16];
    decode(7, &src, &mut dst, &t).unwrap();
    let mut w = Bits::default();
    w.put(1 << 6, 7);
    for (v, n) in [
        (0x2a, 7),
        (0x7f, 7),
        (3, 7),
        (0, 7),
        (0, 7),
        (0, 7),
        (0x3f, 7),
        (0, 7),
    ] {
        w.put(v, n);
    }
    w.put(1, 1);
    w.put(1, 1);
    assert_eq!(dst, w.to_le_bytes());
}

#[test]
fn bc7_rotation_applies_only_to_modes_4_and_5() {
    const CTRL7_OFFSET: usize = MODELS * BUCKETS * 2 + 256 + 64 + 256 + 64 + 64;
    let tables_for = |ctrl: u16| {
        let mut raw = tables();
        raw[CTRL7_OFFSET..CTRL7_OFFSET + 2].copy_from_slice(&ctrl.to_le_bytes());
        let t = Tables::parse(&raw).unwrap();
        let rt = ref_oracle::RefTables::parse(&raw).unwrap();
        assert_eq!(t.ctrl7_meta[0].ctrl, ctrl);
        assert_eq!(rt.ctrl7[0], ctrl);
        (t, rt)
    };

    let mut record = vec![0u8; 32];
    for (i, &val) in [11, 23, 5, 19, 13, 29, 7, 17, 3, 25, 9, 21, 15, 31, 1, 12]
        .iter()
        .enumerate()
    {
        record[4 + i] = zigzag(val);
    }
    record[20] = zigzag(6);
    record[21] = zigzag(14);

    // Modes without a BC7 rotation field must ignore ctrl bits 4:3 instead of
    // panicking on shift overflow (modes 0/1/3 with rot=1) or corrupting channels.
    for (mode, subsets) in [(0u16, 3u16), (1, 2), (2, 3), (3, 2), (6, 1), (7, 2)] {
        let base_ctrl = (subsets << 6) | mode;
        let (base_tables, base_ref) = tables_for(base_ctrl);
        let base_src = stream(&base_ref, &BC7_WIDTHS, 2, std::slice::from_ref(&record));
        let mut want = [0u8; 16];
        decode(7, &base_src, &mut want, &base_tables).unwrap();

        for rot in 1..=3u16 {
            let ctrl = base_ctrl | (rot << 3);
            let (t, rt) = tables_for(ctrl);
            let src = stream(&rt, &BC7_WIDTHS, 2, std::slice::from_ref(&record));
            let mut got = [0u8; 16];
            decode(7, &src, &mut got, &t).unwrap();
            assert_eq!(got, want, "mode {mode} rot {rot}");
            assert_eq!(
                bc7_precision(ctrl),
                bc7_precision(base_ctrl),
                "mode {mode} rot {rot}"
            );
        }
    }

    // Modes 4 and 5 do have a 2-bit rotation field: rotation swaps alpha with channel rot-1.
    for (mode, base_bits) in [(4u16, [5u8, 5, 5, 6]), (5u16, [7u8, 7, 7, 8])] {
        for rot in 1..=3usize {
            let ctrl = (1 << 6) | ((rot as u16) << 3) | mode;
            let mut expected_prec = base_bits;
            expected_prec.swap(3, rot - 1);
            assert_eq!(bc7_precision(ctrl), expected_prec, "mode {mode} rot {rot}");
        }

        // Decode mode 4/5 with rot=1 (swap R and A) and check the packed BC7 block.
        let ctrl = (1 << 6) | (1 << 3) | mode;
        let (t, rt) = tables_for(ctrl);
        let mut s = vec![0u8; 32];
        s[4] = zigzag(0x21); // stored R0 (holds alpha precision after rot=1)
        s[5] = zigzag(0x12); // stored R1
        s[6] = zigzag(0x05); // stored G0
        s[7] = zigzag(0x06); // stored G1
        s[8] = zigzag(0x09); // stored B0
        s[9] = zigzag(0x0a); // stored B1
        s[10] = zigzag(0x0d); // stored A0 (holds color precision after rot=1)
        s[11] = zigzag(0x0e); // stored A1
        let src = stream(&rt, &BC7_WIDTHS, 2, &[s]);
        let mut dst = [0u8; 16];
        decode(7, &src, &mut dst, &t).unwrap();

        let color_bits = u32::from(base_bits[0]);
        let alpha_bits = u32::from(base_bits[3]);
        let mut w = Bits::default();
        w.put(1 << mode, u32::from(mode) + 1);
        w.put(1, 2); // rotation = 1
        if mode == 4 {
            w.put(0, 1); // indexSelectionBit = 0
        }
        // Endpoint order after rot=1 swaps indices 3 and 0: [3 (R), 1 (G), 2 (B), 0 (A)].
        for (v, n) in [
            (0x0d, color_bits),
            (0x0e, color_bits),
            (0x05, color_bits),
            (0x06, color_bits),
            (0x09, color_bits),
            (0x0a, color_bits),
            (0x21, alpha_bits),
            (0x12, alpha_bits),
        ] {
            w.put(v, n);
        }
        assert_eq!(dst, w.to_le_bytes(), "mode {mode} rot 1");
    }
}

#[test]
fn malformed_input_is_an_error() {
    let raw = tables();
    let t = Tables::parse(&raw).unwrap();
    let rt = ref_oracle::RefTables::parse(&raw).unwrap();
    let records: Vec<Vec<u8>> = (0..64u8)
        .map(|i| vec![0, 0, i, i, 1, 2, 3, 4, 5, 6, 7, 8])
        .collect();
    let src = stream(&rt, &BC4_LANES, 1, &records);
    let mut dst = vec![0u8; 64 * 8];
    decode(4, &src, &mut dst, &t).unwrap();
    // Truncated.
    assert!(decode(4, &src[..src.len() / 2], &mut dst, &t).is_err());
    // Headers promising more payload than the stream holds. (Other corrupt
    // headers decode to garbage: the format has no redundancy.)
    let headers = [[0x30; 8], [0xff; 8]].concat();
    assert!(decode(4, &headers, &mut dst[..8], &t).is_err());
    assert!(decode(4, &[], &mut dst, &t).is_err());
    // Destination not a whole number of blocks, empty, more blocks than coded.
    assert!(decode(4, &src, &mut dst[..12], &t).is_err());
    assert!(decode(4, &src, &mut [], &t).is_err());
    assert!(decode(4, &src, &mut vec![0u8; 65 * 8], &t).is_err());
    // Unsupported formats, bad tables.
    assert!(decode(2, &src, &mut dst, &t).is_err());
    assert!(Tables::parse(&[0; 16]).is_err());
    let mut no_tiling = tables();
    no_tiling[0] = 1;
    assert!(Tables::parse(&no_tiling).is_err());
}

#[test]
fn noise_never_panics() {
    let t = Tables::parse(&tables()).unwrap();
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    for round in 0..300 {
        let len = round * 7 % 900;
        let src: Vec<u8> = (0..len)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        for bc in [1, 3, 4, 5, 6, 7] {
            let mut dst = vec![0u8; 16 * (1 + round % 40)];
            let _ = decode(bc, &src, &mut dst, &t);
        }
    }
}

/// The window table finds the bucket a scan of the starts finds, for
/// every slot of every model, in the shipped tables and in ours (whose
/// buckets are wide) and in tables whose buckets are one slot wide.
#[test]
fn bucket_lookup_matches_a_scan_of_the_starts() {
    let mut narrow = tables();
    for m in 0..MODELS {
        // Buckets 1.. of one slot each where they fit; bucket 0 takes the rest.
        let used = m / 16 + 2;
        let rest = (1u32 << 16) - (1..used).map(|b| 1u32 << (b - 1)).sum::<u32>();
        for b in 0..used {
            let f = if b == 0 { rest } else { 1 };
            narrow[(m * BUCKETS + b) * 2..][..2].copy_from_slice(&(f as u16).to_le_bytes());
        }
    }
    let synth_raw = tables();
    for raw in [
        include_bytes!("../bcpack-tables.bin").as_slice(),
        synth_raw.as_slice(),
        narrow.as_slice(),
    ] {
        let t = Tables::parse(raw).unwrap();
        let rt = ref_oracle::RefTables::parse(raw).unwrap();
        for model in 0..MODELS as u8 {
            let start = &rt.start[usize::from(model)];
            let mt = &t.models[usize::from(model)];
            for slot in 0..1u32 << 16 {
                let scan = start[1..].iter().filter(|&&s| s <= slot).count();
                assert_eq!(
                    ref_oracle::bucket_of(&rt, model, slot),
                    scan,
                    "ref model {model} slot {slot}"
                );
                let slot16 = slot as u16;
                let mut b = usize::from(mt.window[(slot16 >> 8) as usize]) & 15;
                while mt.buckets[b].last_slot < slot16 {
                    b = (b + 1) & 15;
                }
                assert_eq!(b, scan, "fast model {model} slot {slot}");
            }
        }
    }
}

/// One rANS decode as first written: scan for the bucket, divide for the
/// symbol, rebuild its frequency and start from the symbol.
fn reference_decode(t: &ref_oracle::RefTables, model: u8, x: u32) -> (u8, u32) {
    let (freq, start) = (&t.freq[usize::from(model)], &t.start[usize::from(model)]);
    let slot = x & 0xffff;
    let b = start[1..BUCKETS].iter().filter(|&&s| s <= slot).count();
    let sym = match b {
        0 => 0,
        1 => 1,
        _ => (1u32 << (b - 1)) + (slot - start[b]) / freq[b],
    } as u8;
    let (f, c) = if sym == 0 {
        (freq[0] - 1, 1)
    } else {
        let k = (8 - sym.leading_zeros()) as usize;
        let f = freq[k];
        (
            f,
            ((u32::from(sym) - (1 << (k - 1))) * f + start[k]) & 0xffff,
        )
    };
    (
        sym,
        (x >> 16).wrapping_mul(f).wrapping_sub(c).wrapping_add(slot),
    )
}

/// A payload step decodes the symbol and state the first version did, for
/// every model and slot of the shipped tables, ours, and narrow edge tables
/// (including `slot == 0` and `freq[0] == 1`).
#[test]
fn payload_step_matches_the_reference_decode() {
    // Table where bucket 0 has freq == 1 (only slot 0 lands in bucket 0) and
    // bucket 1 takes the bulk, plus a narrow table where buckets 1.. have freq == 1.
    let mut freq0_one = tables();
    let mut narrow = tables();
    for m in 0..MODELS {
        let used = m / 16 + 2;
        let rest = (1u32 << 16) - (1..used).map(|b| 1u32 << (b - 1)).sum::<u32>();
        for b in 0..used {
            let f_narrow = if b == 0 { rest } else { 1 };
            narrow[(m * BUCKETS + b) * 2..][..2]
                .copy_from_slice(&(f_narrow as u16).to_le_bytes());

            let f_one = if b == 1 { rest } else { 1 };
            freq0_one[(m * BUCKETS + b) * 2..][..2]
                .copy_from_slice(&(f_one as u16).to_le_bytes());
        }
    }
    let synth_raw = tables();
    for raw in [
        include_bytes!("../bcpack-tables.bin").as_slice(),
        synth_raw.as_slice(),
        narrow.as_slice(),
        freq0_one.as_slice(),
    ] {
        let t = Tables::parse(raw).unwrap();
        let rt = ref_oracle::RefTables::parse(raw).unwrap();
        for model in 0..MODELS as u8 {
            let mt = &t.models[usize::from(model)];
            for high in [0x100u32, 0x1234, 0xffff] {
                for slot in 0..1u32 << 16 {
                    let x = high << 16 | slot;
                    if x <= LOW {
                        continue;
                    }
                    // Check branchless ModelTable decode directly.
                    let got_fast = Lane::decode_symbol(mt, x);
                    let (sym, next) = reference_decode(&rt, model, x);
                    assert_eq!(got_fast, (sym, next), "fast model {model} x {x:#x}");

                    // Also check Lane::step_slow on representative slots.
                    if slot < 4 || slot == 0xffff {
                        let mut lane = Lane {
                            phase: 3, model, x, left: 1,
                            ..Lane::new(1)
                        };
                        let result = lane.step_slow(7, &t);
                        if slot == 0 {
                            assert_eq!(result, Err(Error("unused rANS slot")));
                        } else {
                            result.unwrap();
                            assert_eq!((lane.out, lane.x), (i16::from(sym), next));
                        }
                    }
                }
            }
        }
    }
}

/// Pseudo-random records that fit each lane's alphabet; BC7 keeps control
/// code 0 (mode 6), the only one the synthetic tables define.
fn random_records(widths: &[u8], per: usize, blocks: usize, bc7: bool) -> Vec<Vec<u8>> {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    (0..blocks)
        .map(|_| {
            let mut r: Vec<u8> = (0..widths.len() * per)
                .map(|k| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let alphabet = 1u32 << (widths[k / per] + 1);
                    (seed as u32 % alphabet) as u8
                })
                .collect();
            if bc7 {
                r[30] = 0;
                r[31] = 0;
            }
            r
        })
        .collect()
}

/// Pseudo-random valid records for any BC format (1, 3, 4, 5, 6, 7) and any `Tables`.
fn valid_records_for(bc: u8, t: &Tables, blocks: usize, seed_init: u64) -> Vec<Vec<u8>> {
    let (widths, per): (&[u8], usize) = match bc {
        1 => (&BC1_WIDTHS, 1),
        3 => (&BC3_WIDTHS, 2),
        4 => (&BC4_WIDTHS, 1),
        5 => (&BC5_WIDTHS, 2),
        6 => (&BC6_WIDTHS, 2),
        _ => (&BC7_WIDTHS, 2),
    };
    let valid_ctrl7: Vec<u16> = (0..512u16)
        .filter(|&c| t.ctrl7_meta[usize::from(c)].ctrl != 0)
        .collect();
    let mut seed = seed_init;
    (0..blocks)
        .map(|bi| {
            let mut r: Vec<u8> = (0..widths.len() * per)
                .map(|k| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let alphabet = 1u32 << (widths[k / per] + 1);
                    (seed as u32 % alphabet) as u8
                })
                .collect();
            if bc == 6 {
                // Valid BC6H modes are 1..=14 -> stored s[30] in 0..14.
                r[30] = (bi % 14) as u8;
            } else if bc == 7 {
                let code = valid_ctrl7[bi % valid_ctrl7.len()];
                r[30] = (code & 31) as u8;
                r[31] = ((code >> 5) & 15) as u8;
            }
            r
        })
        .collect()
}

/// The fast paths decode exactly what one lane step at a time does, on
/// every format's lane layout, with short and long fragments.
#[test]
fn every_layout_round_trips_through_the_lanes() {
    let raw = tables();
    let t = Tables::parse(&raw).unwrap();
    let rt = ref_oracle::RefTables::parse(&raw).unwrap();
    for blocks in [0, 1, 2, 17, 255, 256, 257, 300, 1000] {
        macro_rules! check_layout {
            ($widths:expr, $L:literal, $P:literal, $S:literal) => {{
                let records = random_records(&$widths, $P, blocks, false);
                let src = stream(&rt, &$widths, $P, &records);
                let mut got = vec![[0u8; $S]; blocks];
                let mut lanes = [Lane::new(blocks * $P); $L];
                let mut src_pos = 0;
                for chunk in got.chunks_mut(STRIP) {
                    lanes_strip::<$L, $P, $S>(
                        &t,
                        &$widths,
                        &mut lanes,
                        &src,
                        &mut src_pos,
                        chunk,
                    )
                    .unwrap();
                }
                assert_eq!(
                    got.as_flattened(),
                    records.concat(),
                    "{:?} x{}, {blocks} blocks",
                    $widths,
                    $P
                );
            }};
        }
        check_layout!(BC1_WIDTHS, 12, 1, 12);
        check_layout!(BC3_WIDTHS, 12, 2, 24);
        check_layout!(BC4_WIDTHS, 12, 1, 12);
        check_layout!(BC5_WIDTHS, 12, 2, 24);
        check_layout!(BC6_WIDTHS, 16, 2, 32);
        check_layout!(BC7_WIDTHS, 16, 2, 32);
    }
}

/// Bit-exact oracle parity across all 6 formats (`BC1`, `BC3`, `BC4`, `BC5`, `BC6H`, `BC7`),
/// both `Tables::builtin()` and synthetic tables, at strip-boundary block counts and with
/// short, long, and reset multi-fragment streams.
#[test]
fn oracle_parity_all_formats_and_strip_boundaries() {
    let builtin = Tables::builtin().unwrap();
    let builtin_ref = ref_oracle::RefTables::builtin().unwrap();
    let synth_raw = tables();
    let synth = Tables::parse(&synth_raw).unwrap();
    let synth_ref = ref_oracle::RefTables::parse(&synth_raw).unwrap();

    for (label, t, rt, use_multi) in [
        ("builtin", &builtin, &builtin_ref, true),
        ("synthetic", &synth, &synth_ref, false),
        ("synthetic-multi", &synth, &synth_ref, true),
    ] {
        for (bc, widths, per, block_bytes) in [
            (1u8, &BC1_WIDTHS[..], 1usize, 8usize),
            (3, &BC3_WIDTHS[..], 2, 16),
            (4, &BC4_WIDTHS[..], 1, 8),
            (5, &BC5_WIDTHS[..], 2, 16),
            (6, &BC6_WIDTHS[..], 2, 16),
            (7, &BC7_WIDTHS[..], 2, 16),
        ] {
            for blocks in [0usize, 1, 2, 255, 256, 257, 512, 513, 1024] {
                if blocks == 0 {
                    let mut got = [];
                    let mut want = [];
                    assert_eq!(
                        decode(bc, &[], &mut got, t),
                        ref_oracle::decode(bc, &[], &mut want, rt),
                        "{label} BC{bc} 0 blocks"
                    );
                    continue;
                }
                // Keep runtime brisk while hitting every boundary count for all 6 formats.
                if label == "synthetic-multi" && blocks > 513 {
                    continue;
                }
                let recs = valid_records_for(
                    bc,
                    t,
                    blocks,
                    0x1234_5678_9abc_def0 ^ u64::from(bc) ^ (blocks as u64).rotate_left(17),
                );
                let src = if use_multi {
                    // Mix short (<256 B) and long (>256 B) reset fragments.
                    let chunk = if blocks >= 512 { 380 } else { 37 };
                    stream_multi_fragment(rt, widths, per, &recs, chunk)
                } else {
                    stream(rt, widths, per, &recs)
                };
                let mut got = vec![0u8; blocks * block_bytes];
                let mut want = vec![0u8; blocks * block_bytes];
                decode(bc, &src, &mut got, t).unwrap();
                ref_oracle::decode(bc, &src, &mut want, rt).unwrap();
                assert_eq!(got, want, "{label} BC{bc} {blocks} blocks");
            }
        }
    }
}

/// Bit-exact oracle parity for ALL BC7 modes (0..=7), rotations (0..=3), subsets (1..=3),
/// index selection bits, and all 64 partitions, with dictionary and history references.
#[test]
fn oracle_parity_all_bc7_modes_rotations_subsets() {
    const CTRL7_OFFSET: usize = MODELS * BUCKETS * 2 + 256 + 64 + 256 + 64 + 64;
    let mut raw = tables();
    // Populate ctrl7 with all 8 modes, all rotations (0..=3), indexSel (0/1), and partitions.
    let mut codes: Vec<u16> = Vec::new();
    for mode in 0u16..8 {
        let subsets = match mode {
            0 | 2 => 3u16,
            1 | 3 | 7 => 2u16,
            _ => 1u16,
        };
        match mode {
            0 => {
                for part in 0..16u16 {
                    codes.push((part << 8) | (subsets << 6) | mode);
                }
            }
            1 | 2 | 3 | 7 => {
                for part in 0..64u16 {
                    codes.push((part << 8) | (subsets << 6) | mode);
                }
            }
            4 => {
                for rot in 0..4u16 {
                    for idx_sel in 0..2u16 {
                        codes.push((subsets << 6) | (idx_sel << 5) | (rot << 3) | mode);
                    }
                }
            }
            5 => {
                for rot in 0..4u16 {
                    codes.push((subsets << 6) | (rot << 3) | mode);
                }
            }
            6 => {
                for rot in 0..4u16 {
                    // Also include non-zero ignored rotation bits on mode 6.
                    codes.push((subsets << 6) | (rot << 3) | mode);
                }
            }
            _ => unreachable!(),
        }
    }
    assert!(codes.len() <= 512);
    for (i, &ctrl) in codes.iter().enumerate() {
        let off = CTRL7_OFFSET + i * 2;
        raw[off..off + 2].copy_from_slice(&ctrl.to_le_bytes());
    }
    let t = Tables::parse(&raw).unwrap();
    let rt = ref_oracle::RefTables::parse(&raw).unwrap();

    // Decode 600 blocks cycling through every defined ctrl code (crossing strip boundaries).
    let blocks = 600usize;
    let mut recs = valid_records_for(7, &t, blocks, 0xfeed_face_cafe_babe);
    for (i, r) in recs.iter_mut().enumerate() {
        let code = (i % codes.len()) as u16;
        r[30] = (code & 31) as u8;
        r[31] = ((code >> 5) & 15) as u8;
    }
    let src = stream(&rt, &BC7_WIDTHS, 2, &recs);
    let mut got = vec![0u8; blocks * 16];
    let mut want = vec![0u8; blocks * 16];
    decode(7, &src, &mut got, &t).unwrap();
    ref_oracle::decode(7, &src, &mut want, &rt).unwrap();
    assert_eq!(got, want);

    // Also test every non-zero ctrl7 code in Tables::builtin() (real game modes/partitions).
    let builtin = Tables::builtin().unwrap();
    let builtin_ref = ref_oracle::RefTables::builtin().unwrap();
    let builtin_blocks = 512usize;
    let recs_b = valid_records_for(7, &builtin, builtin_blocks, 0x0123_4567_89ab_cdef);
    let src_b = stream_multi_fragment(&builtin_ref, &BC7_WIDTHS, 2, &recs_b, 128);
    let mut got_b = vec![0u8; builtin_blocks * 16];
    let mut want_b = vec![0u8; builtin_blocks * 16];
    decode(7, &src_b, &mut got_b, &builtin).unwrap();
    ref_oracle::decode(7, &src_b, &mut want_b, &builtin_ref).unwrap();
    assert_eq!(got_b, want_b);
}

/// Bit-exact oracle parity for ALL BC6H modes (1..=14) and all 32 partitions,
/// across both `Tables::builtin()` and synthetic tables.
#[test]
fn oracle_parity_all_bc6_modes() {
    let builtin = Tables::builtin().unwrap();
    let builtin_ref = ref_oracle::RefTables::builtin().unwrap();
    let synth_raw = tables();
    let synth = Tables::parse(&synth_raw).unwrap();
    let synth_ref = ref_oracle::RefTables::parse(&synth_raw).unwrap();
    // 14 modes * 32 partitions = 448 blocks (> 1 strip, exercises every mode x partition pair).
    let blocks = 14 * 32;
    for (label, t, rt, use_multi) in [
        ("builtin", &builtin, &builtin_ref, true),
        ("synthetic", &synth, &synth_ref, false),
    ] {
        let mut recs = valid_records_for(6, t, blocks, 0xabcd_ef01_2345_6789);
        for (i, r) in recs.iter_mut().enumerate() {
            r[30] = (i % 14) as u8; // mode = 1..=14
            r[31] = ((i / 14) % 32) as u8; // partition = 0..=31
        }
        let src = if use_multi {
            stream_multi_fragment(rt, &BC6_WIDTHS, 2, &recs, 150)
        } else {
            stream(rt, &BC6_WIDTHS, 2, &recs)
        };
        let mut got = vec![0u8; blocks * 16];
        let mut want = vec![0u8; blocks * 16];
        decode(6, &src, &mut got, t).unwrap();
        ref_oracle::decode(6, &src, &mut want, rt).unwrap();
        assert_eq!(got, want, "{label} BC6H all modes");
    }
}

/// Identical error behavior on truncated, corrupt, invalid mode/ctrl, and noise inputs.
#[test]
fn oracle_parity_errors_and_noise() {
    let builtin = Tables::builtin().unwrap();
    let builtin_ref = ref_oracle::RefTables::builtin().unwrap();
    let synth_raw = tables();
    let synth = Tables::parse(&synth_raw).unwrap();
    let synth_ref = ref_oracle::RefTables::parse(&synth_raw).unwrap();

    // 1. Truncated valid streams across strip boundaries for all 6 formats.
    for (bc, widths, per, block_bytes) in [
        (1u8, &BC1_WIDTHS[..], 1usize, 8usize),
        (3, &BC3_WIDTHS[..], 2, 16),
        (4, &BC4_WIDTHS[..], 1, 8),
        (5, &BC5_WIDTHS[..], 2, 16),
        (6, &BC6_WIDTHS[..], 2, 16),
        (7, &BC7_WIDTHS[..], 2, 16),
    ] {
        let blocks = 300usize;
        let recs =
            valid_records_for(bc, &builtin, blocks, 0x7777_1111_2222_3333 ^ u64::from(bc));
        let src = stream_multi_fragment(&builtin_ref, widths, per, &recs, 100);
        for cut in [0, 1, 7, 8, 9, src.len() / 3, src.len() / 2, src.len() - 1] {
            let mut got = vec![0u8; blocks * block_bytes];
            let mut want = vec![0u8; blocks * block_bytes];
            let r_got = decode(bc, &src[..cut], &mut got, &builtin);
            let r_want = ref_oracle::decode(bc, &src[..cut], &mut want, &builtin_ref);
            assert_eq!(r_got, r_want, "BC{bc} truncated at {cut}/{}", src.len());
            if r_got.is_ok() {
                assert_eq!(got, want, "BC{bc} ok at {cut}");
            }
        }
    }

    // 2. Invalid BC6H mode (mode 15, 16, 32) in strip 0 and strip 1.
    for bad_block in [0usize, 5, 255, 256, 260] {
        for bad_s30 in [14u8, 15, 31] {
            let blocks = 270;
            let mut recs = valid_records_for(6, &synth, blocks, 0x4242);
            recs[bad_block][30] = bad_s30;
            let src = stream(&synth_ref, &BC6_WIDTHS, 2, &recs);
            let mut got = vec![0u8; blocks * 16];
            let mut want = vec![0u8; blocks * 16];
            assert_eq!(
                decode(6, &src, &mut got, &synth),
                ref_oracle::decode(6, &src, &mut want, &synth_ref),
                "BC6H bad mode s30={bad_s30} at block {bad_block}"
            );
            assert_eq!(
                decode(6, &src, &mut got, &synth),
                Err(Error("BC6H mode out of range"))
            );
        }
    }

    // 3. Unused BC7 control code (`ctrl == 0`) in strip 0 and strip 1.
    for bad_block in [0usize, 5, 255, 256, 260] {
        let blocks = 270;
        let mut recs = valid_records_for(7, &synth, blocks, 0x9999);
        recs[bad_block][30] = 1; // synthetic tables only define code 0
        recs[bad_block][31] = 0;
        let src = stream(&synth_ref, &BC7_WIDTHS, 2, &recs);
        let mut got = vec![0u8; blocks * 16];
        let mut want = vec![0u8; blocks * 16];
        assert_eq!(
            decode(7, &src, &mut got, &synth),
            ref_oracle::decode(7, &src, &mut want, &synth_ref),
            "BC7 unused ctrl at block {bad_block}"
        );
        assert_eq!(
            decode(7, &src, &mut got, &synth),
            Err(Error("unused BC7 control code"))
        );
    }

    // 4. Random noise parity across all 6 formats and both table sets.
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    for round in 0..200 {
        let len = (round * 13) % 900;
        let src: Vec<u8> = (0..len)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        let (t, rt) = if round % 2 == 0 {
            (&builtin, &builtin_ref)
        } else {
            (&synth, &synth_ref)
        };
        for bc in [1u8, 3, 4, 5, 6, 7] {
            let block_bytes = if matches!(bc, 1 | 4) { 8 } else { 16 };
            let blocks = 1 + (round % 40);
            let mut got = vec![0u8; blocks * block_bytes];
            let mut want = vec![0u8; blocks * block_bytes];
            let r_got = decode(bc, &src, &mut got, t);
            let r_want = ref_oracle::decode(bc, &src, &mut want, rt);
            assert_eq!(r_got, r_want, "noise round {round} BC{bc}");
            if r_got.is_ok() {
                assert_eq!(got, want, "noise ok round {round} BC{bc}");
            }
        }
    }
}

/// Decode throughput on synthetic streams (no game data):
/// `cargo test --release -p victory-formats bcpack_throughput -- --ignored --nocapture`.
#[test]
#[ignore = "benchmark"]
fn bcpack_throughput() {
    let raw = tables();
    let t = Tables::parse(&raw).unwrap();
    let rt = ref_oracle::RefTables::parse(&raw).unwrap();
    let cases: [(u8, &[u8], usize, usize); 3] = [
        (1, &BC1_WIDTHS, 1, 8),
        (4, &BC4_LANES, 1, 8),
        (7, &BC7_WIDTHS, 2, 16),
    ];
    for (bc, widths, per, block) in cases {
        // One fragment per lane holds at most 65792 bytes.
        let blocks = 1 << 14;
        let records = random_records(widths, per, blocks, bc == 7);
        let src = stream(&rt, widths, per, &records);
        let mut dst = vec![0u8; blocks * block];
        decode(bc, &src, &mut dst, &t).unwrap();
        let runs = 40;
        let started = std::time::Instant::now();
        for _ in 0..runs {
            decode(bc, std::hint::black_box(&src), &mut dst, &t).unwrap();
        }
        let secs = started.elapsed().as_secs_f64() / f64::from(runs);
        println!(
            "BC{bc}: {blocks} blocks, {:.1} MB out/s, {:.1} ns/block",
            (blocks * block) as f64 / secs / 1e6,
            secs * 1e9 / blocks as f64
        );
    }
}

/// Decode throughput across all 6 formats using `Tables::builtin()`:
/// `cargo test --release -p victory-formats bcpack_throughput_builtin -- --ignored --nocapture`.
#[test]
#[ignore = "benchmark"]
fn bcpack_throughput_builtin() {
    let t = Tables::builtin().unwrap();
    let rt = ref_oracle::RefTables::builtin().unwrap();
    let cases: [(u8, &[u8], usize, usize); 6] = [
        (1, &BC1_WIDTHS, 1, 8),
        (3, &BC3_WIDTHS, 2, 16),
        (4, &BC4_WIDTHS, 1, 8),
        (5, &BC5_WIDTHS, 2, 16),
        (6, &BC6_WIDTHS, 2, 16),
        (7, &BC7_WIDTHS, 2, 16),
    ];
    for (bc, widths, per, block) in cases {
        let blocks = 1 << 14;
        let records = valid_records_for(bc, &t, blocks, 0x9e37_79b9_7f4a_7c15 ^ u64::from(bc));
        let src = stream_multi_fragment(&rt, widths, per, &records, 4096);
        let mut dst = vec![0u8; blocks * block];
        decode(bc, &src, &mut dst, &t).unwrap();
        let runs = 40;
        let started = std::time::Instant::now();
        for _ in 0..runs {
            decode(bc, std::hint::black_box(&src), &mut dst, &t).unwrap();
        }
        let secs = started.elapsed().as_secs_f64() / f64::from(runs);
        println!(
            "builtin BC{bc}: {blocks} blocks, {:.1} MB out/s, {:.1} ns/block",
            (blocks * block) as f64 / secs / 1e6,
            secs * 1e9 / blocks as f64
        );
    }
}

/// Compares with reference outputs made outside the repository:
/// `VICTORY_BCPACK_TABLES` (the table file) and `VICTORY_BCPACK_CASES`, a
/// directory of `<name>.bc<n>` packed chunks with `<name>.out` beside them.
#[test]
#[ignore = "needs the format tables and reference chunks"]
fn reference_chunks() {
    let tables = std::env::var_os("VICTORY_BCPACK_TABLES").expect("VICTORY_BCPACK_TABLES");
    let cases = std::env::var_os("VICTORY_BCPACK_CASES").expect("VICTORY_BCPACK_CASES");
    let t = Tables::parse(&std::fs::read(tables).unwrap()).unwrap();
    let mut n = 0;
    for entry in std::fs::read_dir(cases).unwrap() {
        let path = entry.unwrap().path();
        let Some(bc) = path
            .extension()
            .and_then(|e| e.to_str()?.strip_prefix("bc")?.parse().ok())
        else {
            continue;
        };
        let want = std::fs::read(path.with_extension("out")).unwrap();
        let mut got = vec![0u8; want.len()];
        decode(bc, &std::fs::read(&path).unwrap(), &mut got, &t).unwrap();
        assert!(got == want, "{}", path.display());
        n += 1;
    }
    assert!(n > 0);
}

/// Predictors contain signed residual-domain indices, including unused
/// sets. Read every fixed-size record without dropping an i16 at its start.
#[test]
fn bc7_dictionary_indices_line_up() {
    let t = Tables::builtin().unwrap();
    let bytes = include_bytes!("../bcpack-tables.bin");
    let start = TABLES_SIZE - DICTIONARY * 116;
    for (k, (ep, ix)) in t.bc7.iter().enumerate() {
        let record = &bytes[start + k * 116..start + (k + 1) * 116];
        assert_eq!(ep.ctrl, u16::from_le_bytes([record[0], record[1]]));
        assert_eq!(ix.bits, [record[50], record[51]]);
        for p in 0..32 {
            let at = 52 + 2 * p;
            assert_eq!(
                ix.ix[p / 16][p % 16],
                i16::from_le_bytes([record[at], record[at + 1]]),
                "entry {k} index {p}"
            );
        }
    }
    assert_eq!(
        t.bc7[0].1.ix[0],
        [2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
    );
}
