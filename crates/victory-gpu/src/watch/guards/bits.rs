use super::*;

/// Whether a write fault opens the view that was written and leaves the
/// page's other views read-only, not clean any more
/// (`VICTORY_OPEN_ONE_VIEW=0`: opens them all, as before).
///
/// The others were opened (a change of protection each, under the guards'
/// lock, with other faults waiting) and made read-only again when the page
/// was next taken, though the title writes through one of them: 586 faults a
/// frame opened 880 blocks (run faults-1). A write through one left as it was
/// faults, and opens it.
pub(crate) fn open_one_view() -> bool {
    crate::toggled!("VICTORY_OPEN_ONE_VIEW")
}

/// How long a block the title has just opened by a write is left open by
/// those that take it (`VICTORY_GUARD_REST=<microseconds>`, 3,000 unless
/// given; `0`: not at all, as before).
///
/// 220 of a frame's 586 faults came within 3 ms after a refresh had taken the
/// block and made it read-only, while the title was still writing it, and
/// what a refresh takes is asked about again by the next within a millisecond
/// (run faults-1): made read-only, written, opened, up to a dozen times a
/// frame. A block that rests counts as written at each asking, so nothing is
/// missed; it is read-only at the first asking after its rest, which the
/// title's later writes are seen by.
pub(crate) fn rest() -> std::time::Duration {
    #[cfg(test)]
    {
        REST_IN_TEST.get()
    }
    #[cfg(not(test))]
    {
        static US: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        if !crate::toggled!("VICTORY_GUARD_REST") {
            return std::time::Duration::ZERO;
        }
        let us = *US.get_or_init(|| {
            std::env::var("VICTORY_GUARD_REST").ok().and_then(|v| v.trim().parse().ok()).filter(|us| *us > 1).unwrap_or(3000)
        });
        std::time::Duration::from_micros(us)
    }
}

/// How long a block the title writes again and again is left open
/// (`VICTORY_GUARD_HOT=<milliseconds>`; off unless given, 50 when only
/// `VICTORY_AB` names it, which turns it on and off): a block that a write
/// fault opens within that time after its last rest ended rests that long.
///
/// Nearly every block a frame makes read-only is written again and faults:
/// 321 to 1,017 blocks made read-only and 323 to 331 guard faults a frame
/// in play (logs coolfox-20261126-155824 and -172435), each fault a change
/// of protection on a title thread and each guarding one on ours, with the
/// guards' lock held. A block that rests counts as written at every asking,
/// as for [`rest`], so nothing is missed: it is copied at each refresh that
/// takes it while it rests, with no fault and no change of protection.
pub(crate) fn hot() -> Option<std::time::Duration> {
    #[cfg(test)]
    {
        let keep = HOT_IN_TEST.get();
        (!keep.is_zero()).then_some(keep)
    }
    #[cfg(not(test))]
    {
        static HOT: std::sync::OnceLock<(std::time::Duration, Option<u32>)> = std::sync::OnceLock::new();
        let &(keep, _bit) = HOT.get_or_init(|| {
            let ms = std::env::var("VICTORY_GUARD_HOT").ok().and_then(|v| v.trim().parse::<f64>().ok()).filter(|ms| *ms > 0.0);
            #[cfg(any(feature = "diagnostics", feature = "ab"))]
            let bit = crate::ab::bit("VICTORY_GUARD_HOT");
            #[cfg(not(any(feature = "diagnostics", feature = "ab")))]
            let bit = None;
            let ms = ms.or(bit.map(|_| 50.0)).unwrap_or(0.0);
            (std::time::Duration::from_secs_f64(ms.min(1e6) / 1000.0), bit)
        });
        #[cfg(any(feature = "diagnostics", feature = "ab"))]
        if _bit.is_some_and(|bit| !crate::ab::on(bit)) {
            return None;
        }
        (!keep.is_zero()).then_some(keep)
    }
}


impl Bits {
pub(crate) const fn new() -> Bits {
    Bits([const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; Bits::PIECES])
}

pub(crate) fn piece(&self, word: usize) -> Option<&BitsPiece> {
    let piece = self.0.get(word / Bits::WORDS)?.load(std::sync::atomic::Ordering::Acquire);
    // SAFETY: null, or a piece made by `set`, which is never freed.
    unsafe { piece.as_ref() }
}

pub(crate) fn set(&self, block: usize) {
    self.swap_on(block);
}

/// Sets it; whether it was set already (so too of a block outside the
/// address space, which has no bit).
pub(crate) fn swap_on(&self, block: usize) -> bool {
    use std::sync::atomic::Ordering::{AcqRel, Acquire, SeqCst};
    let word = block / 64;
    let Some(place) = self.0.get(word / Bits::WORDS) else {
        return true;
    };
    if place.load(Acquire).is_null() {
        let piece: Box<BitsPiece> = Box::new([const { std::sync::atomic::AtomicU64::new(0) }; Bits::WORDS]);
        let piece = Box::into_raw(piece);
        if place.compare_exchange(std::ptr::null_mut(), piece, AcqRel, Acquire).is_err() {
            // SAFETY: made just now, and another thread's is there.
            drop(unsafe { Box::from_raw(piece) });
        }
    }
    let bit = 1 << (block % 64);
    self.piece(word).is_none_or(|piece| piece[word % Bits::WORDS].fetch_or(bit, SeqCst) & bit != 0)
}

/// Sixty-four of them.
pub(crate) fn word(&self, word: usize) -> u64 {
    self.piece(word).map_or(0, |piece| piece[word % Bits::WORDS].load(std::sync::atomic::Ordering::SeqCst))
}

/// Whether it was set, and is no more.
pub(crate) fn take(&self, block: usize) -> bool {
    self.any(block, block + 1) && {
        let (word, bit) = (block / 64, 1 << (block % 64));
        self.piece(word)
            .is_some_and(|piece| piece[word % Bits::WORDS].fetch_and(!bit, std::sync::atomic::Ordering::SeqCst) & bit != 0)
    }
}

pub(crate) fn clear(&self, block: usize) {
    let word = block / 64;
    if let Some(piece) = self.piece(word) {
        // Ahead of the protection's change, and seen by whoever the
        // writer tells of its write.
        piece[word % Bits::WORDS].fetch_and(!(1 << (block % 64)), std::sync::atomic::Ordering::SeqCst);
    }
}

/// Clears those of `[first, last)`.
pub(crate) fn clear_all(&self, first: usize, last: usize) {
    // (No bit past the address space's end.)
    let last = last.min(Bits::PIECES * Bits::WORDS * 64);
    let mut block = first;
    while block < last {
        let word = block / 64;
        let until = ((word + 1) * 64).min(last);
        let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
        match self.piece(word) {
            Some(piece) => {
                piece[word % Bits::WORDS].fetch_and(!mask, std::sync::atomic::Ordering::SeqCst);
                block = until;
            }
            // None of the piece's.
            None => block = (word / Bits::WORDS + 1) * Bits::WORDS * 64,
        }
    }
}

/// Whether a bit of `[first, last)` is set.
pub(crate) fn any(&self, first: usize, last: usize) -> bool {
    let mut block = first;
    while block < last {
        let word = block / 64;
        let until = ((word + 1) * 64).min(last);
        let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
        match self.piece(word) {
            Some(piece) => {
                if piece[word % Bits::WORDS].load(std::sync::atomic::Ordering::SeqCst) & mask != 0 {
                    return true;
                }
                block = until;
            }
            // None of the piece's.
            None => block = (word / Bits::WORDS + 1) * Bits::WORDS * 64,
        }
    }
    false
}

/// Whether the bits of all of `[first, last)` are set (not so of none).
pub(crate) fn all(&self, first: usize, last: usize) -> bool {
    let mut block = first;
    while block < last {
        let word = block / 64;
        let until = ((word + 1) * 64).min(last);
        let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
        let Some(piece) = self.piece(word) else {
            return false;
        };
        if piece[word % Bits::WORDS].load(std::sync::atomic::Ordering::Acquire) & mask != mask {
            return false;
        }
        block = until;
    }
    first < last
}
}


impl Blocks {
pub(crate) const fn new() -> Blocks {
    Blocks(BTreeMap::new())
}

pub(crate) fn word(&self, word: usize) -> u64 {
    self.0.get(&(word / Blocks::WORDS)).map_or(0, |piece| piece[word % Blocks::WORDS])
}

pub(crate) fn contains(&self, block: usize) -> bool {
    self.word(block / 64) >> (block % 64) & 1 != 0
}

/// Whether it was not there.
pub(crate) fn insert(&mut self, block: usize) -> bool {
    let piece = self.0.entry(block / Blocks::IN_PIECE).or_insert_with(|| Box::new([0; Blocks::WORDS]));
    let word = &mut piece[block % Blocks::IN_PIECE / 64];
    let was = *word;
    *word |= 1 << (block % 64);
    was != *word
}

/// Whether it was there.
pub(crate) fn remove(&mut self, block: usize) -> bool {
    let Some(piece) = self.0.get_mut(&(block / Blocks::IN_PIECE)) else {
        return false;
    };
    let word = &mut piece[block % Blocks::IN_PIECE / 64];
    let was = *word;
    *word &= !(1 << (block % 64));
    was != *word
}

pub(crate) fn insert_all(&mut self, blocks: std::ops::Range<usize>) {
    for block in blocks {
        self.insert(block);
    }
}

/// Those of `range`, in order.
pub(crate) fn range(&self, range: impl RangeBounds<usize>) -> impl Iterator<Item = usize> + '_ {
    let first = match range.start_bound() {
        Bound::Included(&first) => first,
        Bound::Excluded(&before) => before.saturating_add(1),
        Bound::Unbounded => 0,
    };
    // (Exclusive. No block's number is near the top.)
    let last = match range.end_bound() {
        Bound::Included(&last) => last.saturating_add(1),
        Bound::Excluded(&last) => last,
        Bound::Unbounded => usize::MAX,
    }
    .max(first);
    self.0.range(first / Blocks::IN_PIECE..=last / Blocks::IN_PIECE).flat_map(move |(&piece, words)| {
        let base = piece * Blocks::IN_PIECE;
        let from = first.max(base) - base;
        let to = last.min(base + Blocks::IN_PIECE).saturating_sub(base);
        let words = if from < to { &words[from / 64..to.div_ceil(64)] } else { &[][..] };
        words.iter().enumerate().flat_map(move |(k, &bits)| {
            let at = (from / 64 + k) * 64;
            BitsOf(bits & in_word(at, from, to)).map(move |bit| base + at + bit)
        })
    })
}

pub(crate) fn len(&self) -> usize {
    self.0.values().flat_map(|piece| piece.iter()).map(|word| word.count_ones() as usize).sum()
}

/// Whether every block of `[first, last)` is there (`range(first..last).count() == last - first`,
/// a word at a time instead of a block at a time). [`guard`] asks it of every range it is given,
/// under the guards' lock, and a frame's ranges are some 150,000 blocks.
#[allow(dead_code)] // the merged guard path no longer asks it (main's guard kept)
pub(crate) fn all(&self, first: usize, last: usize) -> bool {
    let mut block = first;
    while block < last {
        let Some(piece) = self.0.get(&(block / Blocks::IN_PIECE)) else {
            return false;
        };
        let base = block / Blocks::IN_PIECE * Blocks::IN_PIECE;
        let piece_end = (base + Blocks::IN_PIECE).min(last);
        while block < piece_end {
            let at = block / 64 * 64;
            let mask = in_word(at, block, piece_end);
            if piece[(at - base) / 64] & mask != mask {
                return false;
            }
            block = (at + 64).min(piece_end);
        }
    }
    true
}
}
