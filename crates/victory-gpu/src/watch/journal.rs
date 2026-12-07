use super::*;

pub(crate) fn journal() -> std::sync::RwLockReadGuard<'static, Journal> {
    if let Ok(j) = JOURNAL.try_read() {
        return j;
    }
    waited(1, || JOURNAL.read().unwrap_or_else(|e| e.into_inner()))
}

pub(crate) fn journal_mut() -> std::sync::RwLockWriteGuard<'static, Journal> {
    if let Ok(j) = JOURNAL.try_write() {
        return j;
    }
    waited(2, || JOURNAL.write().unwrap_or_else(|e| e.into_inner()))
}

#[cfg(feature = "diagnostics")]
pub(crate) fn waited<T>(what: usize, f: impl FnOnce() -> T) -> T {
    use std::sync::atomic::Ordering::Relaxed;
    let began = std::time::Instant::now();
    let got = f();
    WAITS[what][0].fetch_add(1, Relaxed);
    WAITS[what][1].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    got
}

#[cfg(not(feature = "diagnostics"))]
pub(crate) fn waited<T>(_: usize, f: impl FnOnce() -> T) -> T {
    f()
}

/// [`WAITS`], taken, for the log: per frame.
#[cfg(feature = "diagnostics")]
pub(crate) fn lock_waits(frames: f64) -> String {
    let of = |what: usize| {
        let [n, ns] = [0, 1].map(|i| WAITS[what][i].swap(0, std::sync::atomic::Ordering::Relaxed));
        format!("{:.0} {:.2} ms", n as f64 / frames, ns as f64 / 1e6 / frames)
    };
    let [locked, waiting, holding, unlocked, opening, fell] =
        std::array::from_fn(|i| FAULTS[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / frames);
    format!(
        "ranges held {}, journal read {}, journal noted in {}, guards {}; write faults opened under the guards' lock {locked:.0} \
         ({:.2} ms waiting for it, {:.2} ms holding it), without it {unlocked:.0} ({:.2} ms), going the locked way after all \
         {fell:.0} (VICTORY_FAULT_UNLOCKED)",
        of(0),
        of(1),
        of(2),
        of(3),
        waiting / 1e6,
        holding / 1e6,
        opening / 1e6
    )
}


impl Journal {
/// Page `page` was found written by asking `now`: the parts in `parts`
/// (a bit each). The asking that found it written before (0: none).
pub(super) fn note(&mut self, page: usize, parts: u16, now: u64) -> u64 {
    self.gpu_landings.remove(&page);
    let before = self.written.insert(page, now).unwrap_or(0);
    if self.sync_epochs {
        WRITTEN_EPOCHS.set(page, now);
    }
    if parts == WHOLE || !parts_on() {
        self.parts.remove(&page);
        return before;
    }
    let all = self.parts.entry(page).or_insert([before; PARTS]);
    for (k, at) in all.iter_mut().enumerate() {
        if parts >> k & 1 != 0 {
            *at = now;
        }
    }
    before
}

/// Keep a foreign landing visible until the copy has taken it. A later
/// landing through this view can touch a different part of the block.
pub(super) fn note_landing(&mut self, page: usize, parts: u16, now: u64, source: usize) -> u64 {
    let previous = self.gpu_landings.get(&page).copied();
    let before = self.note(page, parts, now);
    let cpu = previous.map_or(before, |landing| landing.cpu);
    let foreign = if source != page { now } else { previous.map_or(0, |landing| landing.foreign) };
    self.gpu_landings.insert(page, GpuLandings { latest: now, foreign, cpu });
    before
}

pub(super) fn foreign_gpu_since(&self, page: usize, taken: u64) -> bool {
    taken != 0 && self.gpu_landings.get(&page).is_some_and(|landing| {
        landing.foreign > taken && landing.cpu <= taken
    })
}

pub(super) fn gpu_only_since(&self, page: usize, taken: u64) -> bool {
    taken != 0 && self.gpu_landings.get(&page).is_some_and(|landing| {
        landing.latest > taken && landing.cpu <= taken
    })
}

/// The parts of `page` written by an asking after `taken`.
pub(super) fn parts_since(&self, page: usize, taken: u64) -> u16 {
    match self.parts.get(&page) {
        Some(all) => all.iter().enumerate().filter(|(_, at)| **at > taken).fold(0, |m, (k, _)| m | 1 << k),
        None => WHOLE,
    }
}
}


impl PageEpochs {
pub(super) const fn new() -> Self {
    Self([const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; Self::L0_LEN])
}

pub(super) fn set(&self, page: usize, now: u64) {
    use std::sync::atomic::Ordering::{AcqRel, Acquire, Release};
    let l0 = page >> Self::L0_SHIFT;
    let Some(slot0) = self.0.get(l0) else {
        return;
    };
    let mut mid_ptr = slot0.load(Acquire);
    if mid_ptr.is_null() {
        let fresh = Box::into_raw(Box::new([const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; Self::L1_LEN]));
        match slot0.compare_exchange(std::ptr::null_mut(), fresh, AcqRel, Acquire) {
            Ok(_) => mid_ptr = fresh,
            Err(existing) => {
                // SAFETY: allocated just above, lost race and not shared.
                drop(unsafe { Box::from_raw(fresh) });
                mid_ptr = existing;
            }
        }
    }
    // SAFETY: `mid_ptr` is non-null and permanently allocated.
    let mid = unsafe { &*mid_ptr };
    let l1 = (page >> Self::L1_SHIFT) & (Self::L1_LEN - 1);
    let slot1 = &mid[l1];
    let mut leaf_ptr = slot1.load(Acquire);
    if leaf_ptr.is_null() {
        let fresh = Box::into_raw(Box::new([const { std::sync::atomic::AtomicU64::new(0) }; Self::L2_LEN]));
        match slot1.compare_exchange(std::ptr::null_mut(), fresh, AcqRel, Acquire) {
            Ok(_) => leaf_ptr = fresh,
            Err(existing) => {
                // SAFETY: allocated just above, lost race and not shared.
                drop(unsafe { Box::from_raw(fresh) });
                leaf_ptr = existing;
            }
        }
    }
    // SAFETY: `leaf_ptr` is non-null and permanently allocated.
    // Exclusive `JOURNAL` write lock serializes writers; plain Release store avoids x86 CAS loop.
    let leaf = unsafe { &*leaf_ptr };
    leaf[page & (Self::L2_LEN - 1)].store(now, Release);
}

pub(super) fn slot(&self, page: usize) -> Option<&std::sync::atomic::AtomicU64> {
    use std::sync::atomic::Ordering::Acquire;
    let mid = self.0.get(page >> Self::L0_SHIFT)?.load(Acquire);
    // SAFETY: published nodes of the epoch table are never freed.
    let mid = unsafe { mid.as_ref() }?;
    let leaf = mid[(page >> Self::L1_SHIFT) & (Self::L1_LEN - 1)].load(Acquire);
    // SAFETY: published leaves likewise remain allocated.
    let leaf = unsafe { leaf.as_ref() }?;
    Some(&leaf[page & (Self::L2_LEN - 1)])
}

pub(super) fn all_within(&self, first: usize, last: usize, taken: &[std::sync::atomic::AtomicU64], ranged: u64) -> bool {
    use std::sync::atomic::Ordering::Acquire;
    if last > Self::MAX_PAGES {
        return false;
    }
    // Ultra-common fast path (~95% of buffers): single 64 KiB page.
    if last == first + 1 {
        let t = taken[0].load(Acquire).max(ranged);
        if t == 0 {
            return false;
        }
        let l0 = first >> Self::L0_SHIFT;
        let mid_ptr = self.0[l0].load(Acquire);
        if mid_ptr.is_null() {
            return true;
        }
        // SAFETY: non-null and permanently allocated.
        let mid = unsafe { &*mid_ptr };
        let leaf_ptr = mid[(first >> Self::L1_SHIFT) & (Self::L1_LEN - 1)].load(Acquire);
        if leaf_ptr.is_null() {
            return true;
        }
        // SAFETY: non-null and permanently allocated.
        let leaf = unsafe { &*leaf_ptr };
        let w = leaf[first & (Self::L2_LEN - 1)].load(Acquire);
        return w <= t;
    }
    if ranged == 0 && taken.iter().any(|at| at.load(Acquire) == 0) {
        return false;
    }
    let mut page = first;
    while page < last {
        let l0 = page >> Self::L0_SHIFT;
        let mid_ptr = self.0[l0].load(Acquire);
        if mid_ptr.is_null() {
            page = ((l0 + 1) << Self::L0_SHIFT).min(last);
            continue;
        }
        // SAFETY: non-null and permanently allocated.
        let mid = unsafe { &*mid_ptr };
        let l0_end = ((l0 + 1) << Self::L0_SHIFT).min(last);
        while page < l0_end {
            let l1 = (page >> Self::L1_SHIFT) & (Self::L1_LEN - 1);
            let l1_end = (((page >> Self::L1_SHIFT) + 1) << Self::L1_SHIFT).min(l0_end);
            let leaf_ptr = mid[l1].load(Acquire);
            if leaf_ptr.is_null() {
                page = l1_end;
                continue;
            }
            // SAFETY: non-null and permanently allocated.
            let leaf = unsafe { &*leaf_ptr };
            while page < l1_end {
                let w = leaf[page & (Self::L2_LEN - 1)].load(Acquire);
                if w != 0 {
                    let t = taken[page - first].load(Acquire).max(ranged);
                    if w > t {
                        return false;
                    }
                }
                page += 1;
            }
        }
    }
    true
}

pub(super) fn collect_range(&self, first: usize, last: usize) -> Vec<(usize, u64)> {
    use std::sync::atomic::Ordering::Acquire;
    if first >= last || last > Self::MAX_PAGES {
        return Vec::new();
    }
    if last == first + 1 {
        let l0 = first >> Self::L0_SHIFT;
        let mid_ptr = self.0[l0].load(Acquire);
        if mid_ptr.is_null() {
            return Vec::new();
        }
        // SAFETY: non-null and permanently allocated.
        let mid = unsafe { &*mid_ptr };
        let leaf_ptr = mid[(first >> Self::L1_SHIFT) & (Self::L1_LEN - 1)].load(Acquire);
        if leaf_ptr.is_null() {
            return Vec::new();
        }
        // SAFETY: non-null and permanently allocated.
        let leaf = unsafe { &*leaf_ptr };
        let w = leaf[first & (Self::L2_LEN - 1)].load(Acquire);
        return if w != 0 { vec![(first, w)] } else { Vec::new() };
    }
    let mut out = Vec::new();
    let mut page = first;
    while page < last {
        let l0 = page >> Self::L0_SHIFT;
        let mid_ptr = self.0[l0].load(Acquire);
        if mid_ptr.is_null() {
            page = ((l0 + 1) << Self::L0_SHIFT).min(last);
            continue;
        }
        // SAFETY: non-null and permanently allocated.
        let mid = unsafe { &*mid_ptr };
        let l0_end = ((l0 + 1) << Self::L0_SHIFT).min(last);
        while page < l0_end {
            let l1 = (page >> Self::L1_SHIFT) & (Self::L1_LEN - 1);
            let l1_end = (((page >> Self::L1_SHIFT) + 1) << Self::L1_SHIFT).min(l0_end);
            let leaf_ptr = mid[l1].load(Acquire);
            if leaf_ptr.is_null() {
                page = l1_end;
                continue;
            }
            // SAFETY: non-null and permanently allocated.
            let leaf = unsafe { &*leaf_ptr };
            while page < l1_end {
                let w = leaf[page & (Self::L2_LEN - 1)].load(Acquire);
                if w != 0 {
                    out.push((page, w));
                }
                page += 1;
            }
        }
    }
    out
}

pub(super) fn any_after(&self, first: usize, last: usize, since: u64) -> bool {
    use std::sync::atomic::Ordering::Acquire;
    if first >= last || last > Self::MAX_PAGES {
        return false;
    }
    if last == first + 1 {
        let l0 = first >> Self::L0_SHIFT;
        let mid_ptr = self.0[l0].load(Acquire);
        if mid_ptr.is_null() {
            return false;
        }
        // SAFETY: non-null and permanently allocated.
        let mid = unsafe { &*mid_ptr };
        let leaf_ptr = mid[(first >> Self::L1_SHIFT) & (Self::L1_LEN - 1)].load(Acquire);
        if leaf_ptr.is_null() {
            return false;
        }
        // SAFETY: non-null and permanently allocated.
        let leaf = unsafe { &*leaf_ptr };
        return leaf[first & (Self::L2_LEN - 1)].load(Acquire) > since;
    }
    let mut page = first;
    while page < last {
        let l0 = page >> Self::L0_SHIFT;
        let mid_ptr = self.0[l0].load(Acquire);
        if mid_ptr.is_null() {
            page = ((l0 + 1) << Self::L0_SHIFT).min(last);
            continue;
        }
        // SAFETY: non-null and permanently allocated.
        let mid = unsafe { &*mid_ptr };
        let l0_end = ((l0 + 1) << Self::L0_SHIFT).min(last);
        while page < l0_end {
            let l1 = (page >> Self::L1_SHIFT) & (Self::L1_LEN - 1);
            let l1_end = (((page >> Self::L1_SHIFT) + 1) << Self::L1_SHIFT).min(l0_end);
            let leaf_ptr = mid[l1].load(Acquire);
            if leaf_ptr.is_null() {
                page = l1_end;
                continue;
            }
            // SAFETY: non-null and permanently allocated.
            let leaf = unsafe { &*leaf_ptr };
            while page < l1_end {
                if leaf[page & (Self::L2_LEN - 1)].load(Acquire) > since {
                    return true;
                }
                page += 1;
            }
        }
    }
    false
}
}
