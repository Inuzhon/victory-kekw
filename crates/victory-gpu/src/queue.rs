//! Command queues. Submitted lists run on the host GPU and are waited for,
//! so fence signals complete at once.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(windows)]
use std::sync::{Arc, Mutex};

mod waits;
mod execute;
mod present;

pub(crate) use waits::*;
pub(crate) use execute::*;
pub(crate) use present::*;

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, QUEUE, S_OK, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

#[cfg(windows)]
mod behind;

pub(crate) const QUEUE_IIDS: [Iid; 4] = [
    guid(
        0x0ec870a6,
        0x5d7e,
        0x4c22,
        [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct QueueDesc {
    kind: u32,
    priority: i32,
    flags: u32,
    nodes: u32,
}

/// The title reads the list type right after the header.
#[repr(C)]
pub(crate) struct Queue {
    object: Object,
    kind: u32,
    desc: QueueDesc,
    /// What the queue was given after a wait for a fence that had not been
    /// reached, in order; it runs when the fence gets there.
    #[cfg(windows)]
    held: Arc<QueueLine>,
}
const _: () = assert!(std::mem::offset_of!(Queue, kind) == 0x10);

/// One thing a waiting queue holds back.
#[cfg(windows)]
pub(crate) enum Held {
    /// The queue waits for the fence to reach the value. It holds a
    /// reference to the fence: the title may release it before the wait is
    /// passed.
    Wait(crate::fence::FenceRef, u64),
    /// A list of the next submission waits for a memory value.
    Value(crate::list::ValueWait),
    /// A submission: the lists' host sides, taken from the title's lists
    /// (which it may reset meanwhile), and the order they run in.
    Run(Vec<crate::list::Detached>, Vec<usize>),
    /// A signal of the queue's, due after what it holds before it (the fence
    /// is held as for a wait).
    Signal(crate::fence::FenceRef, u64),
}

// SAFETY: what a line holds is host lists and the title's blocks and state
// that go with them. A line is reached only under its mutex, and the host
// objects are free-threaded: the thread that releases the line (ours or the
// title's) is not the one that filled it.
#[cfg(windows)]
unsafe impl Send for Held {}

/// A queue's line: what it holds, and whether the queue is gone. The line
/// is shared: whoever
/// runs what the line holds takes its own reference to it first, so a title
/// that releases the queue meanwhile cannot leave that thread reading freed
/// memory. A retired line is not run.
#[cfg(windows)]
#[derive(Default)]
pub(crate) struct QueueLine {
    commands: Mutex<Vec<Held>>,
    retired: AtomicBool,
}

/// The queues that hold something: the address (for diagnostics only; the
/// queue may be freed and another made at it) and the queue's line.
#[cfg(windows)]
pub(crate) static WAITING: Mutex<Vec<(usize, Arc<QueueLine>)>> = Mutex::new(Vec::new());

/// The last release of the queue retires its line and takes it off the list
/// before the queue's memory is freed.
#[cfg(windows)]
impl Drop for Queue {
    fn drop(&mut self) {
        self.held.retired.store(true, Ordering::Release);
        unregister(&self.held);
    }
}

/// How many entries each queue's line has given up so far: a queue whose
/// count is the same at two presents stood at one entry all along.
#[cfg(windows)]
pub(crate) static PROGRESS: std::sync::Mutex<Option<std::collections::HashMap<usize, u64>>> = std::sync::Mutex::new(None);
/// [`PROGRESS`] of the queues that held something at the last present.
#[cfg(windows)]
pub(crate) static AT_PRESENT: std::sync::Mutex<Option<std::collections::HashMap<usize, u64>>> = std::sync::Mutex::new(None);

/// The queues the title submitted to, in the order it first did: address,
/// kind, then submissions and lists since the last line.
/// shortcut: a queue let go of keeps its row, and one made later at the
/// same address is counted in it.
#[cfg(windows)]
pub(crate) static CENSUS: std::sync::Mutex<Vec<(usize, u32, u64, u64)>> = std::sync::Mutex::new(Vec::new());

/// Whether a queue may pass `wait`: memory holds the value, or, with
/// submissions sent to the card without a wait (`crate::host::late`), it
/// will once those in the air have run.
#[cfg(windows)]
fn value_met(wait: &crate::list::ValueWait) -> bool {
    wait.met() || (crate::host::late() && crate::host::late_met(wait))
}

/// The title's queues (their addresses) and their list types, for what is
/// done with a queue's submission later, on another thread, when the
/// queue may have been let go ([`kind_of`]).
#[cfg(windows)]
pub(crate) static KINDS: std::sync::Mutex<Vec<(usize, u32)>> = std::sync::Mutex::new(Vec::new());

/// The console's queue description: an engine or pipe and a queue on it
/// in place of PC's priority and node mask.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct QueueDescX {
    kind: u32,
    flags: u32,
    engine_or_pipe: u32,
    queue: u32,
}

/// The start of a present plane: frame token, then the plane's resources.
#[repr(C)]
pub(crate) struct Plane {
    token: u64,
    count: u32,
    resources: *const This,
}
/// Retail PresentX adds source-rectangle and destination pointers, a color
/// space and seven option words after the common prefix. Older callers pass
/// only the prefix for single-plane presents.
#[cfg(windows)]
#[repr(C)]
pub(crate) struct RetailPlane {
    prefix: Plane,
    source_rects: *const (),
    destination: *const (),
    color_space: u32,
    options: [u32; 7],
}
#[cfg(windows)]
const _: () = assert!(size_of::<RetailPlane>() == 72);

pub(crate) const TIMESTAMP_FREQUENCY: u64 = 100_000_000;

/// What a list's bottom-of-pipe write stores when the list has run.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Written {
    Value(u64),
    #[cfg(windows)]
    OcclusionFallback(u64),
    #[cfg(windows)]
    InvalidateOcclusion,
    /// Address in the originating host list's retained readback buffer.
    #[cfg(windows)]
    PublishOcclusion { address: usize, kind: u32 },
    #[cfg(windows)]
    ResolveOcclusion { slot: usize, kind: u32, visible: u64 },
    /// The GPU clock: [`TIMESTAMP_FREQUENCY`] ticks per second since the
    /// process started (our GPU work is done on the CPU's timeline).
    GpuTimestamp,
    /// The CPU's performance counter.
    SystemTimestamp,
    /// The bytes title memory holds at this address then (a buffer copy put
    /// behind the list, `crate::host::place::late_size_copy`).
    From(u64),
}

impl Written {
}

/// Frames presented so far.
pub(crate) static FRAMES: AtomicU64 = AtomicU64::new(0);

/// The frame a present shows, the title's resource it shows, and whether
/// that frame was classed as a movie at the title's Present.
#[cfg(windows)]
#[derive(Clone, Copy)]
pub(crate) struct Shown {
    frame: u64,
    resource: usize,
    video: bool,
    /// Where the base plane and the overlay are shown.
    placement: [crate::compose::Placement; 2],
}

/// Diagnostics: logs a presented frame that is black after one that was
/// not, with what was presented and how many draws ran since.
#[cfg(all(windows, feature = "diagnostics"))]
fn blinks(frame: u64, resource: This, state: u32, shown: Option<bool>) {
    static LAST: std::sync::Mutex<(bool, u64, u64)> = std::sync::Mutex::new((false, 0, 0));
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let drawn = crate::draw::drawn();
    let black = shown.unwrap_or(false);
    let draws = crate::draw::take_frame();
    if black && !last.0 {
        last.2 += 1;
        tracing::warn!(
            frame,
            resource = ?resource,
            state = format_args!("{state:#x}"),
            draws = drawn - last.1,
            copied = shown.is_some(),
            black_frames = last.2,
            levels = ?crate::capture::recent_levels(),
            "a black frame after a frame that was not"
        );
        for d in draws {
            tracing::warn!("black frame {frame}: {d}");
        }
        AFTER.store(frame + 6, Ordering::Relaxed);
    }
    // Six frames on: the levels around it (a fade or a single drop).
    static AFTER: AtomicU64 = AtomicU64::new(0);
    if AFTER.load(Ordering::Relaxed) == frame {
        tracing::warn!(frame, levels = ?crate::capture::recent_levels(), "levels after the black frame");
    }
    *last = (black, drawn, last.2);
}

/// A run of destination pages: how they are mapped (0 pool pages from
/// `start` on, 1 pool page `start` each, 2 unmapped, 3 left as they are)
/// and how many.
#[repr(C)]
pub(crate) struct PageRange {
    kind: u32,
    start: u32,
    count: u32,
}

/// The ranges mapped from a destination address on.
#[repr(C)]
pub(crate) struct PageBatch {
    destination: u64,
    count: u32,
    ranges: *const PageRange,
}

/// Bytes per mapped page.
pub(crate) const PAGE: u64 = 64 << 10;

/// Contiguous `(address, bytes)` spans of `ranges` from `destination` on that
/// change page mappings (`kind <= 2`), leaving out ranges left as they are
/// (`kind == 3`).
#[cfg_attr(not(windows), allow(dead_code))]
fn remapped_spans(destination: u64, ranges: &[PageRange]) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    let mut at = destination;
    for r in ranges {
        let len = u64::from(r.count) * PAGE;
        if r.kind <= 2 && len > 0 {
            match out.last_mut() {
                Some((start, slen)) if start.saturating_add(*slen) == at => {
                    *slen = slen.saturating_add(len);
                }
                _ => out.push((at, len)),
            }
        }
        at = at.saturating_add(len);
    }
    out
}

/// Whether what the queues' line holds and is free to run is run from the
/// caller's thread before each of the title's page-mapping copies
/// (`VICTORY_REMAP_SYNC=1`; off). Without it, a submission the title made
/// just before such a copy may still stand in the line ([`behind`], with
/// `VICTORY_ASYNC_SUBMIT=1` or `VICTORY_THIN=1`) when the pages are mapped.
///
/// Ported from Steenax6/VIctory-NVID 9e7edae, df2c40c and b63c115, where it
/// was a stop-gap for a day for the host device lost at the open world's
/// entry, where the title maps pages by the thousand (removal reason: hung):
/// 34 of 115 entries lost without it, 1 of about 65 with it. Why it helped is
/// not known. It is not the order of the reads and the remap: with the line
/// run behind the remap none of 13 entries was lost, and with the
/// submissions that stood reading the pages mapped before by their physical
/// place 4 of 18 were. What the forms that held had in common is that the
/// caller does not go on until the line is empty. That fork turned it off
/// again for what it costs where the player moves and the title maps pages
/// nearly every frame: 41 ms a frame of the title's two streaming threads
/// stood in it, single calls up to 345 ms, more with list calls only written
/// down (`crate::list::thin`: the line waits for the translation too). Since
/// its texture slots show a new texture only once the texture's upload has
/// run on the card (here `crate::descriptor::host::show_after` and
/// `show_new_later`), 16 entries without it lost none (no proof: the rate
/// was low). If the device is lost at the world's entry, this switch is the
/// first thing to turn on.
///
/// That fork, after the line, also lands the flights in the air whose
/// shaders may write the pages before it maps them, and every count above
/// was taken with that. Here too ([`crate::host::land_before_remap`], from
/// Steenax6/VIctory-NVID 20315a5), with or without this switch, unless
/// `VICTORY_LAND_BEFORE_REMAP=0`: so what the line sends here lands before
/// the remap if its shaders may write the pages. Neither is run in the game
/// here; what the switch does here is not measured.
#[cfg(windows)]
fn remap_sync() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_REMAP_SYNC").is_some_and(|v| v == "1"))
}

/// `CopyPageMappingsBatchX(count, batches, pool, pool pages, flags)`: maps
/// pages of a pool (memory the title mapped physical pages into) at the
/// batches' addresses. The title streams textures into pool pages
/// and maps them into its tiled heap this way (title+0xf2c470, ranges of
/// one constant page or of unmapped pages). Done at once, once the flights
/// sent ahead whose shaders may write the pages have landed
/// ([`crate::host::land_before_remap`]): every earlier submission has run,
/// but for those that stand in the queues' line ([`remap_sync`] runs them
/// first).
/// shortcut: a submission a queue still holds behind a wait that is not
/// met runs after the remap, where the console runs it before when it was
/// sent first (fxceless/victory-fork #1131).
extern "system" fn copy_page_mappings(
    _: This,
    count: u32,
    batches: *const PageBatch,
    pool: u64,
    pool_pages: u32,
    _flags: u32,
) -> HRESULT {
    let Some(map) = crate::resource::page_mapper() else {
        return E_INVALIDARG;
    };
    if batches.is_null() && count > 0 {
        return E_INVALIDARG;
    }
    let _called = crate::timeline::span("the title's CopyPageMappings");
    // Keep the trace useful in a release build without logging fast calls.
    static TRACE_REMAP: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("VICTORY_REMAP_TIMING").is_some_and(|v| v == "1")
    });
    let started = TRACE_REMAP.then(std::time::Instant::now);
    // With the switch: what the title sent before runs first (see above).
    #[cfg(windows)]
    if remap_sync() {
        before_sync();
    }
    let synced = started.map(|_| std::time::Instant::now());
    let batches = (count > 0).then(|| {
        // SAFETY: the title passes `count` batches.
        unsafe { std::slice::from_raw_parts(batches, count as usize) }
    });
    // And what that work's shaders write must land in the pages mapped
    // now, not in those mapped next (flights sent ahead land after their
    // submission returned). No lock of ours is held here.
    #[cfg(windows)]
    for b in batches.into_iter().flatten() {
        if b.ranges.is_null() {
            continue;
        }
        // SAFETY: each batch holds `count` ranges.
        let ranges = unsafe { std::slice::from_raw_parts(b.ranges, b.count as usize) };
        for (start, len) in remapped_spans(b.destination, ranges) {
            crate::host::land_before_remap(start, len);
        }
    }
    let landed = started.map(|_| std::time::Instant::now());
    let mut ok = true;
    let many = crate::resource::many_page_mapper();
    let mut gathered: Vec<(u64, u64, u64)> = Vec::new();
    let mut map = |to: u64, from: u64, len: u64| match many {
        Some(_) => {
            gathered.push((to, from, len));
            true
        }
        None => map(to, from, len),
    };
    for b in batches.into_iter().flatten() {
        if b.ranges.is_null() {
            continue;
        }
        // SAFETY: each batch holds `count` ranges.
        let ranges = unsafe { std::slice::from_raw_parts(b.ranges, b.count as usize) };
        let mut at = b.destination;
        for r in ranges {
            let len = u64::from(r.count) * PAGE;
            let inside = |pages: u32| r.start.checked_add(pages).is_some_and(|e| e <= pool_pages);
            let source = pool + u64::from(r.start) * PAGE;
            ok &= match r.kind {
                0 if inside(r.count) => map(at, source, len),
                1 if inside(1) => (0..u64::from(r.count)).all(|k| map(at + k * PAGE, source, PAGE)),
                2 => map(at, 0, len),
                3 => true,
                _ => false,
            };
            at += len;
        }
    }
    if let Some(many) = many {
        ok &= many(&gathered);
    }
    if let (Some(started), Some(synced), Some(landed)) = (started, synced, landed) {
        let finished = std::time::Instant::now();
        let total = finished.duration_since(started);
        if total >= std::time::Duration::from_millis(5) {
            tracing::info!(
                batches = count,
                ok,
                total_us = total.as_micros() as u64,
                queue_sync_us = synced.duration_since(started).as_micros() as u64,
                land_us = landed.duration_since(synced).as_micros() as u64,
                map_us = finished.duration_since(landed).as_micros() as u64,
                "slow page-mapping copy"
            );
        }
    }
    if !ok {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(pool = format_args!("{pool:#x}"), "a page mapping failed"));
    }
    S_OK
}

extern "system" fn desc(this: This, out: *mut QueueDesc) {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a description.
        unsafe { out.write(queue(this).desc) };
    }
}

/// The queue methods by their slot in older titles' queues (the 2020-era
/// layout): IUnknown 3, object 4, device child 1, queue 26 (12 as on PC,
/// then console ones).
pub(crate) const METHODS: [(usize, *const ()); 18] = [
    (17, clock_calibration as *const ()), // 0x88 (newer 0x98)
    (21, suspend_x as *const ()),         // 0xa8 (newer 0xb8)
    (22, resume_x as *const ()),          // 0xb0 (newer 0xc0)
    (0, query as *const ()),
    (2, release as *const ()),
    (7, object::parent_device as *const ()), // 0x38
    (10, execute as *const ()),              // 0x50
    (11, marker as *const ()),               // 0x58 set marker
    (12, marker as *const ()),               // 0x60 begin event
    (13, marker as *const ()),               // 0x68 end event
    (14, signal as *const ()),               // 0x70
    (15, wait as *const ()),                 // 0x78
    (16, timestamp_frequency as *const ()),  // 0x80
    (26, desc as *const ()),                 // 0xd0
    (29, copy_page_mappings as *const ()),   // 0xe8 page mapping batch
    (30, present as *const ()),              // 0xf0
    (33, execute_x as *const ()),            // 0x108
    (32, signal2_x as *const ()),            // 0x100
];

/// Newer titles' queues have two more methods before Signal, which moved
/// from 0x70 to 0x80: every slot from 0x70 on is two later, the methods
/// before it kept in place. First inferred from the title's calls, now as
/// the console's `ID3D12CommandQueue` has it: the two
/// are `InsertGpuMarker` 0x70 and `InsertTimingMarker` 0x78, then Signal
/// 0x80 `(fence, value)`, `GetTimestampFrequency` 0x90 (title+0x24841a6),
/// `SuspendX`/`ResumeX` 0xb8/0xc0, `PresentX` 0x100 and
/// `ExecuteCommandLists2X` 0x118 `(count, lists, token, flags)`
/// (title+0x24821dd).
pub(crate) const fn newer_slot(slot: usize) -> usize {
    if slot >= 14 { slot + 2 } else { slot }
}

/// Newer queues end with `EnableLiveDebuggingX` (0x120, left missing) and
/// `WaitX` (0x128), as d3d12_xs.h has them.
pub(crate) const fn queue_table(newer: bool) -> [*const (); 46] {
    let mut f = object::d3d12_object(object::missing_table::<QUEUE, 46>());
    let mut i = 0;
    while i < METHODS.len() {
        let (slot, method) = METHODS[i];
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    if newer {
        f[23] = suspend_x as *const ();
        f[24] = resume_x as *const ();
        f[37] = wait_x as *const ();
    }
    f
}

pub(crate) static FUNCTIONS: Table<46> = Table(queue_table(false));
pub(crate) static NEWER_FUNCTIONS: Table<46> = Table(queue_table(true));
const _: () = assert!(object::slots(&FUNCTIONS) >= object::console_slots::QUEUE);
const _: () = assert!(object::slots(&NEWER_FUNCTIONS) >= object::console_slots::QUEUE);

#[cfg(test)]
mod tests;
