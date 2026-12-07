use super::*;

impl<B: Clone> Pool<B> {
    pub(crate) const fn new(most: usize) -> Pool<B> {
        Self::with_budget(most, &SPARES)
    }

    pub(crate) const fn with_budget(most: usize, budget: &'static AtomicUsize) -> Pool<B> {
        Pool { blocks: Vec::new(), free_bytes: 0, resting: VecDeque::new(), spare: 0, most, budget, retry_growth_at: 0, making_ahead: 0 }
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room.
    /// (`make` runs with the pool borrowed; the pools of the process are
    /// taken from with [`take_from`], which makes blocks with their lock let go.)
    #[cfg(test)]
    pub(crate) fn take(&mut self, len: u64, align: u64, now: u64, make: impl FnMut() -> Option<B>) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few are empty.
    #[cfg(test)]
    pub(crate) fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        self.take_sized(len, align, now, ripe, || make().map(|memory| (memory, BLOCK)))
    }

    #[cfg(test)]
    pub(crate) fn take_sized(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<(B, u64)>,
    ) -> Option<(Piece, B, bool)> {
        let (i, start) = match self.cut(len, align, now, ripe)? {
            Some(found) => found,
            None => {
                if !self.may_grow(now) {
                    return None;
                }
                let Some((memory, size)) = make() else {
                    self.failed_growth(now);
                    return None;
                };
                self.add_and_cut(memory, size, ripe.started, len, align)?
            }
        };
        if self.short_ahead(now, ripe) {
            match make() {
                Some((memory, size)) => {
                    self.add(memory, size, ripe.started);
                }
                None => self.failed_growth(now),
            }
        }
        self.taken(i, start, len, ripe)
    }

    /// Where a piece of `len` bytes was cut from a block there is: `None`
    /// if it is never pooled, `Some(None)` if no block has room.
    pub(crate) fn cut(&mut self, len: u64, align: u64, now: u64, ripe: Ripe) -> Option<Option<(usize, u64)>> {
        // With blocks made ahead, what would be an allocation of its own (and
        // new when the card first reads it) lies in one of those too.
        if len == 0 || len > if ripe.ahead > 0 { BLOCK } else { BLOCK / 2 } {
            return None;
        }
        self.rested(now);
        let mut found = None;
        // The fullest block with room first ([`fullest_first`]), else the
        // first one with room.
        let mut order: Vec<usize> = (0..self.blocks.len()).collect();
        if fullest_first() {
            order.sort_by_key(|&i| std::cmp::Reverse(self.blocks[i].as_ref().map_or(0, |b| b.held)));
        }
        for i in order {
            if let Some(block) = self.blocks[i].as_mut()
                && ripe.is(block)
                && let Some(start) = block.free.take(len, align)
            {
                found = Some((i, start));
                break;
            }
        }
        if found.is_none() && ripe.ahead > 0 {
            // The one that has been there the longest.
            let mut unripe: Vec<(u64, usize)> =
                self.blocks.iter().enumerate().filter_map(|(i, b)| Some((b.as_ref()?.made, i))).collect();
            unripe.sort_unstable();
            found = unripe.into_iter().find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        }
        if found.is_some() {
            self.free_bytes -= len;
        }
        Some(found)
    }

    /// Whether a block may be made now: a failed 64 MiB block must not
    /// trigger another driver call for each small texture. Existing free
    /// ranges remain usable during backoff.
    pub(crate) fn may_grow(&self, now: u64) -> bool {
        now >= self.retry_growth_at
    }

    pub(crate) fn failed_growth(&mut self, now: u64) {
        self.retry_growth_at = now.saturating_add(GROWTH_BACKOFF_MS);
    }

    /// Adds a block just made and cuts the piece from it.
    pub(crate) fn add_and_cut(&mut self, memory: B, size: u64, made: u64, len: u64, align: u64) -> Option<(usize, u64)> {
        let i = self.add(memory, size, made);
        let start = self.blocks[i].as_mut()?.free.take(len, align)?;
        self.free_bytes -= len;
        Some((i, start))
    }

    /// Whether a block is to be made ahead: fewer are empty (or being made)
    /// than are wanted.
    pub(crate) fn short_ahead(&self, now: u64, ripe: Ripe) -> bool {
        ripe.ahead > 0
            && self.may_grow(now)
            && self.blocks.iter().flatten().filter(|b| b.free.whole(b.size)).count() + self.making_ahead < ripe.ahead
    }

    /// The piece cut at `start` of block `i`, its memory, and whether it was
    /// used before.
    pub(crate) fn taken(&mut self, i: usize, start: u64, len: u64, ripe: Ripe) -> Option<(Piece, B, bool)> {
        let block = self.blocks[i].as_mut()?;
        if ripe.ahead > 0 && !ripe.is(block) {
            let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
            }
        }
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        block.held += len;
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    pub(crate) fn add(&mut self, memory: B, size: u64, made: u64) -> usize {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block { memory, free: Ranges::new(size), size, used_to: 0, made, since: crate::host::now_ms(), held: 0 });
        self.free_bytes += size;
        i
    }

    pub(crate) fn give(&mut self, piece: Piece, now: u64) {
        self.resting.push_back((now + REST, piece));
    }

    /// Makes the pieces that rested long enough free, and lets go of empty
    /// blocks past [`SPARE`].
    pub(crate) fn rested(&mut self, now: u64) {
        self.reclaim(now, self.budget.load(Ordering::Relaxed), false);
    }

    pub(crate) fn reclaim(&mut self, now: u64, limit: usize, sweep: bool) {
        let mut any = false;
        while let Some(&(ready, piece)) = self.resting.front()
            && ready <= now
        {
            self.resting.pop_front();
            if let Some(block) = self.blocks[piece.block].as_mut() {
                block.free.give(piece.start, piece.len);
                self.free_bytes += piece.len;
                block.held = block.held.saturating_sub(piece.len);
                any |= block.free.whole(block.size);
            }
        }
        // (Without a piece given back too, once there is less room.)
        let most = limit.min(self.most);
        let previous = std::mem::replace(&mut self.spare, most);
        if sweep || any || most < previous {
            let mut spare = 0;
            for block in &mut self.blocks {
                if let Some(empty) = block.as_ref().filter(|b| b.free.whole(b.size)) {
                    spare += 1;
                    if spare > most {
                        self.free_bytes -= empty.size;
                        LET_GO[0].fetch_add(1, Ordering::Relaxed);
                        LET_GO[1].fetch_add(empty.size, Ordering::Relaxed);
                        *block = None;
                    }
                }
            }
        }
    }

    #[cfg(any(test, feature = "diagnostics"))]
    pub(crate) fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }

    pub(crate) fn empty_blocks(&self) -> usize {
        self.blocks.iter().flatten().filter(|block| block.free.whole(BLOCK)).count()
    }

    /// What the blocks hold now, for [`stats`].
    pub(crate) fn census(&self) -> Census {
        let mut c = Census::default();
        for block in self.blocks.iter().flatten() {
            c.blocks += 1;
            c.empty += u64::from(block.free.whole(block.size));
            let mut free = 0;
            for &len in block.free.0.values() {
                free += len;
                c.ranges += 1;
                c.largest = c.largest.max(len);
                if len >= 1 << 20 {
                    c.wide += len;
                }
            }
            c.free += free;
            // (Pieces that rest count as taken: they are not free yet.)
            c.full[((block.size - free) * 4 / block.size).min(3) as usize] += 1;
        }
        c.resting = self.resting.iter().map(|(_, piece)| piece.len).sum();
        c
    }

    /// The blocks by how full they are: under a quarter, a quarter to a
    /// half, a half to three quarters, and more.
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    pub(crate) fn fullness(&self) -> [u64; 4] {
        let mut n = [0u64; 4];
        for block in self.blocks.iter().flatten() {
            n[((block.held * 4 / block.size) as usize).min(3)] += 1;
        }
        n
    }
}
