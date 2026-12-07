use super::*;

impl Memory {
/// `page` is held at `at` in the arena that is `copy`.
pub(crate) fn hold(&mut self, page: u64, at: usize, copy: usize) {
    self.pages.insert(page, Held { at, copy, taken: 0, looked: u64::MAX, born: self.frame, owners: 0, theirs: false });
    self.order.push(page);
    fill(self.entry(page), copy, at as u64 - self.copies[copy].span().0);
}

/// Give `page`'s arena place back and clear its directory entry.
pub(crate) fn release(&mut self, page: u64) {
    self.fault_held.forgot(page);
    let Some(held) = self.pages.remove(&page) else { return };
    self.free.push((held.copy, held.at));
    // SAFETY: an entry of the directory, under the mutex.
    unsafe { self.entry(page).write_volatile(0) };
}

/// The packed structure at `address` is gone: the pages it alone had are
/// given back.
pub(crate) fn gone(&mut self, address: u64) {
    let Some(packed) = self.packed.remove(&address) else { return };
    for page in address / PAGE..=(address + packed.len - 1) / PAGE {
        let Some(held) = self.pages.get_mut(&page) else { continue };
        held.owners = held.owners.saturating_sub(1);
        if held.owners == 0 && held.theirs {
            self.release(page);
            crate::watch::owner_wrote(self.entry(page) as usize, 8);
        }
    }
    self.stats.gone += 1;
}

/// Faulted pages the builder may still store to stay: those of a packed
/// structure, and ones taken or looked at in the last [`YOUNG`] frames.
/// The rest go back oldest first until the budget is met.
pub(crate) fn retire_faults(&mut self) {
    let frame = self.frame;
    let pages = &self.pages;
    let gone = self.fault_held.retire(fault_limit(), |page| {
        pages.get(&page).is_some_and(|held| {
            held.owners != 0
                || held.theirs
                || held.born.saturating_add(YOUNG) >= frame
                || held.looked.saturating_add(YOUNG) >= frame
        })
    });
    for page in gone {
        self.release(page);
    }
}

/// The packed structure at `address` gave way to another one at the same
/// address ([`Memory::land`]): as [`Memory::gone`], but its pages stay
/// where they are, and the new structure takes them as they are.
///
/// Given back and placed again, they would go to other places in the
/// arenas (the free list hands them out last-in first), while the
/// submission that lands the new structure has asked the write watch
/// already: the card's directory would still name the old places when
/// the builder unpacks the new structure there, and its packed bytes
/// would go up to the new places, where nothing unpacks them again. Rays
/// then walk packed bytes as nodes until their iteration limit: frames
/// of seconds, for as long as such a structure stays in the scene (seen
/// when streaming in fast, where new structures often reuse the
/// addresses of ones streamed out).
pub(crate) fn replaced(&mut self, address: u64) {
    let Some(packed) = self.packed.remove(&address) else { return };
    for page in address / PAGE..=(address + packed.len - 1) / PAGE {
        if let Some(held) = self.pages.get_mut(&page) {
            held.owners = held.owners.saturating_sub(1);
        }
    }
    self.stats.gone += 1;
}

/// Whether the packed structure at `address` is still in title memory.
pub(crate) fn there(&self, address: u64) -> bool {
    let mut header = [0u8; 8];
    crate::texture::committed(address as *const u8, 8) && {
        crate::host::copy_mapped(header.as_mut_ptr(), address as *const u8, 8, false);
        self.packed.get(&address).is_some_and(|p| p.header == u64::from_le_bytes(header))
    }
}

/// Looks at some of the pages and packed structures again.
pub(crate) fn look_again(&mut self) {
    for _ in 0..self.order.len().div_ceil(SWEEP) {
        self.sweep = (self.sweep + 1) % self.order.len();
        let page = self.order[self.sweep];
        if self.pages.contains_key(&page) {
            self.bring(page, page + 1);
        } else {
            self.order.swap_remove(self.sweep);
            if self.order.is_empty() {
                break;
            }
        }
    }
    for _ in 0..self.packed_order.len().div_ceil(SWEEP) {
        self.packed_sweep = (self.packed_sweep + 1) % self.packed_order.len();
        let address = self.packed_order[self.packed_sweep];
        if !self.packed.contains_key(&address) {
            self.packed_order.swap_remove(self.packed_sweep);
            if self.packed_order.is_empty() {
                break;
            }
        } else if !self.there(address) {
            self.gone(address);
        }
    }
}

/// A dispatch of the builder was given `address` to write: if it is in a
/// title buffer's copy, stores by address reach that from here on.
pub(crate) fn opens(&mut self, address: u64) {
    let Some(n) = self.map(address / PAGE).then(|| self.copy_of(address / PAGE)).flatten() else {
        return;
    };
    if self.pages.contains_key(&(address / PAGE)) || !self.open.insert(n) {
        return;
    }
    // (Its pages hold what the CPU writes beside the builder's scratch.)
    self.copies[n].keep_stores();
    let (first, len) = self.copies[n].span();
    tracing::info!(
        start = format_args!("{first:#x}"),
        len,
        "title memory by address: the structure builder may store in a title buffer"
    );
    for page in first.div_ceil(PAGE)..(first + len) / PAGE {
        if self.copy_of(page) == Some(n) {
            fill(self.entry(page), n, page * PAGE - first);
        }
    }
}

/// [`Memory::map`] of the pages of `[address, address + len)`, up to the
/// first that is not the title's, and what the title wrote there since
/// they were taken goes into the arenas.
pub(crate) fn ready(&mut self, address: u64, len: u64) {
    let first = address / PAGE;
    let mut end = first;
    while end * PAGE < address + len && self.map(end) {
        end += 1;
    }
    self.bring(first, end);
}
}
