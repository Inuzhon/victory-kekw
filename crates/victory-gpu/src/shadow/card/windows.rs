use super::*;

/// [`CARD_STATS`], taken; then the copies in the card's memory, their
/// bytes and their "before" twins' bytes.
pub(crate) fn card_stats() -> [u64; 10] {
    let mut out = [0u64; 10];
    for (i, stat) in CARD_STATS.iter().enumerate() {
        out[i] = stat.swap(0, Ordering::Relaxed);
    }
    out[7] = CARDED.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|w| w.strong_count() > 0).count() as u64;
    out[8] = live_span_bytes();
    out[9] = CARD_BYTES[1].load(Ordering::Relaxed);
    out
}

/// The bytes of the hashes kept on the card for a copy of `size` bytes: 16
/// for each 64 KiB piece (a copy that does not start on a piece boundary
/// has one piece more).
pub(crate) fn card_hash_bytes(size: u64) -> u64 {
    (size / PIECE as u64 + 2) * 16
}

/// A buffer of `size` bytes in the card's memory for a title buffer's
/// copy, if the copy is to be there: [`cards`] is on, the size is within
/// [`card_limits`] and below 1 GiB (the compare counts in 32 bits), and the
/// host has what it takes (`Host::card_ready`).
pub(crate) fn card_for(size: u64) -> Option<CardSide> {
    let there = card_room_for(size);
    if there.is_some() || !card_all() || size >= 1 << 30 {
        return there.map(|buffer| (buffer, Some(&CARD_BYTES[0])));
    }
    // Two sides all the same, the card's in the PC's memory.
    let host = host()?;
    if !cards() || !host.card_ready() {
        return None;
    }
    let (buffer, _) = host.shared_buffer(size)?;
    let counted = system_side_counter(!crate::asked_for!("VICTORY_LOCAL_CARD_BUDGET"));
    counted.fetch_add(size, Ordering::Relaxed);
    Some((buffer, Some(counted)))
}

/// Whether every title buffer's copy has two sides, however small
/// (`VICTORY_CARD_ALL=1`; off by default).
///
/// A copy with one side, in the PC's memory, is what the card reads while
/// our refreshes write it: a submission that is prepared changes it under
/// the ones in the air ahead of it. The title's CPU does not write what they
/// still read, but its own buffer copies are done by us at preparing
/// (`crate::host::send` has the order of those right for copies with two
/// sides), and so are the bytes put in beside shaders' writes.
pub(crate) fn card_all() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_ALL").is_some_and(|v| v == "1"))
}

pub(crate) fn card_copy_size_allowed(size: u64, least: u64) -> bool {
    size >= least && size < 1 << 30
}

pub(crate) fn reserve_card_copy_bytes(bytes: &AtomicU64, size: u64, most: u64) -> bool {
    if bytes.fetch_add(size, Ordering::Relaxed) + size > most {
        bytes.fetch_sub(size, Ordering::Relaxed);
        return false;
    }
    true
}

/// Whether a title buffer's copy of `size` bytes is to have a device-local side, before one is
/// allocated ([`card_room_for`]): exactly the checks `card_for` makes, without allocating. `Err`
/// is why not: the copy then stays in system memory (or gets `VICTORY_CARD_ALL`'s second side),
/// counted in [`crate::residency`].
pub(crate) fn card_admission(size: u64) -> Result<(), crate::residency::Fallback> {
    use crate::residency::Fallback;
    if !cards() {
        return Err(Fallback::SwitchOff);
    }
    let (least, most) = card_limits();
    if !card_copy_size_allowed(size, least) {
        return Err(Fallback::NotEligible);
    }
    let Some(host) = host() else {
        return Err(Fallback::HostUnavailable);
    };
    if !host.card_ready() {
        return Err(Fallback::HostUnavailable);
    }
    let hundredths = if card_room_kept_on() { 97 } else { 80 };
    if let Some([budget, used, ..]) = host.video_memory()
        && used + size > budget / 100 * hundredths
    {
        return Err(Fallback::Budget);
    }
    if CARD_BYTES[0].load(Ordering::Relaxed) + size > most {
        return Err(Fallback::Cap);
    }
    Ok(())
}

/// [`card_for`] in the card's own memory.
pub(crate) fn card_room_for(size: u64) -> Option<ID3D12Resource> {
    if !cards() {
        return None;
    }
    let (least, most) = card_limits();
    if !card_copy_size_allowed(size, least) {
        return None;
    }
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    crate::ahead::want_card();
    // Only while the card has room: with this copy on it, a fifth of the
    // budget the system gives us must still be free. Copies are made when
    // the world loads, before the textures fill the card; the texture
    // queue's own rule (`resource::room`: nine tenths of the budget) counts
    // them, so the card's use stays where it was and the textures' share
    // shrinks by the copies' bytes, at most `card_limits`' second number.
    // (With `card_room_kept_on` the texture queue kept this copy's room
    // free, and the copy may go up to the queue's own line.)
    let hundredths = if card_room_kept_on() { 97 } else { 80 };
    if let Some([budget, used, ..]) = host.video_memory()
        && used + size > budget / 100 * hundredths
    {
        // Said, with the numbers it was decided by: run 193 made 31 copies
        // of 95 and no line named the others. The first 64, then every
        // 32nd.
        let n = CARD_REFUSED[0].fetch_add(1, Ordering::Relaxed) + 1;
        let bytes = CARD_REFUSED[1].fetch_add(size, Ordering::Relaxed) + size;
        if n <= 64 || n.is_multiple_of(32) {
            tracing::info!(
                "no card copy for a title buffer of {} KiB: the card has {} MB in use of a budget of {} MB and a copy is made up to \
                 {} MB; the copies made hold {} MB of at most {} MB; {} buffers turned down so far ({} MB), frame {}",
                size >> 10,
                used >> 20,
                budget >> 20,
                (budget / 100 * hundredths) >> 20,
                CARD_BYTES[0].load(Ordering::Relaxed) >> 20,
                most >> 20,
                n,
                bytes >> 20,
                crate::frame::current()
            );
        }
        return None;
    }
    if !reserve_card_copy_bytes(&CARD_BYTES[0], size, most) {
        return None;
    }
    // (one made ahead, if it is of that size and one is in store: `crate::ahead`)
    let ahead = if size == crate::ahead::SIZE { crate::ahead::card() } else { None };
    let buffer = ahead.or_else(|| host.uav_buffer(size));
    if buffer.is_none() {
        CARD_BYTES[0].fetch_sub(size, Ordering::Relaxed);
    }
    buffer
}

/// The most bytes of windows outside buffers whose copies go to the card's
/// memory (`VICTORY_CARD_WINDOWS_MB`; 0, the default, none).
///
/// Windows are two thirds of the PC memory the card shares (run 104: 861
/// windows, 3,552 MB of 5,400), and every draw that takes vertices, indices
/// or constants from the title's own allocator reads them over the bus.
/// Shaders write none of them (run 91: "0.0 MB compared in 0 ranges of
/// windows"), so a window on the card needs only what a card copy has
/// already: the CPU's side takes title memory as before, and what changed
/// in it goes up before each submission. No hashes, no compare, no fetch,
/// unless a shader does declare a write to it one day.
///
/// A window goes to the card while there is room under this number and
/// while the card's use is under [`window_line`] and the card has room
/// ([`crate::resource::card_copy_fits`]): textures keep their room, and once
/// they have filled the card later windows stay where they are. The CPU's
/// side stays in the PC's memory, so the memory shared with the card does
/// not shrink by this alone; what moves is what shaders read.
///
/// Unset, it follows the card's budget ([`default_window_card_mb`]).
pub(crate) fn window_card_most() -> u64 {
    // `VICTORY_HOT_AB` file: read at each placement; windows already placed stay where they are.
    if let Some(mb) = crate::hot::over("VICTORY_CARD_WINDOWS_MB").and_then(|v| v.trim().parse::<u64>().ok()) {
        return mb << 20;
    }
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        let asked = std::env::var("VICTORY_CARD_WINDOWS_MB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        let budget = || crate::host::host().and_then(|h| h.video_memory()).map(|[budget, ..]| budget);
        let mb = asked.unwrap_or_else(|| default_window_card_mb(budget()));
        tracing::info!(window_card_mb = mb, asked = asked.is_some(), "card room for windows");
        mb << 20
    })
}

/// The default of [`window_card_most`], in MiB, from the card's budget in
/// bytes: none when it is not known; 9% of it, at most 1024 MiB, from 8 GiB
/// on. 1024 on an RTX 4070 SUPER (budget 11,229 MB), with the copies of title
/// buffers at 2048 ([`default_card_limits_mb`]), moved the reads of the
/// title's allocator off the bus: the release build's gameplay went from
/// 3 to 21-25 fps (2026-11-26, log coolfox-20261126-140546).
///
/// Above 12 GiB, in the bands of [`default_card_limits_mb`], 2560 MiB (16 GB
/// cards) and from 20 GiB 5120 MiB (24 GB and more), as the 16 and 24 GB
/// tiers of crossducking/RAZDA4A-XEN (76b5813) have them. The windows came
/// to 3,552 MB in run 104, and the pages of title memory by address count
/// under this number too ([`by_address`]), so 1024 left most windows of a
/// 16 GB card in the PC's memory.
pub(crate) fn default_window_card_mb(local_vram_budget: Option<u64>) -> u64 {
    match local_vram_budget.map(|b| b >> 20) {
        Some(mb) if mb >= 20 * 1024 => 5120,
        Some(mb) if mb > 12 * 1024 => 2560,
        Some(mb) if mb >= 8 * 1024 => (mb * 9 / 100).min(1024),
        _ => 0,
    }
}

/// The share of the card's budget, in percent, that [`window_line`] starts
/// from: `VICTORY_CARD_WINDOWS_PERCENT` (50 to 97) if set, else
/// [`default_window_card_percent`] of `budget`.
pub(crate) fn window_card_percent(budget: u64) -> u64 {
    static SET: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    SET.get_or_init(|| {
        std::env::var("VICTORY_CARD_WINDOWS_PERCENT")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|percent| percent.clamp(50, 97))
    })
    .unwrap_or_else(|| default_window_card_percent(budget))
}

/// The default of [`window_card_percent`] for a budget of `budget` bytes:
/// 80 up to 12 GiB, as before; 89 above that and 91 from 20 GiB, as the 16
/// and 24 GB tiers of crossducking/RAZDA4A-XEN (76b5813) have them.
pub(crate) fn default_window_card_percent(budget: u64) -> u64 {
    match budget >> 20 {
        mb if mb >= 20 * 1024 => 91,
        mb if mb > 12 * 1024 => 89,
        _ => 80,
    }
}

/// The card's use, in bytes of a budget of `budget`, up to which a window
/// goes to the card: `percent` of the budget less `kept`, what the texture
/// queue keeps free for card copies of title buffers and for render targets
/// not made yet ([`card_room_kept`], `resource::targets_room_kept`), and
/// not over `cap`, the texture queue's own line (`resource::room_line`);
/// never under four fifths of the budget (or `percent` of it, if less), the
/// line windows had before. A line of 89 % with nothing kept takes the room
/// of the targets the world makes in its first frame, which are made with
/// no room test; once they are made and that room is given up, windows have
/// all of it. The cap keeps what play leaves free for frame generation
/// (`VICTORY_TEXTURE_ROOM_PERCENT` 86 or 80, 1.5 to 2 GB) free of windows
/// too.
pub(crate) fn window_line(budget: u64, percent: u64, kept: u64, cap: u64) -> u64 {
    let share = |percent: u64| budget / 100 * percent;
    share(percent).saturating_sub(kept).min(cap).max(share(percent.min(80)))
}

/// Whether a window of `size` bytes is to have a device-local side, before one is allocated
/// ([`window_room_for`]): exactly the checks it makes, without allocating. `Err` is why not.
pub(crate) fn window_admission(size: u64) -> Result<(), crate::residency::Fallback> {
    use crate::residency::Fallback;
    let most = window_card_most();
    if most == 0 || !cards() {
        return Err(Fallback::SwitchOff);
    }
    let Some(host) = host() else {
        return Err(Fallback::HostUnavailable);
    };
    if !host.card_ready() {
        return Err(Fallback::HostUnavailable);
    }
    let memory = host.video_memory();
    if let Some([budget, used, ..]) = memory
        && (used + size
            > window_line(
                budget,
                window_card_percent(budget),
                card_room_kept() + crate::resource::targets_room_kept(memory),
                crate::resource::room_line(budget),
            )
            || !crate::resource::card_copy_fits(budget, used, size))
    {
        return Err(Fallback::Budget);
    }
    if WINDOW_CARD_BYTES.load(Ordering::Relaxed) + size > most {
        return Err(Fallback::Cap);
    }
    Ok(())
}

/// The most [`ARENA_CARD_BYTES`] may come to: 4 GiB unless `VICTORY_MEMORY_CARD_MB` says otherwise.
pub(crate) fn arena_card_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        let mb = std::env::var("VICTORY_MEMORY_CARD_MB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        mb.unwrap_or(4096) << 20
    })
}

/// `(on the card, in the PC's memory, at most on the card)`, in bytes, of the arenas alive.
pub(crate) fn arena_bytes() -> (u64, u64, u64) {
    (ARENA_CARD_BYTES.load(Ordering::Relaxed), ARENA_SPILLED_BYTES.load(Ordering::Relaxed), arena_card_most())
}

/// Adds `len` to `counter` if the sum stays within `most`; otherwise leaves it as it was.
pub(crate) fn take_under(counter: &AtomicU64, len: u64, most: u64) -> bool {
    if counter.fetch_add(len, Ordering::Relaxed) + len > most {
        counter.fetch_sub(len, Ordering::Relaxed);
        return false;
    }
    true
}

/// A buffer in the card's memory for a window of `size` bytes, if it is to
/// be there ([`window_card_most`]).
pub(crate) fn window_card_for(size: u64) -> Option<CardSide> {
    let there = window_room_for(size);
    if there.is_some() || !windows_own() || !cards() {
        return there.map(|buffer| (buffer, Some(&WINDOW_CARD_BYTES)));
    }
    // Two sides all the same, the card's in the PC's memory.
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    // The second side is system memory: it is counted in the placement ledger, not against
    // the windows' device-local budget.
    let (buffer, _) = host.shared_buffer(size)?;
    Some((buffer, None))
}

/// The most bytes of windows outside buffers that lie in the card's memory
/// and are filled by the CPU through the bus (`VICTORY_WINDOWS_BAR_MB`; unset,
/// [`window_mapped_default`]): one buffer (`D3D12_HEAP_TYPE_GPU_UPLOAD`), no CPU's side, no
/// copy to send and no list of changes, unlike [`window_card_most`]. The CPU
/// only writes them, as no shader is declared to write a window; if one were,
/// its snapshot and compare would read through the bus, right but slow. In a
/// captured frame the lists take 26 ms of the card instead of 29, the frame 32
/// instead of 36; filling them costs the CPU what it did.
///
/// Windows go there while a fifth of the card's budget is free, as with
/// [`window_room_for`], which this comes before.
pub(crate) fn window_mapped_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        let big_card = host()
            .and_then(|host| host.video_memory())
            .is_some_and(|[budget, ..]| budget >= WINDOW_MAPPED_BIG_CARD);
        let unset = window_mapped_default(
            crate::residency::shared_is_small(),
            crate::residency::small_host_ram(),
            big_card,
        );
        std::env::var("VICTORY_WINDOWS_BAR_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(unset) << 20
    })
}

/// [`window_mapped_most`] in MiB when `VICTORY_WINDOWS_BAR_MB` is unset.
/// 4096 when the shared budget is small and card memory can be mapped; else
/// 3072 on a small host, by itself: Windows lets a card share at most half
/// the RAM, and the windows filled that on a 16 GB PC (RTX 3060) about a
/// minute into the world: `0x8007000E` on a host command list, then a driver
/// fault (issue #1520; PR #6, the launcher's auto of 85a529b, lost when the
/// script became a shim). Else 4096 on a card with a big budget
/// ([`WINDOW_MAPPED_BIG_CARD`]): on an RTX 5080 16 GB with 32 GB of RAM the
/// process's shared GPU memory was 1.6-2.4 GB lower in the world and the
/// card's own 1.9-2.2 GB higher, with the picture unchanged. Other machines
/// keep them off, as before. An explicit
/// `VICTORY_WINDOWS_BAR_MB` (0 included) decides as before.
pub(crate) fn window_mapped_default(shared_small: bool, small_ram: bool, big_card: bool) -> u64 {
    if shared_small {
        4096
    } else if small_ram {
        3072
    } else if big_card {
        4096
    } else {
        0
    }
}

pub(crate) fn mapped_window_use() -> u64 {
    WINDOW_MAPPED_BYTES.load(Ordering::Relaxed).saturating_sub(tiled::mapped_unbacked_bytes())
}

/// A buffer for a window of `size` bytes in card memory the CPU maps, if it is
/// to be there ([`window_mapped_most`]).
pub(crate) fn window_mapped_for(size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    with_window_mapped_room(size, |host| host.mapped_card_buffer(size, true))
}

/// A reserved window and its dense counterpart use the same virtual-byte
/// admission budget. Only tiles actually allocated contribute to memory use.
pub(crate) fn with_window_mapped_room<T>(size: u64, make: impl FnOnce(&crate::host::Host) -> Option<T>) -> Option<T> {
    let most = window_mapped_most();
    if most == 0 {
        return None;
    }
    let host = host()?;
    // Nothing to ask for without card memory the CPU maps (no resizable BAR).
    if !host.mapped_card_memory() {
        return None;
    }
    if let Some([budget, used, ..]) = host.video_memory()
        && used + size > budget / 10 * 8
    {
        return None;
    }
    if WINDOW_MAPPED_BYTES.fetch_add(size, Ordering::Relaxed) + size > most {
        WINDOW_MAPPED_BYTES.fetch_sub(size, Ordering::Relaxed);
        return None;
    }
    let made = make(host);
    if made.is_none() {
        WINDOW_MAPPED_BYTES.fetch_sub(size, Ordering::Relaxed);
    }
    made
}

/// Whether windows outside buffers have two sides too, so that submissions
/// in the air read the bytes they were prepared with (`VICTORY_WINDOWS_OWN=1`;
/// off by default: it takes the windows' bytes again, 3.3 GB in capture
/// replay2, and what changes in them under submissions in the air is what the
/// title's CPU writes, which it does not while they read it).
pub(crate) fn windows_own() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WINDOWS_OWN").is_some_and(|v| v == "1"))
}

/// [`window_card_for`] in the card's own memory.
pub(crate) fn window_room_for(size: u64) -> Option<ID3D12Resource> {
    let most = window_card_most();
    if most == 0 || !cards() {
        return None;
    }
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    // Windows stay under their line ([`window_line`]: a share of the budget by the card's
    // size, less the room kept) and never pass the texture line either.
    let memory = host.video_memory();
    if let Some([budget, used, ..]) = memory
        && (used + size
            > window_line(
                budget,
                window_card_percent(budget),
                card_room_kept() + crate::resource::targets_room_kept(memory),
                crate::resource::room_line(budget),
            )
            || !crate::resource::card_copy_fits(budget, used, size))
    {
        WINDOW_ROOM_REFUSED[0].fetch_add(1, Ordering::Relaxed);
        WINDOW_ROOM_REFUSED[1].fetch_add(size, Ordering::Relaxed);
        return None;
    }
    if WINDOW_CARD_BYTES.fetch_add(size, Ordering::Relaxed) + size > most {
        WINDOW_CARD_BYTES.fetch_sub(size, Ordering::Relaxed);
        WINDOW_ROOM_REFUSED[0].fetch_add(1, Ordering::Relaxed);
        WINDOW_ROOM_REFUSED[1].fetch_add(size, Ordering::Relaxed);
        return None;
    }
    let buffer = host.uav_buffer(size);
    if buffer.is_none() {
        WINDOW_CARD_BYTES.fetch_sub(size, Ordering::Relaxed);
    }
    buffer
}

/// Windows get their side in the card's own memory ([`window_room_for`])
/// only once asked for in this many frames after the one they were made in,
/// those asked for in the most frames first (`VICTORY_CARD_WINDOWS_LATE`;
/// "1" is 2 frames, another number that many; unset or 0, when made, as
/// before). Made with the window, the room went to whichever came first,
/// and many windows are read in one frame only.
pub(crate) fn card_late() -> u32 {
    static FRAMES: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *FRAMES.get_or_init(|| {
        match std::env::var("VICTORY_CARD_WINDOWS_LATE").ok().and_then(|v| v.trim().parse::<u32>().ok()) {
            Some(1) => 2,
            Some(frames) => frames,
            None => 0,
        }
    })
}

/// Gives the windows due ([`card_late`]) their side on the card. The window
/// becomes a new copy whose CPU's side is the old copy's buffer, with the
/// same bytes: slots made earlier still show that buffer, and as the new
/// copy is brought up to date there they read what they read before, over
/// the bus. Slots made after, root views and the copy's own refreshes take
/// the new copy and its card side.
///
/// Only windows that only the table holds (no list, no pass), that were
/// asked for in the last frame, that shaders never wrote, and with no side
/// of their own. The buffers are made with no lock held; a window handed
/// out in the meantime stays as it is. Called by [`let_go_idle`].
pub(crate) fn card_late_windows() {
    let late = card_late();
    if late == 0 || !cards() || WINDOW_CARD_BYTES.load(Ordering::Relaxed) >= window_card_most() {
        return;
    }
    let frame = crate::host::moment() >> 32;
    let mut due: Vec<((u64, u64), Arc<Shadow>)> = {
        let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        map.iter()
            .filter(|(_, s)| {
                s.window
                    && s.card.is_none()
                    && s.place.is_none()
                    && s.tiled.is_none()
                    && !s.mapped
                    && !s.written.load(Ordering::Relaxed)
                    && s.frames.load(Ordering::Relaxed) >= late
                    && frame.saturating_sub(s.used.load(Ordering::Relaxed) >> 32) <= 1
                    && Arc::strong_count(s) == 1
            })
            .map(|(key, s)| (*key, s.clone()))
            .collect()
    };
    if due.is_empty() {
        return;
    }
    due.sort_unstable_by_key(|(_, s)| std::cmp::Reverse(s.frames.load(Ordering::Relaxed)));
    due.truncate(LATE_AT_ONCE);
    let mut made = Vec::new();
    for (key, old) in due {
        let Some(on_card) = window_room_for(old.len) else {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::CardLateRefused, 1);
            break;
        };
        let (start, len) = (old.start, old.len);
        crate::host::name(&on_card, || format!("title memory {start:#x}+{len:#x} on the card"));
        // SAFETY: a live buffer.
        let gpu = unsafe { on_card.GetGPUVirtualAddress() };
        let mut shadow = Shadow::new(on_card, old.data, gpu, start, len);
        shadow.window = true;
        shadow.card = Some(Card {
            staging: CardCpu::Shared(old.buffer.clone()),
            before: std::sync::OnceLock::new(),
            before_lock: Mutex::new(()),
            dirty: Mutex::default(),
            sent: Mutex::default(),
            touched: Default::default(),
            me: std::sync::OnceLock::new(),
            size: len,
            counted: Some(&WINDOW_CARD_BYTES),
        });
        for (to, from) in [
            (&shadow.used, &old.used),
            (&shadow.asked[0], &old.asked[0]),
            (&shadow.asked[1], &old.asked[1]),
            (&shadow.unsized_asks, &old.unsized_asks),
        ] {
            to.store(from.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        shadow.frames.store(old.frames.load(Ordering::Relaxed), Ordering::Relaxed);
        made.push((key, old, Arc::new(shadow)));
    }
    let mut moved = Vec::new();
    let mut unused = Vec::new();
    {
        let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        for (key, old, shadow) in made {
            // Ours and the table's: nothing took it since.
            if map.get(&key).is_some_and(|s| Arc::ptr_eq(s, &old)) && Arc::strong_count(&old) == 2 {
                carded(&shadow);
                map.insert(key, shadow);
                moved.push(old);
            } else {
                unused.push(shadow);
            }
        }
    }
    drop(unused);
    for old in moved {
        #[cfg(feature = "diagnostics")]
        {
            crate::copystat::add(crate::copystat::C::CardLateMoved, 1);
            crate::copystat::add(crate::copystat::C::CardLateMovedBytes, old.len);
        }
        crate::host::retire(old);
    }
}
