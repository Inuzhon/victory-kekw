//! Steps of a submission that read title memory flights in the air may
//! still write, done on the card in the flights' order instead of on the
//! CPU after a wait for them (`VICTORY_CARD_STEPS`, see [`stage`]).

use std::sync::Arc;
use std::sync::atomic::AtomicU64;

mod plan;
mod fills;
mod report;
mod state;
mod host;

pub(crate) use plan::*;
pub(crate) use fills::*;
pub(crate) use report::*;

use super::*;
use crate::shadow::Shadow;

/// Why a submission whose fills read where a copy at its place does ([`read_behind_placed`]) is
/// refused all the same.
pub(crate) const PLACED_READER: &str = "a step other than a fill done on the card reads what a copy at its place writes";

/// Why [`plan`] refuses for [`place`].
pub(crate) const BEHIND_PLACED: &str = "a copy at its place in a list writes what it reads, or reads or writes what it writes";

/// The bytes of our buffer between reading and writing: what one submission
/// may do this way (each place read once, however many fills take it).
pub(crate) const BETWEEN: u64 = 4 << 20;

/// The most steps of a submission done this way.
pub(crate) const MOST: usize = 12288;

/// A range of a host copy that steps read, and where it goes in the buffer
/// between ([`lay_out`]).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Place {
    /// The host copy, by its address.
    from: usize,
    src: usize,
    len: usize,
    level: u32,
    /// Read through a descriptor slot: a constant buffer view, whose address
    /// must lie on 256 bytes.
    slot: bool,
    at: u64,
}

/// One copy into the buffer between: of the host copy that place `first`
/// reads, `[src, src + len)` to `at`.
#[derive(Debug)]
pub(crate) struct Span {
    first: usize,
    src: usize,
    len: usize,
    level: u32,
    at: u64,
}

/// How a fill's bytes get where its list reads them, if the card brings
/// them.
#[derive(Clone)]
pub(crate) enum FillTo {
    /// A descriptor slot that shows the fill's memory, and nothing else does
    /// (title heap, slot): it is made to show our buffer instead.
    Slot(usize, u32),
    /// A buffer the card can write, and the byte offset in it.
    Buffer(ID3D12Resource, u64),
}

/// Title memory something in the air writes: the host copy it goes through
/// (`None`: none, the bytes reach title memory when the flight lands), from,
/// to, and whether it is the destination of a copy done here.
pub(crate) struct Writer {
    shadow: Option<Arc<Shadow>>,
    from: usize,
    to: usize,
    copy: bool,
}

/// A copy of an earlier flight brought on the card from the host copy it
/// wrote into another that the submission refreshes ([`forward_on`]):
/// title memory `[at, end)`.
pub(crate) struct Forward {
    from: Arc<Shadow>,
    to: Arc<Shadow>,
    at: usize,
    end: usize,
}

/// What [`copied_reads`] found in the way: whether by a step that reads on
/// the CPU, the span of the host copy the copy wrote, and the span of the
/// one refreshed (none for a read on the CPU).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Seen {
    host: bool,
    copy: (u64, u64),
    other: (u64, u64),
}

/// Why a submission is refused for [`Seen`].
pub(crate) const REFRESHED: &str = "a copy done on the card is refreshed through another host copy";
pub(crate) const READ_ON_CPU: &str = "a copy done on the card is read on the CPU by a step of ours (rectangle vertices, movie planes)";

impl Seen {

}

/// Since the last frame-rate line: submissions refused for a copy done on
/// the card refreshed through another host copy, for one read on the CPU;
/// copies brought into another host copy ([`forward_on`]), their bytes.
pub(crate) static COPIED: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What a step of a submission does to title memory, as the plan sees it.
/// `asked`: flights in the air stop it from being done on the CPU now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Does {
    Copy { dst: usize, src: usize, len: usize, asked: bool },
    /// `to`: its memory can be given the bytes on the card; `slot`: through a
    /// descriptor slot (`FillTo::Slot`, needed by [`served_fills`]).
    Fill { src: usize, len: usize, asked: bool, to: bool, slot: bool },
    /// Another read on the CPU (a texture, vertices expanded).
    Read { from: usize, to: usize, asked: bool },
    /// A refresh of a host copy (named by its address).
    Refresh { shadow: usize, from: usize, to: usize },
    /// A copy that its list does on the card ([`place`]).
    Placed { dst: usize, src: usize, len: usize },
    /// Anything, anywhere.
    Run,
}

/// A table by addresses and numbers of ours.
pub(crate) type HashMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<AddressHash>>;

/// A fill's slot made to show a copy at its place's bytes ([`placed_fills`]):
/// the slot (title heap, slot), the host copy the copy writes, and the card
/// address and bytes of the fill's part of it.
pub(crate) struct Shown {
    heap: usize,
    index: u32,
    shadow: Arc<Shadow>,
    gpu: u64,
    len: u32,
}

/// Since the last frame-rate line: fills shown a copy at its place's bytes.
pub(crate) static SERVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A step done on the card.
pub(crate) struct Op {
    from: (Arc<Shadow>, usize),
    len: usize,
    /// This slot reads the original GPU buffer for the whole submission.
    direct: bool,
    /// Its place in the buffer between.
    at: u64,
    level: u32,
    to: To,
}

pub(crate) enum To {
    /// A host copy, and the title address.
    Copy(Arc<Shadow>, usize),
    /// A descriptor slot (title heap, slot).
    Slot(usize, u32),
    /// A buffer, and the byte offset in it.
    Buffer(ID3D12Resource, u64),
}

/// The list in front of a submission's, and its buffer ([`BETWEEN`] bytes).
pub(crate) struct Own {
    list: HostList,
    between: ID3D12Resource,
    /// What the buffer between held, read back ([`late`]).
    back: Option<ID3D12Resource>,
}

// SAFETY: D3D12 objects are free-threaded, and the list is touched by one
// thread at a time (the submitting one until it is sent, then the one that
// lands it, then nobody until it is taken out of `POOL`).
unsafe impl Send for Own {}

/// Those that have landed: closed, their steps dropped.
pub(crate) static POOL: Mutex<Vec<Own>> = Mutex::new(Vec::new());

/// Since the last frame-rate line: fills and copies done on the card, their
/// bytes, submissions that waited instead, refused by a check, and fills that read where a
/// copy at its place ahead of them takes its bytes from ([`read_behind_placed`]).
pub(crate) static DONE: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Eligible slots, slots bound directly, slots filled on the card, CPU fills,
/// and unique CopyBufferRegion reads omitted. Many slots share one read.
pub(crate) static CONSTANTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// Since the last frame-rate line: copies into the buffer between (the spans
/// of [`lay_out`]).
pub(crate) static READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What [`Host::card_steps`] took off a submission: the list that does it,
/// for the submission to run first, and the steps the CPU leaves out (their
/// list by address, their place in it).
pub(crate) struct Taken {
    own: Own,
    steps: std::collections::HashSet<(usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    copied: Vec<(Arc<Shadow>, usize, usize)>,
    /// Copies of earlier flights it brought into other host copies, held
    /// so their host copies live as long as the list that copies them.
    _forwards: Vec<Forward>,
    /// The fills' places, lengths and places in the buffer between
    /// ([`late`]).
    sent: Vec<(usize, usize, u64)>,
    /// The fills of the submission done on the CPU: upload memory, place,
    /// length ([`late`]).
    cpu: Vec<(usize, usize, usize)>,
    /// Those of them on learned pages, done when the card gets to the
    /// submission ([`put_off`]).
    put_off: Vec<(usize, usize, usize)>,
    /// The slots it fills, if they are written later ([`Host::card_steps`]).
    slots: Option<Slots>,
    #[cfg(feature = "diagnostics")]
    pub(super) selected_cbv_slots: Vec<crate::capture::dlss::SelectedCbvSlot>,
}

/// Places the title writes after the submission that reads them was sent.
///
/// Without card steps a submission behind flights waits for them, and all its
/// fills read title memory after that; on the console the card reads a
/// constant buffer when the draw runs. Taken, the submission is sent at once:
/// the fills done on the card take their bytes then, and so do the ones left
/// to the CPU, which no flight writes and are done while it is prepared. The
/// title counts on the later moment: some constant buffers (at the boat five
/// places of 240 bytes to 32 KiB read on the card, and two of 32 and 544
/// bytes read on the CPU, the same ones frame after frame) are written again
/// by its CPU between sending and landing, and the draws get the bytes of
/// before: the skinned characters and the boat throw vertices off, a few times
/// a second, more the longer a cutscene runs and the more the camera moves
/// (`VICTORY_CARD_STEPS=1` and `2`). A check that read back what the card took
/// found every such fill's bytes changed by no write of the relay, and none
/// changed while the card's host copy was behind; with fills on the card
/// learned and those on the CPU not, the stretching stayed.
///
/// So what each fill of a taken submission read (on the card: read back from
/// the buffer between; on the CPU: the upload memory it filled) is compared
/// with title memory when the submission has landed (the title has not been
/// told: what it wrote meanwhile it wrote before the card was to read it).
/// Pages where they differ are learned, and a submission with any fill there
/// waits as without card steps. The first time is drawn with the old bytes;
/// from then on it is exact. At the boat that is about every submission card
/// steps took: 88 ms a frame against 94 without the check, and 95 without card
/// steps (the frame waits on the card; runs at one place, within their
/// spread). Only with `VICTORY_CARD_STEPS_LEARN=1`; off by default.
///
/// A page learned in loading stays learned, and every submission with a fill
/// there waits from then on, even when the title never writes it late again.
/// With `VICTORY_LEARN_FORGET=N` (8 when unset, 0 never) a submission refused
/// for a learned page keeps what its fills there read when it was refused;
/// once the wait is over that is compared with title memory, and a page found
/// the same N times running is forgotten. A difference starts its count
/// again. A forgotten page is back on the card, compared at landing, and
/// learned again if it differs. Each time a page is learned again the waits
/// it needs double, so a page the title really writes late now and then is
/// drawn with old bytes a few times and then stays learned.
mod late {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    const PAGE: usize = 4096;

    /// Learned pages, and how many waits running each was found the same
    /// after ([`waited`]).
    static PAGES: Mutex<Option<std::collections::HashMap<usize, u32>>> = Mutex::new(None);
    /// Pages forgotten ([`waited`]), for counting the ones learned again.
    static FORGOTTEN: Mutex<Option<std::collections::HashMap<usize, u32>>> = Mutex::new(None);
    /// What the refused submission's fills of learned pages read (place,
    /// bytes) when it was refused.
    static HELD: Mutex<Vec<(usize, Vec<u8>)>> = Mutex::new(Vec::new());
    /// Fills done on the card compared, found written again, submissions
    /// refused for a learned page; pages learned in all; fills done on the CPU
    /// compared, found written again; fills put off to the card's turn, and
    /// the submissions with them ([`super::put_off`]); fills of learned pages
    /// compared after a wait, found written; pages forgotten in all, learned
    /// again in all.
    pub(super) static COUNTS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];

    pub(super) fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_STEPS_LEARN").is_some_and(|v| v == "1"))
    }

    /// `VICTORY_LEARN_FORGET`: the waits a learned page is found the same
    /// after before it is forgotten the first time; 0 never.
    pub(super) fn forget() -> u32 {
        static N: OnceLock<u32> = OnceLock::new();
        *N.get_or_init(|| std::env::var("VICTORY_LEARN_FORGET").ok().and_then(|v| v.parse().ok()).unwrap_or(8))
    }

    /// Whether the title was found writing a page of `[from, to)` late.
    pub(super) fn written(from: usize, to: usize) -> bool {
        let pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
        pages.as_ref().is_some_and(|p| (from / PAGE..to.div_ceil(PAGE)).any(|page| p.contains_key(&page)))
    }

    /// A submission is refused for a learned page: what its fill of
    /// `[src, src + len)` reads now is kept for [`waited`].
    pub(super) fn hold(src: usize, len: usize) {
        let mut now = vec![0; len];
        if crate::host::read_into(src as *const u8, &mut now) {
            HELD.lock().unwrap_or_else(|e| e.into_inner()).push((src, now));
        }
    }

    /// The refused submission's wait is over (`waited`), or it did not wait:
    /// what [`hold`] kept compared with title memory now.
    pub(super) fn waited(waited: bool) {
        let held = std::mem::take(&mut *HELD.lock().unwrap_or_else(|e| e.into_inner()));
        if !waited || held.is_empty() {
            return;
        }
        let n = forget();
        let mut now = Vec::new();
        let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pages) = pages.as_mut() else { return };
        for (src, then) in held {
            now.clear();
            now.resize(then.len(), 0);
            if !crate::host::read_into(src as *const u8, &mut now) {
                continue;
            }
            COUNTS[8].fetch_add(1, Ordering::Relaxed);
            let same = now == then;
            if !same {
                COUNTS[9].fetch_add(1, Ordering::Relaxed);
            }
            for page in src / PAGE..(src + then.len()).div_ceil(PAGE) {
                let Some(clean) = pages.get_mut(&page) else { continue };
                *clean = if same { *clean + 1 } else { 0 };
                let mut forgotten = FORGOTTEN.lock().unwrap_or_else(|e| e.into_inner());
                let times = forgotten.get_or_insert_with(Default::default).entry(page).or_insert(0);
                if *clean < n.saturating_mul(1 << (*times).min(10)) {
                    continue;
                }
                *times += 1;
                drop(forgotten);
                let waits = *clean;
                pages.remove(&page);
                COUNTS[10].fetch_add(1, Ordering::Relaxed);
                tracing::info!(
                    page = format_args!("{:#x}", page * PAGE),
                    fill = format_args!("{src:#x}+{:#x}", then.len()),
                    "card steps: a learned page was found the same after {waits} waits running (VICTORY_LEARN_FORGET); \
                     fills there go on the card again"
                );
            }
        }
    }

    #[cfg(test)]
    pub(super) fn forget_pages(from: usize, to: usize) {
        let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = pages.as_mut() {
            for page in from / PAGE..to.div_ceil(PAGE) {
                p.remove(&page);
            }
        }
    }

    /// The submission has landed: what the fills of `sent` (place, length,
    /// place in the buffer between) read, in `back`, compared with title
    /// memory now.
    pub(super) fn landed(sent: &[(usize, usize, u64)], back: &windows::Win32::Graphics::Direct3D12::ID3D12Resource) {
        use windows::Win32::Graphics::Direct3D12::D3D12_RANGE;
        let Some(end) = sent.iter().map(|&(_, len, at)| at as usize + len).max() else {
            return;
        };
        let mut mapped: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: a read-back buffer the landed list wrote, `end` bytes of it.
        if unsafe { back.Map(0, Some(&D3D12_RANGE { Begin: 0, End: end }), Some(&mut mapped)) }.is_err() || mapped.is_null() {
            return;
        }
        // SAFETY: mapped, `end` bytes.
        compare(sent, unsafe { std::slice::from_raw_parts(mapped as *const u8, end) });
        // SAFETY: mapped above; nothing written.
        unsafe { back.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 })) };
    }

    /// [`landed`] with what the card read in `card`.
    pub(super) fn compare(sent: &[(usize, usize, u64)], card: &[u8]) {
        let mut now = Vec::new();
        for &(src, len, at) in sent {
            let Some(read) = card.get(at as usize..at as usize + len) else { continue };
            now.clear();
            now.resize(len, 0);
            if !crate::host::read_into(src as *const u8, &mut now) {
                continue;
            }
            COUNTS[0].fetch_add(1, Ordering::Relaxed);
            if now == read {
                continue;
            }
            COUNTS[1].fetch_add(1, Ordering::Relaxed);
            learn(src, src + len, "on the card");
        }
    }

    /// The submission has landed: the fills of it the CPU did when it was
    /// sent (upload memory, place, length) compared with title memory now.
    pub(super) fn landed_cpu(cpu: &[(usize, usize, usize)]) {
        let mut now = Vec::new();
        for &(dst, src, len) in cpu {
            now.clear();
            now.resize(len, 0);
            if !crate::host::read_into(src as *const u8, &mut now) {
                continue;
            }
            // SAFETY: the submission's upload memory, alive until its lists
            // are reset, after this.
            let read = unsafe { std::slice::from_raw_parts(dst as *const u8, len) };
            COUNTS[4].fetch_add(1, Ordering::Relaxed);
            if now == read {
                continue;
            }
            COUNTS[5].fetch_add(1, Ordering::Relaxed);
            learn(src, src + len, "on the CPU");
        }
    }

    fn learn(from: usize, to: usize, by: &str) {
        let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
        let pages = pages.get_or_insert_with(Default::default);
        for page in from / PAGE..to.div_ceil(PAGE) {
            if pages.insert(page, 0).is_none() {
                COUNTS[3].fetch_add(1, Ordering::Relaxed);
                let forgotten = FORGOTTEN.lock().unwrap_or_else(|e| e.into_inner());
                let again = forgotten.as_ref().is_some_and(|f| f.get(&page).is_some_and(|&t| t > 0));
                if again {
                    COUNTS[11].fetch_add(1, Ordering::Relaxed);
                }
                tracing::info!(
                    page = format_args!("{:#x}", page * PAGE),
                    fill = format_args!("{from:#x}+{:#x}", to - from),
                    by,
                    again,
                    "card steps: the title wrote a constant buffer after the submission that reads it was sent; fills \
                     there wait from now on"
                );
            }
        }
    }

    #[cfg(test)]
    pub(super) fn reset() {
        *PAGES.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Why a submission is refused for [`late`].
pub(crate) const WRITTEN_LATE: &str = "a fill reads a place the title was found writing after sending";

/// `VICTORY_LATE_FILLS=1`: a submission with fills on learned pages
/// ([`late`]) is not refused when those fills read nothing a flight writes
/// and none is done on the card. The CPU leaves them out when it prepares the
/// submission; the card waits on a fence of ours before running it, and a
/// thread of ours does them and signals that fence once the card has run
/// everything sent before. So they read title memory when the card gets to
/// the submission, as on the console, and the rest of it no longer waits.
///
/// In play every submission that still waited waited for this, with the
/// card idle behind us.
/// The submission [`Host::card_steps`] gave nothing for is past its wait for
/// flights (`waited`), or did not wait ([`late`]).
pub(crate) fn waited(waited: bool) {
    if late::on() && late::forget() > 0 {
        late::waited(waited);
    }
}

pub(crate) mod put_off {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Condvar, Mutex, OnceLock};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Graphics::Direct3D12::{D3D12_FENCE_FLAG_NONE, ID3D12Device, ID3D12Fence};
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

    pub(in super::super) fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_LATE_FILLS").is_some_and(|v| v == "1"))
    }

    struct Fence(ID3D12Fence);
    // SAFETY: D3D12 fences are free-threaded.
    unsafe impl Send for Fence {}
    unsafe impl Sync for Fence {}

    struct Job {
        card: Fence,
        after: u64,
        fills: Vec<(usize, usize, usize)>,
        value: u64,
    }

    static JOBS: Mutex<VecDeque<Job>> = Mutex::new(VecDeque::new());
    static MOVED: Condvar = Condvar::new();
    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn ours(device: &ID3D12Device) -> Option<&'static Fence> {
        static OURS: OnceLock<Option<Fence>> = OnceLock::new();
        OURS.get_or_init(|| {
            // SAFETY: a plain fence of our own.
            let fence = Fence(unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.ok()?);
            let signals = Fence(fence.0.clone());
            if let Err(e) = std::thread::Builder::new().name("victory-late-fills".into()).spawn(move || worker(signals)) {
                tracing::warn!(error = %e, "no thread for fills put off to the card's turn: they are done when prepared");
                return None;
            }
            tracing::info!("fills on learned pages are done when the card gets to their submission (VICTORY_LATE_FILLS=1)");
            Some(fence)
        })
        .as_ref()
    }

    /// The fills `fills` (upload memory, place, length) of the submission
    /// sent after `card` reaches `after`: the fence and value the queue is to
    /// wait for before it. `None`: done now.
    pub(in super::super) fn send(
        device: &ID3D12Device,
        card: &ID3D12Fence,
        after: u64,
        fills: Vec<(usize, usize, usize)>,
    ) -> Option<(ID3D12Fence, u64)> {
        let Some(fence) = ours(device) else {
            for &(dst, src, len) in &fills {
                crate::host::copy_mapped(dst as *mut u8, src as *const u8, len, false);
            }
            return None;
        };
        super::late::COUNTS[6].fetch_add(fills.len() as u64, Ordering::Relaxed);
        super::late::COUNTS[7].fetch_add(1, Ordering::Relaxed);
        let value = NEXT.fetch_add(1, Ordering::Relaxed) + 1;
        JOBS.lock().unwrap_or_else(|e| e.into_inner()).push_back(Job {
            card: Fence(card.clone()),
            after,
            fills,
            value,
        });
        MOVED.notify_one();
        Some((fence.0.clone(), value))
    }

    fn worker(signals: Fence) {
        crate::cores::keep_on_fast_cores("victory-late-fills");
        // SAFETY: a plain event of our own.
        let event: Option<HANDLE> = unsafe { CreateEventW(None, false, false, None) }.ok();
        loop {
            let job = {
                let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(job) = jobs.pop_front() {
                        break job;
                    }
                    jobs = MOVED.wait(jobs).unwrap_or_else(|e| e.into_inner());
                }
            };
            // SAFETY: live fences and our event. (A removed device reads
            // every value as reached.)
            unsafe {
                if job.card.0.GetCompletedValue() < job.after {
                    match event {
                        Some(event) if job.card.0.SetEventOnCompletion(job.after, event).is_ok() => {
                            WaitForSingleObject(event, INFINITE);
                        }
                        _ => {
                            while job.card.0.GetCompletedValue() < job.after {
                                std::thread::yield_now();
                            }
                        }
                    }
                }
            }
            let fills = std::panic::AssertUnwindSafe(&job.fills);
            let done = std::panic::catch_unwind(|| {
                for &(dst, src, len) in fills.iter() {
                    crate::host::copy_mapped(dst as *mut u8, src as *const u8, len, false);
                }
            });
            if done.is_err() {
                tracing::warn!("a fill put off to the card's turn failed: the card runs its submission anyway");
            }
            // (Write-combined upload memory: out to memory before the card is
            // let go.)
            std::sync::atomic::fence(Ordering::SeqCst);
            // SAFETY: our fence. Always signalled: the queue waits for it.
            let _ = unsafe { signals.0.Signal(job.value) };
        }
    }
}

/// The descriptor slots a submission's steps on the card fill: each is
/// made a view of the bytes the list copies into the buffer between
/// ([`Own`]) for them (heap, index, address, bytes).
pub(crate) struct Slots {
    ops: Vec<(usize, u32, u64, u32)>,
    between: ID3D12Resource,
    parts: usize,
}

// SAFETY: D3D12 objects are free-threaded; the slots are written by one
// thread, once.
unsafe impl Send for Slots {}

impl Slots {
}

impl Taken {

}

impl Host {

}

/// Diagnostics: the copies and fills done on the card since the last
/// frame-rate line, by bytes, host copy read and host copy written (start
/// and length; zeros for a fill): how many, and the last title addresses.
#[cfg(feature = "diagnostics")]
pub(crate) type Noted = std::collections::HashMap<(usize, (u64, u64), (u64, u64)), (u64, usize, usize)>;
#[cfg(feature = "diagnostics")]
pub(crate) static NOTED: Mutex<Option<Noted>> = Mutex::new(None);

/// Why submissions were refused since the last line, and how often (few a frame: a list is enough).
pub(crate) static REFUSALS: std::sync::Mutex<Vec<(&'static str, u32)>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
mod tests;
