//! The console's ray-tracing node test, `image_bvh_intersect_ray` and
//! `image_bvh64_intersect_ray`, as inline DXIL: the host has no instruction
//! that tests one ray against one node of the title's own structures.
//!
//! [`crate::bvh`] says what the instruction computes and is the reference:
//! the code made here does the same float operations in the same order
//! (DXIL float operations carry no fast-math flags, so the host may not
//! reorder or fuse them), and the tests in `intersect_tests.rs` run it on
//! the card against the reference.
//!
//! The title's nodes are in title memory, named by address: they are read
//! through the host's copies of title memory ([`Lower::memory`]), one look
//! in its directory per node (a second one only for a 128-byte box node
//! that ends a 64 KiB page, [`Lower::bvh_second_words`]).
//!
//! Shape of the code, under the instruction's lane guard:
//!
//! ```text
//! kind = pointer & 7
//! box (4, 5):  4 child pointers; 24 box floats (kind 5) or 24 halves widened (kind 4);
//!              four slab tests; the sorting network
//! triangle (0-3): the id dword, three vertices at the bytes it names; the watertight test
//! other (6, 7): all ones (-1, as the hardware returns)
//! ```
//!
//! Each lane reads only the dwords its node's kind needs: 28 for a 32-bit
//! box node, 16 for a 16-bit one, 10 for a triangle.

#[path = "intersect/ops.rs"]
mod ops;

use super::{Attr, Bin, Fields, Inst, Lower, Operand, Reg, Term, V, Why, flags, pred};
use crate::bvh;
use crate::resource::BvhNodes;

#[cfg(test)]
thread_local! {
    /// The tests' stand-in for title memory ([`Lower::bvh_memory`]): a
    /// heap slot holding a raw buffer, and the title address of its first
    /// byte. (The card tests have no host to keep copies of title memory
    /// and their directory.)
    pub(in crate::emit) static TEST_MEMORY: std::cell::Cell<Option<(u32, u64)>> =
        const { std::cell::Cell::new(None) };
    /// The tests' way to translate as with `VICTORY_BVH_NO_HIT=1`
    /// ([`no_hit`]).
    pub(in crate::emit) static TEST_NO_HIT: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// The tests' way to translate as with `VICTORY_BVH_MISS=1`
    /// ([`bvh_miss`]).
    pub(in crate::emit) static TEST_MISS: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

thread_local! {
    /// Whether the program being translated traces shadow rays
    /// ([`occlusion_program`]); set by [`crate::emit::translate`] for each
    /// container, as `lower::pair::PROGRAM_KEY` is.
    pub(in crate::emit) static OCCLUSION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Notes whether `container` is a program of the title's shadow rays
/// ([`OCCLUSION`]), before it is translated.
pub(in crate::emit) fn note_program(container: &[u8]) {
    OCCLUSION.set(occlusion_program(container));
}

/// Whether a program's rays are shadow rays: `CS_RaytraceShadows_*` (the
/// `_Mixed` variant, `0873f80dd84a3c5c`, among them). Such a program marks a
/// ray occluded only when its walk ends on a triangle (it writes the ray's
/// entry, with bit 15 set, on a hit and leaves it as it was otherwise), so
/// with [`bvh_miss`] or [`no_hit`] every ray it traces counts as unshadowed.
/// It traces one ray in a block of pixels at a jittered place (16 by 16 in the
/// pictures of 2026-11-30), and in shade each of them came out lit: after the
/// title's filter, a regular grid of white dots on walls, skin and clothes in
/// the shade (run v10v, a balcony at dusk). `VICTORY_SHADOW_RAYS_LIT=1`: as
/// before, its rays miss too.
pub(in crate::emit) fn occlusion_program(container: &[u8]) -> bool {
    const NAME: &[u8] = b"CS_RaytraceShadows";
    !shadow_rays_lit() && container.windows(NAME.len()).any(|w| w == NAME)
}

/// `VICTORY_SHADOW_RAYS_LIT=1`: shadow rays miss every node as other rays do
/// while the structures are not built ([`occlusion_program`]). Part of the
/// translation: the shader cache keys on it.
fn shadow_rays_lit() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SHADOW_RAYS_LIT").is_some_and(|v| v == "1"))
}

/// The pointer a box of a shadow program gives as its one child while the
/// structures are not built ([`OCCLUSION`]): a triangle (kind 0) one node
/// past the structure's start, so in memory the structure holds (the
/// program reads the triangle's flags itself) and not 0, which the title's
/// walk takes for "no hit".
const OCCLUDER: u32 = 8;

/// Where along the ray the stand-in triangle is hit: just short of the ray's
/// end, so past its start (which the walk takes as the least distance), and
/// never at infinity.
const OCCLUDER_AT: f32 = 0.996;

/// Whether a node test answers "no hit" and reads nothing
/// (opt-in via `VICTORY_BVH_NO_HIT=1`; off by default; never active with
/// `VICTORY_BVH_BUILDER=1`).
///
/// With the structure builder off, ray-traced passes still run and walk
/// unrehydrated packed memory. Answering no hit lets every ray leave on its
/// first node test without loading `SLOT_MEMORY` or touching `SLOT_FAULTS`.
/// Ported from `fxceless/victory-fork`.
fn no_hit() -> bool {
    // Unit tests opt in via `TEST_NO_HIT` so existing traversal tests keep
    // running the full node test without environment mutation.
    #[cfg(test)]
    {
        TEST_NO_HIT.get()
    }
    #[cfg(not(test))]
    {
        crate::emit::bvh_no_hit()
    }
}

/// Where the instruction's node is.
#[derive(Clone, Copy)]
pub(crate) enum NodeAt {
    /// At this byte of a raw buffer of the host.
    Buffer { handle: V, byte: V },
    /// In title memory: the raw view of the host copy holding the node's
    /// first 64 bytes and the node's byte in it ([`Lower::bvh_memory`]),
    /// the node's address, for the second half of a 128-byte node, and
    /// whether there is a copy.
    Memory { handle: V, byte: V, low: V, high: V, mapped: V },
}

/// The ray operands, as floats.
pub(crate) struct Ray {
    extent: V,
    origin: [V; 3],
    direction: [V; 3],
    inverse: [V; 3],
}

/// `VICTORY_BVH_MISS=1`: the node test misses every node. While the title's
/// structure builder is off its structures are never built, and a walk of
/// what lies in their memory brings back garbage light (purple/magenta on
/// plants). Ported from rorodev6's victory-nvidia-megafork. Lowered as
/// [`no_hit`] is: a box returns no child, anything else the triangle miss,
/// and nothing is read, so a walk ends at its first node.
/// Part of the translation: the shader cache keys on it
/// ([`crate::emit::bvh_miss`]).
pub(in crate::emit) fn bvh_miss() -> bool {
    #[cfg(test)]
    if TEST_MISS.get() {
        return true;
    }
    // With `VICTORY_HW_RT=1` (`hw_rt`) the title's builder is ours and never
    // runs: the console-format structures are never written, and a loop left
    // unlifted that walked them would read memory nobody filled (garbage
    // nodes, a walk that may not end: a device removal). So it always misses,
    // whatever `VICTORY_BVH_MISS` says (`victory-gpu`'s `hwrt::requested`
    // says so once if `VICTORY_BVH_MISS=0` was asked).
    if crate::emit::hw_rt() {
        return true;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // Never while the title's own builder runs (VICTORY_BVH_BUILDER=1, the F1
    // menu's ray tracing): then the structures are real.
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_BVH_MISS").is_some_and(|v| v == "1")
            && !std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1")
    })
}
