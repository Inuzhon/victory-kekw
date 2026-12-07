//! Two-level 64-bit bitmap allocator for a host descriptor heap's dynamic slots.
//!
//! Replaces linear `Vec<bool>` scanning with:
//! - Level 0 (`bits`): 1 bit per slot (`1` = taken, `0` = free). Padding bits
//!   at indices `>= len` in the final word are permanently set to `1`.
//! - Level 1 (`full`): 1 bit per 64-slot word in `bits`, set iff that word is
//!   completely taken (`u64::MAX`). Padding bits beyond `bits.len()` are
//!   permanently set to `1`.
//!
//! Preserves exact next-fit cursor, wrap-around (without wrapping a single
//! contiguous run past the physical end), `free`, `too_long`, and release
//! semantics.

/// Pure-Rust allocator for `0..len` contiguous dynamic descriptor slots.
pub(crate) struct DynamicSlots {
    /// Total number of allocatable slots (`0..len`).
    len: u32,
    /// Next-fit search cursor (`0..len`, or `0` when `len == 0`).
    cursor: u32,
    /// Number of currently free slots (`0..=len`).
    free: u32,
    /// Shortest request length that found no contiguous free run since slots
    /// were last given back (`u32::MAX`: none).
    too_long: u32,
    /// Level 0 bitmap: bit `i` is `1` iff slot `i` is taken (or `i >= len`).
    bits: Vec<u64>,
    /// Level 1 coarse summary bitmap: bit `w` is `1` iff `bits[w] == u64::MAX`
    /// (or `w >= bits.len()`).
    full: Vec<u64>,
    /// One flag per slot, scanned as before #704; the default (see [`plain`]).
    /// `None`: the bitmaps above are used.
    plain: Option<Vec<bool>>,
}

/// The bitmap allocator only with `VICTORY_SLOTS_BITMAP=1`: with it, draws
/// on the character could pick up another draw's descriptors (blocky,
/// see-through patches while moving), so the plain scan is the default.
fn plain() -> bool {
    if cfg!(test) {
        return false;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SLOTS_BITMAP").is_none_or(|v| v != "1"))
}

impl DynamicSlots {
    /// The pre-#704 next-fit scan over one flag per slot.
    fn plain_alloc(&mut self, n: u32) -> Option<u32> {
        let taken = self.plain.as_mut()?;
        let end = taken.len();
        let enough = n > 0 && self.free >= n && n < self.too_long;
        let n = n as usize;
        let cursor = self.cursor as usize;
        let second_end = cursor.saturating_add(n.saturating_sub(1)).min(end);
        let starts = (cursor..end).chain(0..second_end);
        let mut run = 0;
        let mut found = None;
        let mut last = usize::MAX;
        for at in starts.take(if enough { usize::MAX } else { 0 }) {
            if at != last.wrapping_add(1) {
                run = 0;
            }
            last = at;
            run = if taken[at] { 0 } else { run + 1 };
            if run == n {
                found = Some(at + 1 - n);
                break;
            }
        }
        let Some(first) = found else {
            if enough {
                self.too_long = self.too_long.min(n as u32);
            }
            return None;
        };
        taken[first..first + n].fill(true);
        self.free -= n as u32;
        self.cursor = ((first + n) % end) as u32;
        Some(first as u32)
    }

    /// The pre-#704 release: flags cleared, the freed count given back.
    fn plain_release(&mut self, at: u32, n: u32) -> u32 {
        let Some(taken) = self.plain.as_mut() else { return 0 };
        let end = (at as usize).saturating_add(n as usize).min(taken.len());
        let Some(slots) = taken.get_mut(at as usize..end) else { return 0 };
        let given = slots.iter().filter(|t| **t).count() as u32;
        slots.fill(false);
        self.free += given;
        self.too_long = u32::MAX;
        given
    }

    /// Creates an allocator managing `len` initially free slots (`0..len`).
    pub(crate) fn new(len: u32) -> Self {
        if len == 0 {
            return Self {
                len: 0,
                cursor: 0,
                free: 0,
                too_long: u32::MAX,
                bits: Vec::new(),
                full: Vec::new(),
                plain: plain().then(Vec::new),
            };
        }
        let words = (len as usize).div_ceil(64);
        let mut bits = vec![0u64; words];
        let rem = len & 63;
        if rem != 0 {
            bits[words - 1] = u64::MAX << rem;
        }
        let summary_words = words.div_ceil(64);
        let mut full = vec![0u64; summary_words];
        let srem = (words & 63) as u32;
        if srem != 0 {
            full[summary_words - 1] = u64::MAX << srem;
        }
        Self {
            len,
            cursor: 0,
            free: len,
            too_long: u32::MAX,
            bits,
            full,
            plain: plain().then(|| vec![false; len as usize]),
        }
    }

    /// Number of free slots remaining.
    #[inline]
    pub(crate) fn free(&self) -> u32 {
        self.free
    }

    /// Whether relative slot `index` is currently taken (`None` if out of range).
    #[cfg_attr(not(any(feature = "diagnostics", test)), allow(dead_code))]
    #[inline]
    pub(crate) fn is_taken(&self, index: u32) -> Option<bool> {
        if let Some(taken) = &self.plain {
            return taken.get(index as usize).copied();
        }
        (index < self.len).then(|| {
            let i = index as usize;
            (self.bits[i >> 6] >> (i & 63)) & 1 != 0
        })
    }

    /// Allocates `n` contiguous free slots starting from the next-fit cursor,
    /// wrapping to `0` (extending past the cursor by `n - 1` so runs crossing
    /// the cursor are found, while never wrapping a single run past `len`).
    pub(crate) fn alloc(&mut self, n: u32) -> Option<u32> {
        if self.plain.is_some() {
            return self.plain_alloc(n);
        }
        if n == 0 || n > self.len {
            return None;
        }
        if self.free < n || n >= self.too_long {
            return None;
        }
        let len = self.len as usize;
        let cursor = self.cursor as usize;
        let count = n as usize;
        let found = if count == 1 {
            self.find_one(cursor, len)
                .or_else(|| (cursor > 0).then(|| self.find_one(0, cursor)).flatten())
        } else {
            self.find_run(cursor, len, count).or_else(|| {
                if cursor > 0 {
                    let second_end = cursor.saturating_add(count - 1).min(len);
                    self.find_run(0, second_end, count)
                } else {
                    None
                }
            })
        };
        let Some(first) = found else {
            self.too_long = self.too_long.min(n);
            return None;
        };
        if count == 1 {
            self.set_one(first as usize);
        } else {
            self.set_range(first as usize, count);
        }
        self.free -= n;
        let next = first + n;
        self.cursor = if next == self.len { 0 } else { next };
        Some(first)
    }

    /// Releases `n` slots starting at relative index `at`. Safe with
    /// overlapping, duplicate, zero-length, or out-of-range inputs. Returns
    /// the number of slots that were actually taken and freed.
    pub(crate) fn release(&mut self, at: u32, n: u32) -> u32 {
        if self.plain.is_some() {
            return self.plain_release(at, n);
        }
        if at >= self.len || n == 0 {
            return 0;
        }
        let end = at.saturating_add(n).min(self.len);
        let given = self.clear_bits(at as usize, end as usize);
        if given > 0 {
            self.free += given;
            self.too_long = u32::MAX;
        }
        given
    }

    /// Releases a batch of `(at, n)` relative slot ranges in one pass.
    /// Produces the exact same state as calling [`Self::release`] on each
    /// range in order. Returns total slots freed.
    pub(crate) fn release_batch(&mut self, ranges: impl IntoIterator<Item = (u32, u32)>) -> u32 {
        if self.plain.is_some() {
            return ranges.into_iter().map(|(at, n)| self.plain_release(at, n)).sum();
        }
        let mut total_given = 0u32;
        for (at, n) in ranges {
            if at >= self.len || n == 0 {
                continue;
            }
            let end = at.saturating_add(n).min(self.len);
            total_given += self.clear_bits(at as usize, end as usize);
        }
        if total_given > 0 {
            self.free += total_given;
            self.too_long = u32::MAX;
        }
        total_given
    }

    /// Finds the lowest non-full word index in `from_word..=end_word` using
    /// the Level 1 `full` summary bitmap (skipping 4,096 taken slots per word).
    #[inline]
    fn next_non_full(&self, from_word: usize, end_word: usize) -> Option<usize> {
        if from_word > end_word {
            return None;
        }
        let mut sw = from_word >> 6;
        let mut sb = from_word & 63;
        let last_sw = end_word >> 6;
        while sw <= last_sw {
            let mut s = self.full[sw] | ((1u64 << sb) - 1);
            if sw == last_sw {
                let s_end_bit = (end_word & 63) + 1;
                if s_end_bit < 64 {
                    s |= u64::MAX << s_end_bit;
                }
            }
            if s != u64::MAX {
                return Some((sw << 6) + (!s).trailing_zeros() as usize);
            }
            sw += 1;
            sb = 0;
        }
        None
    }

    /// Fast path for `n == 1`: finds the lowest free slot in `[lo, hi)`.
    #[inline]
    fn find_one(&self, lo: usize, hi: usize) -> Option<u32> {
        if lo >= hi {
            return None;
        }
        let start_word = lo >> 6;
        let start_bit = lo & 63;
        let end_word = (hi - 1) >> 6;
        let end_bit = ((hi - 1) & 63) + 1;
        let low_taken = (1u64 << start_bit) - 1;
        let high_taken = if end_bit == 64 {
            0
        } else {
            u64::MAX << end_bit
        };

        // Check `start_word` directly first (the hot path when slots near cursor are free).
        let first_word = self.bits[start_word]
            | low_taken
            | if start_word == end_word {
                high_taken
            } else {
                0
            };
        if first_word != u64::MAX {
            return Some(((start_word << 6) + (!first_word).trailing_zeros() as usize) as u32);
        }
        if start_word == end_word {
            return None;
        }

        let w = self.next_non_full(start_word + 1, end_word)?;
        let word = if w == end_word {
            self.bits[w] | high_taken
        } else {
            self.bits[w]
        };
        if word != u64::MAX {
            Some(((w << 6) + (!word).trailing_zeros() as usize) as u32)
        } else {
            None
        }
    }

    /// Finds the lowest starting slot `first` in `[lo, hi)` such that all `n`
    /// slots `first..first + n` are free (`n >= 2`).
    fn find_run(&self, lo: usize, hi: usize, n: usize) -> Option<u32> {
        debug_assert!(n >= 2);
        if hi.saturating_sub(lo) < n {
            return None;
        }
        let start_word = lo >> 6;
        let start_bit = lo & 63;

        // O(1) fast path for the common next-fit bump case: the `n` slots
        // immediately starting at `lo` are already free.
        if n <= 64 {
            if start_bit + n <= 64 {
                let mask = (u64::MAX >> (64 - n)) << start_bit;
                if self.bits[start_word] & mask == 0 {
                    return Some(lo as u32);
                }
            } else {
                let overflow = start_bit + n - 64;
                if (self.bits[start_word] >> start_bit) == 0
                    && (self.bits[start_word + 1] & ((1u64 << overflow) - 1)) == 0
                {
                    return Some(lo as u32);
                }
            }
        }

        let end_word = (hi - 1) >> 6;
        let end_bit = ((hi - 1) & 63) + 1;
        let low_taken = (1u64 << start_bit) - 1;
        let high_taken = if end_bit == 64 {
            0
        } else {
            u64::MAX << end_bit
        };

        let mut w = if self.bits[start_word] != u64::MAX {
            start_word
        } else {
            self.next_non_full(start_word + 1, end_word)?
        };
        let mut run = 0usize;

        loop {
            if ((w << 6) - run).saturating_add(n) > hi {
                return None;
            }
            let mut word = self.bits[w];
            if w == start_word {
                word |= low_taken;
            }
            if w == end_word {
                word |= high_taken;
            }

            if word == 0 {
                run += 64;
                if run >= n {
                    return Some(((w << 6) + 64 - run) as u32);
                }
                if w == end_word {
                    return None;
                }
                w += 1;
                continue;
            }

            if word != u64::MAX {
                let low_zeros = word.trailing_zeros() as usize;
                if run + low_zeros >= n {
                    return Some(((w << 6) - run) as u32);
                }
                if n < 64
                    && word.count_zeros() as usize >= n
                    && let Some(bit) = find_zero_run_in_word(word, n as u32)
                {
                    return Some(((w << 6) + bit as usize) as u32);
                }
                run = word.leading_zeros() as usize;
            } else {
                run = 0;
            }

            if w == end_word {
                return None;
            }
            if run == 0 {
                w = self.next_non_full(w + 1, end_word)?;
            } else {
                w += 1;
            }
        }
    }

    #[inline]
    fn set_full(&mut self, w: usize) {
        self.full[w >> 6] |= 1u64 << (w & 63);
    }

    #[inline]
    fn clear_full(&mut self, w: usize) {
        self.full[w >> 6] &= !(1u64 << (w & 63));
    }

    #[inline]
    fn set_one(&mut self, index: usize) {
        let w = index >> 6;
        self.bits[w] |= 1u64 << (index & 63);
        if self.bits[w] == u64::MAX {
            self.set_full(w);
        }
    }

    fn set_range(&mut self, first: usize, n: usize) {
        debug_assert!(n > 0 && first + n <= self.len as usize);
        let end = first + n;
        let mut w = first >> 6;
        let start_bit = first & 63;
        let end_word = (end - 1) >> 6;
        let end_bit = ((end - 1) & 63) + 1;

        if w == end_word {
            let mask = (u64::MAX << start_bit) & (u64::MAX >> (64 - end_bit));
            self.bits[w] |= mask;
            if self.bits[w] == u64::MAX {
                self.set_full(w);
            }
            return;
        }

        let first_mask = u64::MAX << start_bit;
        self.bits[w] |= first_mask;
        if self.bits[w] == u64::MAX {
            self.set_full(w);
        }
        w += 1;

        while w < end_word {
            self.bits[w] = u64::MAX;
            self.set_full(w);
            w += 1;
        }

        let last_mask = u64::MAX >> (64 - end_bit);
        self.bits[end_word] |= last_mask;
        if self.bits[end_word] == u64::MAX {
            self.set_full(end_word);
        }
    }

    fn clear_bits(&mut self, start: usize, end: usize) -> u32 {
        debug_assert!(start < end && end <= self.len as usize);
        let mut w = start >> 6;
        let start_bit = start & 63;
        let end_word = (end - 1) >> 6;
        let end_bit = ((end - 1) & 63) + 1;

        if w == end_word {
            let mask = (u64::MAX << start_bit) & (u64::MAX >> (64 - end_bit));
            let old = self.bits[w];
            let hit = old & mask;
            if hit != 0 {
                self.bits[w] = old & !mask;
                if old == u64::MAX {
                    self.clear_full(w);
                }
                return hit.count_ones();
            }
            return 0;
        }

        let mut given = 0u32;

        {
            let mask = u64::MAX << start_bit;
            let old = self.bits[w];
            let hit = old & mask;
            if hit != 0 {
                self.bits[w] = old & !mask;
                if old == u64::MAX {
                    self.clear_full(w);
                }
                given += hit.count_ones();
            }
            w += 1;
        }

        while w < end_word {
            let old = self.bits[w];
            if old != 0 {
                self.bits[w] = 0;
                if old == u64::MAX {
                    self.clear_full(w);
                }
                given += old.count_ones();
            }
            w += 1;
        }

        {
            let mask = u64::MAX >> (64 - end_bit);
            let old = self.bits[end_word];
            let hit = old & mask;
            if hit != 0 {
                self.bits[end_word] = old & !mask;
                if old == u64::MAX {
                    self.clear_full(end_word);
                }
                given += hit.count_ones();
            }
        }

        given
    }
}

/// Returns the lowest bit index `b` such that bits `b..b + n` of `word` are
/// all `0` (with `b + n <= 64`), for `2 <= n <= 63`.
#[inline]
fn find_zero_run_in_word(word: u64, n: u32) -> Option<u32> {
    debug_assert!((2..64).contains(&n));
    let mut rem = n;
    let mut span = word;
    let mut step = 1u32;
    let mut acc = 0u64;
    let mut acc_len = 0u32;
    loop {
        if rem & 1 != 0 {
            if acc_len == 0 {
                acc = span;
            } else {
                acc |= (span >> acc_len) | (u64::MAX << (64 - acc_len));
            }
            acc_len += step;
        }
        rem >>= 1;
        if rem == 0 {
            break;
        }
        span |= (span >> step) | (u64::MAX << (64 - step));
        step <<= 1;
    }
    (acc != u64::MAX).then(|| (!acc).trailing_zeros())
}

#[cfg(test)]
mod tests;
