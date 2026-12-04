//! Sparse backing for one-sided windows. Adapted from the GPL-3.0 foxhound
//! commits `ee2cc1f1` and `5853406c` by readmet3xt-lab. A window keeps one GPU
//! address, but takes physical memory only for the pages its commands use.

use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::residency::{self, Fallback};
use crate::tilepool::{self, Kind, Tile};

pub(super) const TILE: usize = tilepool::TILE as usize;
const _: () = assert!(TILE == super::PAGE && TILE == super::PIECE);
static ZERO: [u8; TILE] = [0; TILE];

// Number of live windows, their virtual bytes, and bytes of physical tiles.
static LIVE: [[AtomicU64; 3]; 2] = [const { [const { AtomicU64::new(0) }; 3] }; 2];

/// A window's choice of backing survives for the process. A diagnostic A/B
/// phase must not change the path while descriptors still name its buffers.
pub(crate) fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| crate::asked_for!("VICTORY_WINDOWS_TILED"))
}

pub(super) struct Tiled {
    kind: Kind,
    fallback: Option<Fallback>,
    tiles: Mutex<Vec<Option<Tile>>>,
    // Published after the map request and the lease have been installed.
    // These pointers remain valid as long as a caller holds the window.
    cpu: Vec<AtomicPtr<u8>>,
}

impl Tiled {
    pub(super) fn new(kind: Kind, len: u64, fallback: Option<Fallback>) -> Self {
        let pages = len as usize / TILE;
        let counts = &LIVE[usize::from(kind == Kind::Mapped)];
        counts[0].fetch_add(1, Ordering::Relaxed);
        counts[1].fetch_add(len, Ordering::Relaxed);
        Self {
            kind,
            fallback,
            tiles: Mutex::new((0..pages).map(|_| None).collect()),
            cpu: (0..pages).map(|_| AtomicPtr::new(std::ptr::null_mut())).collect(),
        }
    }

    pub(super) fn cpu_at(&self, offset: usize) -> Option<*mut u8> {
        let data = self.cpu.get(offset / TILE)?.load(Ordering::Acquire);
        (!data.is_null()).then(|| data.wrapping_add(offset % TILE))
    }

    /// Valid up to this page's end. An unbacked page reads zeros on both sides.
    pub(super) fn held_at(&self, offset: usize) -> *const u8 {
        self.cpu_at(offset).map_or_else(|| ZERO.as_ptr().wrapping_add(offset % TILE), |data| data.cast_const())
    }

    /// The caller holds the window and writes only bytes owned by this work.
    pub(super) fn ensure_at(&self, resource: &ID3D12Resource, offset: usize) -> *mut u8 {
        if let Some(data) = self.cpu_at(offset) {
            return data;
        }
        let page = offset / TILE;
        let mut tiles = self.tiles.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = tiles.get_mut(page) else {
            crate::host::fail(format_args!("tile outside its reserved window: page {page}"));
        };
        if let Some(tile) = slot {
            return tile.cpu().wrapping_add(offset % TILE);
        }
        let Some(tile) = tilepool::take(self.kind) else {
            // Recorded descriptors contain this GPU address. Replacing it
            // after recording cannot recover a missing page safely.
            crate::host::fail(format_args!("backing a page of a tiled window failed: page {page}"));
        };
        tilepool::queue_map(resource, page as u32, &tile);
        let data = tile.cpu();
        *slot = Some(tile);
        self.cpu[page].store(data, Ordering::Release);
        LIVE[usize::from(self.kind == Kind::Mapped)][2].fetch_add(TILE as u64, Ordering::Relaxed);
        if let Some(why) = self.fallback {
            residency::fallback_add(TILE as u64, why, true);
        }
        data.wrapping_add(offset % TILE)
    }

    pub(super) fn retire(self, resource: &ID3D12Resource) {
        let tiles = self.tiles.into_inner().unwrap_or_else(|e| e.into_inner());
        let occupied = (tiles.iter().filter(|t| t.is_some()).count() * TILE) as u64;
        let counts = &LIVE[usize::from(self.kind == Kind::Mapped)];
        counts[0].fetch_sub(1, Ordering::Relaxed);
        counts[1].fetch_sub((tiles.len() * TILE) as u64, Ordering::Relaxed);
        counts[2].fetch_sub(occupied, Ordering::Relaxed);
        if let Some(why) = self.fallback {
            residency::fallback_freed(occupied, occupied / TILE as u64, why, true);
        }
        tilepool::unmap_window(resource, tiles);
    }
}

/// The admission budget still accounts for the full mapped window. Actual
/// use counts only its tiles, for the card's memory and placement reports.
pub(super) fn mapped_unbacked_bytes() -> u64 {
    LIVE[1][1].load(Ordering::Relaxed).saturating_sub(LIVE[1][2].load(Ordering::Relaxed))
}

pub(crate) fn log_memory() {
    if enabled() {
        let [plain, mapped] = LIVE.each_ref().map(|kind| kind.each_ref().map(|n| n.load(Ordering::Relaxed)));
        tracing::info!(
            plain_windows = plain[0], plain_virtual_bytes = plain[1], plain_tile_bytes = plain[2],
            mapped_windows = mapped[0], mapped_virtual_bytes = mapped[1], mapped_tile_bytes = mapped[2],
            "tiled windows: {}", tilepool::line(),
        );
    }
}
