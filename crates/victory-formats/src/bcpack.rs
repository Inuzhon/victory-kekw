//! BCPack: lossless packing of BC1-BC7 block streams, as the console's
//! DirectStorage hardware unpacks them. Decode only, BC1 through BC7.
//!
//! A packed stream has no header. It is 12, 15 or 16 interleaved rANS *lanes*;
//! each lane is a run of fragments (header byte, length, payload) coded with
//! one of 128 static models, and a fixed schedule decides which lane takes
//! the next input byte. The lanes' symbols form one record per block: two
//! back references (to one of the last 256 blocks, or to a per-format
//! dictionary that stands in for blocks -1 to -255) and the residuals of the
//! endpoints and indices against them. The models, the index rank tables,
//! the BC7 control codes and the dictionaries are constants of the format,
//! kept in `bcpack-tables.bin` beside this file ([`Tables::builtin`]); BC2 constants are in
//! `bcpack_bc2_tables.rs`. See `docs/bcpack.md` for provenance and checks.

use std::fmt;

mod tables;
mod bc;
mod bc67;

pub(crate) use tables::*;
pub(crate) use bc::*;
pub(crate) use bc67::*;

#[path = "bcpack_bc2_tables.rs"]
mod bc2_tables;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(pub &'static str);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BCPack: {}", self.0)
    }
}

impl std::error::Error for Error {}

pub(crate) const MODELS: usize = 128;
pub(crate) const BUCKETS: usize = 9;
pub(crate) const HISTORY: usize = 256;
pub(crate) const DICTIONARY: usize = 255;
/// Blocks decoded per L1-resident strip.
pub(crate) const STRIP: usize = 256;
/// rANS: decode while the state is above this, read while below.
pub(crate) const LOW: u32 = 1 << 24;
/// Input bytes per schedule round.
pub(crate) const ROUND_BYTES: usize = 8;
/// Sentinel for an absent byte in `Lane::latch` and `Lane::out`.
pub(crate) const NONE: i16 = -1;

/// Bytes of the table file (see [`Tables::parse`]).
pub const TABLES_SIZE: usize = MODELS * BUCKETS * 2
    + 256
    + 64
    + 256
    + 64
    + 64
    + 512 * 2
    + DICTIONARY * (6 + 16 + 8 + 32 + 2 + 16 + 4 + 32 + 25 + 33 + 50 + 66);

/// Spreads 4 bits into even bit positions (0, 2, 4, 6).
pub(crate) const SPREAD4: [u8; 16] = {
    let mut t = [0u8; 16];
    let mut v = 0usize;
    while v < 16 {
        let mut out = 0u8;
        let mut k = 0;
        while k < 4 {
            out |= (((v >> k) & 1) as u8) << (2 * k);
            k += 1;
        }
        t[v] = out;
        v += 1;
    }
    t
};

/// Spreads 8 bits into even bit positions (0, 2, ..., 14).
pub(crate) const SPREAD8: [u16; 256] = {
    let mut t = [0u16; 256];
    let mut v = 0usize;
    while v < 256 {
        let lo = SPREAD4[v & 15] as u16;
        let hi = SPREAD4[v >> 4] as u16;
        t[v] = lo | (hi << 8);
        v += 1;
    }
    t
};

/// For each byte, its `[even, odd]` bit-deinterleaved 4-bit zigzag-decoded residuals (`-8..=7`).
pub(crate) const NIBBLES: [[i8; 2]; 256] = {
    let mut t = [[0i8; 2]; 256];
    let mut b = 0usize;
    while b < 256 {
        let mut even = 0u8;
        let mut odd = 0u8;
        let mut k = 0;
        while k < 4 {
            even |= (((b >> (2 * k)) & 1) as u8) << k;
            odd |= (((b >> (2 * k + 1)) & 1) as u8) << k;
            k += 1;
        }
        let ze = ((even >> 1) as i8) ^ -((even & 1) as i8);
        let zo = ((odd >> 1) as i8) ^ -((odd & 1) as i8);
        t[b] = [ze, zo];
        b += 1;
    }
    t
};

/// SWAR masks for 16 packed 3-bit lanes in bits `0..48` of a `u64`.
pub(crate) const M3_LO2: u64 = 0o3333_3333_3333_3333;
pub(crate) const M3_HI1: u64 = 0o4444_4444_4444_4444;
pub(crate) const M3_LSB: u64 = 0o1111_1111_1111_1111;

/// Per-bucket rANS decode metadata (16 bytes, power-of-2 stride).
///
/// Bucket 0 is folded branchlessly into the general formula:
/// - `b == 0`: `eff_start = 1`, `eff_freq = freq[0] - 1`, `base_sym = 0`, `recip = 0`.
///   Even when `slot == 0`, `offset = slot.wrapping_sub(1) = 0xffff_ffff`,
///   `q = ((offset * 0) >> 32) = 0`, `sym = 0`, `rem = offset = slot.wrapping_sub(1)`.
/// - `b >= 1`: `eff_start = start[b]`, `eff_freq = freq[b]`, `base_sym = 1 << (b - 1)`,
///   `recip = ceil(2^32 / freq[b])`.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(crate) struct BucketEntry {
    recip: u64,
    eff_start: u16,
    eff_freq: u16,
    /// `start[b + 1] - 1`, or `65535` for the last used bucket and unused tail.
    last_slot: u16,
    base_sym: u8,
    _pad: u8,
}

/// Cache-packed per-model rANS lookup table (512 bytes, cache-line aligned).
///
/// `buckets` has 16 entries (9 used + 7 sentinel tail) so `(b & 15)` eliminates
/// bounds checks and aligns the whole struct to 512 bytes.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
pub(crate) struct ModelTable {
    buckets: [BucketEntry; 16],
    /// Bucket index of the first slot of each 256-slot window.
    window: [u8; 256],
}

impl Default for ModelTable {
    fn default() -> Self {
        Self {
            buckets: [BucketEntry::default(); 16],
            window: [0; 256],
        }
    }
}

/// Precomputed BC7 control-word metadata (avoids per-block mode/rotation/anchor work).
#[derive(Clone, Copy, Default)]
pub(crate) struct Ctrl7Meta {
    ctrl: u16,
    header_bits: u16,
    anchor_mask: u16,
    header_len: u8,
    mode: u8,
    subsets: u8,
    columns: u8,
    has_pbits: bool,
    idx_bits: [u8; 2],
    prec: [u8; 4],
    order: [u8; 4],
}

/// Packed history/dictionary entries for plain formats.
#[derive(Clone, Copy, Default)]
pub(crate) struct Bc1Entry {
    ep: [u8; 6],
    /// 16 2-bit indices packed in bits `0..32` (`2 * p`).
    ix: u32,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Bc3Entry {
    ep: [u8; 8],
    /// 16 3-bit alpha indices packed in bits `0..48` (`3 * p`).
    ix_a: u64,
    /// 16 2-bit colour indices packed in bits `0..32` (`2 * p`).
    ix_c: u32,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Bc4Entry {
    ep: [u8; 2],
    /// 16 3-bit indices packed in bits `0..48` (`3 * p`).
    ix: u64,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Bc5Entry {
    ep: [u8; 4],
    /// 16 3-bit red indices packed in bits `0..48` (`3 * p`).
    ix0: u64,
    /// 16 3-bit green indices packed in bits `0..48` (`3 * p`).
    ix1: u64,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Bc6Ep {
    /// Endpoint 0 R G B, then endpoints 1-3, left-aligned and biased.
    e: [[u16; 3]; 4],
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Bc6Ix {
    mode: u8,
    ix: [i16; 16],
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Bc7Ep {
    ctrl: u16,
    /// Per subset: R0 R1 G0 G1 B0 B1 A0 A1, left-aligned.
    rows: [[u16; 8]; 3],
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Bc7Ix {
    bits: [u8; 2],
    ix: [[i16; 16]; 2],
}

/// The format's constant tables.
pub struct Tables {
    models: Box<[ModelTable; MODELS]>,
    /// Pre-positioned 2x2 quad masks (`bits 0..4` and `bits 8..12`) for BC1/BC3c.
    rank1_quad: [u16; 256],
    /// Pre-packed 2x3-bit pair masks (`bits 0..6`) for BC3a/BC4/BC5.
    rank3a_pair: [u8; 64],
    rank3c_quad: [u16; 256],
    rank4_pair: [u8; 64],
    rank5_pair: [u8; 64],
    ctrl7_meta: Box<[Ctrl7Meta; 512]>,
    bc1: Vec<Bc1Entry>,
    bc3: Vec<Bc3Entry>,
    bc4: Vec<Bc4Entry>,
    bc5: Vec<Bc5Entry>,
    bc6: Vec<(Bc6Ep, Bc6Ix)>,
    bc7: Vec<(Bc7Ep, Bc7Ix)>,
}

pub(crate) struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
}

impl Tables {

}

/// Unpacks `src` (BC number `bc`, 1 through 7) into `dst`, whose length gives
/// the block count. The stream carries no size: zero padding may follow the
/// terminal lane states. Truncation, invalid states and nonzero tails are errors.
/// On error, earlier strips may already have been written to `dst`.
pub fn decode(bc: u8, src: &[u8], dst: &mut [u8], tables: &Tables) -> Result<(), Error> {
    let block = match bc {
        1 | 4 => 8,
        2 | 3 | 5 | 6 | 7 => 16,
        _ => return Err(Error("unsupported BC format")),
    };
    if dst.is_empty() || !dst.len().is_multiple_of(block) {
        return Err(Error("destination is not a whole number of blocks"));
    }
    match bc {
        1 => decode_bc1(src, dst, tables),
        2 => decode_bc2(src, dst, tables),
        3 => decode_bc3(src, dst, tables),
        4 => decode_bc4(src, dst, tables),
        5 => decode_bc5(src, dst, tables),
        6 => decode_bc6(src, dst, tables),
        _ => decode_bc7(src, dst, tables),
    }
}

// Lanes.

pub(crate) const BC1_WIDTHS: [u8; 12] = [7, 7, 4, 5, 4, 4, 5, 4, 7, 7, 7, 7];
pub(crate) const BC2_WIDTHS: [u8; 15] = [3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 4, 5, 4, 7, 7];
pub(crate) const BC3_WIDTHS: [u8; 12] = [3, 3, 7, 5, 5, 5, 5, 4, 5, 4, 7, 7];
pub(crate) const BC4_WIDTHS: [u8; 12] = [7, 7, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5];
pub(crate) const BC5_WIDTHS: [u8; 12] = [3, 3, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5];
pub(crate) const BC6_WIDTHS: [u8; 16] = [3, 3, 7, 7, 7, 4, 4, 4, 5, 5, 5, 7, 7, 7, 7, 4];
pub(crate) const BC7_WIDTHS: [u8; 16] = [3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4];

/// A complete lane tracks its output budget independently. Finished lanes must
/// stop asking for bytes while other lanes drain their final symbols.
#[derive(Clone, Copy)]
pub(crate) struct Lane {
    phase: u8, // 0/1/2 header, 3 payload, 4 drain, 5 finished
    model: u8,
    x: u32,
    left: u32,
    remaining: usize,
    reset: bool,
    long: bool,
    zeros: u8,
    latch: i16,
    out: i16,
}

impl Lane {

}

// Block reconstruction helpers.

// Specialized strip-streaming decoders for BC1, BC3, BC4, BC5.

/// Fast two-word little-endian bit writer for one 128-bit block.
#[derive(Default)]
pub(crate) struct Bits {
    lo: u64,
    hi: u64,
    at: u32,
}

impl Bits {

}

// BC7.

/// Public BC7 anchor indices: second subset of two; second and third of three.
pub(crate) const ANCHOR2: [u8; 64] = [
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 2, 8, 2, 2, 8, 8, 15, 2, 8,
    2, 2, 8, 8, 2, 2, 15, 15, 6, 8, 2, 8, 15, 15, 2, 8, 2, 2, 2, 15, 15, 6, 6, 2, 6, 8, 15, 15, 2,
    2, 15, 15, 15, 15, 15, 2, 2, 15,
];
pub(crate) const ANCHOR3A: [u8; 64] = [
    3, 3, 15, 15, 8, 3, 15, 15, 8, 8, 6, 6, 6, 5, 3, 3, 3, 3, 8, 15, 3, 3, 6, 10, 5, 8, 8, 6, 8, 5,
    15, 15, 8, 15, 3, 5, 6, 10, 8, 15, 15, 3, 15, 5, 15, 15, 15, 15, 3, 15, 5, 5, 5, 8, 5, 10, 5,
    10, 8, 13, 15, 12, 3, 3,
];
pub(crate) const ANCHOR3B: [u8; 64] = [
    15, 8, 8, 3, 15, 15, 3, 8, 15, 15, 15, 15, 15, 15, 15, 8, 15, 8, 15, 3, 15, 8, 15, 8, 3, 15, 6,
    10, 15, 15, 10, 8, 15, 3, 15, 10, 10, 8, 9, 10, 6, 15, 8, 15, 3, 6, 6, 8, 15, 3, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 3, 15, 15, 8,
];

/// Endpoint bits of R G B A per mode (public), before p-bits and rotation.
pub(crate) const BC7_BITS: [[u8; 4]; 8] = [
    [4, 4, 4, 0],
    [6, 6, 6, 0],
    [5, 5, 5, 0],
    [7, 7, 7, 0],
    [5, 5, 5, 6],
    [7, 7, 7, 8],
    [7, 7, 7, 7],
    [5, 5, 5, 5],
];
/// Index bits of the primary and secondary sets per mode.
pub(crate) const BC7_INDEX: [[u8; 2]; 8] = [
    [3, 0],
    [3, 0],
    [2, 0],
    [2, 0],
    [3, 2],
    [2, 2],
    [4, 0],
    [2, 0],
];

pub(crate) const fn pbits(mode: u16) -> bool {
    matches!(mode, 0 | 1 | 3 | 6 | 7)
}

/// Channel rotation bits; only BC7 modes 4 and 5 have a rotation field.
pub(crate) const fn rotation(ctrl: u16) -> usize {
    if matches!(ctrl & 7, 4 | 5) {
        ((ctrl >> 3) & 3) as usize
    } else {
        0
    }
}

// BC6H.

/// Bits of endpoint 0, then of the other endpoints' R, G, B, per mode 1-14.
pub(crate) const BC6_BITS: [[u8; 4]; 15] = [
    [0; 4],
    [10, 5, 5, 5],
    [7, 6, 6, 6],
    [11, 5, 4, 4],
    [11, 4, 5, 4],
    [11, 4, 4, 5],
    [9, 5, 5, 5],
    [8, 6, 5, 5],
    [8, 5, 6, 5],
    [8, 5, 5, 6],
    [6, 6, 6, 6],
    [10, 10, 10, 10],
    [11, 9, 9, 9],
    [12, 8, 8, 8],
    [16, 4, 4, 4],
];
/// Mode code and its width, modes 1-14.
pub(crate) const BC6_CODE: [(u64, u32); 15] = [
    (0, 0),
    (0, 2),
    (1, 2),
    (2, 5),
    (6, 5),
    (10, 5),
    (14, 5),
    (18, 5),
    (22, 5),
    (26, 5),
    (30, 5),
    (3, 5),
    (7, 5),
    (11, 5),
    (15, 5),
];

/// A run of the public BC6H layout: `len` bits of channel `ch` (0-2; 3 is
/// the partition) of endpoint `ep`, from bit `first` up.
#[derive(Clone, Copy)]
pub(crate) struct Run {
    ch: u8,
    ep: u8,
    first: u8,
    len: u8,
}

pub(crate) const fn r(ch: u8, ep: u8, first: u8, len: u8) -> Run {
    Run { ch, ep, first, len }
}

pub(crate) const R: u8 = 0;
pub(crate) const G: u8 = 1;
pub(crate) const B: u8 = 2;
pub(crate) const D: Run = r(3, 0, 0, 5);

/// The header after the mode bits, per mode 1-14. Modes 13 and 14 write the
/// high base bits in ascending order (what the console's packer does).
#[rustfmt::skip]
pub(crate) const BC6_LAYOUT: [&[Run]; 15] = [
    &[],
    &[
        r(G, 2, 4, 1), r(B, 2, 4, 1), r(B, 3, 4, 1), r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10),
        r(R, 1, 0, 5), r(G, 3, 4, 1), r(G, 2, 0, 4), r(G, 1, 0, 5), r(B, 3, 0, 1), r(G, 3, 0, 4),
        r(B, 1, 0, 5), r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 5), r(B, 3, 2, 1), r(R, 3, 0, 5),
        r(B, 3, 3, 1), D,
    ],
    &[
        r(G, 2, 5, 1), r(G, 3, 4, 1), r(G, 3, 5, 1), r(R, 0, 0, 7), r(B, 3, 0, 1), r(B, 3, 1, 1),
        r(B, 2, 4, 1), r(G, 0, 0, 7), r(B, 2, 5, 1), r(B, 3, 2, 1), r(G, 2, 4, 1), r(B, 0, 0, 7),
        r(B, 3, 3, 1), r(B, 3, 5, 1), r(B, 3, 4, 1), r(R, 1, 0, 6), r(G, 2, 0, 4), r(G, 1, 0, 6),
        r(G, 3, 0, 4), r(B, 1, 0, 6), r(B, 2, 0, 4), r(R, 2, 0, 6), r(R, 3, 0, 6), D,
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 5), r(R, 0, 10, 1), r(G, 2, 0, 4),
        r(G, 1, 0, 4), r(G, 0, 10, 1), r(B, 3, 0, 1), r(G, 3, 0, 4), r(B, 1, 0, 4), r(B, 0, 10, 1),
        r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 5), r(B, 3, 2, 1), r(R, 3, 0, 5), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 4), r(R, 0, 10, 1), r(G, 3, 4, 1),
        r(G, 2, 0, 4), r(G, 1, 0, 5), r(G, 0, 10, 1), r(G, 3, 0, 4), r(B, 1, 0, 4), r(B, 0, 10, 1),
        r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 4), r(B, 3, 0, 1), r(B, 3, 2, 1), r(R, 3, 0, 4),
        r(G, 2, 4, 1), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 4), r(R, 0, 10, 1), r(B, 2, 4, 1),
        r(G, 2, 0, 4), r(G, 1, 0, 4), r(G, 0, 10, 1), r(B, 3, 0, 1), r(G, 3, 0, 4), r(B, 1, 0, 5),
        r(B, 0, 10, 1), r(B, 2, 0, 4), r(R, 2, 0, 4), r(B, 3, 1, 1), r(B, 3, 2, 1), r(R, 3, 0, 4),
        r(B, 3, 4, 1), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 9), r(B, 2, 4, 1), r(G, 0, 0, 9), r(G, 2, 4, 1), r(B, 0, 0, 9), r(B, 3, 4, 1),
        r(R, 1, 0, 5), r(G, 3, 4, 1), r(G, 2, 0, 4), r(G, 1, 0, 5), r(B, 3, 0, 1), r(G, 3, 0, 4),
        r(B, 1, 0, 5), r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 5), r(B, 3, 2, 1), r(R, 3, 0, 5),
        r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 8), r(G, 3, 4, 1), r(B, 2, 4, 1), r(G, 0, 0, 8), r(B, 3, 2, 1), r(G, 2, 4, 1),
        r(B, 0, 0, 8), r(B, 3, 3, 1), r(B, 3, 4, 1), r(R, 1, 0, 6), r(G, 2, 0, 4), r(G, 1, 0, 5),
        r(B, 3, 0, 1), r(G, 3, 0, 4), r(B, 1, 0, 5), r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 6),
        r(R, 3, 0, 6), D,
    ],
    &[
        r(R, 0, 0, 8), r(B, 3, 0, 1), r(B, 2, 4, 1), r(G, 0, 0, 8), r(G, 2, 5, 1), r(G, 2, 4, 1),
        r(B, 0, 0, 8), r(G, 3, 5, 1), r(B, 3, 4, 1), r(R, 1, 0, 5), r(G, 3, 4, 1), r(G, 2, 0, 4),
        r(G, 1, 0, 6), r(G, 3, 0, 4), r(B, 1, 0, 5), r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 5),
        r(B, 3, 2, 1), r(R, 3, 0, 5), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 8), r(B, 3, 1, 1), r(B, 2, 4, 1), r(G, 0, 0, 8), r(B, 2, 5, 1), r(G, 2, 4, 1),
        r(B, 0, 0, 8), r(B, 3, 5, 1), r(B, 3, 4, 1), r(R, 1, 0, 5), r(G, 3, 4, 1), r(G, 2, 0, 4),
        r(G, 1, 0, 5), r(B, 3, 0, 1), r(G, 3, 0, 4), r(B, 1, 0, 6), r(B, 2, 0, 4), r(R, 2, 0, 5),
        r(B, 3, 2, 1), r(R, 3, 0, 5), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 6), r(G, 3, 4, 1), r(B, 3, 0, 1), r(B, 3, 1, 1), r(B, 2, 4, 1), r(G, 0, 0, 6),
        r(G, 2, 5, 1), r(B, 2, 5, 1), r(B, 3, 2, 1), r(G, 2, 4, 1), r(B, 0, 0, 6), r(G, 3, 5, 1),
        r(B, 3, 3, 1), r(B, 3, 5, 1), r(B, 3, 4, 1), r(R, 1, 0, 6), r(G, 2, 0, 4), r(G, 1, 0, 6),
        r(G, 3, 0, 4), r(B, 1, 0, 6), r(B, 2, 0, 4), r(R, 2, 0, 6), r(R, 3, 0, 6), D,
    ],
    &[r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 10), r(G, 1, 0, 10), r(B, 1, 0, 10)],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 9), r(R, 0, 10, 1), r(G, 1, 0, 9),
        r(G, 0, 10, 1), r(B, 1, 0, 9), r(B, 0, 10, 1),
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 8), r(R, 0, 10, 2), r(G, 1, 0, 8),
        r(G, 0, 10, 2), r(B, 1, 0, 8), r(B, 0, 10, 2),
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 4), r(R, 0, 10, 6), r(G, 1, 0, 4),
        r(G, 0, 10, 6), r(B, 1, 0, 4), r(B, 0, 10, 6),
    ],
];

#[inline(always)]
pub(crate) const fn bc6_index_bits(mode: u8) -> u8 {
    match mode {
        1..=10 => 3,
        11..=14 => 4,
        _ => 0,
    }
}

#[cfg(test)]
#[path = "bcpack_goldens.rs"]
mod goldens;

#[cfg(test)]
mod tests;
