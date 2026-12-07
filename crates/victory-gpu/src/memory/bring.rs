use super::*;

impl Memory {
/// Takes the pages `[first, end)` that are in arenas from title memory
/// where it wrote them.
pub(crate) fn bring(&mut self, first: u64, end: u64) {
    // Once a frame: the builder names the same pages list after list.
    let frame = self.frame;
    if !(first..end).any(|page| self.pages.get(&page).is_some_and(|h| h.looked != frame)) {
        return;
    }
    // Not while a submission asks the write watch (seconds a frame in
    // longer play runs): every recording thread waits on the mutex. The
    // pages keep what they last took and a later draw looks again. A page
    // never taken waits.
    let never = (first..end).any(|page| self.pages.get(&page).is_some_and(|h| h.looked != frame && h.taken == 0));
    if !never && no_wait() && crate::watch::would_wait((first * PAGE) as usize, (end * PAGE) as usize, true) {
        self.stats.put_off += 1;
        return;
    }
    let started = std::time::Instant::now();
    let answer = crate::watch::writes((first * PAGE) as usize, (end * PAGE) as usize, true);
    self.stats.asked += started.elapsed().as_micros() as u64;
    for page in first..end {
        let Some(held) = self.pages.get_mut(&page) else {
            continue;
        };
        if held.looked == frame {
            continue;
        }
        held.looked = frame;
        self.stats.looked += 1;
        let wrote = answer
            .as_ref()
            .map(|(_, w)| w.binary_search_by_key(&(page as usize), |w| w.0).map_or(0, |i| w[i].1));
        let now = answer.as_ref().map_or(1, |a| a.0);
        let stale = held.taken == 0 || wrote.is_none_or(|w| w > held.taken);
        if !stale {
            continue;
        }
        let never = std::mem::replace(&mut held.taken, now.max(1)) == 0;
        let shadow = &self.copies[held.copy];
        let base = held.at - shadow.span().0 as usize;
        let mut title = [0u8; PIECE];
        // The pieces that took something: from the first to past the last.
        let mut wrote = (usize::MAX, 0);
        for piece in (0..PAGE as usize).step_by(PIECE) {
            let from = (page * PAGE) as usize + piece;
            // (Pages that are not there read as zeros.)
            crate::host::copy_mapped(title.as_mut_ptr(), from as *const u8, PIECE, false);
            // SAFETY: a page of an arena of ours, under the mutex.
            let ours = unsafe { std::slice::from_raw_parts_mut((held.at + piece) as *mut u8, PIECE) };
            let changed = merge(&title, ours, never);
            if changed != 0 {
                wrote = (wrote.0.min(piece), piece + PIECE);
            }
            self.stats.changed += changed as u64 * 4;
        }
        if wrote.0 < wrote.1 {
            crate::watch::owner_wrote(held.at + wrote.0, wrote.1 - wrote.0);
        }
        if never {
            shadow.resend(base, base + PAGE as usize);
        }
    }
    self.stats.micros += started.elapsed().as_micros() as u64;
}

/// The bytes of a packed structure title memory has at `address` by now,
/// and its first two dwords.
pub(crate) fn packed_at(&self, address: u64) -> Option<(u64, u64)> {
    if address & 0xFF != 0 {
        return None;
    }
    let mut header = [0u8; 8];
    crate::host::copy_mapped(header.as_mut_ptr(), address as *const u8, 8, false);
    let header = u64::from_le_bytes(header);
    Some((packed_len(header)?, header))
}

/// At the submission of a list whose builder dispatch was given `address`
/// outside buffers, in the order of its copies: what title memory has
/// there now goes up. When the dispatch is recorded it may not be there
/// yet: the title's queue waits for its streaming. (Nothing is asked of
/// the write watch here: the submission's asking stands.)
pub(crate) fn land(&mut self, address: u64) {
    let page = address / PAGE;
    if !crate::texture::committed((page * PAGE) as *const u8, PAGE as usize) {
        return;
    }
    let Some((len, header)) = self.packed_at(address) else {
        // Anything else: what came since its page was first taken.
        for page in page..=(address + VIEW - 1) / PAGE {
            if self.pages.get(&page).is_some_and(|h| h.born + YOUNG >= self.frame) {
                self.take(page, 0, PAGE as usize, false);
            }
        }
        return;
    };
    if let Some(known) = self.packed.get_mut(&address) {
        let soon = known.frame + AGAIN >= self.frame;
        known.frame = self.frame;
        if known.header == header && soon {
            return;
        }
        if known.header != header {
            self.replaced(address);
        }
    }
    let last = (address + len - 1) / PAGE;
    if !self.packed.contains_key(&address) {
        self.packed.insert(address, Packed { frame: self.frame, len, header });
        self.packed_order.push(address);
        for page in page..=last {
            let new = self.copy_of(page).is_none();
            if new && !self.place(page) {
                continue;
            }
            if let Some(held) = self.pages.get_mut(&page) {
                held.owners += 1;
                held.theirs |= new;
            }
        }
        self.stats.packed_bytes += len;
    }
    for page in page..=last {
        let from = address.max(page * PAGE) - page * PAGE;
        let to = (address + len).min((page + 1) * PAGE) - page * PAGE;
        self.take(page, from as usize, to as usize, true);
    }
    self.stats.packed += 1;
}

/// A place in an arena for a page of committed title memory, at a
/// submission: only one there is already (the list brings up the arenas
/// it knew when it was recorded).
pub(crate) fn place(&mut self, page: u64) -> bool {
    if page < 0x1_0000
        || page >= u64::from(MEMORY_PAGES) - 1
        || !crate::texture::committed((page * PAGE) as *const u8, PAGE as usize)
        || crate::shadow::in_buffer(page * PAGE, PAGE).is_some()
    {
        return false;
    }
    let Some((copy, at)) = self.free.pop() else {
        return false;
    };
    self.hold(page, at, copy);
    self.take(page, 0, PAGE as usize, true);
    true
}

/// Bytes `from..to` of `page` from title memory into its arena's page, at
/// a submission; `whole`: sent whether they differ from those last taken
/// or not.
pub(crate) fn take(&mut self, page: u64, from: usize, to: usize, whole: bool) {
    let Some(held) = self.pages.get(&page) else { return };
    let shadow = &self.copies[held.copy];
    let base = held.at - shadow.span().0 as usize;
    let mut title = [0u8; PIECE];
    let mut at = from;
    while at < to {
        let n = (PIECE - at % PIECE).min(to - at);
        crate::host::copy_mapped(title.as_mut_ptr(), (page as usize * PAGE as usize + at) as *const u8, n, false);
        // SAFETY: a page of an arena of ours, under the mutex.
        let ours = unsafe { std::slice::from_raw_parts_mut((held.at + at) as *mut u8, n) };
        if *ours != title[..n] {
            ours.copy_from_slice(&title[..n]);
            crate::watch::owner_wrote(held.at + at, n);
        }
        at += n;
    }
    if whole {
        shadow.resend(base + from, base + to);
    }
}

/// The pages shaders found empty since the last frame.
pub(crate) fn take_faults(&mut self) {
    let mut pages = Vec::new();
    for i in 1..MEMORY_FAULTS as usize {
        // SAFETY: inside the faults' mapping; the GPU may be writing,
        // a number missed now is written again next frame.
        let at = unsafe { self.faults.1.add(i) };
        // SAFETY: as above.
        let page = unsafe { at.read_volatile() };
        if page != 0 {
            pages.push(u64::from(page));
            // SAFETY: as above.
            unsafe { at.write_volatile(0) };
        }
    }
    if pages.is_empty() {
        return;
    }
    pages.sort_unstable();
    let mut made = 0;
    let limit = if fault_recycle() { fault_limit() } else { FAULTS_ALL };
    for &page in &pages {
        if made < FAULTS
            && self.fault_held.len() < limit
            && self.copy_of(page).is_none()
            && self.map(page)
        {
            made += 1;
            if self.pages.contains_key(&page) {
                self.fault_held.add(page);
            }
        }
        // A page may be faulted again before what it holds is on the
        // card. What the title wrote since it was taken goes up here.
        if self.pages.contains_key(&page) {
            self.bring(page, page + 1);
        }
    }
    if fault_recycle() {
        self.retire_faults();
    }
    self.stats.faults += pages.len() as u64;
    // Each is an access that read 0 or was dropped.
    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let said = SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if said < 40 || said.is_multiple_of(100) {
        let some: Vec<String> = pages
            .iter()
            .step_by(pages.len().div_ceil(12))
            .map(|&p| format!("{:#x}", p * PAGE))
            .collect();
        tracing::warn!(
            frame = self.frame,
            pages = pages.len(),
            made,
            held = self.pages.len(),
            ?some,
            "title memory by address: shaders touched pages that had no copy (those accesses read 0 or were dropped); those that are the title's are there now"
        );
    }
}
}
