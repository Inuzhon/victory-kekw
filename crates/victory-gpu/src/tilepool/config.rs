use super::*;

/// unload, against big heaps that stay); our implementation. Read once.
pub(crate) fn heap_tiles() -> u32 {
    static TILES: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *TILES.get_or_init(|| {
        let mb = std::env::var("VICTORY_TILE_HEAP_MB").ok().and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(64).clamp(4, 64) / 4 * 4;
        if mb != 64 {
            tracing::info!(mb, "tiles of windows: heaps of {mb} MiB (VICTORY_TILE_HEAP_MB)");
        }
        mb * (1 << 20) / TILE as u32
    })
}

/// The bytes of one heap of a pool ([`heap_tiles`]).
pub(crate) fn heap_bytes() -> u64 {
    u64::from(heap_tiles()) * TILE
}

/// A new heap's free bits: its [`heap_tiles`] tiles, whole words.
pub(crate) fn free_bits() -> [u64; WORDS] {
    let mut free = [0; WORDS];
    free[..heap_tiles() as usize / 64].fill(u64::MAX);
    free
}

/// Which memory a tile is of.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    /// System memory the CPU maps write-back.
    Plain,
    /// The card's memory the CPU maps (`D3D12_HEAP_TYPE_GPU_UPLOAD`).
    Mapped,
}

impl Kind {
    pub(crate) const ALL: [Kind; 2] = [Kind::Plain, Kind::Mapped];

pub(crate) fn index(self) -> usize {
        match self {
            Kind::Plain => 0,
            Kind::Mapped => 1,
        }
    }

pub(crate) fn name(self) -> &'static str {
        match self {
            Kind::Plain => "plain",
            Kind::Mapped => "mapped",
        }
    }

    /// The heap properties of this kind's heaps.
pub(crate) fn properties(self) -> D3D12_HEAP_PROPERTIES {
        match self {
            Kind::Plain => D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            },
            Kind::Mapped => D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
                ..Default::default()
            },
        }
    }
}

/// What the host card offers: its tiled resources tier, and whether it has
/// card memory the CPU maps (`Host::mapped_card_memory`).
#[derive(Clone, Copy)]
pub(crate) struct Support {
    pub(crate) tier: i32,
    pub(crate) upload: bool,
}

/// [`Support`], asked once; `None` without a host card.
pub(crate) fn support() -> Option<Support> {
    static SUPPORT: OnceLock<Option<Support>> = OnceLock::new();
    *SUPPORT.get_or_init(|| {
        let host = host()?;
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
        // SAFETY: a plain query into a struct of its own size.
        let asked = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS,
                (&raw mut options).cast(),
                size_of_val(&options) as u32,
            )
        };
        let tier = if asked.is_ok() { options.TiledResourcesTier.0 } else { 0 };
        Some(Support {
            tier,
            upload: host.mapped_card_memory(),
        })
    })
}

/// Whether tiles of `kind` can be had and used, decided once from the host
/// card: tiled resources tier 2 or more for both kinds (a page without a
/// tile reads zeros), and card memory the CPU maps for [`Kind::Mapped`]
/// (`D3D12_FEATURE_D3D12_OPTIONS16.GPUUploadHeapSupported`).
pub(crate) fn usable(kind: Kind) -> bool {
    support().is_some_and(|s| s.tier >= D3D12_TILED_RESOURCES_TIER_2.0 && (kind == Kind::Plain || s.upload))
}

/// Per kind, since the start or now: tiles mapped (calls of [`map`] with
/// a tile of the kind), tiles taken, tiles given back (free again), heaps
/// now, heaps made, heaps released.
pub(crate) static KIND_STATS: [[AtomicU64; 6]; 2] = [const { [const { AtomicU64::new(0) }; 6] }; 2];

/// Since the start: calls of `UpdateTileMappings`, their microseconds, the
/// longest of them, those of them that unmapped a page, tiles that could
/// not be had (no heap could be made), and the pages the calls named.
pub(crate) static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// One heap of a pool.
pub(crate) struct Heap {
    pub(crate) heap: ID3D12Heap,
    /// The placed buffer over the whole heap, mapped once; kept so that its
    /// mapping lives as long as the heap.
    pub(crate) buffer: ID3D12Resource,
    /// The start of that mapping.
    pub(crate) cpu: *mut u8,
    /// A bit a tile: set while the tile is free.
    pub(crate) free: [u64; WORDS],
    /// A bit a tile: set once the tile has been taken (it is no longer the
    /// zeros a new heap holds).
    pub(crate) used: [u64; WORDS],
    /// Tiles taken and not back yet.
    pub(crate) taken: u32,
}

// SAFETY: a heap and a buffer of the device (free-threaded objects) and the
// address of the buffer's mapping, which lives as long as the buffer; the
// bitmaps are plain numbers behind the pool's lock.
unsafe impl Send for Heap {}

impl Heap {
    /// The first free tile, if any.
pub(crate) fn first_free(&self) -> Option<u32> {
        let word = self.free.iter().position(|&w| w != 0)?;
        Some(word as u32 * 64 + self.free[word].trailing_zeros())
    }
}

/// The heaps of one kind by place; a place is empty after its heap was
/// released (a tile names its heap by place).
pub(crate) struct Pool {
    pub(crate) heaps: Vec<Option<Heap>>,
}

/// One pool per kind, by [`Kind::index`].
pub(crate) static POOLS: [Mutex<Pool>; 2] = [const { Mutex::new(Pool { heaps: Vec::new() }) }; 2];

pub(crate) fn pool(kind: Kind) -> std::sync::MutexGuard<'static, Pool> {
    POOLS[kind.index()].lock().unwrap_or_else(|e| e.into_inner())
}

/// One tile taken from a pool: its heap, its place in the pool, its place
/// in the heap, and its 64 KiB through the mapping of the heap's buffer.
/// Goes back with [`give_back`]; a tile only dropped keeps its heap from
/// being released.
pub(crate) struct Tile {
    pub(crate) kind: Kind,
    pub(crate) heap: ID3D12Heap,
    pub(crate) heap_index: usize,
    pub(crate) tile_index: u32,
    pub(crate) cpu: *mut u8,
    /// Handed to [`give_back`] (see the `Drop`).
    pub(crate) returned: bool,
}

// SAFETY: a heap of the device (a free-threaded object) and the address of
// 64 KiB of a mapping that lives while the heap is in the pool, which it is
// while this tile is out; who writes through it is the owner's business.
unsafe impl Send for Tile {}
// SAFETY: as above; the tile itself is never changed through `&Tile`.
unsafe impl Sync for Tile {}

/// A tile dropped without [`give_back`] is a leak (its heap is never
/// released): said once, and a debug build stops.
impl Drop for Tile {
fn drop(&mut self) {
        if !self.returned {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!("a tile of a window was dropped without being given back: its heap is kept for the run"));
            debug_assert!(self.returned, "a tile dropped without give_back");
        }
    }
}

impl Tile {
    /// The tile's 64 KiB, through the mapping of its heap's buffer.
    pub(crate) fn cpu(&self) -> *mut u8 {
        self.cpu
    }
}
