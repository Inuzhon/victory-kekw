use super::*;

impl Shadow {
/// Of a copy in the card's memory: where its CPU side is.
pub(crate) fn card_data(&self) -> *const u8 {
    self.data
}

/// Diagnostics: of a copy in the card's memory, what its CPU side holds
/// at offsets `[at, at + len)` (cut to the copy).
pub(crate) fn card_held(&self, at: usize, len: usize) -> Vec<u8> {
    let to = (at + len).min(self.len as usize);
    if self.card.is_none() || at >= to {
        return Vec::new();
    }
    // SAFETY: inside the mapping; the caller holds the submission lock,
    // under which it is written but for what is being landed.
    unsafe { std::slice::from_raw_parts(self.data.add(at).cast_const(), to - at) }.to_vec()
}

/// Diagnostics: the offsets whose bytes have not gone to the card's side
/// yet.
pub(crate) fn card_dirty_now(&self) -> Vec<(usize, usize)> {
    self.card.as_ref().map_or_else(Vec::new, |c| c.dirty.lock().unwrap_or_else(|e| e.into_inner()).clone())
}

/// Of a copy in the card's memory: the CPU's side (PC memory), the
/// card side's bytes from before if made yet, and their size.
pub(crate) fn card_sides(&self) -> Option<(Option<&ID3D12Resource>, Option<&ID3D12Resource>, u64)> {
    let card = self.card.as_ref()?;
    let before = card.before.get().map(|(b, _)| b);
    Some((card.staging.shared(), before, card.size))
}

/// Lock-free check for whether this card copy has its hash-comparison
/// `before` buffer created.
#[inline]
pub(crate) fn card_has_before(&self) -> bool {
    self.card.as_ref().is_some_and(|c| c.before.get().is_some())
}

/// Lock-free cached GPU virtual address of this card copy's `before`
/// hash buffer, if created.
#[inline]
pub(crate) fn card_before_gpu(&self) -> Option<u64> {
    self.card.as_ref()?.before.get().map(|&(_, gpu)| gpu)
}

/// Shader writes are declared for a copy in the card's memory: makes
/// its "before" twin with `make` (bytes to buffer) if it has none.
/// Whether one was made now: the caller fills it, whole, from the
/// card's side before the submission's lists run. Without one (no
/// memory) every piece of a declared range is fetched.
pub(crate) fn card_make_before(&self, make: impl FnOnce(u64) -> Option<ID3D12Resource>) -> bool {
    let Some(card) = &self.card else {
        return false;
    };
    if card.before.get().is_some() {
        return false;
    }
    // Defensive double-check lock (the sole current caller already holds `CARD_WORK`;
    // does not add reader-side ordering beyond `OnceLock`'s acquire/release).
    let _lock = card.before_lock.lock().unwrap_or_else(|e| e.into_inner());
    if card.before.get().is_some() {
        return false;
    }
    let Some(buf) = make(card.size) else {
        return false;
    };
    // SAFETY: `buf` is a live D3D12 buffer created by `make`.
    let gpu = unsafe { buf.GetGPUVirtualAddress() };
    let set = card.before.set((buf, gpu));
    debug_assert!(set.is_ok());
    CARD_BYTES[1].fetch_add(card_hash_bytes(card.size), Ordering::Relaxed);
    true
}

/// The declared range `[address, end)` as the compare on the card
/// takes it; `None` if none of it lies in the copy.
pub(crate) fn card_span(&self, address: usize, end: usize) -> Option<CardSpan> {
    let (from, to) = self.inside(address, end.saturating_sub(address));
    (from < to).then(|| card_span_of(self.start as usize, from, to))
}

/// The pieces that hold offsets `[from, to)` of the copy (cut to it),
/// as the card's hashing takes them.
pub(crate) fn card_run(&self, from: usize, to: usize) -> CardSpan {
    let to = to.min(self.len as usize);
    card_span_of(self.start as usize, from.min(to.saturating_sub(1)), to)
}

/// Pieces of `ranges` as sorted disjoint runs.
pub(crate) fn card_piece_runs(&self, ranges: &[(usize, usize)]) -> Vec<CardSpan> {
    card_piece_runs_of(self.start as usize, self.len as usize, ranges)
}

/// The offsets of piece `i` of `span` that lie in the span.
pub(crate) fn card_piece(&self, span: &CardSpan, i: u32) -> (usize, usize) {
    card_piece_of(self.start as usize, self.len as usize, span, i)
}

/// The piece that holds offset `at`.
pub(crate) fn card_piece_of(&self, at: usize) -> u32 {
    self.pieces(at, at + 1).start as u32
}

/// The offsets the compare on the card hashes of a piece: what lies of
/// it in the card's buffer (which may be longer than the copy), widened
/// to 16 bytes.
pub(crate) fn card_hashed(&self, piece: u32) -> (usize, usize) {
    let size = self.card_hash_size() as usize;
    card_hashed_of(self.start as usize, size, piece as usize)
}

/// The bytes of the copy the card's hashes cover: the title buffer's own,
/// rounded up to the hash's 16-byte step. The card's buffer is the title
/// buffer rounded up to 64 KiB, of which a title buffer of 288 bytes can
/// give nothing back but those (after fxceless c36971b2).
/// `VICTORY_CARD_HASH_LEN=0`: the whole buffer.
pub(crate) fn card_hash_size(&self) -> u64 {
    static OWN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let size = self.card.as_ref().map_or(self.len, |c| c.size);
    if *OWN.get_or_init(|| std::env::var_os("VICTORY_CARD_HASH_LEN").is_none_or(|v| v != "0")) {
        self.len.next_multiple_of(16).min(size)
    } else {
        size
    }
}

/// The walls trace (`crate::host::walls_trace`): a piece of `fetched`
/// bytes of this copy came back from the card and `written` of them
/// went into title memory. Summed per buffer and logged once a frame:
/// which shader-written buffers the title's CPU could see fresh in
/// that frame, and how much of each changed.
pub(crate) fn walls_merged(&self, fetched: usize, written: usize) {
    if !crate::host::walls_trace() {
        return;
    }
    static SEEN: Mutex<(u64, BTreeMap<u64, (u64, u32, u64, u64)>)> = Mutex::new((0, BTreeMap::new()));
    let frame = crate::frame::current();
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.0 != frame {
        let buffers: Vec<String> = seen
            .1
            .iter()
            .map(|(at, v)| format!("{at:#x}+{:#x}: {} pieces, {} fetched, {} written", v.0, v.1, v.2, v.3))
            .take(32)
            .collect();
        if !buffers.is_empty() {
            tracing::info!(
                frame = seen.0,
                count = seen.1.len(),
                buffers = ?buffers,
                "walls trace: shader-written card buffers merged into title memory in this frame"
            );
        }
        seen.1.clear();
        seen.0 = frame;
    }
    let entry = seen.1.entry(self.start).or_insert((self.len, 0, 0, 0));
    entry.1 += 1;
    entry.2 += fetched as u64;
    entry.3 += written as u64;
}

/// After a submission, for a copy in the card's memory: `gpu` is what
/// the card's side holds at offset `at` on, in a piece the compare
/// found differing. The bytes shaders wrote (those that differ from the
/// CPU's side, which is what the card's side held when they started)
/// go into title memory, from the first to the last of them, as
/// [`Shadow::copy_back`] puts them; the CPU's side takes the result and
/// sends it up before the next submission. `title` is scratch memory.
/// Returns the bytes written to title memory.
pub(crate) fn card_merge(&self, at: usize, gpu: &[u8], title: &mut Vec<u8>) -> usize {
    let start = self.start as usize;
    if self.card.is_none() || at + gpu.len() > self.len as usize {
        return 0;
    }
    // SAFETY: inside the mapping (checked above); only the submitting
    // thread writes it.
    let old = unsafe { std::slice::from_raw_parts_mut(self.data.add(at), gpu.len()) };
    let Some(first) = first_difference(gpu, old) else {
        return 0;
    };
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::BackDiffer, 1);
    let last = last_difference(gpu, old).unwrap_or(first);
    let (at, n) = (at + first, last + 1 - first);
    let (gpu, old) = (&gpu[first..=last], &mut old[first..=last]);
    title.clear();
    title.resize(n, 0);
    let mut written = 0;
    if crate::host::read_into((start + at) as *const u8, title) {
        // The stretch as read: what the card did not change is the
        // title's, and may have been written again since.
        // As in `copy_back`: the card's byte where it is not what it
        // was before the submission, else the title's.
        let mut differs = 0u8;
        let was = title.clone();
        for ((t, g), o) in title.iter_mut().zip(gpu).zip(old.iter_mut()) {
            let wrote = if *g != *o { 0xffu8 } else { 0 };
            let merged = (*t & !wrote) | (*g & wrote);
            differs |= merged ^ *t;
            *t = merged;
            *o = merged;
        }
        if differs != 0 {
            written = put_changed(start + at, &was, title);
            if written > 0 {
                self.check_gpu_ro_merge(start + at, n, "card_merge");
            }
        }
    } else {
        // Title memory is not mapped there: the copy keeps what the
        // card wrote, as before.
        old.copy_from_slice(gpu);
    }
    // The card's side and its "before" take the result.
    self.card_changed(at, at + n);
    written
}

/// [`relay`], for a copy in the card's memory: `gpu` is what the
/// card's side held at offset `at` on when a fetch sent after send
/// `fetched_after` (`crate::host`'s order of the queue) ran, in a piece
/// the compare found differing. The bytes that differ from the CPU's
/// side are what shaders wrote; they go into title memory, from the
/// first to the last of them, and into the CPU's side. Nothing is sent
/// up afterwards (the card holds these bytes or newer ones: sending
/// them up could undo a later flight's write), and the title's other
/// bytes are left to the refresh.
///
/// Left out: bytes of the CPU's side that hold title bytes the card
/// had not received when the fetch ran, those still to go up and those
/// that went up with a later send. There the card's side is the older
/// one, and taking it for a shader's write would put it over what the
/// title wrote. Under the CPU side's lock (the snapshot's, which such
/// a copy has no other use for), as [`Shadow::merge_under_writes`].
/// `title` is scratch memory. Returns the bytes written to title
/// memory.
pub(crate) fn card_merge_relay(&self, at: usize, gpu: &[u8], fetched_after: u64, title: &mut Vec<u8>) -> usize {
    let start = self.start as usize;
    let Some(card) = &self.card else {
        return 0;
    };
    if at + gpu.len() > self.len as usize {
        return 0;
    }
    let _side = self.before.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: inside the mapping (checked above). The offsets are in a
    // range declared and not done with, which no refresh writes; what
    // does write it (the title's bytes put in under shader writes)
    // holds the lock held here.
    let held = unsafe { std::slice::from_raw_parts_mut(self.data.add(at), gpu.len()) };
    let Some(first) = first_difference(gpu, held) else {
        return 0;
    };
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::BackDiffer, 1);
    let last = last_difference(gpu, held).unwrap_or(first);
    let (at, n) = (at + first, last + 1 - first);
    let (gpu, held) = (&gpu[first..=last], &mut held[first..=last]);
    let skip: Vec<(usize, usize)> = {
        let dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
        let sent = card.sent.lock().unwrap_or_else(|e| e.into_inner());
        let mut skip: Vec<(usize, usize)> = dirty.iter().copied().filter(|&(a, b)| a < at + n && b > at).collect();
        sent.near(fetched_after, at, at + n, &mut skip);
        skip
    };
    title.clear();
    title.resize(n, 0);
    let mapped = crate::host::read_into((start + at) as *const u8, title);
    let was = title.clone();
    let mut changed = false;
    for (a, b) in outside(at, at + n, skip) {
        let (a, b) = (a - at, b - at);
        // Title memory that is not mapped: the CPU's side keeps what
        // the card wrote, as before; `title` is scratch then.
        changed |= merge_piece(&gpu[a..b], &mut held[a..b], &mut title[a..b]);
    }
    if !mapped || !changed {
        return 0;
    }
    let put = put_changed(start + at, &was, title);
    if put > 0 {
        self.check_gpu_ro_merge(start + at, n, "card_merge_relay");
    }
    put
}
}
