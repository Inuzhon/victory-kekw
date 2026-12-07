use super::*;

impl Shadow {
/// The host GPU address of a title address inside the buffer.
pub(crate) fn gpu(&self, address: u64) -> u64 {
    self.gpu + (address - self.start)
}

/// Cached GPU virtual address shaders bind for host and card copies
/// (`self.buffer`'s own VA; in-place copies include their window offset).
#[inline]
pub(crate) fn buffer_gpu(&self) -> u64 {
    debug_assert!(self.place.is_none(), "buffer_gpu on an in-place copy");
    self.gpu
}

/// The title memory the copy is of: its start and length.
pub(crate) fn span(&self) -> (u64, u64) {
    (self.start, self.len)
}

/// The offset of a title address in the copy, if it lies in it.
pub(crate) fn offset_in(&self, address: u64) -> Option<u64> {
    address.checked_sub(self.start).filter(|&at| at < self.len)
}

/// Bytes from a title address to the buffer's end.
pub(crate) fn left(&self, address: u64) -> u64 {
    (self.start + self.len).saturating_sub(address)
}

/// Bounds an unsized view by its title buffer, even when it shares backing.
pub(crate) fn root_left(&self, address: u64) -> u64 {
    let end = self.start + self.len;
    let end = if self.heap_feed {
        extent(address).map_or(end, |(at, len)| end.min(at + len))
    } else {
        end
    };
    end.saturating_sub(address)
}

/// Whether the memory behind the copy turned out not to be write-watched:
/// every refresh then copies its whole range.
pub(crate) fn unwatched(&self) -> bool {
    self.watched.load(Ordering::Relaxed) == NOT_WATCHED
}

/// Whether a submission asks the kernel about the copy's ranges ahead:
/// not of memory that is not watched, nor of view memory, which the
/// kernel would refuse (and with it the ranges asked about together).
pub(crate) fn asked_ahead(&self) -> bool {
    let watched = self.watched.load(Ordering::Relaxed);
    watched != NOT_WATCHED && (watched != GUARDED || !crate::watch::light())
}

/// The copy's own number (see the field).
pub(crate) fn id(&self) -> u64 {
    self.id
}

/// Whether it is no copy but title memory in place (`crate::inplace`).
pub(crate) fn in_place(&self) -> bool {
    self.place.is_some()
}

/// Offset of a title address from the buffer's start.
pub(crate) fn offset(&self, address: u64) -> u64 {
    address - self.start + self.place.as_ref().map_or(0, |place| place.1)
}

/// Title memory `[start, start + len)` in place: `placed` is a buffer
/// over it in a heap opened on it. Shaped as a copy so that everything
/// that binds, views or keeps a copy works on it unchanged; what
/// copies does nothing ([`Shadow::update`], [`Shadow::gpu_writes`]).
pub(super) fn placed(placed: crate::inplace::Placed, start: u64, len: u64, window: bool) -> Shadow {
    crate::host::name(&placed.buffer, || format!("title memory {start:#x}+{len:#x} in place"));
    let mut shadow = Shadow::new(placed.buffer, start as *mut u8, placed.gpu, start, len);
    // Not a copy: not counted with them, and nothing asks what the
    // title wrote there.
    LIVE[0].fetch_sub(1, Ordering::Relaxed);
    LIVE[1].fetch_sub(len, Ordering::Relaxed);
    *shadow.watched.get_mut() = NOT_WATCHED;
    shadow.window = window;
    shadow.place = Some((placed.heap, placed.bias));
    shadow.place_keep = placed.keep;
    crate::residency::direct_add(window, len);
    shadow
}

/// Brings `len` bytes at `address` up to date when `list` is submitted,
/// and keeps the copy alive until the list is reset.
pub(crate) fn refresh(self: &Arc<Self>, list: &HostList, address: u64, len: u64) {
    let len = len.min(self.start + self.len - address);
    #[cfg(feature = "diagnostics")]
    crate::facewatch::asked(self.face_side(), address, len);
    list.defer_refresh(self, address as usize, len as usize);
    self.forward(address, len, |before, address, len| before.refresh(list, address, len));
}

/// With [`grow`]: `f` for each window this one took the place of that a
/// descriptor slot still shows, with the part of `[address, address +
/// len)` it holds. Only those: [`TAKEN_OVER`] holds each until it is let
/// go, and forwarding to one no slot shows would put it in this list
/// too, so that one in use every frame would keep it for good.
pub(super) fn forward(&self, address: u64, len: u64, f: impl Fn(&Arc<Shadow>, u64, u64)) {
    if !grow() {
        return;
    }
    let before: Vec<Arc<Shadow>> = {
        let mut before = self.before_me.lock().unwrap_or_else(|e| e.into_inner());
        if before.is_empty() {
            return;
        }
        before.retain(|w| w.strong_count() > 0);
        before
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .filter(|s| crate::host::references(&s.buffer) > 1)
            .collect()
    };
    for shadow in before {
        if let Some((from, bytes)) = overlap(address, len, shadow.start, shadow.len) {
            f(&shadow, from, bytes);
        }
    }
}

/// With [`grow`]: whether a longer window took this one's place.
pub(crate) fn is_taken_over(&self) -> bool {
    self.taken_over.load(Ordering::Relaxed)
}

#[cfg(feature = "diagnostics")]
pub(super) fn face_side(&self) -> crate::facewatch::Side {
    crate::facewatch::Side {
        id: self.id,
        in_place: self.place.is_some(),
        window: self.window,
        card: self.card.is_some(),
        start: self.start,
        len: self.len,
    }
}

/// The bytes of the host buffer.
pub(crate) fn width(&self) -> u64 {
    // SAFETY: a live buffer.
    *self.width.get_or_init(|| unsafe { self.buffer.GetDesc() }.Width)
}

pub(super) fn new(buffer: ID3D12Resource, data: *mut u8, gpu: u64, start: u64, len: u64) -> Shadow {
    let pages = (start + len).div_ceil(PAGE as u64) - start / PAGE as u64;
    LIVE[0].fetch_add(1, Ordering::Relaxed);
    LIVE[1].fetch_add(len, Ordering::Relaxed);
    Shadow {
        landings: Mutex::default(),
        landing: Default::default(),
        width: Default::default(),
        buffer,
        data,
        gpu,
        start,
        len,
        copy_lock: Mutex::new(()),
        copied: (0..pages as usize).map(|_| AtomicU64::new(0)).collect(),
        ranged_seq: AtomicU64::new(0),
        ranged: [const { (AtomicUsize::new(0), AtomicUsize::new(0), AtomicU64::new(0)) }; 2],
        memo: (0..if range_memo() && len > 4096 { MEMO_SLOTS } else { 0 })
            .map(|_| (AtomicUsize::new(0), AtomicUsize::new(0), AtomicU64::new(0)))
            .collect(),
        watched: AtomicU8::new(0),
        pending: Mutex::default(),
        has_pending: std::sync::atomic::AtomicBool::new(false),
        flights: Mutex::default(),
        before: Mutex::default(),
        merging: Box::new(std::array::from_fn(|_| RwLock::default())),
        kept: Mutex::default(),
        used: AtomicU64::new(crate::host::moment()),
        frames: Default::default(),
        asked: [AtomicU64::new(u64::MAX), AtomicU64::new(0)],
        unsized_asks: AtomicU64::new(0),
        written: Default::default(),
        gpu_write_view: Default::default(),
        id: {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            NEXT.fetch_add(1, Ordering::Relaxed)
        },
        card: None,
        window: false,
        changes_only: Default::default(),
        heap_feed: false,
        #[cfg(feature = "diagnostics")]
        skin_writeback: Default::default(),
        wc: AtomicU8::new(0),
        mapped: false,
        tiled: None,
        place: None,
        place_keep: None,
        fallback: (0, crate::residency::Fallback::ViewCopy),
        before_me: Mutex::default(),
        taken_over: Default::default(),
    }
}
}
