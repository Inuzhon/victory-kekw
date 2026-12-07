//! Descriptor heap hooks (`VICTORY_HEAP_HOOKS=1`; off unless asked for): the
//! title's view heap is not looked at page by page for what changed; what
//! writes it says which slots it wrote.
//!
//! What the layer does without them (`crate::descriptor::sync_heaps`): the
//! heap's memory is guarded, a write of the title's opens a 64 KiB block, and
//! each round of the heaps' records reads every block opened since, whole,
//! and compares its 2,048 slots with what it saw last (some 127 blocks a
//! frame at 1440p, 27 ms a frame of heap sync over all threads, lane book
//! lb4).
//!
//! What is done here: every store of the title's into the heap is hooked at
//! load (`victory_loader::heap_sites`), and so are the title's `memcpy`,
//! `memmove` and `memset` ([`import`]) and our own writes of records
//! ([`write`], [`copy`]). A hooked write goes through our own view of the
//! heap's pages (`crate::inplace::beside_page`) and notes its 32-byte slots
//! in a journal: a record written, bytes that are no record (the frame
//! allocator's own lists, which live in the same memory), or a slot given
//! back to the title's pool of persistent slots (its first word is then the
//! pool's link). A round of the sync takes the journal ([`take`]) and reads,
//! compares and makes the slots written, no others; it never reads the
//! others.
//!
//! The title's addresses of the heap stay read-only, as a guard: a write that
//! faults there is one no hook took ([`guard_fault`]). It is taken: its
//! instruction, caller, stack and blocks are kept for `heap-writers.tsv`, its
//! block is opened and noted written, and the next sync guards it again, so
//! such writers can be hooked from their trace later. With
//! `VICTORY_HEAP_HOOKS_STRICT=1` the process stops at the first one instead.
//!
//! What else changes the heap's bytes, and how that is taken:
//! - the runtime mapping or unmapping its pages, the kernel or DirectStorage
//!   writing them, our copy-back of what shaders wrote
//!   (`crate::descriptor::host::remapped`, `page_written`): every slot of the
//!   range is noted written ([`changed`]); where what the addresses show
//!   changed, the blocks' ways to our view are forgotten ([`views_gone`]);
//! - a block found not guarded at a round (a change of mapping opened it, a
//!   view of its pages was mapped elsewhere, our own writes at the title's
//!   address): guarded again, and what the watch says was written there is
//!   read ([`reguard`]).
//!
//! The heap shares memory with a buffer of the title's whose host copy the
//! write watch keeps (the frame allocator's memory, 174 MB, of which the
//! heap's last 27 MB are a part). A write through our view does not fault, so
//! each block written is told to the watch before it answers anything about
//! title memory ([`tell_watch`]), as `crate::watch::put_beside` tells it.
//!
//! Ordering: the journal is taken by a round of the heaps' records that
//! begins after the title's submission (`crate::descriptor::begin_sync_heaps`,
//! as before), so every write before the title submitted is in it; the
//! submission goes to the queue only after that round. The host slots are
//! made as before, by the same code: what is new is only which slots are
//! looked at. A slot given back to the pool, or overwritten by the frame
//! allocator's lists, is left showing what it showed: a list still in flight
//! that reads it reads the view it was recorded with, never a link.

use std::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU8, AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};

/// Whether the hooks are asked for.
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // Read once, here: the switch of the heap hooks.
    *ON.get_or_init(|| std::env::var("VICTORY_HEAP_HOOKS").is_ok_and(|v| v.trim() == "1"))
}

/// What the journal says of a slot: a record written (or bytes that may be
/// one), bytes that are no record, a slot given back to the title's pool.
pub const RECORD: u8 = 1;
pub const OTHER: u8 = 2;
pub const FREED: u8 = 3;mod state;
mod adopt;
mod pieces;
mod guard;
mod trace;
mod fault;

pub use state::*;
pub(crate) use adopt::*;
pub use pieces::*;
pub use guard::*;
pub use trace::*;
pub(crate) use fault::*;

#[cfg(test)]
mod tests;
