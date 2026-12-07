use super::*;

/// Whether a piece is cut from the fullest block that has room for it
/// (`VICTORY_POOL_FULLEST=0`: from the first one, as before). Cut from the
/// first one, new textures filled the holes old ones left in every block, so
/// that a block was seldom empty and let go: in run f-s1 the texture blocks
/// held 9.3 GB with 0.6 to 1.9 GB of them free. Cut from the fullest, the
/// sparse ones empty as their textures go and are let go
/// ([`Pool::reclaim`]).
pub(crate) fn fullest_first() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_FULLEST").is_none_or(|v| v != "0"))
}

/// A pool's blocks at one moment: how many there are and how many of them
/// are empty; the bytes free in them now, in how many ranges, the largest of
/// those, and the bytes in ranges of 1 MiB and more; the bytes of pieces
/// given back that rest; and the blocks by how full they are, in quarters.
#[derive(Default)]
pub(crate) struct Census {
    pub(crate) blocks: u64,
    pub(crate) empty: u64,
    pub(crate) free: u64,
    pub(crate) ranges: u64,
    pub(crate) largest: u64,
    pub(crate) wide: u64,
    pub(crate) resting: u64,
    pub(crate) full: [u64; 4],
}

/// A mapped upload buffer's memory.
#[derive(Clone)]
pub(crate) struct Upload(pub(crate) ID3D12Resource, pub(crate) *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

pub(crate) static TEXTURES: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(SPARE_KEPT));
/// Blocks of their own for the textures placed at multiples of 4 KiB
/// ([`small_placement`], [`small_apart`]).
pub(crate) static SMALL: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(SPARE_KEPT));

/// Whether the textures placed at multiples of 4 KiB are cut from blocks of
/// their own, never beside a texture of 64 KiB multiples
/// (`VICTORY_POOL_SMALL_APART=0`: from the same blocks, as before).
///
/// Run f-ps1 (`VICTORY_POOL_SMALL=1`, the same blocks): the house's walls
/// black from their first frame, every time, and no line in the log. A probe
/// on the card (RTX 4070 Ti SUPER) placed ten kinds of the title's small
/// textures side by side at 4 KiB, eight of a kind and one of each, and all
/// kept their own bytes: the card lays them out where they were placed. What is left is a small texture in the same 64 KiB of a
/// block as a texture of 64 KiB multiples (the card maps a block's memory
/// in pages of one size or the other); apart, none is.
pub(crate) fn small_apart() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_SMALL_APART").is_none_or(|v| v != "0"))
}

/// The pool a texture of `alignment` is cut from, and whether it is the
/// one of small textures.
pub(crate) fn pool_for(alignment: u64, apart: bool) -> (&'static Mutex<Pool<ID3D12Heap>>, bool) {
    let small = apart && alignment < 64 << 10;
    (if small { &SMALL } else { &TEXTURES }, small)
}
pub(crate) static STAGING: Mutex<Pool<Upload>> = Mutex::new(Pool::with_budget(STAGING_KEPT, &STAGING_SPARES));
pub(crate) static UPLOADS: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::with_budget(BUFFERS_KEPT, &BUFFER_SPARES));
pub(crate) static SHARED: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::with_budget(BUFFERS_KEPT, &BUFFER_SPARES));

pub(crate) fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A growth callback can defer before making a driver allocation. Only
/// an allocation actually tried and refused starts the growth backoff.
pub(crate) enum BlockGrowth<B> {
    Deferred,
    Attempted(Option<(B, u64)>),
}

/// [`Pool::take_ripe`] of a pool behind a lock, with blocks made while the
/// lock is let go. Making one is a 64 MiB heap or upload buffer, made
/// resident and waited for until it is mapped (`crate::host::resident`,
/// `crate::host::mapped`): a tenth of a millisecond to some, but over a
/// second near the card's budget (`MakeResident` waits for the system to
/// evict first). Under the lock every thread that took a texture, or gave
/// one back, waited for that.
///
/// `ripe` is asked again once a block is made: a block is ripe once the
/// submissions begun before it was made have finished, so its mark is
/// taken after the making (a mark taken before would be too low).
///
/// Two threads that both find no room may each make a block; the second
/// is a block made ahead, or a spare that [`Pool::reclaim`] lets go.
pub(crate) fn take_from<B: Clone + 'static>(
    pool: &'static Mutex<Pool<B>>,
    len: u64,
    align: u64,
    ripe: impl Fn() -> Ripe,
    mut make: impl FnMut() -> Option<B>,
) -> Option<(Piece, B, bool)> {
    take_from_with_growth(pool, len, align, ripe, || BlockGrowth::Attempted(make().map(|memory| (memory, BLOCK))))
}

pub(crate) fn take_from_with_growth<B: Clone + 'static>(
    pool: &'static Mutex<Pool<B>>,
    len: u64,
    align: u64,
    ripe: impl Fn() -> Ripe,
    mut make: impl FnMut() -> BlockGrowth<B>,
) -> Option<(Piece, B, bool)> {
    let first = ripe();
    let mut p = lock(pool);
    let (i, start) = match p.cut(len, align, now(), first)? {
        Some(found) => found,
        None => {
            if !p.may_grow(now()) {
                return None;
            }
            drop(p);
            let made = make();
            let mark = ripe().started;
            p = lock(pool);
            let (memory, size) = match made {
                BlockGrowth::Deferred => return None,
                BlockGrowth::Attempted(Some(memory)) => memory,
                BlockGrowth::Attempted(None) => {
                    p.failed_growth(now());
                    return None;
                }
            };
            p.add_and_cut(memory, size, mark, len, align)?
        }
    };
    let ahead = p.short_ahead(now(), first);
    if ahead {
        p.making_ahead += 1;
    }
    let taken = p.taken(i, start, len, first);
    drop(p);
    if ahead {
        /// Counts the block as made (or not) even if `make` unwinds.
        struct Making<B: Clone + 'static>(&'static Mutex<Pool<B>>);
        impl<B: Clone + 'static> Drop for Making<B> {
            fn drop(&mut self) {
                let mut p = lock(self.0);
                p.making_ahead = p.making_ahead.saturating_sub(1);
            }
        }
        let making = Making(pool);
        let made = make();
        let mark = ripe().started;
        let mut p = lock(pool);
        // Counted off under the same lock the block is added under.
        std::mem::forget(making);
        p.making_ahead = p.making_ahead.saturating_sub(1);
        match made {
            BlockGrowth::Deferred => {}
            BlockGrowth::Attempted(Some((memory, size))) => {
                p.add(memory, size, mark);
            }
            BlockGrowth::Attempted(None) => p.failed_growth(now()),
        }
    }
    taken
}

/// Bytes of the pieces textures hold now.
pub(crate) static HELD: AtomicU64 = AtomicU64::new(0);
