use super::*;

/// Memory a submission's sends come from, mapped.
pub(crate) struct Memory {
    pub(crate) buffer: ID3D12Resource,
    pub(crate) data: usize,
    pub(crate) size: u64,
    /// While a submission has it, not the spares: the bytes its request
    /// needed, at the size made for it ([`IN_USE`]).
    pub(crate) lent: Option<u64>,
}

// SAFETY: a D3D12 object (free-threaded) and its mapping, with one owner.
unsafe impl Send for Memory {}

impl Drop for Memory {
fn drop(&mut self) {
        // A submission's that is let go without coming back (a plan given
        // up) is not in use any more either.
        if let Some(need) = self.lent {
            IN_USE.back(self.size, need);
        }
    }
}

/// What submissions that have run gave back.
pub(crate) static SPARE: Mutex<Vec<Memory>> = Mutex::new(Vec::new());

/// The least send memory made ([`made_for`]).
pub(crate) const LEAST: u64 = 8 << 20;

/// Send memory is made by doubles from [`LEAST`] up to this, and past it in
/// steps of it up to [`BIG`] ([`made_for`]).
pub(crate) const STEP: u64 = 64 << 20;

/// Send memory past this is made at its own size and let go as soon as its
/// submission has run, never kept ([`give_back`]): at world load one
/// submission sends 2 GB and more, which no frame of play sends again, and
/// kept, those buffers held the PC's memory for nothing (one sweep of a
/// walk made 640 MiB at once in two buffers, which then stayed).
pub(crate) const BIG: u64 = 256 << 20;

/// Size classes of send memory, by doubles from [`LEAST`]: 8 MiB up to
/// 2 GiB, and the last for every one larger.
pub(crate) const CLASSES: usize = 10;

/// The class of `size` bytes of send memory: one not a double (made in
/// [`STEP`]s, or at its own size) is of the double below it.
pub(crate) fn class(size: u64) -> usize {
    ((size.max(LEAST).ilog2() - LEAST.ilog2()) as usize).min(CLASSES - 1)
}

/// What submissions have of send memory now, and the most they had at once
/// since the sweep before ([`InUse::roll`]): of each class, how many; and
/// the bytes their requests needed, at the sizes made for them. Memory past
/// [`BIG`] is not counted: it is never kept.
pub(crate) struct InUse {
    pub(crate) now: [AtomicU32; CLASSES],
    pub(crate) most: [AtomicU32; CLASSES],
    pub(crate) need_now: std::sync::atomic::AtomicU64,
    pub(crate) need_most: std::sync::atomic::AtomicU64,
}

impl InUse {
    pub(crate) const fn new() -> Self {
        Self {
            now: [const { AtomicU32::new(0) }; CLASSES],
            most: [const { AtomicU32::new(0) }; CLASSES],
            need_now: std::sync::atomic::AtomicU64::new(0),
            need_most: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// A submission took memory of `size` bytes for a request that needed
    /// `need` ([`made_for`]; less than `size` when a bigger spare was free).
pub(crate) fn lend(&self, size: u64, need: u64) {
        let class = class(size);
        let now = self.now[class].fetch_add(1, Ordering::Relaxed) + 1;
        self.most[class].fetch_max(now, Ordering::Relaxed);
        let need = self.need_now.fetch_add(need, Ordering::Relaxed) + need;
        self.need_most.fetch_max(need, Ordering::Relaxed);
    }

    /// Memory [`InUse::lend`] counted came back (or was let go).
pub(crate) fn back(&self, size: u64, need: u64) {
        let _ = self.now[class(size)].try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        let _ = self.need_now.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_sub(need)));
    }

    /// The most in use at once since the last call, and what is in use now;
    /// the next count starts from that.
pub(crate) fn roll(&self) -> Sweep {
        let out = self.need_now.load(Ordering::Relaxed);
        Sweep {
            most: std::array::from_fn(|class| self.most[class].swap(self.now[class].load(Ordering::Relaxed), Ordering::Relaxed)),
            need: self.need_most.swap(out, Ordering::Relaxed),
            out,
        }
    }
}

pub(crate) static IN_USE: InUse = InUse::new();

/// One sweep's [`InUse::roll`]: of each class the most in use at once, the
/// most bytes needed at once, and the bytes in use at the sweep.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Sweep {
    pub(crate) most: [u32; CLASSES],
    pub(crate) need: u64,
    pub(crate) out: u64,
}

/// The last sweeps ([`tick`]), the newest last.
pub(crate) static SEEN: Mutex<std::collections::VecDeque<Sweep>> = Mutex::new(std::collections::VecDeque::new());

/// For how many sweeps (once a second) send memory in use is remembered
/// (`VICTORY_SEND_KEEP_SECONDS`, 10 by default): under pressure the spares
/// keep, of each class, as many as were in use at once in that time
/// ([`trim_line`]). `0`: none is, and they go down to the hot floor, as
/// before.
///
/// Ten is a choice, not a measurement: long enough that the busiest frames
/// of a walk or a drive, which do not come every second, find their memory
/// again, and short enough that what a scene left behind goes within
/// seconds.
pub(crate) fn keep_sweeps() -> usize {
    static SWEEPS: OnceLock<usize> = OnceLock::new();
    *SWEEPS.get_or_init(|| {
        std::env::var("VICTORY_SEND_KEEP_SECONDS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(10).min(600)
    })
}

/// Since the last sweep: send memory made, its bytes; let go, its bytes.
pub(crate) static CHURN: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Once a sweep, under pressure or not: what submissions had in use at once
/// since the sweep before is remembered for [`trim`]; what was made and let
/// go meanwhile is said.
pub(crate) fn tick() {
    let sweep = IN_USE.roll();
    remember(&mut SEEN.lock().unwrap_or_else(|e| e.into_inner()), sweep, keep_sweeps());
    let [made, made_bytes, gone, gone_bytes] = std::array::from_fn(|i| CHURN[i].swap(0, Ordering::Relaxed));
    if made + gone > 0 {
        let spare: u64 = SPARE.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|m| m.size).sum();
        tracing::info!(
            made,
            made_mib = made_bytes >> 20,
            let_go = gone,
            let_go_mib = gone_bytes >> 20,
            spare_mib = spare >> 20,
            needed_at_once_mib = sweep.need >> 20,
            "submission send memory since the last sweep (VICTORY_SEND_OWN)"
        );
    }
}

/// [`tick`]'s window: `sweep` joins `seen`, which keeps the last `sweeps`.
pub(crate) fn remember(seen: &mut std::collections::VecDeque<Sweep>, sweep: Sweep, sweeps: usize) {
    seen.push_back(sweep);
    while seen.len() > sweeps {
        seen.pop_front();
    }
}

/// Of each class, the most in use at once in any sweep of `seen`.
pub(crate) fn wanted(seen: &std::collections::VecDeque<Sweep>) -> [u32; CLASSES] {
    seen.iter().fold([0; CLASSES], |most, sweep| std::array::from_fn(|class| most[class].max(sweep.most[class])))
}

/// The bytes of spares that stay under pressure whatever was in use lately,
/// the smallest ([`staying`]): 158d3177's hot floor.
pub(crate) const HOT_FLOOR: u64 = 16 << 20;

/// Free RAM from which the whole of [`kept`] may stay beyond what the
/// window used ([`room`]); the copy sources' spares keep theirs from the
/// same line (`keeps_under_pressure` in `host.rs`).
pub(crate) const ROOMY: u64 = 8 << 30;

/// The bytes of spares that may stay under pressure beyond what the window
/// used: `cap` (what [`kept`] allows) by the share of [`ROOMY`] that is
/// `free`.
pub(crate) fn room(cap: u64, free: u64) -> u64 {
    (u128::from(cap) * u128::from(free.min(ROOMY)) / u128::from(ROOMY)) as u64
}

/// At most this much is kept (of the card's memory, with [`on_card`]); a
/// fraction of it on a small host: these sit in L0, and with under 24 GiB of
/// RAM the L0 caches of ours add up past the 8 GiB Windows gives the card
/// (issue #1520).
pub(crate) fn kept() -> u64 {
    match (on_card(), crate::residency::small_host_ram()) {
        (true, true) => 64 << 20,
        (true, false) => 256 << 20,
        (false, true) => 128 << 20,
        (false, false) => 768 << 20,
    }
}

/// Under host memory pressure the spares go down to what submissions used
/// lately ([`trim_line`]), whatever RAM is free, and beyond that to what the
/// free RAM allows ([`room`]); all of them go when commit is critical (as the
/// copy sources' spares do, `spare_trim_to` in `host.rs`). The sweep calls
/// this with the others, and those let go are released on a thread of their
/// own ([`let_go`]).
///
/// Down to the hot floor alone (158d3177), a 32 GB PC lost them every
/// second: with the title at ~31 GB private, the free RAM stays under 5 GB
/// and the pressure never clears, and a frame sends ~46 MB, so the next
/// frames made them again. Walking (RTX 5080, Series X, 1440p) the trim took
/// ~71 ms of the sweep each second, single sweeps 79-98 ms of the submitting
/// thread; the card copies went from 3.4 to 6.6 ms a frame with the fresh
/// buffers counted there, and pages came in 2-4 times as often. What was in
/// use lately is made again within frames when it goes, so letting it go
/// saves nothing at the frame's peak, however little RAM is free: what goes
/// now is what no frame of the window used, as a scene's leftovers; on a
/// small host the spares stay within [`kept`] as before.
pub(crate) fn trim() {
    let critical = crate::residency::critical_commit();
    let free = if critical { 0 } else { crate::residency::physical_free() };
    let line = trim_line(critical, &SEEN.lock().unwrap_or_else(|e| e.into_inner()), free, kept());
    let going: Vec<Memory> = {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        let sizes: Vec<u64> = spare.iter().map(|m| m.size).collect();
        let (stay, going): (Vec<_>, Vec<_>) =
            std::mem::take(&mut *spare).into_iter().zip(staying(&sizes, &line)).partition(|(_, stays)| *stays);
        *spare = stay.into_iter().map(|(m, _)| m).collect();
        going.into_iter().map(|(m, _)| m).collect()
    };
    let_go(going);
    if critical {
        SPARE_PLANS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}
