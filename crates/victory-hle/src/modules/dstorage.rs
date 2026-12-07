//! The console's DirectStorage (`XCRDAPI.dll`): a factory that opens files
//! and creates request queues and status arrays the title polls. Its
//! interfaces have grown since 2020 (new interface ids, new slots); the
//! slots here are the ones the title calls, read from its call
//! sites. Slots nobody has needed yet log their offset.
//!
//! A request starts once it is submitted, not before: the title maps the
//! pages a batch is read into, and fills in their page lists, in its own
//! submit (`submit`).
//!
//! Submitted requests of every queue run on one pool of workers, as the
//! console's hardware runs them: in parallel, started in queue order,
//! queues served by weighted round robin over their priorities (about 10x
//! per level, counted in bytes), with at most the staging buffer's worth of
//! compressed source in flight. Each request reads its source (a file or
//! memory), inflates zlib data and/or unpacks BCPack data, and writes the
//! destination (an address, or physical pages). Completion is what stays
//! in order: a status entry is written once every request enqueued before
//! it on its queue has finished, with the first failure (in queue order)
//! since the previous status entry, or success.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::fs::FileExt;
use std::os::windows::io::FromRawHandle;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use victory_trace::tracy::streaming::{self, Count, Peak};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

mod factory;
mod request;

pub(crate) use request::*;
mod file;
mod scheduler;
mod trace;
mod execute;
mod inflate;
mod scratch;
mod types;

pub(crate) use factory::*;
pub(crate) use file::*;
pub(crate) use scheduler::*;
pub(crate) use trace::*;
pub(crate) use execute::*;
pub(crate) use inflate::*;
pub(crate) use scratch::*;
pub(crate) use types::*;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent};

use victory_formats::bcpack::{self, Tables};

use super::xasync::{E_INVALIDARG, E_NOTIMPL, E_PENDING};
use super::xgameruntime::{Guid, HRESULT, Methods, Object, S_OK, add_ref, missing, put};
use crate::{HleModule, hle_export};

mod cache;
mod disk_cache;

impl<T> Instance<T> {
}

// The factory.

// Files.

mod prompt_patch;
pub use prompt_patch::install as install_playstation_prompts;
mod model_patches;
pub use model_patches::install as install_model_patches;
pub(super) use model_patches::redirect_archive as redirect_model_archive;

mod native_dstorage;

impl Io {

    const DEFAULT: Io = Io::Handles;
}

impl Files {

}

// Status arrays.

// Queues.

impl Drop for Queue {
    fn drop(&mut self) {
        // Once closed no request finishes, so nothing sets the event after.
        close_lane(self.id);
        if self.error_event != 0 {
            // SAFETY: our own event.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.error_event as HANDLE) };
        }
    }
}

impl ErrorRecord {

}

// SAFETY: the title keeps its buffers valid until completion; queued file
// and status array references are counted atomically.
unsafe impl Send for Lane {}

// SAFETY: as for `Lane`.
unsafe impl Send for Job {}

impl Scheduler {
}

/// The stuck watch (`VICTORY_DSTORAGE_STUCK_MS=<n>`, off by default): once a
/// second, every command older than n ms is named once, with the stage it
/// sits in, and again with its whole age when it moves on. Stages: enqueued
/// and not submitted by the title, submitted and not started (with what
/// holds the start back), running, and a status entry held behind earlier
/// reads of its queue (entries are written in submit order).
mod stuck;

/// The streaming log (`VICTORY_DSTORAGE_LOG=<file>`): a line for every
/// request (`R`: queue, number, file, offset, source bytes, destination
/// bytes, options, when enqueued, submitted, started, done, result), every
/// status entry written (`S`: array, number, when enqueued, when written),
/// the title's first look at it after (`P`: array, when written, when
/// seen), every file opened (`F`), and each second what the title's mapping
/// calls cost (`M`, `xmem::map_costs`). Times are milliseconds since the
/// Unix epoch.
pub(crate) mod stream_log;

impl Lanes {

}

impl Lane {

}

// Bits 5-20 select a further transform, bit 23 a source in physical pages;
// The title's packages need neither, so requests with them fail.

impl Signal {
    /// `ID3D12Fence` slots: `AddRef`, `Release`, `Signal`.
    const ADD_REF: usize = 0x08;
    const RELEASE: usize = 0x10;
    const SIGNAL: usize = 0x50;

}

// SAFETY: the fence is a COM object, which D3D12 lets any thread call.
unsafe impl Send for Signal {}

impl Drop for Signal {
    fn drop(&mut self) {
        // SAFETY: `Release` has this signature; ours since `new`.
        let release: extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(self.method(Self::RELEASE)) };
        release(self.fence);
    }
}

impl Drop for HeldFile {
    fn drop(&mut self) {
        if let Some(file) = self.0 {
            release(file.as_ptr());
        }
    }
}

impl Read {
    fn new(request: Request, note: Note) -> Self {
        let file = HeldFile::new(&request);
        Self {
            request,
            note,
            file,
        }
    }
}

impl Note {
    fn enqueued(request: &Request) -> Note {
        match trace() {
            0 if stream_log::on() || stuck::on() => Note { enqueued: Some(std::time::Instant::now()), ..Note::default() },
            0 => Note::default(),
            _ => Note {
                enqueued: Some(std::time::Instant::now()),
                at_enqueue: list_hash(request),
                ..Note::default()
            },
        }
    }

    fn submitted(&mut self, request: &Request, early: bool) {
        self.early = early;
        if trace() > 0 || stream_log::on() || stuck::on() || streaming::active() {
            self.submitted = Some(std::time::Instant::now());
        }
        if trace() > 0 {
            self.at_submit = list_hash(request);
        }
    }
}

impl Traced {

}

impl Drop for Status {
    fn drop(&mut self) {
        release(self.array);
    }
}

impl Status {
    fn entry(&self) -> &AtomicI32 {
        // SAFETY: we hold a reference; the index was checked when enqueued.
        &unsafe { &*self.array }.state.entries[self.index as usize]
    }

    fn written(&self) -> &AtomicU64 {
        // SAFETY: as above.
        &unsafe { &*self.array }.state.written[self.index as usize]
    }
}

impl std::ops::Deref for Held {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Held::Borrowed(bytes) => bytes,
            Held::Scratch(bytes) => bytes,
        }
    }
}

thread_local! {
    static SPARE: std::cell::RefCell<Spares> = const { std::cell::RefCell::new(Spares(Vec::new())) };
}

impl Scratch {

}

impl std::ops::Deref for Scratch {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl std::ops::DerefMut for Scratch {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.keep {
            let bytes = std::mem::take(&mut self.bytes);
            // A thread that is ending has nowhere to keep it: dropped.
            let _ = SPARE.try_with(|spare| {
                let mut spare = spare.borrow_mut();
                if spare.0.len() < SPARE_COUNT && scratch_keep(&KEPT, bytes.capacity() as u64, spare_budget()) {
                    spare.0.push(bytes);
                } else if spare.0.len() < SPARE_COUNT {
                    let n = LET_GO.fetch_add(1, Ordering::Relaxed) + 1;
                    if n == 1 || n.is_power_of_two() {
                        tracing::info!(
                            let_go = n,
                            kept_mb = KEPT.load(Ordering::Relaxed) >> 20,
                            "dstorage: a spare buffer was let go: the workers' spare buffers are at their budget (VICTORY_DSTORAGE_BUFFER_BUDGET)"
                        );
                    }
                }
            });
        }
    }
}

impl ReadBuffer<'_> {
    fn slice(&mut self) -> &mut [u8] {
        match self { Self::Guest(out) => out, Self::Owned(out) => out.as_mut_slice() }
    }
}

#[cfg(test)]
mod tests;

/// Sizes and offsets as the console lays them out.
#[cfg(test)]
mod abi;
