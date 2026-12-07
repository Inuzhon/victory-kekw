use super::*;

/// Bytes per descriptor, by heap type (views, samplers, render targets,
/// depth).
pub(crate) fn increment(kind: u32) -> Option<u32> {
    [32, 16, 128, 128].get(kind as usize).copied()
}

/// Device method. Never inlined: small enough that a release build may give
/// each codegen unit its own copy, and the device slot test compares
/// addresses.
#[inline(never)]
pub(crate) extern "system" fn increment_size(_: This, kind: u32) -> u32 {
    increment(kind).unwrap_or(0)
}

/// Device method: records the view at `handle` (descriptor memory).
pub(crate) extern "system" fn create_rtv(
    _: This,
    resource: This,
    desc: *const [u32; 6],
    handle: u64,
) {
    if handle == 0 {
        return;
    }
    // SAFETY: the title passes a description or null.
    let described = unsafe { desc.as_ref() };
    let record = RtvRecord {
        tag: RTV_TAG,
        described: u32::from(described.is_some()),
        resource,
        desc: described.copied().unwrap_or_default(),
    };
    // SAFETY: the handle is a descriptor slot, at least 112 bytes.
    unsafe { (handle as *mut RtvRecord).write_unaligned(record) };
}

/// Device method: a depth view, recorded as render target views are.
pub(crate) extern "system" fn create_dsv(
    this: This,
    resource: This,
    desc: *const [u32; 6],
    handle: u64,
) {
    create_rtv(this, resource, desc, handle);
    if handle != 0 {
        // SAFETY: just written by `create_rtv`.
        unsafe { (handle as *mut u32).write_unaligned(DSV_TAG) };
    }
}

#[inline]
pub(crate) fn views_lock() -> &'static std::sync::RwLock<Views> {
    VIEWS.get_or_init(|| {
        std::sync::RwLock::new(Views {
            list: Vec::new(),
            index: FastMap::default(),
            by_resource: FastMap::default(),
            free: Vec::new(),
            ownerless: std::collections::VecDeque::new(),
        })
    })
}

#[inline]
pub(crate) fn shapes_lock() -> &'static std::sync::RwLock<ViewShapes> {
    VIEW_SHAPES.get_or_init(|| {
        std::sync::RwLock::new(ViewShapes {
            shapes: Vec::new(),
            shape_index: FastMap::default(),
        })
    })
}

/// How many table entries of views without a resource are kept
/// ([`Views::ownerless`]). Once the shapes of placed views are full (the
/// title makes far more of them than it has kinds of textures: 4,194,304
/// after half an hour of play), every placed view it writes becomes such an
/// entry, some 15,000 a second: kept for the run they took 16.7 GB after 70
/// minutes and the frame rate fell by half. A descriptor names the view it
/// was written with for a frame or a few, so the oldest of a million are
/// long out of use; one naming a freed entry reads as stale (no view).
/// `VICTORY_OWNERLESS_VIEWS=<n>` keeps `n` (0: all, as before).
pub(crate) fn ownerless_cap() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("VICTORY_OWNERLESS_VIEWS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(1 << 20)
    })
}

/// Whether constant buffer views and views of placed memory are named whole
/// in their records ([`Views`]). On by default; `VICTORY_VIEW_INLINE=0`
/// makes every view a table entry, as before.
pub(crate) fn inline() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_VIEW_INLINE").is_none_or(|v| v != "0"))
}

/// The two record words of the 62 bits `payload` of kind `kind`.
pub(crate) fn kind_words(kind: u32, payload: u64) -> [u32; 2] {
    [payload as u32, kind << KIND_SHIFT | (payload >> 32) as u32]
}

/// The 62 bits two record words carry beside their kind.
pub(crate) fn payload(i: u32, generation: u32) -> u64 {
    u64::from(generation & GENERATIONS) << 32 | u64::from(i)
}

/// The record words that name the constant buffer view of `size` bytes at
/// `address` whole; `None` if they cannot: an address past 47 bits, or a
/// size of 16 KiB or more that is no multiple of 256 or reaches 4 MiB (the
/// size has 15 bits: bytes below 16 KiB, else units of 256 bytes). Such a
/// view is a table entry.
pub(crate) fn constant_words(address: u64, size: u32) -> Option<[u32; 2]> {
    if address >> CONSTANT_ADDRESS_BITS != 0 {
        return None;
    }
    let code = if size < 1 << 14 {
        u64::from(size)
    } else if size.is_multiple_of(256) && size >> 8 < 1 << 14 {
        1 << 14 | u64::from(size >> 8)
    } else {
        return None;
    };
    Some(kind_words(CONSTANT, code << CONSTANT_ADDRESS_BITS | address))
}

/// The constant buffer view [`constant_words`] named.
pub(crate) fn constant_of(i: u32, generation: u32) -> View {
    let payload = payload(i, generation);
    let code = (payload >> CONSTANT_ADDRESS_BITS) as u32;
    let size = if code >> 14 == 0 { code } else { (code & 0x3fff) << 8 };
    View::Constant(payload & ((1 << CONSTANT_ADDRESS_BITS) - 1), size)
}

/// A placed view's shape and its address.
pub(crate) fn shape_of(unordered: bool, resource: &[u32; 14], desc: &[u32; 16]) -> (Shape, u64) {
    let mut rest = [0u32; 14];
    rest[..10].copy_from_slice(&desc[..10]);
    rest[10..].copy_from_slice(&desc[12..]);
    (
        (unordered, *resource, rest),
        u64::from(desc[10]) | u64::from(desc[11]) << 32,
    )
}

/// Diagnostics: which words of placed views' shapes vary. Each new shape's
/// 29 words (unordered, the resource's 14, the view's 14 without its
/// address) go into a set per word, of at most 4,096 values; at 1,000 shapes
/// and then every 50,000 the distinct values per word are logged, with the
/// last shape's words. (Shapes were meant to be as many as the title has
/// kinds of textures and buffers; run leak1 filled all 4,194,304.)
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn shape_census(shape: &Shape, count: usize) {
    use std::collections::HashSet;
    static SEEN: std::sync::Mutex<Vec<HashSet<u32>>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.is_empty() {
        seen.resize_with(29, HashSet::new);
    }
    let (unordered, resource, rest) = shape;
    let words: Vec<u32> = std::iter::once(u32::from(*unordered)).chain(resource.iter().copied()).chain(rest.iter().copied()).collect();
    for (set, &w) in seen.iter_mut().zip(&words) {
        if set.len() < 4096 {
            set.insert(w);
        }
    }
    if count == 1000 || (count > 0 && count.is_multiple_of(50_000)) {
        let distinct: Vec<String> = seen.iter().map(|s| s.len().to_string()).collect();
        let last: Vec<String> = words.iter().map(|w| format!("{w:x}")).collect();
        tracing::info!(
            shapes = count,
            "placed view shapes, distinct values per word (0 unordered, 1-14 the resource, 15-24 the view's words 0-9, 25-28 its words 12-15): {}; the last: {}",
            distinct.join(" "),
            last.join(" ")
        );
    }
}

/// The record words that name the view of placed memory at `address` with
/// shape number `shape`.
pub(crate) fn placed_words(shape: u32, address: u64) -> [u32; 2] {
    kind_words(PLACED, u64::from(shape) << PLACED_ADDRESS_BITS | address)
}

#[cfg(windows)]
pub(crate) fn cache_shape_address(at: u32, shape: &Shape) {
    let idx = at as usize;
    let Some(slot) = SHAPE_ADDR_CACHE.get(idx / SHAPE_ADDR_CHUNK) else {
        return;
    };
    let chunk = slot.get_or_init(|| Box::new([const { std::sync::atomic::AtomicU64::new(SHAPE_ADDR_UNSET) }; SHAPE_ADDR_CHUNK]));
    let code = host::placed_shape_address_code(shape.0, &shape.1, &shape.2);
    chunk[idx % SHAPE_ADDR_CHUNK].store(code, std::sync::atomic::Ordering::Release);
}

#[cfg(windows)]
pub(crate) fn shape_address_code(shape: usize) -> Option<u64> {
    let chunk = SHAPE_ADDR_CACHE.get(shape / SHAPE_ADDR_CHUNK)?.get()?;
    let code = chunk[shape % SHAPE_ADDR_CHUNK].load(std::sync::atomic::Ordering::Acquire);
    (code != SHAPE_ADDR_UNSET).then_some(code)
}

/// The two words that name `view` in a record: the view itself where its
/// kind allows ([`Views`]), else its table entry.
pub(crate) fn words_for(view: View) -> [u32; 2] {
    use std::sync::atomic::Ordering::Relaxed;
    if inline() {
        match &view {
            View::Constant(address, size) => {
                if let Some(words) = constant_words(*address, *size) {
                    NAMED_WHOLE[0].fetch_add(1, Relaxed);
                    return words;
                }
            }
            View::Placed(unordered, resource, desc) => {
                let (shape, address) = shape_of(*unordered, resource, desc);
                if address >> PLACED_ADDRESS_BITS == 0 {
                    // Nearly every placed view has a shape seen before.
                    let known = if shape_cache() {
                        cached_shape_id(&shape)
                    } else {
                        shapes_read().shape_index.get(&shape).copied()
                    };
                    let shape = known.or_else(|| shapes_write().shape(shape));
                    if let Some(shape) = shape {
                        NAMED_WHOLE[1].fetch_add(1, Relaxed);
                        return placed_words(shape, address);
                    }
                }
            }
            _ => {}
        }
    }
    // A view written before keeps its entry and generation.
    if let Some(words) = views_read().entry_of(&view) {
        return words;
    }
    views_write().entry(view)
}

pub(crate) fn views_read() -> std::sync::RwLockReadGuard<'static, Views> {
    let lock = views_lock();
    match lock.try_read() {
        Ok(views) => views,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let started = std::time::Instant::now();
            let views = lock.read().unwrap_or_else(|e| e.into_inner());
            waited(1, started);
            views
        }
    }
}

pub(crate) fn views_write() -> std::sync::RwLockWriteGuard<'static, Views> {
    let lock = views_lock();
    match lock.try_write() {
        Ok(views) => views,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let started = std::time::Instant::now();
            let views = lock.write().unwrap_or_else(|e| e.into_inner());
            waited(1, started);
            views
        }
    }
}

/// `VICTORY_SHAPE_CACHE=1`: the shapes of placed views are looked up in the
/// thread's own copies first ([`cached_shape_id`], [`cached_shape`]), the
/// shared table and its lock only when a copy does not have them.
///
/// Why: the table only ever grows, and each shape keeps its number, so a copy
/// is never stale; read under one lock by the eight list translators at once,
/// taking that lock was 8-11 % of their time (`shapes_read`, a sampled kernel
/// trace with the executable's symbols, Core Ultra 7 265KF, 2026-11-29). Two
/// in-run A/B runs of 5 minutes (`VICTORY_AB=10,` this switch, the opening's
/// house): frame time -9.1 % in the median of 21 phases against the two
/// around each, but only 13 of the 21 faster; the process's processor time
/// the same. Off by default until more runs say more.
pub(crate) fn shape_cache() -> bool {
    crate::asked_for!("VICTORY_SHAPE_CACHE")
}

/// The number of `shape` in [`ViewShapes`], if it is there: the thread's copy
/// first, else the table (and the copy keeps it).
pub(crate) fn cached_shape_id(shape: &Shape) -> Option<u32> {
    use std::hash::BuildHasher;
    let slot = std::hash::BuildHasherDefault::<FxHasher>::default().hash_one(shape) as usize % CACHED;
    NUMBERS_BY_SHAPE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.is_empty() {
            cache.resize(CACHED, None);
        }
        if let Some((kept, number)) = &cache[slot]
            && kept == shape
        {
            return Some(*number);
        }
        let number = shapes_read().shape_index.get(shape).copied()?;
        cache[slot] = Some((*shape, number));
        Some(number)
    })
}

/// Shape number `number` of [`ViewShapes`], if there is one: the thread's
/// copy first, else the table (and the copy keeps it).
pub(crate) fn cached_shape(number: u32) -> Option<Shape> {
    let slot = number as usize % CACHED;
    SHAPES_BY_NUMBER.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.is_empty() {
            cache.resize(CACHED, None);
        }
        if let Some((kept, shape)) = &cache[slot]
            && *kept == number
        {
            return Some(*shape);
        }
        let shape = *shapes_read().shapes.get(number as usize)?;
        cache[slot] = Some((number, shape));
        Some(shape)
    })
}

/// The view of placed memory the record payload names, from its shape.
pub(crate) fn placed_from(shape: &Shape, payload: u64) -> View {
    let address = payload & ((1 << PLACED_ADDRESS_BITS) - 1);
    let &(unordered, resource, rest) = shape;
    let mut desc = [0u32; 16];
    desc[..10].copy_from_slice(&rest[..10]);
    (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
    desc[12..].copy_from_slice(&rest[10..]);
    View::Placed(unordered, resource, desc)
}

pub(crate) fn shapes_read() -> std::sync::RwLockReadGuard<'static, ViewShapes> {
    let lock = shapes_lock();
    match lock.try_read() {
        Ok(shapes) => shapes,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let started = std::time::Instant::now();
            let shapes = lock.read().unwrap_or_else(|e| e.into_inner());
            waited(1, started);
            shapes
        }
    }
}

pub(crate) fn shapes_write() -> std::sync::RwLockWriteGuard<'static, ViewShapes> {
    let lock = shapes_lock();
    match lock.try_write() {
        Ok(shapes) => shapes,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let started = std::time::Instant::now();
            let shapes = lock.write().unwrap_or_else(|e| e.into_inner());
            waited(1, started);
            shapes
        }
    }
}

/// For the memory line: the distinct views kept ([`Views`]), those of them
/// free for reuse, and the bytes the table and its index hold for them (an
/// estimate: an entry of the table, and one of the index with its share of
/// a tree node; the shapes likewise); then the entries that are constant
/// buffer views and views of placed memory (those that did not fit a
/// record, or all of them with `VICTORY_VIEW_INLINE=0`), the shapes of
/// placed views kept, and the views named whole in their records since the
/// start: constant buffer views, views of placed memory.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn views_kept() -> [u64; 8] {
    use std::sync::atomic::Ordering::Relaxed;
    let views = views_read();
    let shapes = shapes_read();
    let each = size_of::<(View, u32)>() as u64;
    let shape = size_of::<Shape>() as u64;
    let (mut constants, mut placed) = (0, 0);
    for (view, _) in &views.list {
        match view {
            View::Constant(..) => constants += 1,
            View::Placed(..) => placed += 1,
            _ => {}
        }
    }
    [
        views.list.len() as u64,
        views.free.len() as u64,
        views.list.capacity() as u64 * each
            + views.index.len() as u64 * each * 3 / 2
            + shapes.shapes.capacity() as u64 * shape
            + shapes.shape_index.len() as u64 * shape * 3 / 2,
        constants,
        placed,
        shapes.shapes.len() as u64,
        NAMED_WHOLE[0].load(Relaxed),
        NAMED_WHOLE[1].load(Relaxed),
    ]
}


impl RtvRecord {
/// All the view it records is made from: records with equal keys have
/// equal views (of the same host texture).
#[cfg(windows)]
pub(crate) fn key(&self) -> (usize, [u32; 7]) {
    let mut words = [self.described; 7];
    words[1..].copy_from_slice(&self.desc);
    (self.resource as usize, words)
}

/// The view description in the host's type (the same layout).
#[cfg(windows)]
pub(crate) fn desc(
    &self,
) -> Option<windows::Win32::Graphics::Direct3D12::D3D12_RENDER_TARGET_VIEW_DESC> {
    const TEXTURE_2D: u32 = 4;
    self.host_desc(TEXTURE_2D)
}

/// The depth view description in the host's type (the same layout).
#[cfg(windows)]
pub(crate) fn depth_desc(
    &self,
) -> Option<windows::Win32::Graphics::Direct3D12::D3D12_DEPTH_STENCIL_VIEW_DESC> {
    const TEXTURE_2D: u32 = 3;
    self.host_desc(TEXTURE_2D)
}

/// The description words as a host type, the format as the host has it.
/// Without one, a typeless host copy gets a 2D view (`dimension`) in
/// the title's format, which the host needs spelled out.
#[cfg(windows)]
pub(super) fn host_desc<T>(&self, dimension: u32) -> Option<T> {
    assert!(size_of::<T>() <= size_of::<[u32; 6]>());
    let mut words = if self.described != 0 {
        self.desc
    } else {
        [
            crate::resource::view_format(self.resource)?,
            dimension,
            0,
            0,
            0,
            0,
        ]
    };
    // A target or depth view: of a target, in its stand-in format.
    words[0] = crate::resource::target_format(crate::resource::pc_format(words[0]));
    // SAFETY: both host view descriptions are 24 bytes in this layout.
    Some(unsafe { (&raw const words).cast::<T>().read_unaligned() })
}
}


impl View {
/// Whether the view reads buffer memory (constant buffers, buffer views
/// of resources or of memory) or memory the title placed a texture in:
/// such views get host slots only for draws.
#[cfg(windows)]
pub(super) fn is_buffer(&self) -> bool {
    match self {
        View::Constant(..) | View::Placed(..) => true,
        View::Shader(r, _) | View::Unordered(r, _, _) => {
            crate::resource::buffer_bytes(*r as This).is_some()
        }
        View::Sampler(_) | View::ConsoleSampler(_) => false,
    }
}

/// The resource objects the view names.
pub(super) fn resources(&self) -> [usize; 2] {
    match *self {
        View::Shader(r, _) => [r, 0],
        View::Unordered(r, counter, _) => [r, counter],
        _ => [0, 0],
    }
}

/// The texture object the view is of, if that texture has no host copy
/// yet (`crate::resource::host_waits`): a slot written with such a
/// view is left null until the texture is first used.
#[cfg(windows)]
pub(super) fn waiting_texture(&self) -> Option<usize> {
    match *self {
        View::Shader(r, _) | View::Unordered(r, _, _)
            if crate::resource::host_waits(r as This) =>
        {
            Some(r)
        }
        _ => None,
    }
}
}


impl ViewShapes {
/// The number of `shape`, a new one if it is not there yet; `None` when
/// the shapes are full (the view is then a table entry).
pub(super) fn shape(&mut self, shape: Shape) -> Option<u32> {
    if let Some(&at) = self.shape_index.get(&shape) {
        return Some(at);
    }
    if self.shapes.len() >= SHAPES {
        return None;
    }
    #[cfg(all(windows, feature = "diagnostics"))]
    shape_census(&shape, self.shapes.len());
    let at = self.shapes.len() as u32;
    #[cfg(windows)]
    cache_shape_address(at, &shape);
    self.shapes.push(shape);
    self.shape_index.insert(shape, at);
    Some(at)
}

/// The view of placed memory [`placed_words`] named.
pub(super) fn placed_of(&self, i: u32, generation: u32) -> Option<View> {
    let payload = payload(i, generation);
    let shape = self.shapes.get((payload >> PLACED_ADDRESS_BITS) as usize)?;
    Some(placed_from(shape, payload))
}
}


impl Views {
/// The record words of `view` as a table entry, if it has one.
pub(super) fn entry_of(&self, view: &View) -> Option<[u32; 2]> {
    let &i = self.index.get(view)?;
    Some([i, self.list[i as usize].1])
}

/// The record words of `view` as a table entry: its entry (a new or a
/// freed one if the view is not there yet) and that entry's generation.
pub(super) fn entry(&mut self, view: View) -> [u32; 2] {
    self.entry_kept(view, ownerless_cap())
}

/// [`entry`](Self::entry), keeping at most `cap` entries of views
/// without a resource (0: all).
pub(super) fn entry_kept(&mut self, view: View, cap: usize) -> [u32; 2] {
    let ownerless = view.resources() == [0, 0] && matches!(view, View::Constant(..) | View::Placed(..));
    let fresh = !self.index.contains_key(&view);
    let words = self.entry_made(view);
    if ownerless && fresh {
        self.ownerless.push_back((words[0], words[1]));
        while cap != 0 && self.ownerless.len() > cap {
            let (i, generation) = self.ownerless.pop_front().expect("longer than cap");
            self.free_ownerless(i, generation);
        }
    }
    words
}

/// Frees entry `i` if it still holds the view it had at `generation`
/// (it may have been freed and made again for another view since).
pub(super) fn free_ownerless(&mut self, i: u32, generation: u32) {
    let Some((view, current)) = self.list.get(i as usize).cloned() else {
        return;
    };
    if current != generation || self.index.get(&view) != Some(&i) {
        return;
    }
    self.index.remove(&view);
    self.list[i as usize].1 = ((generation + 1) & GENERATIONS).max(1);
    self.free.push(i);
}

pub(super) fn entry_made(&mut self, view: View) -> [u32; 2] {
    let i = match self.index.get(&view) {
        Some(&i) => i,
        None => {
            let i = match self.free.pop() {
                Some(i) => {
                    self.list[i as usize].0 = view.clone();
                    i
                }
                None => {
                    self.list.push((view.clone(), 1));
                    self.list.len() as u32 - 1
                }
            };
            for r in view.resources().into_iter().filter(|&r| r != 0) {
                self.by_resource.entry(r).or_default().push(i);
            }
            self.index.insert(view, i);
            i
        }
    };
    [i, self.list[i as usize].1]
}
}
