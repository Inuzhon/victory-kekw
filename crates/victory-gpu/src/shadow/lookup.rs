use super::*;

/// The window grid in bytes for a setting in KiB: a power of two from
/// 64 KiB to 4 MiB, 4 MiB for anything else.
pub(crate) fn grid(kb: Option<u64>) -> u64 {
    match kb {
        Some(kb) if kb.is_power_of_two() && (64..=4096).contains(&kb) => kb << 10,
        _ => WINDOW,
    }
}

/// What an ask without a length can read past the end of its 4 MiB cell,
/// in bytes: 2 MiB unless `VICTORY_WINDOW_REACH_KB` says otherwise (a
/// multiple of 64, 4096 at the most; 0: nothing, as before).
/// A root view has no length: the console reads from its address as far as
/// the program goes. The title binds each mesh's vertex block that way, and
/// the block's streams lie megabytes apart (positions, then normals, texture
/// coordinates, part numbers). A window that ended with the cell cut off
/// every block that began near the cell's end: what lay past it read zeros,
/// so a vehicle's body came out with triangles drawn to its origin and no
/// normals or texture coordinates. (One captured frame: 3,613 such views, 4
/// with a stream that began past its window; a van's block of 1.1 MB began
/// 128 KiB below the line.)
/// shortcut: a block longer than this that begins nearer than its length to
/// the line is still cut off; the longest stream offset seen is 2.4 MB. The
/// whole next cell would hold them all and makes every such window 8 MiB.
pub(crate) fn reach() -> u64 {
    static REACH: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *REACH.get_or_init(|| {
        let kb = std::env::var("VICTORY_WINDOW_REACH_KB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        reach_of(kb)
    })
}

/// The reach in bytes for a setting in KiB: a multiple of 64 KiB up to
/// 4 MiB, 2 MiB for anything else.
pub(crate) fn reach_of(kb: Option<u64>) -> u64 {
    match kb {
        Some(kb) if kb % 64 == 0 && kb <= 4096 => kb << 10,
        _ => 2 << 20,
    }
}

/// The window (start, bytes) of an ask without a length at `address`: its
/// 4 MiB cell and `reach` bytes of the next ([`reach`]).
pub(crate) fn unsized_window(address: u64, reach: u64) -> (u64, u64) {
    (address & !(WINDOW - 1), WINDOW + reach)
}

/// The window an ask names. An ask without a length names its cell's long
/// window ([`unsized_window`]); so does an ask with a length whose window on
/// `grid` is that very cell, so that a cell's memory is held once whoever
/// asks (two windows of one cell are two copies of its memory). Other asks
/// with a length (cut finer than a cell, or over more than one) name the
/// window they did.
pub(crate) fn named_window(address: u64, end: u64, unsized_ask: bool, grid: u64, reach: u64) -> (u64, u64) {
    let long = unsized_window(address, reach);
    if unsized_ask {
        return long;
    }
    let sized = window_of(address, end, grid);
    if sized == (long.0, WINDOW) { long } else { sized }
}

/// The part (start, bytes) of `[address, address + len)` that lies in
/// `[start, start + bytes)`, if any does.
pub(crate) fn overlap(address: u64, len: u64, start: u64, bytes: u64) -> Option<(u64, u64)> {
    let from = address.max(start);
    let to = (address + len).min(start + bytes);
    (from < to).then(|| (from, to - from))
}

/// The window (start, bytes) of title memory for an ask of `[address,
/// end)` on a grid of `grid` bytes.
pub(crate) fn window_of(address: u64, end: u64, grid: u64) -> (u64, u64) {
    let start = address & !(grid - 1);
    (start, end.next_multiple_of(grid) - start)
}

/// Whether the window of an ask without a length begins at the ask instead
/// of at the 4 MiB line below it. Such an ask (a root view) reads from its
/// address to the end of its 4 MiB cell and [`reach`] on; what lies below the lowest
/// address ever asked for in the cell is memory the host zeroed and nothing
/// reads (513 of run 65's 782 windows were asked for that way, 2,052 MB;
/// of all windows' 3,236 MB, 1,988 MB were ever copied). With this on, the
/// window is the cell's tail from the ask's step on ([`TAIL_STEP`]); an ask
/// lower in the cell later makes a longer tail, which every ask from then
/// on takes, and the shorter one goes when nothing holds it any more.
/// shortcut: off unless `VICTORY_WINDOW_TAILS=1`. A longer tail is another
/// host buffer than the shorter one: what was bound to the shorter stays
/// right only because every list brings up to date the copy it bound
/// (`draw.rs` keeps a root view's copy with its slot). It pays only
/// together with `VICTORY_WINDOW_KB` below 4096: on the 4 MiB grid an ask
/// with a length in the same cell makes the whole cell's window, and the
/// tail is that.
pub(crate) fn tails() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WINDOW_TAILS").is_some_and(|v| v == "1"))
}

/// The window (start, bytes) a tail ask at `address` makes: from the ask's
/// step ([`TAIL_STEP`]) to the end of its 4 MiB cell and `reach` bytes on
/// ([`reach`]).
pub(crate) fn tail_of(address: u64, end: u64, reach: u64) -> (u64, u64) {
    let (cell, len) = window_of(address, end, WINDOW);
    let start = address & !(TAIL_STEP - 1);
    (start, cell + len + reach - start)
}

/// Of `windows` (start, bytes), the one an ask of `[address, end)` that
/// may take any window takes ([`find_any`]): the longest that holds the
/// whole range.
pub(crate) fn holder(windows: impl Iterator<Item = (u64, u64)>, address: u64, end: u64) -> Option<(u64, u64)> {
    windows
        .filter(|&(start, bytes)| start <= address && start + bytes >= end)
        .max_by_key(|&(start, bytes)| (bytes, std::cmp::Reverse(start)))
}

/// Whether windows may be smaller than their 4 MiB cell (a finer grid, or
/// tails): only then is there more than one window to choose from.
pub(crate) fn fine() -> bool {
    !grow() && (tails() || window() < WINDOW)
}

/// Whether a window covers only what was asked for in its 4 MiB cell, and
/// grows when more is (`VICTORY_WINDOW_GROW=1`; off by default).
///
/// A window is the PC's memory, all of it, whatever is read (run
/// nv-1127-k, RTX 5080: 727 windows, 3,100 MB, all resident; between the
/// lowest and highest address asked for in each, 1,700 MB). Cut on a finer
/// grid (`VICTORY_WINDOW_KB`, `VICTORY_WINDOW_TAILS`) the same memory lay
/// in several windows held at once, each by the descriptor slots made on
/// it (nv-1127-l: 3,060 MB of windows over 1,746 MB of title memory).
///
/// Here a cell has one window, from the lowest [`GROW_STEP`] asked for to
/// the highest (for an ask without a length, to the cell's end and
/// [`reach`] past it, which it reads). An ask past it makes a longer window that takes the place of
/// the shorter one: [`find`] gives the longer one from then on, the pass
/// over the heap remakes the slots that show the shorter one
/// ([`taken_over`]), and until nothing holds the shorter one any more what
/// is brought up to date or written through the longer one is through it
/// too ([`Shadow::forward`]).
///
/// A slot of a draw's table made on the shorter window is made again by
/// the next draw that reads it (`State::table_entry`), a slot the pass
/// keeps by the next pass. Until then the two windows are two copies of the
/// same bytes: what shaders write through one reaches the other a frame
/// late (copy back, then refresh).
pub(crate) fn grow() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WINDOW_GROW").is_some_and(|v| v == "1"))
}

/// Whether `buffer` is a window's that a longer window took the place of.
pub(crate) fn taken_over(buffer: &ID3D12Resource) -> bool {
    use windows::core::Interface;
    grow()
        && TAKEN_OVER_N.load(Ordering::Relaxed) > 0
        && TAKEN_OVER.read().unwrap_or_else(|e| e.into_inner()).contains_key(&(buffer.as_raw() as usize))
}

/// Of what kind host copy `buffer` is (diagnostics, for the heap pass's slots
/// that show another copy than the one brought up to date): 0 a window taken
/// over, 1 a window of [`LOOSE`], 2 a copy of a view's own bytes ([`EXACT`]),
/// 3 a title buffer's copy, 4 none of these (let go).
#[cfg(feature = "diagnostics")]
pub(crate) fn copy_kind(buffer: &ID3D12Resource) -> usize {
    use windows::core::Interface;
    let raw = buffer.as_raw();
    let is = |s: &Shadow| s.buffer.as_raw() == raw;
    // (A lock at a time: each is let go before the next is taken.)
    if TAKEN_OVER.read().unwrap_or_else(|e| e.into_inner()).values().any(|s| is(s)) {
        return 0;
    }
    if LOOSE.read().unwrap_or_else(|e| e.into_inner()).values().any(|s| is(s)) {
        return 1;
    }
    if EXACT.map.read().unwrap_or_else(|e| e.into_inner()).values().any(|(s, _)| is(s)) {
        return 2;
    }
    if buffers_read().copies().any(|copy| is(copy)) {
        return 3;
    }
    4
}

/// Whether any window was taken over and is still held.
pub(crate) fn any_taken_over() -> bool {
    TAKEN_OVER_N.load(Ordering::Relaxed) > 0
}

/// Lets go of the windows taken over that only [`TAKEN_OVER`] holds: no list,
/// no pass's kept range, no newer window's [`Shadow::forward`] holds the
/// copy, and no descriptor slot its buffer. Called with [`let_go_idle`].
pub(crate) fn let_go_taken_over() {
    if !any_taken_over() {
        return;
    }
    let gone: Vec<Arc<Shadow>> = {
        let mut map = TAKEN_OVER.write().unwrap_or_else(|e| e.into_inner());
        let free: Vec<usize> = map
            .iter()
            .filter(|(_, s)| Arc::strong_count(s) == 1 && crate::host::references(&s.buffer) == 1)
            .map(|(&key, _)| key)
            .collect();
        let gone: Vec<Arc<Shadow>> = free.into_iter().filter_map(|key| map.remove(&key)).collect();
        TAKEN_OVER_N.store(map.len() as u64, Ordering::Relaxed);
        gone
    };
    for shadow in gone {
        LET_GO[0].fetch_add(1, Ordering::Relaxed);
        LET_GO[1].fetch_add(shadow.len, Ordering::Relaxed);
        crate::host::retire(shadow);
    }
}

/// For the memory line: windows taken over and still held, and their bytes.
#[cfg(feature = "diagnostics")]
pub(crate) fn taken_over_held() -> (u64, u64) {
    let map = TAKEN_OVER.read().unwrap_or_else(|e| e.into_inner());
    (map.len() as u64, map.values().map(|s| s.len).sum())
}

/// For the memory line: the bytes of title memory the windows alive lie
/// over (each byte once), beside the windows' own bytes in
/// [`memory`]: the difference is memory that is in more than one window,
/// which is copied once for each.
#[cfg(feature = "diagnostics")]
pub(crate) fn window_cover() -> u64 {
    let loose = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    cover(loose.keys().copied())
}

/// The bytes `windows` (start, bytes; in order of start) lie over, each
/// byte once.
#[cfg_attr(not(any(test, feature = "diagnostics")), allow(dead_code))]
pub(crate) fn cover(windows: impl Iterator<Item = (u64, u64)>) -> u64 {
    let (mut covered, mut reached) = (0, 0);
    for (start, bytes) in windows {
        let end = start + bytes;
        if end > reached {
            covered += end - start.max(reached);
            reached = end;
        }
    }
    covered
}

/// Of `windows` (start, bytes; in order), the longest tail a tail ask at
/// `address` can take: the first that begins in the ask's cell at or below
/// the ask's page and ends where the cell ends.
pub(crate) fn longest_tail(windows: impl Iterator<Item = (u64, u64)>, address: u64, end: u64, reach: u64) -> Option<(u64, u64)> {
    let (cell, len) = window_of(address, end, WINDOW);
    let step = address & !(TAIL_STEP - 1);
    windows
        .filter(|&(start, bytes)| start >= cell && start <= step && start + bytes == cell + len + reach)
        .min()
}

/// Whether `[address, address + len)` lies in one title buffer.
pub(crate) fn in_buffer(address: u64, len: u64) -> Option<(u64, u64)> {
    let end = address.checked_add(len)?;
    let state = buffers_read();
    let (key, entry) = find_buffer(&state.map, state.max_size(), address, end)?;
    Some((key.0, entry.end - key.0))
}

/// Whether a title buffer of at most `most` bytes lies in `[address, address
/// + len)`, all of it or in part.
pub(crate) fn small_buffer_in(address: u64, len: u64, most: u64) -> bool {
    let state = buffers_read();
    state
        .map
        .range((address.saturating_sub(most), 0)..(address + len, 0))
        .any(|(key, entry)| entry.end > address && entry.end - key.0 <= most)
}

/// A copy of the memory `[start, start + len)` (an arena of
/// [`crate::memory`]'s, its directory, title memory around a small buffer)
/// for the programs that find memory by address, on the card: the structures
/// rays are traced through, read with every step of every ray.
///
/// What shaders write there by address is not brought back, so the copy is
/// the only place that has it. The CPU's side holds the bytes as they were
/// last taken, and only dwords that changed since go up.
pub(crate) fn by_address(start: u64, len: u64) -> Option<Arc<Shadow>> {
    let host = host()?;
    if !cards() || !host.card_ready() {
        return None;
    }
    // At most `arena_card_most` on the card's own memory, and while the card has room for it
    // ([`crate::resource::card_copy_fits`]); past that the side shaders see is in the PC's memory.
    let room = host.video_memory().is_none_or(|[budget, used, ..]| crate::resource::card_copy_fits(budget, used, len));
    let (staging, data) = CardCpu::allocate(len)?;
    let on_card = if room && take_under(&ARENA_CARD_BYTES, len, arena_card_most()) {
        let made = host.uav_buffer(len);
        if made.is_none() {
            ARENA_CARD_BYTES.fetch_sub(len, Ordering::Relaxed);
        }
        made
    } else {
        None
    };
    let (buffer, counted) = match on_card {
        Some(buffer) => (buffer, &ARENA_CARD_BYTES),
        None => {
            let buffer = host.shared_buffer(len)?.0;
            ARENA_SPILLED_BYTES.fetch_add(len, Ordering::Relaxed);
            (buffer, &ARENA_SPILLED_BYTES)
        }
    };
    if let Some(cpu) = staging.shared() { crate::host::name(cpu, || format!("title memory {start:#x}+{len:#x} by address, the CPU's side")); }
    crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x} by address"));
    // Drop releases the same counter charged by the allocator.
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    let mut shadow = Shadow::new(buffer, data, gpu, start, len);
    shadow.window = true;
    shadow.changes_only.store(true, Ordering::Relaxed);
    shadow.card = Some(Card {
        staging,
        before: std::sync::OnceLock::new(),
        before_lock: Mutex::new(()),
        dirty: Mutex::default(),
        sent: Mutex::default(),
        touched: Default::default(),
        me: std::sync::OnceLock::new(),
        size: len,
        counted: Some(counted),
    });
    let shadow = Arc::new(shadow);
    carded(&shadow);
    Some(shadow)
}

/// A window the pass over the heap brought up to date for slots that shaders
/// pick by index (`draw.rs`, `heap_buffer_pass`) counts as asked for in this
/// frame, as one a draw names does ([`loose`]'s note). The pass keeps the
/// copies it found from pass to pass and looks a slot up again only when it
/// is written (or every 16 passes), so without this the windows read only
/// through the heap looked cold to [`card_late`] and [`let_go_idle`] however
/// often the mesh shaders read them (issue 4036: 266 windows, 1,140 MB, all
/// left in the PC's memory). `VICTORY_HEAP_WINDOWS_USED=0` leaves it out.
pub(crate) fn heap_used(shadow: &Shadow) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_WINDOWS_USED").is_none_or(|v| v != "0")) || !shadow.window {
        return;
    }
    let now = crate::host::moment();
    let was = shadow.used.load(Ordering::Relaxed);
    if was != now {
        shadow.used.store(now, Ordering::Relaxed);
        if was >> 32 != now >> 32 {
            shadow.frames.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub(crate) fn loose(address: u64, end: u64, unsized_ask: bool, any: bool) -> Option<Arc<Shadow>> {
    let (cell, _) = window_of(address, end, WINDOW);
    let named = named_window(address, end, unsized_ask, window(), reach());
    // Under the lock, with the handing out: see `let_go_idle`.
    let note = |shadow: &Shadow| {
        // (Read first: the lines are shared by all recording threads.)
        let now = crate::host::moment();
        let was = shadow.used.load(Ordering::Relaxed);
        if was != now {
            shadow.used.store(now, Ordering::Relaxed);
            if was >> 32 != now >> 32 {
                shadow.frames.fetch_add(1, Ordering::Relaxed);
            }
        }
        if shadow.asked[0].load(Ordering::Relaxed) > address {
            shadow.asked[0].fetch_min(address, Ordering::Relaxed);
        }
        if shadow.asked[1].load(Ordering::Relaxed) < end {
            shadow.asked[1].fetch_max(end, Ordering::Relaxed);
        }
        if unsized_ask {
            shadow.unsized_asks.fetch_add(1, Ordering::Relaxed);
        }
    };
    if grow() {
        return grown(address, end, unsized_ask, &note);
    }
    // The window is there already (nearly always): readers share the lock.
    if !(unsized_ask && tails()) && !(any && fine() && !unsized_ask) {
        let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        if let Some(shadow) = map.get(&named) {
            note(shadow);
            return Some(shadow.clone());
        }
    }
    let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    let (start, len) = if unsized_ask && tails() {
        let there = map.range((cell, 0)..=(address, u64::MAX)).map(|(key, _)| *key);
        longest_tail(there, address, end, reach()).unwrap_or_else(|| tail_of(address, end, reach()))
    } else if any && (fine() || take_longer()) && !unsized_ask {
        // The windows that begin in the ask's cell at or below the ask (one
        // that begins in a cell below and reaches this far is passed over:
        // the ask then makes its own).
        let there = map.range((cell, 0)..=(address, u64::MAX)).map(|(key, _)| *key);
        let held = holder(there, address, end);
        if !fine()
            && let Some(held) = held
            && held != named
            && !map.contains_key(&named)
        {
            TAKEN[0].fetch_add(1, Ordering::Relaxed);
            TAKEN[1].fetch_add(named.1, Ordering::Relaxed);
        }
        held.unwrap_or(named)
    } else {
        named
    };
    if let Some(shadow) = map.get(&(start, len)) {
        note(shadow);
        return Some(shadow.clone());
    }
    let shadow = made_window(start, len)?;
    note(&shadow);
    map.insert((start, len), shadow.clone());
    Some(shadow)
}

/// A new copy of the window `[start, start + len)` of title memory outside
/// buffers (not yet in [`LOOSE`]).
pub(crate) fn made_window(start: u64, len: u64) -> Option<Arc<Shadow>> {
    // In place, if asked for and the window's memory can be opened: the
    // window is the title's own memory, with nothing to copy.
    if let Some(placed) = crate::port::place_for(start, len, true).or_else(|| crate::inplace::place_for(start, len, true)) {
        let shadow = Arc::new(Shadow::placed(placed, start, len, true));
        remember_placed(&shadow);
        return Some(shadow);
    }
    let tiled = windows_tiled() && len != 0 && start.is_multiple_of(TILE as u64) && len.is_multiple_of(TILE as u64);
    if tiled && tilepool::usable(Kind::Mapped)
        && let Some(buffer) = with_window_mapped_room(len, |_| tilepool::reserved_buffer(len))
    {
        return Some(tiled_window(buffer, start, len, Kind::Mapped, None));
    }
    // One buffer in the card's memory, filled by the CPU through the bus.
    if let Some((buffer, data)) = window_mapped_for(len) {
        crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x} mapped on the card"));
        // SAFETY: a live buffer.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        let mut shadow = Shadow::new(buffer, data, gpu, start, len);
        shadow.window = true;
        shadow.mapped = true;
        return Some(Arc::new(shadow));
    }
    // With room for windows on the card (`window_card_most`): shaders get a
    // buffer there, and the CPU's side beside it. With `card_late`, later.
    let card_late_blocked = card_late() > 0 && !windows_own();
    let admission = if card_late_blocked { None } else { Some(window_admission(len)) };
    // The windows the policy refuses a device-local side would stay in system memory: place them
    // over the title's own backing when it can be opened (`crate::inplace::place_fallback`).
    if admission.as_ref().is_some_and(|a| a.is_err())
        && let Some(placed) = crate::inplace::place_fallback(start, len, true)
    {
        let shadow = Arc::new(Shadow::placed(placed, start, len, true));
        remember_placed(&shadow);
        return Some(shadow);
    }
    // Two-sided copies and memory that may take a device-local side later
    // retain their contiguous CPU mapping. Only a single side can be tiled.
    if tiled && !windows_own()
        && let Some(Err(why)) = admission
        && tilepool::usable(Kind::Plain)
        && let Some(buffer) = tilepool::reserved_buffer(len)
    {
        return Some(tiled_window(buffer, start, len, Kind::Plain, Some(why)));
    }
    let card_side = |len| {
        if card_late_blocked {
            None
        } else {
            window_card_for(len)
        }
    };
    let (buffer, data, cpu) = buffer_sides(len, card_side)?;
    let card = cpu.map(|(staging, counted)| {
        crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x} on the card"));
        if let Some(cpu) = staging.shared() {
            crate::host::name(cpu, || format!("title memory {start:#x}+{len:#x}"));
        }
        Card {
            staging,
            before: std::sync::OnceLock::new(),
            before_lock: Mutex::new(()),
            dirty: Mutex::default(),
            sent: Mutex::default(),
            touched: Default::default(),
            me: std::sync::OnceLock::new(),
            size: len,
            counted,
        }
    });
    if card.is_none() { crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x}")); }
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    tracing::debug!(
        start = format_args!("{start:#x}"),
        len,
        "loose memory copied to the host"
    );
    let mut shadow = Shadow::new(buffer, data, gpu, start, len);
    shadow.window = true;
    shadow.card = card;
    if let Some(admission) = admission
        && crate::residency::class_of(&shadow.buffer) != crate::residency::HeapClass::DeviceLocal
    {
        shadow.fallback = (len, admission.err().unwrap_or(crate::residency::Fallback::AllocationFailed));
        crate::residency::fallback_add(shadow.fallback.0, shadow.fallback.1, true);
    }
    let shadow = Arc::new(shadow);
    if shadow.card.is_some() {
        carded(&shadow);
    }
    Some(shadow)
}

pub(crate) fn tiled_window(buffer: ID3D12Resource, start: u64, len: u64, kind: Kind, fallback: Option<crate::residency::Fallback>) -> Arc<Shadow> {
    crate::host::name(&buffer, || format!("tiled title memory {start:#x}+{len:#x}"));
    // SAFETY: a live reserved buffer with a stable virtual address.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    let mut shadow = Shadow::new(buffer, std::ptr::null_mut(), gpu, start, len);
    shadow.window = true;
    shadow.mapped = kind == Kind::Mapped;
    shadow.tiled = Some(Tiled::new(kind, len, fallback));
    Arc::new(shadow)
}

/// The window (start, end) that holds `[address, reach)` and the cell's
/// window `now` (start, bytes), on [`GROW_STEP`]s.
pub(crate) fn grown_extent(address: u64, reach: u64, now: Option<(u64, u64)>) -> (u64, u64) {
    let (from, to) = (address & !(GROW_STEP - 1), reach.next_multiple_of(GROW_STEP));
    match now {
        Some((start, len)) => (from.min(start), to.max(start + len)),
        None => (from, to),
    }
}

/// Of the windows in `map`, by (start, bytes), the one that begins in
/// `cell` at or below `address` and holds `[address, reach)`.
pub(crate) fn holding_in<T: Clone>(map: &BTreeMap<(u64, u64), T>, cell: u64, address: u64, reach: u64) -> Option<T> {
    map.range((cell, 0)..=(address, u64::MAX))
        .rev()
        .find(|&(&(start, len), _)| start <= address && start + len >= reach)
        .map(|(_, window)| window.clone())
}

/// The chain of the window that takes the place of `old`: those of `old`'s
/// chain `before` that are still held, then `old`.
pub(crate) fn chained<T>(before: &[std::sync::Weak<T>], old: &Arc<T>) -> Vec<std::sync::Weak<T>> {
    let mut chain = before.to_vec();
    chain.retain(|w| w.strong_count() > 0);
    chain.push(Arc::downgrade(old));
    chain
}

/// Where an ask ending at `end` in `cell` reads to. An ask without a length
/// reads from its address to its cell's end and `reach` bytes past it, as
/// its window does without [`grow`] ([`unsized_window`]).
pub(crate) fn grow_reach(cell: u64, end: u64, unsized_ask: bool, reach: u64) -> u64 {
    if unsized_ask { end.max(cell + WINDOW + reach) } else { end }
}

/// [`loose`] with [`grow`]: the window of the ask's cell, grown first if it
/// does not hold the ask.
pub(crate) fn grown(address: u64, end: u64, unsized_ask: bool, note: &dyn Fn(&Shadow)) -> Option<Arc<Shadow>> {
    let (cell, _) = window_of(address, end, WINDOW);
    let reach = grow_reach(cell, end, unsized_ask, reach());
    // The window that begins in the cell, if it holds the ask. Not one of
    // the cell below that reaches this far: `find` would give that one until
    // the cell has a window of its own and this one from then on, and a slot
    // made on the first would show a window nothing brings up to date (it
    // was not taken over). One window per cell, changed only by a takeover;
    // memory at a cell's line may be in two windows.
    if let Some(shadow) = holding_in(&LOOSE.read().unwrap_or_else(|e| e.into_inner()), cell, address, reach) {
        note(&shadow);
        return Some(shadow);
    }
    let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    if let Some(shadow) = holding_in(&map, cell, address, reach) {
        note(&shadow);
        return Some(shadow);
    }
    // The cell's window now (one at most begins in a cell), which the new
    // one takes in.
    let now = map.range((cell, 0)..(cell + WINDOW, 0)).next().map(|(&key, shadow)| (key, shadow.clone()));
    let (from, to) = grown_extent(address, reach, now.as_ref().map(|(key, _)| *key));
    let shadow = made_window(from, to - from)?;
    if let Some((key, old)) = now {
        use windows::core::Interface;
        map.remove(&key);
        // A copy, not taken: a thread that got `old` from `find` before
        // this may still bring it up to date, and must forward to them.
        let before = chained(&old.before_me.lock().unwrap_or_else(|e| e.into_inner()), &old);
        *shadow.before_me.lock().unwrap_or_else(|e| e.into_inner()) = before;
        if !old.taken_over.swap(true, Ordering::Relaxed) {
            let mut taken = TAKEN_OVER.write().unwrap_or_else(|e| e.into_inner());
            taken.insert(old.buffer.as_raw() as usize, old.clone());
            TAKEN_OVER_N.store(taken.len() as u64, Ordering::Relaxed);
        }
        shadow.asked[0].fetch_min(old.asked[0].load(Ordering::Relaxed), Ordering::Relaxed);
        shadow.asked[1].fetch_max(old.asked[1].load(Ordering::Relaxed), Ordering::Relaxed);
        shadow.unsized_asks.fetch_add(old.unsized_asks.load(Ordering::Relaxed), Ordering::Relaxed);
        GROWN[0].fetch_add(1, Ordering::Relaxed);
    }
    note(&shadow);
    map.insert((from, to - from), shadow.clone());
    Some(shadow)
}

/// Power-of-two host allocation size for a pooled [`exact`] view of `len` bytes.
pub(crate) fn exact_bucket(len: u64) -> u64 {
    len.max(EXACT_MIN_ALLOC).next_power_of_two().min(EXACT_MOST)
}

/// Host allocation size [`exact`] uses for `len` bytes under the current
/// pooling policy (`exact_bucket(len)` when pooled, `len.next_multiple_of(256)`
/// when `VICTORY_EXACT_POOL_MB=0`).
#[cfg(test)]
pub(crate) fn exact_alloc_size(len: u64) -> u64 {
    if exact_pool_limit() > 0 {
        exact_bucket(len)
    } else {
        len.next_multiple_of(256)
    }
}

/// Byte budget for quarantined + ready recycled buffers in [`exact`]
/// (`VICTORY_EXACT_POOL_MB`; `0` disables pooling and bucket rounding; unset
/// defaults to 64 MiB on a small host, 256 MiB under limited host RAM, else
/// 320 MiB — a small host's L0 must not fill what Windows lets the card
/// share, issue #1520).
pub(crate) fn exact_pool_limit_from(small_ram: bool, limited_ram: bool, override_mb: Option<u64>) -> u64 {
    match override_mb {
        Some(mb) => mb.saturating_mul(1 << 20),
        None if small_ram => 64 << 20,
        None if limited_ram => 256 << 20,
        None => 320 << 20,
    }
}

pub(crate) fn exact_pool_limit() -> u64 {
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        let asked = std::env::var("VICTORY_EXACT_POOL_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok());
        exact_pool_limit_from(crate::residency::small_host_ram(), crate::residency::limited_host_ram(), asked)
    })
}

/// Called by [`let_go_idle`] during the once-per-second submission sweep.
pub(crate) fn trim_exact_pool(pressured: bool) {
    let (_, finished_sub) = crate::host::submissions();
    EXACT.trim(crate::frame::current(), finished_sub, pressured);
}

/// A copy of the title memory `[address, address + len)` that starts at
/// `address` itself: for a buffer view whose bytes do not start on an
/// element of the copy its buffer has (`descriptor/host.rs` `view_home`).
/// A host view counts its first element from its buffer's start; a console
/// view starts at any address, and the title places views at ring
/// positions inside its big GPU heap. Such a view was refused and its slot
/// read zeros ("buffer view not on an element of its host copy", in every
/// run; upstream VIctory 86a5ed6 found its meshlet culling constants and
/// colour-bake parameter blocks among them and gives each a copy of its
/// own bytes, as here).
///
/// The copy is brought up to date and written back like any other (a list
/// refreshes the copy its view's slot shows, `buffer_copy`). Kept by
/// (start, bytes) for as long as a list or a slot holds it; idle entries are
/// pruned periodically into a GPU-quarantined power-of-two pool so ring-buffer
/// turnover reuses host buffers without per-frame D3D12 allocations.
pub(crate) fn exact(address: u64, len: u64) -> Option<Arc<Shadow>> {
    EXACT.get_or_create(
        address,
        len,
        crate::frame::current(),
        ExactPolicy {
            many: EXACT_MANY,
            pool_limit: exact_pool_limit(),
            count_global: true,
        },
        || {
            let (started, _) = crate::host::submissions();
            started.saturating_add(crate::queue::queued())
        },
        || crate::host::submissions().1,
    )
}

/// With the frame line: the buffer views that got a copy of their own
/// bytes ([`exact`]), per frame over `frames`, and the copies kept/pooled now.
/// Nothing while there are none.
pub(crate) fn exact_line(frames: f64) {
    let [asked, made, reused] = [0, 1, 2].map(|i| EXACT.stats[i].swap(0, Ordering::Relaxed));
    if asked == 0 {
        return;
    }
    let (kept, quarantined, pooled_bytes) = EXACT.snapshot();
    tracing::info!(
        "buffer views off their copy's elements (they were refused and read zeros; VICTORY_VIEW_BYTES=0 refuses them again): \
         {:.1} asked for per frame, {:.1} new + {:.1} recycled copies per frame, {kept} kept ({quarantined} quarantined, {} MiB pooled)",
        asked as f64 / frames,
        made as f64 / frames,
        reused as f64 / frames,
        pooled_bytes >> 20,
    );
}

/// For device-removed reports: the copy of title memory whose host range
/// starts closest below host GPU address `va`, and where `va` is in it.
pub(crate) fn near(va: u64) -> String {
    let mut all: Vec<(u64, u64, u64)> = buffers_read()
        .copies()
        .map(|s| (s.gpu, s.start, s.len))
        .collect();
    all.extend(
        LOOSE
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|s| (s.gpu, s.start, s.len)),
    );
    let below = all.iter().filter(|c| c.0 <= va).max();
    let above = all.iter().filter(|c| c.0 > va).min();
    let mut text = match below {
        Some(&(gpu, start, len)) => format!(
            "; the nearest title memory copy below it: {start:#x}+{len:#x} at host {gpu:#x}, offset {:#x}",
            va - gpu
        ),
        None => "; no title memory copy below it".into(),
    };
    if let Some(&(gpu, start, len)) = above {
        text.push_str(&format!(
            "; the nearest above: {start:#x}+{len:#x} at host {gpu:#x} ({} copies in all)",
            all.len()
        ));
    }
    text
}
