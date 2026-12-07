use super::*;

/// Advances the eight-byte schedule in two phases: grant input and publish
/// pending symbols, then step the lanes. A full output slot stalls that lane;
/// a finished lane must stop taking bytes while its neighbours drain.
///
/// Only one 256-block strip is staged. The caller reconstructs directly into
/// its destination and keeps the 256-entry history across strips.
pub(crate) fn lanes_strip<const LANES: usize, const PER: usize, const STRIDE: usize>(
    t: &Tables,
    widths: &[u8; LANES],
    lanes: &mut [Lane; LANES],
    src: &[u8],
    src_pos: &mut usize,
    records: &mut [[u8; STRIDE]],
) -> Result<(), Error> {
    debug_assert!(PER == 1 || PER == 2);
    debug_assert_eq!(STRIDE, LANES * PER);
    if records.is_empty() {
        return Ok(());
    }
    let symbols = records.len() * PER;
    let mut pos = 0;
    let final_strip = records.len() * PER
        == lanes[0].remaining + usize::from(lanes[0].out >= 0);
    let mut slots = 0u32;
    let mut idle = 0;
    loop {
        // Inside payloads, neither headers nor flush transitions can occur
        // for min(left, remaining) - 1 rounds. Fuse the two phases per lane
        // there, retaining the input grant and output-slot backpressure.
        let mut rounds = u32::MAX as usize;
        for lane in lanes.iter() {
            if lane.phase != 3 {
                rounds = 0;
                break;
            }
            rounds = rounds.min(lane.left as usize).min(lane.remaining);
        }
        rounds = rounds.saturating_sub(1);
        while rounds > 0 && src.len() - *src_pos >= ROUND_BYTES {
            let mut taken = 0;
            let mut progress = false;
            for (j, lane) in lanes.iter_mut().enumerate() {
                let bit = 1u32 << j;
                let need = lane.latch < 0;
                if lane.out >= 0 && slots & bit != 0 || need && taken == ROUND_BYTES {
                    continue;
                }
                if need {
                    lane.latch = i16::from(src[*src_pos + taken]);
                    taken += 1;
                    progress = true;
                }
                if lane.out >= 0 {
                    records[pos / PER][j * PER + pos % PER] = lane.out as u8;
                    lane.out = NONE;
                    slots |= bit;
                    progress = true;
                }
                let mut x = lane.x;
                if x < LOW && lane.latch >= 0 {
                    x = (x << 8) | lane.latch as u32;
                    lane.latch = NONE;
                    lane.left -= 1;
                }
                if x > LOW {
                    if x as u16 == 0 {
                        return Err(Error("unused rANS slot"));
                    }
                    let (sym, next) = Lane::decode_symbol(&t.models[usize::from(lane.model)], x);
                    lane.x = next;
                    lane.out = i16::from(sym);
                    lane.remaining -= 1;
                } else {
                    lane.x = x;
                }
            }
            *src_pos += taken;
            if slots == (1 << LANES) - 1 {
                slots = 0;
                pos += 1;
                if !final_strip && pos == symbols {
                    return Ok(());
                }
            }
            idle = if progress { 0 } else { idle + 1 };
            if idle > 64 {
                return Err(Error("the stream ends early or is corrupt"));
            }
            rounds -= 1;
        }
        let mut taken = 0;
        let mut stalled = 0u32;
        let mut progress = false;
        for (j, lane) in lanes.iter_mut().enumerate() {
            let bit = 1u32 << j;
            let blocked = lane.out >= 0 && slots & bit != 0;
            let need = lane.latch < 0 && (lane.phase < 3 || lane.phase == 3 && lane.left > 0);
            if blocked || need && (taken == ROUND_BYTES || *src_pos == src.len()) {
                stalled |= bit;
                continue;
            }
            if need {
                lane.latch = i16::from(src[*src_pos]);
                *src_pos += 1;
                taken += 1;
                progress = true;
            }
            if lane.out >= 0 {
                if pos >= symbols {
                    return Err(Error("too many lane symbols"));
                }
                records[pos / PER][j * PER + pos % PER] = lane.out as u8;
                lane.out = NONE;
                slots |= bit;
                progress = true;
            }
        }
        let mut finished = true;
        for (j, (lane, &width)) in lanes.iter_mut().zip(widths).enumerate() {
            if stalled & (1 << j) == 0 {
                let phase = lane.phase;
                lane.step_slow(width, t)?;
                progress |= phase != lane.phase;
            }
            finished &= lane.phase == 5 && lane.out < 0;
        }
        if slots == (1 << LANES) - 1 {
            slots = 0;
            pos += 1;
        }
        if !final_strip && pos == symbols {
            return Ok(());
        }
        if finished {
            if pos != symbols || lanes.iter().any(|lane| {
                !matches!(lane.x, LOW | 0x10000 | 0x100) || lane.remaining != 0
            }) {
                return Err(Error("invalid lane terminal state"));
            }
            if src[*src_pos..].iter().any(|&b| b != 0) {
                return Err(Error("nonzero data after the stream"));
            }
            return Ok(());
        }
        idle = if progress { 0 } else { idle + 1 };
        if idle > 64 {
            return Err(Error("the stream ends early or is corrupt"));
        }
    }
}

/// Two 4-bit symbols, the first on the even bits.
#[inline(always)]
pub(crate) fn interleave(a: u8, b: u8) -> u8 {
    SPREAD4[usize::from(a & 15)] | (SPREAD4[usize::from(b & 15)] << 1)
}

/// Two 8-bit symbols, the first on the even bits.
#[inline(always)]
pub(crate) fn wide(a: u8, b: u8) -> u16 {
    SPREAD8[usize::from(a)] | (SPREAD8[usize::from(b)] << 1)
}

/// The record's endpoint and index references.
#[inline(always)]
pub(crate) fn references_unpaired(s: &[u8]) -> (usize, usize) {
    let d = s[0];
    let ix = s[1];
    let delta = (d >> 1) ^ (d & 1).wrapping_neg();
    (usize::from(ix.wrapping_add(delta)), usize::from(ix))
}

#[inline(always)]
pub(crate) fn references_paired(s: &[u8]) -> (usize, usize) {
    let d = interleave(s[0], s[1]);
    let ix = interleave(s[2], s[3]);
    let delta = (d >> 1) ^ (d & 1).wrapping_neg();
    (usize::from(ix.wrapping_add(delta)), usize::from(ix))
}

/// Block `i`'s reference `r`: 0 none, else `r` blocks back, before the first
/// block into the dictionary.
#[inline(always)]
pub(crate) fn pick<'a, T>(
    i: usize,
    r: usize,
    history: &'a [T; HISTORY],
    dictionary: &'a [T],
    zero: &'a T,
) -> &'a T {
    if r == 0 {
        zero
    } else if r <= i {
        &history[(i - r) & (HISTORY - 1)]
    } else {
        &dictionary[r - i - 1]
    }
}

/// Signed zigzag byte `(0, -1, 1, -2, ...)` in two's complement `u8`.
#[inline(always)]
pub(crate) fn zz_u8(v: u8) -> u8 {
    (v >> 1) ^ (v & 1).wrapping_neg()
}

/// SWAR addition of 16 packed 2-bit lanes modulo 4.
#[inline(always)]
pub(crate) fn swar_add2(a: u32, b: u32) -> u32 {
    let sum_lo = (a & 0x5555_5555) + (b & 0x5555_5555);
    let sum_hi = (a ^ b) & 0xaaaa_aaaa;
    sum_lo ^ sum_hi
}

/// SWAR conversion of 16 packed 2-bit linear indices `[0,1,2,3]` -> BC1 codes `[0,2,3,1]`.
#[inline(always)]
pub(crate) fn swar_bc1_code(ix: u32) -> u32 {
    let lo = (ix >> 1) & 0x5555_5555;
    let hi = (ix ^ (ix << 1)) & 0xaaaa_aaaa;
    lo | hi
}

/// SWAR addition of 16 packed 3-bit lanes modulo 8 (in bits `0..48`).
#[inline(always)]
pub(crate) fn swar_add3(a: u64, b: u64) -> u64 {
    let sum_lo = (a & M3_LO2) + (b & M3_LO2);
    let sum_hi = (a ^ b) & M3_HI1;
    sum_lo ^ sum_hi
}

/// SWAR conversion of 16 packed 3-bit linear indices `[0..=7]` -> BC4 codes `[0,2,3,4,5,6,7,1]`.
#[inline(always)]
pub(crate) fn swar_bc4_code(ix: u64) -> u64 {
    let nz = (ix | (ix >> 1) | (ix >> 2)) & M3_LSB;
    let s7 = (ix & (ix >> 1) & (ix >> 2)) & M3_LSB;
    swar_add3(ix, nz + s7)
}

#[inline(always)]
pub(crate) fn quads_packed(rank_quad: &[u16; 256], s0: u8, s1: u8, s2: u8, s3: u8) -> u32 {
    u32::from(rank_quad[usize::from(s0)])
        | (u32::from(rank_quad[usize::from(s1)]) << 4)
        | (u32::from(rank_quad[usize::from(s2)]) << 16)
        | (u32::from(rank_quad[usize::from(s3)]) << 20)
}

#[inline(always)]
pub(crate) fn pairs_packed(rank_pair: &[u8; 64], s: &[u8]) -> u64 {
    u64::from(rank_pair[usize::from(s[0] & 63)])
        | (u64::from(rank_pair[usize::from(s[1] & 63)]) << 6)
        | (u64::from(rank_pair[usize::from(s[2] & 63)]) << 12)
        | (u64::from(rank_pair[usize::from(s[3] & 63)]) << 18)
        | (u64::from(rank_pair[usize::from(s[4] & 63)]) << 24)
        | (u64::from(rank_pair[usize::from(s[5] & 63)]) << 30)
        | (u64::from(rank_pair[usize::from(s[6] & 63)]) << 36)
        | (u64::from(rank_pair[usize::from(s[7] & 63)]) << 42)
}

#[inline(always)]
pub(crate) fn write_bc1_color(ep: &[u8; 6], ix: u32, out: &mut [u8]) {
    let c0 = (u16::from(ep[0]) << 11) | (u16::from(ep[1]) << 5) | u16::from(ep[2]);
    let c1 = (u16::from(ep[3]) << 11) | (u16::from(ep[4]) << 5) | u16::from(ep[5]);
    let bits = swar_bc1_code(ix);
    let block = u64::from(c0) | (u64::from(c1) << 16) | (u64::from(bits) << 32);
    out[..8].copy_from_slice(&block.to_le_bytes());
}

#[inline(always)]
pub(crate) fn write_bc4_alpha(e0: u8, e1: u8, ix: u64, out: &mut [u8]) {
    let bits = swar_bc4_code(ix);
    let block = u64::from(e0 ^ 0x80) | (u64::from(e1 ^ 0x80) << 8) | (bits << 16);
    out[..8].copy_from_slice(&block.to_le_bytes());
}

#[inline(never)]
pub(crate) fn decode_bc1(src: &[u8], dst: &mut [u8], t: &Tables) -> Result<(), Error> {
    let mut lanes = [Lane::new(dst.len() / 8); 12];
    let mut src_pos = 0usize;
    let mut strip_buf = [[0u8; 12]; STRIP];
    let mut history = [Bc1Entry::default(); HISTORY];
    let zero = Bc1Entry::default();
    let dict = &t.bc1;
    let rank1 = &t.rank1_quad;
    let mut block_base = 0usize;

    for out_strip in dst.chunks_mut(STRIP * 8) {
        let n = out_strip.len() / 8;
        let recs = &mut strip_buf[..n];
        lanes_strip::<12, 1, 12>(t, &BC1_WIDTHS, &mut lanes, src, &mut src_pos, recs)?;
        for (k, (s, out)) in recs.iter().zip(out_strip.chunks_exact_mut(8)).enumerate() {
            let i = block_base + k;
            let (ep_ref, ix_ref) = references_unpaired(s);
            let er = &pick(i, ep_ref, &history, dict, &zero).ep;
            let ir = pick(i, ix_ref, &history, dict, &zero).ix;
            let ep = [
                er[0].wrapping_add(zz_u8(s[2])) & 0x1f,
                er[1].wrapping_add(zz_u8(s[3])) & 0x3f,
                er[2].wrapping_add(zz_u8(s[4])) & 0x1f,
                er[3].wrapping_add(zz_u8(s[5])) & 0x1f,
                er[4].wrapping_add(zz_u8(s[6])) & 0x3f,
                er[5].wrapping_add(zz_u8(s[7])) & 0x1f,
            ];
            let ix = swar_add2(ir, quads_packed(rank1, s[8], s[9], s[10], s[11]));
            history[i & (HISTORY - 1)] = Bc1Entry { ep, ix };
            write_bc1_color(&ep, ix, out);
        }
        block_base += n;
    }
    Ok(())
}

/// BC2 has explicit 4-bit alpha, predicted with the endpoints, and an
/// independent colour-index reference. Unlike BC3 it uses fifteen lanes.
#[inline(never)]
pub(crate) fn decode_bc2(src: &[u8], dst: &mut [u8], t: &Tables) -> Result<(), Error> {
    let mut lanes = [Lane::new(dst.len() / 16 * 2); 15];
    let mut src_pos = 0;
    let mut strip_buf = [[0u8; 30]; STRIP];
    let zero = ([0u8; 16], [0u8; 6], [0u8; 16]);
    let mut history = [zero; HISTORY];
    let mut block_base = 0;
    for out_strip in dst.chunks_mut(STRIP * 16) {
        let n = out_strip.len() / 16;
        let recs = &mut strip_buf[..n];
        lanes_strip::<15, 2, 30>(t, &BC2_WIDTHS, &mut lanes, src, &mut src_pos, recs)?;
        for (k, (s, out)) in recs.iter().zip(out_strip.chunks_exact_mut(16)).enumerate() {
            let i = block_base + k;
            let (er, xr) = references_paired(s);
            let ep = *pick(i, er, &history, &bc2_tables::DICTIONARY, &zero);
            let ix = *pick(i, xr, &history, &bc2_tables::DICTIONARY, &zero);
            let mut state = zero;
            let mut alpha = 0u64;
            for p in 0..16 {
                state.0[p] = ep.0[p].wrapping_add(zz_u8(s[4 + p])) & 15;
                alpha |= u64::from(state.0[p] ^ 8) << (4 * p);
            }
            for c in 0..3 {
                let bits = if c == 1 { 6 } else { 5 };
                for e in 0..2 {
                    let p = 3 * e + c;
                    state.1[p] = ep.1[p].wrapping_add(zz_u8(s[20 + 2 * c + e])) & ((1 << bits) - 1);
                }
            }
            for q in 0..4 {
                let base = (q >> 1) * 8 + (q & 1) * 2;
                for (k, offset) in [0, 1, 4, 5].into_iter().enumerate() {
                    let p = base + offset;
                    state.2[p] = ix.2[p].wrapping_add(bc2_tables::RANK[usize::from(s[26 + q])][k]) & 3;
                }
            }
            out[..8].copy_from_slice(&alpha.to_le_bytes());
            write_bc1_color(&state.1, pack_ix2(&state.2), &mut out[8..]);
            history[i & (HISTORY - 1)] = state;
        }
        block_base += n;
    }
    Ok(())
}

#[inline(never)]
pub(crate) fn decode_bc3(src: &[u8], dst: &mut [u8], t: &Tables) -> Result<(), Error> {
    let mut lanes = [Lane::new(dst.len() / 16 * 2); 12];
    let mut src_pos = 0usize;
    let mut strip_buf = [[0u8; 24]; STRIP];
    let mut history = [Bc3Entry::default(); HISTORY];
    let zero = Bc3Entry::default();
    let dict = &t.bc3;
    let rank3a = &t.rank3a_pair;
    let rank3c = &t.rank3c_quad;
    let mut block_base = 0usize;

    for out_strip in dst.chunks_mut(STRIP * 16) {
        let n = out_strip.len() / 16;
        let recs = &mut strip_buf[..n];
        lanes_strip::<12, 2, 24>(t, &BC3_WIDTHS, &mut lanes, src, &mut src_pos, recs)?;
        for (k, (s, out)) in recs.iter().zip(out_strip.chunks_exact_mut(16)).enumerate() {
            let i = block_base + k;
            let (ep_ref, ix_ref) = references_paired(s);
            let er = &pick(i, ep_ref, &history, dict, &zero).ep;
            let ir = pick(i, ix_ref, &history, dict, &zero);
            let ep = [
                er[0].wrapping_add(zz_u8(s[14])) & 0x1f,
                er[1].wrapping_add(zz_u8(s[16])) & 0x3f,
                er[2].wrapping_add(zz_u8(s[18])) & 0x1f,
                er[3].wrapping_add(zz_u8(s[15])) & 0x1f,
                er[4].wrapping_add(zz_u8(s[17])) & 0x3f,
                er[5].wrapping_add(zz_u8(s[19])) & 0x1f,
                er[6].wrapping_add(zz_u8(s[4])),
                er[7].wrapping_add(zz_u8(s[5])),
            ];
            let ix_a = swar_add3(ir.ix_a, pairs_packed(rank3a, &s[6..14]));
            let ix_c = swar_add2(ir.ix_c, quads_packed(rank3c, s[20], s[21], s[22], s[23]));
            history[i & (HISTORY - 1)] = Bc3Entry { ep, ix_a, ix_c };
            write_bc4_alpha(ep[6], ep[7], ix_a, &mut out[..8]);
            let ep_c = [ep[0], ep[1], ep[2], ep[3], ep[4], ep[5]];
            write_bc1_color(&ep_c, ix_c, &mut out[8..16]);
        }
        block_base += n;
    }
    Ok(())
}

#[inline(never)]
pub(crate) fn decode_bc4(src: &[u8], dst: &mut [u8], t: &Tables) -> Result<(), Error> {
    let mut lanes = [Lane::new(dst.len() / 8); 12];
    let mut src_pos = 0usize;
    let mut strip_buf = [[0u8; 12]; STRIP];
    let mut history = [Bc4Entry::default(); HISTORY];
    let zero = Bc4Entry::default();
    let dict = &t.bc4;
    let rank4 = &t.rank4_pair;
    let mut block_base = 0usize;

    for out_strip in dst.chunks_mut(STRIP * 8) {
        let n = out_strip.len() / 8;
        let recs = &mut strip_buf[..n];
        lanes_strip::<12, 1, 12>(t, &BC4_WIDTHS, &mut lanes, src, &mut src_pos, recs)?;
        for (k, (s, out)) in recs.iter().zip(out_strip.chunks_exact_mut(8)).enumerate() {
            let i = block_base + k;
            let (ep_ref, ix_ref) = references_unpaired(s);
            let er = &pick(i, ep_ref, &history, dict, &zero).ep;
            let ir = pick(i, ix_ref, &history, dict, &zero).ix;
            let ep = [
                er[0].wrapping_add(zz_u8(s[2])),
                er[1].wrapping_add(zz_u8(s[3])),
            ];
            let ix = swar_add3(ir, pairs_packed(rank4, &s[4..12]));
            history[i & (HISTORY - 1)] = Bc4Entry { ep, ix };
            write_bc4_alpha(ep[0], ep[1], ix, out);
        }
        block_base += n;
    }
    Ok(())
}

#[inline(never)]
pub(crate) fn decode_bc5(src: &[u8], dst: &mut [u8], t: &Tables) -> Result<(), Error> {
    let mut lanes = [Lane::new(dst.len() / 16 * 2); 12];
    let mut src_pos = 0usize;
    let mut strip_buf = [[0u8; 24]; STRIP];
    let mut history = [Bc5Entry::default(); HISTORY];
    let zero = Bc5Entry::default();
    let dict = &t.bc5;
    let rank5 = &t.rank5_pair;
    let mut block_base = 0usize;

    for out_strip in dst.chunks_mut(STRIP * 16) {
        let n = out_strip.len() / 16;
        let recs = &mut strip_buf[..n];
        lanes_strip::<12, 2, 24>(t, &BC5_WIDTHS, &mut lanes, src, &mut src_pos, recs)?;
        for (k, (s, out)) in recs.iter().zip(out_strip.chunks_exact_mut(16)).enumerate() {
            let i = block_base + k;
            let (ep_ref, ix_ref) = references_paired(s);
            let er = &pick(i, ep_ref, &history, dict, &zero).ep;
            let ir = pick(i, ix_ref, &history, dict, &zero);
            let ep = [
                er[0].wrapping_add(zz_u8(s[4])),
                er[1].wrapping_add(zz_u8(s[5])),
                er[2].wrapping_add(zz_u8(s[6])),
                er[3].wrapping_add(zz_u8(s[7])),
            ];
            let ix0 = swar_add3(ir.ix0, pairs_packed(rank5, &s[8..16]));
            let ix1 = swar_add3(ir.ix1, pairs_packed(rank5, &s[16..24]));
            history[i & (HISTORY - 1)] = Bc5Entry { ep, ix0, ix1 };
            write_bc4_alpha(ep[0], ep[1], ix0, &mut out[..8]);
            write_bc4_alpha(ep[2], ep[3], ix1, &mut out[8..16]);
        }
        block_base += n;
    }
    Ok(())
}
