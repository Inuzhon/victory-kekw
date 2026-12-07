use super::*;

impl Shadow {
/// A copy at `data` of title memory `[start, start + len)`, with a card
/// side if `card`. It is never let go: there is no buffer to release.
#[cfg(test)]
pub(crate) fn unbacked(start: u64, data: *mut u8, len: u64, card: bool) -> Arc<Shadow> {
    // SAFETY: an interface pointer nothing calls.
    let none = || unsafe { std::mem::transmute::<usize, ID3D12Resource>(8) };
    let mut shadow = Shadow::new(none(), data, 0, start, len);
    if card {
        shadow.card = Some(Card {
            staging: CardCpu::Shared(none()),
            before: std::sync::OnceLock::new(),
            before_lock: Mutex::new(()),
            dirty: Mutex::default(),
            sent: Mutex::default(),
            touched: Default::default(),
            me: std::sync::OnceLock::new(),
            size: len.next_multiple_of(PIECE as u64),
            counted: None,
        });
    }
    let shadow = Arc::new(shadow);
    std::mem::forget(shadow.clone());
    shadow
}

/// What shaders wrote goes into title memory ([`put_changed`]).
#[cfg(test)]
pub(crate) fn put(at: usize, title: &[u8], merged: &[u8]) {
    put_changed(at, title, merged);
}

/// What is to go up to the card, noted as sent with `number`, as
/// [`card_dirty`] does; notes of sends up to `merged` go.
#[cfg(test)]
pub(crate) fn send_up(&self, number: u64, merged: u64) -> Vec<(usize, usize)> {
    let card = self.card.as_ref().unwrap();
    let mut dirty = card.dirty.lock().unwrap();
    let ranges = std::mem::take(&mut *dirty);
    let mut sent = card.sent.lock().unwrap();
    sent.forget(merged);
    sent.note(number, ranges.clone());
    ranges
}

/// What is to go up to the card, taken.
#[cfg(test)]
pub(crate) fn take_dirty(&self) -> Vec<(usize, usize)> {
    std::mem::take(&mut *self.card.as_ref().unwrap().dirty.lock().unwrap())
}

/// [`Shadow::card_merge_relay`] of several pieces, each within one
/// 64 KiB block of title memory: from and to (offsets in the copy), and
/// where the fetched bytes are. On any thread: several may land pieces
/// of one copy, no two the same bytes. Returns the bytes put into title
/// memory.
///
/// What is left out is as there, asked once for all of them: the notes
/// of bytes that went up (or are to go up) behind the fetch only move
/// from `dirty` to `sent`, with a later number, and grow only by
/// [`Shadow::merge_under_writes`], which the lock held here keeps out.
///
/// # Safety
/// The third of each piece is the address of its bytes, which stay as
/// they are during the call.
pub(crate) unsafe fn land_card(&self, pieces: &[(usize, usize, usize)], fetched_after: u64, notes: &mut crate::land::Notes) -> u64 {
    let Some(card) = &self.card else {
        return 0;
    };
    if pieces.is_empty() {
        return 0;
    }
    let (from, to) = pieces.iter().fold((usize::MAX, 0), |(a, b), p| (a.min(p.0), b.max(p.1)));
    let reading = crate::land::alias_reading(pieces.iter().filter(|&&(lo, hi, _)| lo < hi && hi <= self.len as usize)
        .map(|&(lo, hi, _)| (self.start as usize + lo, hi - lo)));
    let waiting = std::time::Instant::now();
    let _merging = self.merge_read_pages(
        (self.start as usize + from) / PAGE,
        (self.start as usize + to).div_ceil(PAGE),
    );
    crate::land::spent(crate::land::stat::LOCK, waiting);
    let skip: Vec<(usize, usize)> = {
        let dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
        let sent = card.sent.lock().unwrap_or_else(|e| e.into_inner());
        let mut skip: Vec<(usize, usize)> = dirty.iter().copied().filter(|&(a, b)| a < to && b > from).collect();
        sent.near(fetched_after, from, to, &mut skip);
        skip
    };
    let skip = if skip.is_empty() { skip } else { joined(skip) };
    let mut parts: Vec<(usize, usize)> = Vec::new();
    let mut put = 0;
    for &(lo, hi, now) in pieces {
        if lo >= hi || hi > self.len as usize {
            continue;
        }
        let slice: &[(usize, usize)] = if skip.is_empty() {
            &[(0, hi - lo)]
        } else {
            outside_sorted_into(lo, hi, &skip, &mut parts);
            &parts
        };
        // SAFETY: inside the mapping (checked above), in a range
        // declared and not done with, which no refresh writes; the
        // title's bytes are kept out by the lock; the caller's.
        // Where title memory is not mapped the CPU's side keeps what
        // the card wrote, as before.
        let merged =
            unsafe { crate::land::piece(self.start as usize + lo, now as *const u8, self.data.add(lo), slice, true, notes, self, reading.as_ref()) };
        self.walls_merged(hi - lo, merged as usize);
        if merged > 0 {
            self.check_gpu_ro_merge(self.start as usize + lo, hi - lo, "land_card");
            self.note_landing(lo, hi);
        }
        put += merged;
    }
    put
}

/// [`Shadow::relay_merge`] of a piece `[at, at + n)` (within one 64 KiB
/// block of title memory) of a copy in the PC's memory; on any thread,
/// as [`Shadow::land_card`]. The copy is read once and never written.
/// Returns the bytes put into title memory.
pub(crate) fn land_back(&self, at: usize, n: usize, notes: &mut crate::land::Notes) -> u64 {
    if self.card.is_some() || n == 0 || at + n > self.len as usize {
        return 0;
    }
    let reading = crate::land::alias_reading(std::iter::once((self.start as usize + at, n)));
    let waiting = std::time::Instant::now();
    let _merging = self.merge_read_pages(
        (self.start as usize + at) / PAGE,
        (self.start as usize + at + n).div_ceil(PAGE),
    );
    crate::land::spent(crate::land::stat::LOCK, waiting);
    // The snapshot's memory stays where it is until the range is done
    // with (`copy_back_done`), which comes after this.
    let Some(held) = self.before.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(Vec::as_mut_ptr) else {
        return 0;
    };
    // SAFETY: inside the copy's mapping (checked above), which only the
    // card writes there, and inside the snapshot's allocation, which
    // holds the copy's length (`writing`): these offsets are in a range
    // declared and not done with, whose bytes it holds, and the lock
    // keeps out what else writes them. Title memory that is not there
    // is looked at again when the next flight that declared the range
    // lands.
    let merged =
        unsafe { crate::land::piece(self.start as usize + at, self.held_at(at), held.add(at), &[(0, n)], false, notes, self, reading.as_ref()) };
    if merged > 0 {
        self.check_gpu_ro_merge(self.start as usize + at, n, "land_back");
    }
    merged
}

/// Proof for merging an aliased GPU result without inventing dwords
/// from bytes of two GPU owners. The proof must be checked around CAS.
pub(crate) fn gpu_only_landing(&self, block: usize) -> Option<crate::watch::GpuLanding> {
    let page = block.checked_sub(self.start as usize / PAGE)?;
    crate::watch::gpu_only_landing(block, self.copied.get(page)?.load(Ordering::Acquire))
}

/// What shaders wrote in 64 KiB block `block` (of title memory) of this
/// copy was put into title memory beside the guard, which was noted as a
/// write with number `now`, `before` the number of the block's last write
/// before. If the copy held title memory's bytes of the block ahead of
/// that it holds them still, and is noted to ([`crate::land`] says why);
/// whether it was.
///
/// That it did: it took the whole block after that write, and no other
/// came that is not noted yet. Looked at after the note, whatever comes
/// later has a number above it: a write of the title's takes the block's
/// bit, until an asking has noted it.
pub(crate) fn landed(&self, block: usize, before: u64, now: u64) -> bool {
    let Some(page) = block.checked_sub(self.start as usize / PAGE) else {
        return false;
    };
    let _lock = self.copy_lock.lock().unwrap_or_else(|e| e.into_inner());
    let Some(slot) = self.copied.get(page) else {
        return false;
    };
    let cur = slot.load(Ordering::Relaxed);
    let held = cur != 0 && cur >= before && crate::watch::block_published(block);
    if held {
        slot.store(cur.max(now), Ordering::Release);
    }
    held
}
}
