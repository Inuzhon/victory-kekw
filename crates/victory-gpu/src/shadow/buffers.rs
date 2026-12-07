use super::*;

impl Buffers {
pub(super) const fn new() -> Self {
    Self {
        map: BTreeMap::new(),
        sizes: BTreeMap::new(),
        graphics: None,
    }
}

pub(super) fn shared_graphics(&self) -> Option<&Arc<Shadow>> {
    self.graphics.as_ref()?.shadow.as_ref()
}

pub(super) fn copy<'a>(&'a self, start: u64, entry: &'a Entry) -> Option<&'a Arc<Shadow>> {
    entry.shadow.as_ref().or_else(|| {
        self.shared_graphics().filter(|s| s.start <= start && entry.end <= s.start + s.len)
    })
}

pub(super) fn copies(&self) -> impl Iterator<Item = &Arc<Shadow>> {
    self.map.values().filter_map(|entry| entry.shadow.as_ref()).chain(self.shared_graphics())
}

pub(super) fn graphics_buffer(&self, start: u64, end: u64) -> Option<(u64, u64)> {
    let layout = self.graphics.as_ref()?;
    if layout.attempted || start < layout.start || end > layout.end {
        return None;
    }
    self.map.range((layout.start, 0)..=(start, usize::MAX))
        .filter_map(|(&(at, _), entry)| {
            let len = entry.end - at;
            (end <= entry.end && entry.end <= layout.end && len >= 16 << 20
                && at.is_multiple_of(PAGE as u64) && len.is_multiple_of(PAGE as u64))
                .then_some((at, len))
        })
        .max_by_key(|&(at, len)| (len, std::cmp::Reverse(at)))
}

pub(super) fn make_shared_graphics(&mut self, start: u64, end: u64) -> Option<Arc<Shadow>> {
    let (at, len) = self.graphics_buffer(start, end)?;
    self.graphics.as_mut()?.attempted = true;
    // A descriptor may still name an existing individual buffer. Make
    // the choice before any overlapping registered copy is handed out.
    if self.map.range((at.saturating_sub(self.max_size()), 0)..(at + len, 0))
        .any(|(_, entry)| at < entry.end && entry.shadow.is_some())
    {
        tracing::warn!("graphics heap feed: an overlapping title buffer already has its own copy");
        return None;
    }
    let Some(copy) = Shadow::graphics_copy(at, len) else {
        tracing::warn!("graphics heap feed: device-local allocation unavailable; using ordinary copies");
        return None;
    };
    tracing::info!(address = format_args!("{at:#x}"), bytes = len, "graphics heap feed: one device-local buffer");
    self.graphics.as_mut()?.shadow = Some(copy.clone());
    Some(copy)
}

pub(super) fn max_size(&self) -> u64 {
    self.sizes.keys().next_back().copied().unwrap_or(0)
}

pub(super) fn insert(&mut self, resource: usize, start: u64, len: u64) {
    if let Some(prev) = self.map.insert(
        (start, resource),
        Entry {
            end: start + len,
            shadow: None,
        },
    ) {
        let old_len = prev.end - start;
        if old_len == len {
            return;
        }
        self.decrement_size(old_len);
    }
    *self.sizes.entry(len).or_insert(0) += 1;
}

pub(super) fn remove(&mut self, resource: usize, start: u64) -> Option<Entry> {
    let removed = self.map.remove(&(start, resource))?;
    self.decrement_size(removed.end - start);
    Some(removed)
}

pub(super) fn decrement_size(&mut self, len: u64) {
    if let std::collections::btree_map::Entry::Occupied(mut entry) = self.sizes.entry(len) {
        if *entry.get() > 1 {
            *entry.get_mut() -= 1;
        } else {
            entry.remove();
        }
    }
}
}


pub(crate) fn find_buffer(
    map: &BTreeMap<(u64, usize), Entry>,
    max_size: u64,
    address: u64,
    end: u64,
) -> Option<(&(u64, usize), &Entry)> {
    let lowest = end.saturating_sub(max_size);
    if lowest > address {
        return None;
    }
    map.range((lowest, 0)..=(address, usize::MAX))
        .rev()
        .find(|(_, e)| e.end >= end)
}

pub(crate) fn buffers() -> std::sync::RwLockWriteGuard<'static, Buffers> {
    let map = BUFFERS.write().unwrap_or_else(|e| e.into_inner());
    // What threads remember of it ([`FOUND`]) is of before.
    BUFFERS_CHANGED.fetch_add(1, Ordering::SeqCst);
    map
}

/// [`BUFFERS_CHANGED`]: what [`find`] answers holds while it stays.
pub(crate) fn changes() -> u64 {
    BUFFERS_CHANGED.load(Ordering::SeqCst)
}

/// Whether [`FOUND`] is kept (`VICTORY_QUICK_FIND=0`: not).
pub(crate) fn quick_find() -> bool {
    crate::toggled!("VICTORY_QUICK_FIND")
}

/// Also remembers repeated misses in the registered buffer table.
pub(crate) fn quick_find_misses() -> bool {
    crate::asked_for!("VICTORY_QUICK_FIND_MISSES")
}

pub(crate) fn found_at(address: u64, len: u64) -> usize {
    let h = (address ^ len.rotate_left(32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (h >> 54) as usize % FOUND_MOST
}

/// What this thread remembers of an ask, if nothing changed since.
pub(crate) fn found(address: u64, len: u64) -> Option<BufferHit> {
    let changed = BUFFERS_CHANGED.load(Ordering::SeqCst);
    let hit = FOUND.with(|f| {
        let f = f.borrow();
        let (a, n, at, shadow) = f.get(found_at(address, len))?;
        if (*a, *n, *at) != (address, len, changed) {
            return None;
        }
        match shadow {
            Some(shadow) => Some(BufferHit::Found(Some(shadow.upgrade()?))),
            None => Some(BufferHit::Miss),
        }
    })?;
    if matches!(hit, BufferHit::Found(_)) {
        // Whoever takes the map to let a copy go that nobody holds finds it held
        // now, or had counted before: then it is not handed out.
        std::sync::atomic::fence(Ordering::SeqCst);
    }
    (BUFFERS_CHANGED.load(Ordering::SeqCst) == changed).then_some(hit)
}

/// Remembers an answer given while `changed` was the count.
pub(crate) fn remember(address: u64, len: u64, changed: u64, shadow: Option<&Arc<Shadow>>) {
    FOUND.with(|f| {
        let mut f = f.borrow_mut();
        if f.is_empty() {
            f.resize_with(FOUND_MOST, || (0, 0, 0, None));
        }
        f[found_at(address, len)] = (address, len, changed, shadow.map(Arc::downgrade));
    });
}

pub(crate) fn buffers_read() -> std::sync::RwLockReadGuard<'static, Buffers> {
    BUFFERS.read().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn graphics_feed_on() -> bool {
    crate::asked_for!("VICTORY_HEAP_FEED")
}

/// The title reserved the low-address graphics arena. No GPU allocation or
/// reads of the reservation happen here, since the title still has to map it.
pub fn title_graphics_reservation(start: usize, len: usize) {
    if !graphics_feed_on() || !crate::host::own_sends() || !(16 << 20..=512 << 20).contains(&len) {
        return;
    }
    let Some(end) = start.checked_add(len).filter(|&end| end <= 1 << 32) else { return };
    let mut state = buffers();
    if state.graphics.is_none() {
        state.graphics = Some(GraphicsHeap { start: start as u64, end: end as u64, attempted: false, shadow: None });
    }
}

/// Ends the graphics reservation's lifetime on a successful title release.
/// Live lists can still hold its previous backing until their fence completes.
pub fn title_graphics_release(start: usize, len: usize) {
    if start >= 1 << 32 || !graphics_feed_on() {
        return;
    }
    let retired = {
        let mut state = buffers();
        if !state.graphics.as_ref().is_some_and(|heap| {
            let end = start.saturating_add(len.max(1)) as u64;
            (start as u64) < heap.end && end > heap.start
        }) {
            return;
        }
        state.graphics.take().and_then(|heap| heap.shadow)
    };
    if let Some(copy) = retired {
        crate::host::retire(copy);
    }
}

/// A title buffer exists at `start` (`len` bytes).
pub(crate) fn register(resource: usize, start: u64, len: u64) {
    buffers().insert(resource, start, len);
}

/// The title released it; lists that still hold its copy keep it alive.
pub(crate) fn unregister(resource: usize, start: u64) {
    buffers().remove(resource, start);
}

/// The title buffer holding `address`, as (start, length), without making
/// its copy (which buffer a dropped program's root view names, and what a dispatch's root views touch for `VICTORY_BARRIER_STATS`).
pub(crate) fn extent(address: u64) -> Option<(u64, u64)> {
    let end = address.checked_add(1)?;
    let state = buffers_read();
    let (key, entry) = find_buffer(&state.map, state.max_size(), address, end)?;
    Some((key.0, entry.end - key.0))
}

/// Notes a placed copy for [`in_place_let_go`]; called where a `Shadow::placed` is made.
pub(crate) fn remember_placed(shadow: &Arc<Shadow>) {
    let mut placed = PLACED.lock().unwrap_or_else(|e| e.into_inner());
    if placed.len() >= 64 {
        placed.retain(|weak| weak.strong_count() > 0);
    }
    placed.push(Arc::downgrade(shadow));
}

/// Title memory `[at, at + len)` is about to show something else or be given up: what is in
/// place there (`crate::inplace`) is taken out of the tables, so that the next ask makes a copy
/// or opens the memory anew, and goes when no list and no slot holds it any more. Returns how
/// many.
pub(crate) fn in_place_let_go(at: u64, len: u64) -> u64 {
    let end = at.saturating_add(len);
    let mut gone: Vec<Arc<Shadow>> = Vec::new();
    {
        let mut placed = PLACED.lock().unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < placed.len() {
            match placed[i].upgrade() {
                Some(shadow) if shadow.start < end && shadow.start.saturating_add(shadow.len) > at => {
                    placed.swap_remove(i);
                    gone.push(shadow);
                }
                Some(_) => i += 1,
                None => {
                    placed.swap_remove(i);
                }
            }
        }
    }
    if gone.is_empty() {
        return 0;
    }
    // Out of the tables, by the key the ask that made each copy used; a copy the tables hold
    // under another key is removed by identity.
    {
        let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        for shadow in &gone {
            let key = (shadow.start, shadow.len);
            if map.get(&key).is_some_and(|s| Arc::ptr_eq(s, shadow)) {
                map.remove(&key);
            } else {
                map.retain(|_, s| !Arc::ptr_eq(s, shadow));
            }
        }
    }
    {
        let mut state = buffers();
        for shadow in &gone {
            let key = (shadow.start, shadow.len as usize);
            if state.map.get(&key).is_some_and(|e| e.shadow.as_ref().is_some_and(|s| Arc::ptr_eq(s, shadow))) {
                if let Some(entry) = state.map.get_mut(&key) {
                    entry.shadow = None;
                }
            } else {
                for entry in state.map.values_mut() {
                    if entry.shadow.as_ref().is_some_and(|s| Arc::ptr_eq(s, shadow)) {
                        entry.shadow = None;
                    }
                }
            }
        }
    }
    let n = gone.len() as u64;
    for shadow in gone {
        crate::host::retire(shadow);
    }
    n
}

/// For the in-place census (`crate::inplace`): the title buffers (start,
/// bytes, false) and the windows outside buffers that have a copy (start,
/// bytes, true).
pub(crate) fn spans() -> Vec<(u64, u64, bool)> {
    let mut spans: Vec<(u64, u64, bool)> = buffers_read().map.iter().map(|(key, entry)| (key.0, entry.end - key.0, false)).collect();
    let loose = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    spans.extend(loose.keys().map(|&(start, len)| (start, len, true)));
    spans
}

/// The copy of the innermost title buffer holding `[address, address +
/// len)`, made on first use. A `len` of 0 or 1 is an ask without a length
/// (a root view: the caller reads on to the copy's end).
pub(crate) fn find(address: u64, len: u64) -> Option<Arc<Shadow>> {
    lookup(address, len, false)
}

/// As [`find`], for an ask that is done with the copy when its list has
/// run (a draw's vertex and index buffers, indirect arguments): outside
/// buffer objects it takes a window that is there already and holds the
/// range ([`holder`]), and makes one of its own only if none does.
///
/// [`find`] names a window by the ask alone, which a descriptor slot needs
/// (the slot shows the window its view found when it was made, and the
/// pass that brings it up to date must find the same one). A draw needs no
/// such thing: it binds the copy it found and brings that copy up to date.
/// Named by the ask alone, every draw's range was a window of its own
/// wherever the windows are cut finer than 4 MiB: draws that bind
/// different ranges of the same memory then each copied their range, and
/// windows nothing asked for again for ten seconds were let go and made
/// (and copied) anew. Run 71, on a 256 KiB grid: 350 MB copied per frame
/// against 120 MB, 7,087 write-watch askings against 2,600, and 5,263
/// windows (4.5 GB) let go in two minutes against 393 in a whole run.
///
/// With whole windows (the default) there is one window to a cell and
/// this is exactly `find`. With `VICTORY_WINDOW_TAKE=1` the cell's own
/// window is taken when it is there; when it is not, a window that begins
/// in the cell and holds the range (made for an ask over more than one
/// cell) is taken over making the cell's own ([`TAKEN`]).
pub(crate) fn find_any(address: u64, len: u64) -> Option<Arc<Shadow>> {
    if !fine() && !take_longer() {
        return find(address, len);
    }
    lookup(address, len, true)
}

/// `VICTORY_WINDOW_TAKE=1`: on whole windows, a draw takes a longer window
/// of its cell that is there already over making the cell's own (off).
pub(crate) fn take_longer() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WINDOW_TAKE").is_some_and(|v| v == "1"))
}

/// The copy [`find`] gives for a range inside a title buffer, if it was made.
pub(crate) fn peek(address: u64, len: u64) -> Option<Arc<Shadow>> {
    let end = address.checked_add(len.max(1))?;
    let state = buffers_read();
    let (&(start, _), entry) = find_buffer(&state.map, state.max_size(), address, end)?;
    state.copy(start, entry).cloned()
}

/// All live host copies (title buffer shadows and loose windows) whose title
/// address range overlaps `[address, address + len)`.
pub(crate) fn peek_overlapping(address: u64, len: u64) -> Vec<Arc<Shadow>> {
    let mut out = Vec::new();
    for_each_overlapping(address, len, |shadow| out.push(shadow.clone()));
    out
}

/// [`peek_overlapping`]'s copies, one at a time: `f` runs under the tables'
/// read locks, so it takes no lock of its own and only clones or keeps what it
/// needs (a clone is the `AddRef` of the resource).
pub(crate) fn for_each_overlapping(address: u64, len: u64, mut f: impl FnMut(&Arc<Shadow>)) {
    let Some(end) = address.checked_add(len.max(1)) else {
        return;
    };
    {
        let state = buffers_read();
        if let Some(shared) = state.shared_graphics()
            && shared.start < end && address < shared.start + shared.len
        {
            f(shared);
        }
        for (_, entry) in state.map.range((address, 0)..(end, 0)) {
            if let Some(shadow) = &entry.shadow {
                f(shadow);
            }
        }
        let lowest = address.saturating_sub(state.max_size());
        for (_, entry) in state.map.range((lowest, 0)..(address, 0)).rev() {
            if entry.end > address
                && let Some(shadow) = &entry.shadow
            {
                f(shadow);
            }
        }
    }
    {
        let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        for (_, shadow) in map.range((address, 0)..(end, 0)) {
            f(shadow);
        }
        for (&(start, bytes), shadow) in map.range(..(address, 0)).rev().take(32) {
            if start.saturating_add(bytes) > address {
                f(shadow);
            }
        }
    }
}

/// Bytes remaining from `address` to the end of the unsized loose window that
/// `loose(address, address + 1, true, false)` would return when `!grow()`
/// (without allocating a window).
pub(crate) fn unsized_window_left(address: u64, reach: u64) -> u64 {
    let (start, len) = unsized_window(address, reach);
    start.saturating_add(len).saturating_sub(address)
}

/// Looks up host backing for a root constant buffer view at `address`.
///
/// Checks registered title buffers ([`BUFFERS`]) with length 1 first so small
/// registered buffers (`< 64 KiB`) and unaligned offsets inside them still hit
/// their exact title buffer (clamping the view to the remaining buffer length
/// and allowing direct binding when the buffer's GPU VA plus offset is
/// 256-byte aligned).
///
/// Outside registered title buffers:
/// - If `!address.is_multiple_of(256)` and `!grow()`, returns
///   [`RootCbv::Scratch`] with the exact byte count
///   `unsized_window_left(address, reach()).min(ROOT_CBV_LEN)` without touching
///   [`LOOSE`].
/// - Otherwise (256-byte-aligned loose addresses, or `VICTORY_WINDOW_GROW=1`,
///   where a previously grown window in the cell can extend further than a
///   fresh unsized cell), uses the existing unsized loose lookup
///   (`loose(address, address + 1, true, false)`) so aligned loose root CBVs
///   keep the exact same window identity and GPU-write coherence as root UAVs
///   and root SRVs and grown windows keep their exact `shadow.left(address)`.
pub(crate) fn find_root_cbv(address: u64) -> Option<RootCbv> {
    match lookup_buffer(address, 1) {
        BufferHit::Found(shadow) => shadow.map(RootCbv::Shadow),
        BufferHit::Miss => {
            if !address.is_multiple_of(256) && !grow() {
                let len = unsized_window_left(address, reach()).min(ROOT_CBV_LEN);
                return Some(RootCbv::Scratch(len));
            }
            let end = address.checked_add(1)?;
            loose(address, end, true, false).map(RootCbv::Shadow)
        }
    }
}

/// Returns `(start, len)` of any [`LOOSE`] window currently covering `address`.
#[cfg(test)]
pub(crate) fn loose_covering(address: u64) -> Option<(u64, u64)> {
    let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
    map.iter()
        .find(|&(&(start, len), _)| start <= address && address < start.saturating_add(len))
        .map(|(&key, _)| key)
}

/// Expected scratch length for an unaligned loose root CBV at `address` under
/// the process's active `reach()` setting when `!grow()`.
#[cfg(test)]
pub(crate) fn expected_root_cbv_scratch_len(address: u64) -> u64 {
    unsized_window_left(address, reach()).min(ROOT_CBV_LEN)
}

/// Removes a test-created loose window from [`LOOSE`].
#[cfg(test)]
pub(crate) fn remove_loose_for_test(start: u64, len: u64) {
    LOOSE.write().unwrap_or_else(|e| e.into_inner()).remove(&(start, len));
}

/// Whether `VICTORY_WINDOW_GROW=1` is active (for test assertions).
#[cfg(test)]
pub(crate) fn is_grow_for_test() -> bool {
    grow()
}

pub(crate) fn lookup(address: u64, len: u64, any: bool) -> Option<Arc<Shadow>> {
    match lookup_buffer(address, len) {
        BufferHit::Found(shadow) => shadow,
        BufferHit::Miss => {
            let end = address.checked_add(len.max(1))?;
            loose(address, end, len <= 1, any)
        }
    }
}

pub(crate) fn lookup_buffer(address: u64, len: u64) -> BufferHit {
    let quick = quick_find();
    if quick && let Some(hit) = found(address, len) {
        return hit;
    }
    let Some(end) = address.checked_add(len.max(1)) else {
        return BufferHit::Found(None);
    };
    {
        let state = buffers_read();
        match find_buffer(&state.map, state.max_size(), address, end) {
            // The copy is made already (nearly always).
            Some((&(start, _), entry)) => {
                if let Some(shadow) = state.copy(start, entry) {
                    if quick {
                    // (Nobody changes the map while this lock is held.)
                        remember(address, len, BUFFERS_CHANGED.load(Ordering::SeqCst), Some(shadow));
                    }
                    return BufferHit::Found(Some(shadow.clone()));
                }
            }
            None => {
                if quick && quick_find_misses() {
                    // This only describes the registered buffers. Loose windows still
                    // go through their own lookup with the caller's current policy.
                    remember(address, len, BUFFERS_CHANGED.load(Ordering::SeqCst), None);
                }
                return BufferHit::Miss;
            }
        }
    }
    let mut state = buffers();
    let Some((&key, hit)) = find_buffer(&state.map, state.max_size(), address, end) else {
        return BufferHit::Miss;
    };
    if let Some(shadow) = state.copy(key.0, hit).cloned() {
        return BufferHit::Found(Some(shadow));
    }
    let end = hit.end;
    if let Some(shadow) = state.make_shared_graphics(key.0, end) {
        return BufferHit::Found(Some(shadow));
    }
    let Some(entry) = state.map.get_mut(&key) else {
        return BufferHit::Found(None);
    };
    if entry.shadow.is_none() {
        let len = entry.end - key.0;
        // Rounded up so that views ending in the buffer's last 256 bytes fit.
        // Shaders write some buffers (unordered access), so not upload memory.
        let size = len.next_multiple_of(1 << 16);
        // In place, if asked for and the memory can be opened
        // (`crate::inplace::place_for`): the buffer is the title's own
        // memory. Not the big ones `cards` puts in the card's memory: those
        // are read too often to stay in the PC's.
        let big = cards() && (size >= card_limits().0 || card_all());
        // Renderer port 1 (`crate::port`, `VICTORY_PORT_CONSTANTS=1`): the
        // title's 32-bit graphics heap in place, big or not.
        if let Some(placed) = crate::port::place_for(key.0, len, false) {
            let shadow = Arc::new(Shadow::placed(placed, key.0, len, false));
            remember_placed(&shadow);
            entry.shadow = Some(shadow);
            return BufferHit::Found(entry.shadow.clone());
        }
        if !big && let Some(placed) = crate::inplace::place_for(key.0, len, false) {
            let shadow = Arc::new(Shadow::placed(placed, key.0, len, false));
            remember_placed(&shadow);
            entry.shadow = Some(shadow);
            return BufferHit::Found(entry.shadow.clone());
        }
        // Write-combined memory with `VICTORY_WC_BAR`: one buffer in the card's
        // memory that the CPU maps, no CPU's side, nothing sent, and what
        // shaders write stays there ([`wc_bar`]).
        if wc_bar(len)
            && is_write_combined(key.0, len)
            && let Some((buffer, data)) = wc_mapped_for(size)
        {
            crate::host::name(&buffer, || {
                format!("title buffer {:#x}+{len:#x} mapped on the card", key.0)
            });
            tracing::info!(
                start = format_args!("{:#x}", key.0),
                len,
                "a write-combined buffer's host copy is in card memory the CPU maps"
            );
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            let mut shadow = Shadow::new(buffer, data, gpu, key.0, len);
            shadow.mapped = true;
            *shadow.wc.get_mut() = 2;
            entry.shadow = Some(Arc::new(shadow));
            return BufferHit::Found(entry.shadow.clone());
        }
        let admission = card_admission(size);
        // The copies the policy refuses a device-local side are the ones that would stay in
        // system memory: place them over the title's own backing instead, when it can be opened
        // (`crate::inplace::place_fallback`; off by default, the mirror as the fallback).
        if admission.is_err()
            && let Some(placed) = crate::inplace::place_fallback(key.0, len, false)
        {
            let shadow = Arc::new(Shadow::placed(placed, key.0, len, false));
            remember_placed(&shadow);
            entry.shadow = Some(shadow);
            return BufferHit::Found(entry.shadow.clone());
        }
        let Some((buffer, data, cpu)) = buffer_sides(size, card_for) else {
            return BufferHit::Found(None);
        };
        let card = cpu.map(|(staging, counted)| {
            crate::host::name(&buffer, || format!("title buffer {:#x}+{len:#x} on the card", key.0));
            if let Some(cpu) = staging.shared() {
                crate::host::name(cpu, || format!("title buffer {:#x}+{len:#x}", key.0));
            }
            tracing::info!(start = format_args!("{:#x}", key.0), len, "a buffer's host copy is in the card's memory");
            Card {
                staging,
                before: std::sync::OnceLock::new(),
                before_lock: Mutex::new(()),
                dirty: Mutex::default(),
                sent: Mutex::default(),
                touched: Default::default(),
                me: std::sync::OnceLock::new(),
                size,
                counted,
            }
        });
        if card.is_none() { crate::host::name(&buffer, || format!("title buffer {:#x}+{len:#x}", key.0)); }
        // SAFETY: a live buffer.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        if len >= 16 << 20 {
            tracing::info!(
                start = format_args!("{:#x}", key.0),
                len,
                "large buffer copied to the host"
            );
        } else {
            tracing::debug!(
                start = format_args!("{:#x}", key.0),
                len,
                "buffer copied to the host"
            );
        }
        let mut shadow = Shadow::new(buffer, data, gpu, key.0, len);
        shadow.card = card;
        if crate::residency::class_of(&shadow.buffer) != crate::residency::HeapClass::DeviceLocal {
            shadow.fallback = (size, admission.err().unwrap_or(crate::residency::Fallback::AllocationFailed));
            crate::residency::fallback_add(shadow.fallback.0, shadow.fallback.1, false);
        }
        let shadow = Arc::new(shadow);
        if shadow.card.is_some() {
            carded(&shadow);
        }
        entry.shadow = Some(shadow);
    }
    BufferHit::Found(entry.shadow.clone())
}

/// The grid the windows of asks with a length are cut on, in bytes: 4 MiB
/// unless `VICTORY_WINDOW_KB` names a smaller power of two (64 at least).
/// A window is the PC's memory, all of it, however little of it is read:
/// 803 windows held 3.3 GB in run 60's gameplay, and all that was ever
/// asked for in them lay within 1.6 GB. On a grid of 1 MiB or 256 KiB a
/// window ends nearer to what is read. An ask without a length keeps the
/// 4 MiB grid whatever is set: a root view reads from its address to its
/// window's end ([`reach`] past the cell), and mesh streams bound that way reach megabytes.
/// shortcut: the default stays 4 MiB until a run with the memory line's
/// window counts has shown what the finer grids give; the same memory
/// asked for with different ranges then lies in more than one window.
pub(crate) fn window() -> u64 {
    static GRID: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *GRID.get_or_init(|| {
        let kb = std::env::var("VICTORY_WINDOW_KB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        grid(kb)
    })
}
