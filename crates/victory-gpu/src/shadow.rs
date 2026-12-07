//! Host copies of title buffers (decision 0007, step 3 and "Copies of title
//! memory"). Title buffers are title memory, which the host GPU cannot
//! read, so a buffer a draw uses gets a persistent host buffer of its size
//! on first use (system memory shaders may also write), and the ranges each
//! submission reads (vertex, index and constant data, buffer views) are
//! brought up to date from title memory before it runs: the 64 KiB pages
//! the title wrote since they were last copied ([`crate::watch`]: write
//! watching, or read-only guards on physical-page views), all of it where
//! neither works. A title GPU address inside the buffer is the same offset
//! in its copy. Ranges shaders write go back to title memory after the
//! submission ([`Shadow::gpu_writes`]).
//!
//! shortcut: only the ranges draws are known to read are brought up to
//! date (vertex and index buffer views, constant buffers in tables, root
//! descriptors, buffer views in tables); buffers read through directly
//! indexed heaps keep what their first use copied.

mod lookup;
mod query;
mod card;
mod relay;
mod wide;
mod merge;
mod protect;
mod words;
mod lifecycle;
mod types;

pub(crate) use card::*;
pub(crate) use lookup::*;
pub(crate) use relay::*;
pub(crate) use wide::*;
pub(crate) use merge::*;
pub use protect::*;
pub(crate) use words::*;
pub(crate) use lifecycle::*;
pub(crate) use types::*;
pub use buffers::*;
mod dirty;
mod update;
mod take;
mod card_state;
mod land;
mod beside;
mod buffers;
mod card_cpu;
mod exact;
mod sends;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::{HostList, host};
use crate::tilepool::{self, Kind};
use crate::watch::PAGE;

mod tiled;
use tiled::{TILE, Tiled};
pub(crate) use tiled::{enabled as windows_tiled, log_memory as log_tiled_memory};

/// A title buffer's host copy.
pub(crate) struct Shadow {
    /// Title memory's pages of 4 KiB (from the one `start` lies in on), a bit
    /// each, that what shaders wrote was put into since a refresh last looked
    /// at them ([`Shadow::take_landed`]); empty until then.
    landings: Mutex<Vec<u64>>,
    /// Whether any is.
    landing: std::sync::atomic::AtomicBool,
    /// The bytes of `buffer`, once asked.
    width: std::sync::OnceLock<u64>,
    pub(crate) buffer: ID3D12Resource,
    data: *mut u8,
    gpu: u64,
    /// Where the title buffer starts and how long it is.
    start: u64,
    len: u64,
    /// Serializes writers updating `copied` and `ranged` (`copy_stale`, `merge_under_writes`, `landed`).
    copy_lock: Mutex<()>,
    /// Per page of title memory from `start`'s on: the write-watch asking
    /// after which it was last copied (0: never). Written under `copy_lock`,
    /// read lock-free by [`Shadow::nothing_new_with`].
    copied: Box<[AtomicU64]>,
    /// Two ranges of title memory taken whole, the last one and the longest,
    /// and the asking after which each was ([`Shadow::copy_stale`]). A page
    /// a range holds in part cannot say so in `copied`. Written under
    /// `copy_lock`, read lock-free via SeqLock (`ranged_seq`).
    ranged_seq: AtomicU64,
    ranged: [(AtomicUsize, AtomicUsize, AtomicU64); 2],
    /// More ranges taken whole, one slot for each by its ends' hash
    /// ([`range_memo`], [`memo_slot`]), under the same lock and SeqLock as
    /// `ranged`; empty with `VICTORY_RANGE_MEMO=0` or for a copy of one
    /// 4 KiB page or less.
    memo: Box<[(AtomicUsize, AtomicUsize, AtomicU64)]>,
    /// Whether the memory is write-watched: unknown, yes, no.
    watched: AtomicU8,
    /// Ranges shaders of a submission not yet copied back may be writing:
    /// title memory there is older than the copy.
    pending: Mutex<Vec<(usize, usize)>>,
    /// Lock-free fast-path mirror of `!pending.is_empty()`, updated under `pending`'s lock.
    has_pending: std::sync::atomic::AtomicBool,
    /// With [`relay`]: how many submissions not yet copied back declared
    /// each range of `pending` ([`Flights`]). Locked inside `pending`'s
    /// lock.
    flights: Mutex<Flights>,
    /// The copy's bytes before the submission ran, for the ranges its
    /// shaders write (`pending`), each at its offset in the copy: what the
    /// GPU wrote differs. Room for the whole copy; only those ranges' bytes
    /// are set (and read).
    before: Mutex<Option<Vec<u8>>>,
    /// Page-striped locks (`page & (MERGE_STRIPES - 1)`) held shared while
    /// pieces of the copy are landed (`crate::land`) and exclusive while title
    /// bytes go in under shader writes ([`Shadow::merge_under_writes`]) or
    /// placed copies ([`Shadow::placed_copy`]). Always acquired in ascending
    /// stripe order ahead of `before`.
    merging: Box<[RwLock<()>; MERGE_STRIPES]>,
    /// With snapshots kept ([`keeps`]): which 64 KiB pieces of the snapshot
    /// hold the copy's bytes as they are now, and whether the snapshot is
    /// counted in [`KEPT_BYTES`].
    kept: Mutex<(Vec<bool>, bool)>,
    /// When the copy was last asked for (`crate::host::moment`): a window
    /// outside buffers nothing asked for in a while, and nothing holds, is
    /// let go ([`let_go_idle`]).
    used: AtomicU64,
    /// Of a window, the frames after the one it was made in that asked for
    /// it ([`card_late`]).
    frames: std::sync::atomic::AtomicU32,
    /// The lowest and highest title address asked for in the copy (a
    /// window is 4 MiB whatever was asked: measured for the memory line).
    asked: [AtomicU64; 2],
    /// Asks for the copy that gave no length (root views: they read from
    /// their address to the copy's end, whatever lies there).
    unsized_asks: AtomicU64,
    /// Whether shaders were ever declared to write it.
    written: std::sync::atomic::AtomicBool,
    /// Once the buffer can be named by a UAV, its GPU side may change without a declared write.
    gpu_write_view: std::sync::atomic::AtomicBool,
    /// A number no other copy has had. Its address is no name for a copy:
    /// one let go and another made may share it.
    id: u64,
    /// With [`cards`], for a big title buffer: `buffer` is in the card's
    /// own memory, and this is the rest of the copy.
    card: Option<Card>,
    /// A window of title memory outside buffers, not a title buffer's copy.
    window: bool,
    /// Of a copy with two sides: only the dwords the title changed go up,
    /// as with [`send_changed`] ([`by_address`]).
    changes_only: std::sync::atomic::AtomicBool,
    /// One device-local copy of the title's 32-bit graphics heap.
    heap_feed: bool,
    /// A diagnosed skinning output keeps WC copy-back even above the size
    /// cutoff. Independent of changed-word uploads and the memory classes.
    #[cfg(feature = "diagnostics")]
    skin_writeback: std::sync::atomic::AtomicBool,
    /// Whether its title memory is write-combined ([`Shadow::write_combined`]):
    /// 0 not known yet, 1 no, 2 yes.
    wc: AtomicU8,
    /// A window in card memory the CPU maps ([`window_mapped_for`]).
    mapped: bool,
    /// Reserved backing for a one-sided window. `data` is null here: its
    /// CPU addresses are per page and live in the tile leases.
    tiled: Option<Tiled>,
    /// With `crate::inplace`: not a copy at all. `buffer` is placed in a
    /// heap opened on the title memory itself, so shaders read and write
    /// the title's own bytes and nothing is copied either way. The heap,
    /// and the bytes from the buffer's first byte to `start` (the heap
    /// begins on a 64 KiB line; a title buffer need not).
    place: Option<(windows::Win32::Graphics::Direct3D12::ID3D12Heap, u64)>,
    /// With `place`: the view of ours the heap was opened on, held so the section's pages stay
    /// alive while a placed buffer does ([`crate::inplace::SectionView`]).
    place_keep: Option<std::sync::Arc<crate::inplace::SectionView>>,
    /// Bytes of this copy whose GPU-visible side is system memory because no device-local side
    /// was made, and why ([`crate::residency::Fallback`]); counted in [`crate::residency`] while
    /// the copy lives. 0 when the GPU-visible side is device-local (or the copy is placed).
    fallback: (u64, crate::residency::Fallback),
    /// With [`grow`]: the windows of the same memory this one took the place
    /// of, while anything still holds them (a descriptor slot made before, a
    /// pass's kept range, a list): what is brought up to date or written
    /// through this one is through them too, so whatever reads them reads
    /// the same bytes ([`Shadow::forward`]).
    before_me: Mutex<Vec<std::sync::Weak<Shadow>>>,
    /// With [`grow`]: a longer window took this one's place ([`TAKEN_OVER`]).
    taken_over: std::sync::atomic::AtomicBool,
}

impl CardCpu {

}

impl Drop for CardCpu {
    fn drop(&mut self) {
        if let Self::Private { address, size } = self {
            use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
            // SAFETY: the base of this mirror's VirtualAlloc reservation, released once.
            unsafe { VirtualFree(*address as *mut _, 0, MEM_RELEASE) };
            PRIVATE_CPU_BYTES.fetch_sub(*size, Ordering::Relaxed);
        } else if let Self::File { size, .. } = self {
            FILE_CPU_BYTES.fetch_sub(*size, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod window_mapped_default_tests;

/// What went up, by send: its number, and the offsets, in order and joined
/// (a refresh sends thousands of runs of a few words).
#[derive(Default)]
struct SentRuns(Vec<(u64, DirtyRanges)>);

impl SentRuns {

}

#[cfg(test)]
mod card_tests;

#[cfg(test)]
mod relay_tests;

impl SnapshotPool {

}

#[cfg(test)]
mod snapshot_pool_tests;


#[cfg(test)]
mod difference_tests;

impl Drop for Beside {
    fn drop(&mut self) {
        let Some((left, undone)) = self.0.take() else {
            return;
        };
        let workers = workers();
        loop {
            let job = workers.queue.lock().unwrap_or_else(|e| e.into_inner()).jobs.pop_front();
            match job {
                Some(job) => {
                    workers.there.fetch_sub(1, Ordering::AcqRel);
                    job()
                }
                None => break,
            }
        }
        spin_for(wait_spin(), || undone.load(Ordering::Acquire) == 0);
        spin(|| left.0.try_lock().is_ok_and(|n| *n == 0));
        let mut n = left.0.lock().unwrap_or_else(|e| e.into_inner());
        while *n > 0 {
            n = left.1.wait(n).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[cfg(test)]
mod wide_tests;

/// Memory classes of title memory by the protection the title asked for
/// (GDK `XMemVirtualAlloc`, graphics memory overview): who may read what
/// the GPU writes there, on the console.
pub(crate) mod mem_class;

#[cfg(test)]
mod unified_class_tests;

#[cfg(test)]
mod merge_tests;

impl Drop for Shadow {
    fn drop(&mut self) {
        if self.place.is_some() {
            // Never counted with the copies (`Shadow::placed`); counted as directly backed.
            crate::inplace::gone(self.window, self.len);
            crate::residency::direct_freed(self.window, self.len);
            return;
        }
        crate::residency::fallback_freed(self.fallback.0, 1, self.fallback.1, self.window);
        LIVE[0].fetch_sub(1, Ordering::Relaxed);
        LIVE[1].fetch_sub(self.len, Ordering::Relaxed);
        if self.kept.get_mut().unwrap_or_else(|e| e.into_inner()).1 {
            KEPT_BYTES.fetch_sub(self.len, Ordering::Relaxed);
        }
        if let Some(tiled) = self.tiled.take() {
            tiled.retire(&self.buffer);
        }
        let window = self.window;
        if self.mapped && window {
            WINDOW_MAPPED_BYTES.fetch_sub(self.len, Ordering::Relaxed);
        } else if self.mapped {
            // A write-combined buffer's (`wc_bar`), counted with card sides.
            CARD_BYTES[0].fetch_sub(self.width(), Ordering::Relaxed);
        }
        if let Some(card) = &mut self.card {
            if let Some(counted) = card.counted {
                counted.fetch_sub(card.size, Ordering::Relaxed);
            }
            if card.before.get_mut().is_some() {
                CARD_BYTES[1].fetch_sub(card_hash_bytes(card.size), Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod piece_tests;

#[cfg(test)]
mod landing_tests;

#[cfg(test)]
mod parts_tests;

#[cfg(test)]
mod stale_tests;

// SAFETY: D3D12 resources are free-threaded; `data` is a persistent mapping
// written only on the submitting thread.
unsafe impl Send for Shadow {}
// SAFETY: as above.
unsafe impl Sync for Shadow {}

impl Shadow {

}

impl Shadow {

}

/// For tests: copies with no host buffer behind them.
#[cfg(test)]
impl Shadow {

}

impl Shadow {

}

#[cfg(test)]
mod land_tests;

impl Buffers {

}

#[cfg(test)]
mod graphics_heap_tests;

thread_local! {
    /// The last answers of [`lookup`] out of [`BUFFERS`], by a hash of the
    /// ask: the same buffers are asked about draw after draw, from five
    /// threads, each time through the map's lock and a dozen of its nodes
    /// (7 % of the recording threads' time, profile waits-1).
    static FOUND: std::cell::RefCell<Vec<Found>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl<B> ExactPool<B> {

}

impl ExactStore {

}

#[cfg(test)]
mod write_combined_tests;

#[cfg(test)]
mod gpu_readonly_tests;

#[cfg(test)]
mod window_tests;

#[cfg(test)]
mod exact_tests;

#[cfg(test)]
mod wide_chunk_tests;

#[cfg(test)]
mod arena_card_tests;

#[cfg(test)]
mod root_cbv_tests;

#[cfg(test)]
mod buffer_lookup_tests;

#[cfg(test)]
mod file_backing_tests;

#[cfg(test)]
mod overlapping_tests;
