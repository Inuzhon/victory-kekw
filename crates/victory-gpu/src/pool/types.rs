use super::*;

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
pub(crate) struct Ripe {
    pub(crate) started: u64,
    pub(crate) finished: u64,
    pub(crate) ahead: usize,
}

impl Ripe {
    pub(crate) const ALL: Ripe = Ripe { started: 0, finished: 0, ahead: 0 };

    pub(crate) fn now() -> Ripe {
        let (started, finished) = crate::host::submissions();
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe { started, finished, ahead: ahead().min(SPARES.load(Ordering::Relaxed)) }
    }

    pub(crate) fn is<B>(self, block: &Block<B>) -> bool {
        self.ahead == 0 || block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
pub(crate) static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// The free ranges of a block: start and length, never two that touch.
pub(crate) struct Ranges(pub(crate) BTreeMap<u64, u64>);

impl Ranges {
    pub(crate) fn new(size: u64) -> Ranges {
        Ranges(BTreeMap::from([(0, size)]))
    }

    /// The lowest place for `len` bytes at a multiple of `align`.
    pub(crate) fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let (start, size, at) = self.0.iter().find_map(|(&start, &size)| {
            let at = start.next_multiple_of(align);
            (at + len <= start + size).then_some((start, size, at))
        })?;
        self.0.remove(&start);
        if at > start {
            self.0.insert(start, at - start);
        }
        if at + len < start + size {
            self.0.insert(at + len, start + size - at - len);
        }
        Some(at)
    }

    pub(crate) fn give(&mut self, mut start: u64, mut len: u64) {
        if let Some((&before, &size)) = self.0.range(..start).next_back()
            && before + size == start
        {
            self.0.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.0.remove(&(start + len)) {
            len += size;
        }
        self.0.insert(start, len);
    }

    pub(crate) fn whole(&self, size: u64) -> bool {
        self.0.get(&0) == Some(&size)
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    pub(crate) block: usize,
    pub(crate) start: u64,
    pub(crate) len: u64,
}

pub(crate) struct Block<B> {
    pub(crate) memory: B,
    pub(crate) free: Ranges,
    pub(crate) size: u64,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    pub(crate) used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    pub(crate) made: u64,
    /// When that was (ms).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    pub(crate) since: u64,
    /// Bytes of its pieces taken and not free again (resting ones count).
    pub(crate) held: u64,
}

pub(crate) struct Pool<B> {
    /// `None`: a block let go, its place to be used again.
    pub(crate) blocks: Vec<Option<Block<B>>>,
    /// Bytes in the free ranges of retained blocks.
    pub(crate) free_bytes: u64,
    /// Pieces given back, and when each may be used again.
    pub(crate) resting: VecDeque<(u64, Piece)>,
    /// The empty blocks it was last told to keep, and the most it keeps.
    pub(crate) spare: usize,
    pub(crate) most: usize,
    pub(crate) budget: &'static AtomicUsize,
    pub(crate) retry_growth_at: u64,
    /// Blocks being made ahead by a thread outside the lock ([`take_from`]),
    /// counted as empty ones so that no two threads make the same one.
    pub(crate) making_ahead: usize,
}
