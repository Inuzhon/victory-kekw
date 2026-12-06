//! Workers add streaming counters while a capture is active. The present
//! thread publishes one interval's work beside the frame marker. Occupancy
//! is kept while disconnected so it is available when the profiler attaches.

#[derive(Clone, Copy)]
#[repr(usize)]
pub enum Count {
    RamHits,
    DiskHits,
    FileDecodes,
    TtlExpiredBytes,
    BudgetEvictedBytes,
    PressureEvictedBytes,
    DiskWrittenBytes,
    DiskWriteDropped,
    DiskBadRecords,
    TextureHeld,
    TexturePlaceholder,
    TexturePublished,
    TextureEvicted,
    GeometryReadyBytes,
    GeometryCopiedBytes,
    GeometryReusedBytes,
    GeometryInvalidated,
}

#[derive(Clone, Copy)]
#[repr(usize)]
pub enum Peak {
    StorageQueueUs,
    DiskWriterBytes,
    TextureWaitFrames,
}

#[derive(Clone, Copy)]
#[repr(usize)]
pub enum Resident {
    RamBytes,
    DiskBytes,
}

#[cfg(feature = "tracy")]
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

#[cfg(feature = "tracy")]
static ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "tracy")]
static COUNTS: [AtomicU64; Count::GeometryInvalidated as usize + 1] = [const { AtomicU64::new(0) }; _];
#[cfg(feature = "tracy")]
static PEAKS: [AtomicU64; Peak::TextureWaitFrames as usize + 1] = [const { AtomicU64::new(0) }; _];
#[cfg(feature = "tracy")]
static RESIDENT: [AtomicU64; Resident::DiskBytes as usize + 1] = [const { AtomicU64::new(0) }; _];
#[cfg(feature = "tracy")]
static SLOT_NOTES: AtomicU32 = AtomicU32::new(0);

/// Whether frame sampling has observed a connected profiler.
#[inline]
pub fn active() -> bool {
    #[cfg(feature = "tracy")]
    { ACTIVE.load(Relaxed) }
    #[cfg(not(feature = "tracy"))]
    { false }
}

#[inline]
pub fn add(counter: Count, amount: u64) {
    #[cfg(feature = "tracy")]
    if amount != 0 && active() {
        COUNTS[counter as usize].fetch_add(amount, Relaxed);
    }
    #[cfg(not(feature = "tracy"))]
    let _ = (counter, amount);
}

#[inline]
pub fn peak(peak: Peak, amount: u64) {
    #[cfg(feature = "tracy")]
    if active() {
        PEAKS[peak as usize].fetch_max(amount, Relaxed);
    }
    #[cfg(not(feature = "tracy"))]
    let _ = (peak, amount);
}

#[inline]
pub fn resident(gauge: Resident, bytes: u64) {
    #[cfg(feature = "tracy")]
    RESIDENT[gauge as usize].store(bytes, Relaxed);
    #[cfg(not(feature = "tracy"))]
    let _ = (gauge, bytes);
}

/// Record a completed wait and name a few slow bindings in the frame.
#[inline]
pub fn texture_published(slot: u32, frames: u64) {
    add(Count::TexturePublished, 1);
    peak(Peak::TextureWaitFrames, frames);
    #[cfg(feature = "tracy")]
    if frames >= 3 && active()
        && SLOT_NOTES.fetch_update(Relaxed, Relaxed, |n| (n < 3).then_some(n + 1)).is_ok()
        && let Some(client) = super::connected_client()
    {
        client.message(&format!("Texture slot {slot} published after {frames} frames"), 0);
    }
    #[cfg(not(feature = "tracy"))]
    let _ = slot;
}

/// Shown at a successful Present. Zeroes are emitted when active work
/// stops, so peaks from one busy interval cannot bleed into a quiet one.
#[inline]
pub fn sample(draws: u64, uploads_ahead: usize) {
    #[cfg(feature = "tracy")]
    {
        use super::client_api::{PlotConfiguration, PlotLineStyle, PlotName, plot_name};

        static NONZERO: AtomicU64 = AtomicU64::new(0);
        static LAST_DRAWS: AtomicU64 = AtomicU64::new(0);
        const MIB: f64 = 1048576.0;
        let Some(client) = super::connected_client() else {
            if ACTIVE.swap(false, Relaxed) {
                for value in COUNTS.iter().chain(PEAKS.iter()) {
                    value.store(0, Relaxed);
                }
            }
            return;
        };
        let first = !ACTIVE.swap(true, Relaxed);
        let mut previous = NONZERO.load(Relaxed);
        let mut next = 0u64;
        let mut bit = 1u64;
        let mut publish = |plot: PlotName, value: u64, divisor: f64| {
            if first {
                client.plot_config(plot, PlotConfiguration::default().line_style(PlotLineStyle::Stepped).fill(false));
            }
            if first || value != 0 || previous & 1 != 0 {
                client.plot(plot, value as f64 / divisor);
            }
            if value != 0 { next |= bit; }
            previous >>= 1;
            bit <<= 1;
        };
        for (counter, plot, divisor) in [
            (Count::RamHits, plot_name!("DirectStorage / RAM hits per frame"), 1.0),
            (Count::DiskHits, plot_name!("DirectStorage / disk hits per frame"), 1.0),
            (Count::FileDecodes, plot_name!("DirectStorage / file decodes per frame"), 1.0),
            (Count::TtlExpiredBytes, plot_name!("DirectStorage / TTL expired (MiB/frame)"), MIB),
            (Count::BudgetEvictedBytes, plot_name!("DirectStorage / RAM budget evictions (MiB/frame)"), MIB),
            (Count::PressureEvictedBytes, plot_name!("DirectStorage / RAM pressure evictions (MiB/frame)"), MIB),
            (Count::DiskWrittenBytes, plot_name!("DirectStorage / cache writes (MiB/frame)"), MIB),
            (Count::DiskWriteDropped, plot_name!("DirectStorage / dropped cache writes per frame"), 1.0),
            (Count::DiskBadRecords, plot_name!("DirectStorage / invalid cache records per frame"), 1.0),
            (Count::TextureHeld, plot_name!("Textures / holds per frame"), 1.0),
            (Count::TexturePlaceholder, plot_name!("Textures / placeholder changes per frame"), 1.0),
            (Count::TexturePublished, plot_name!("Textures / delayed publications per frame"), 1.0),
            (Count::TextureEvicted, plot_name!("Textures / evicted slots per frame"), 1.0),
            (Count::GeometryReadyBytes, plot_name!("Geometry / ready (MiB/frame)"), MIB),
            (Count::GeometryCopiedBytes, plot_name!("Geometry / copied (MiB/frame)"), MIB),
            (Count::GeometryReusedBytes, plot_name!("Geometry / reused (MiB/frame)"), MIB),
            (Count::GeometryInvalidated, plot_name!("Geometry / invalidated ranges per frame"), 1.0),
        ] {
            publish(plot, COUNTS[counter as usize].swap(0, Relaxed), divisor);
        }
        for (peak, plot, divisor) in [
            (Peak::StorageQueueUs, plot_name!("DirectStorage / longest queue wait (ms)"), 1000.0),
            (Peak::DiskWriterBytes, plot_name!("DirectStorage / writer queue peak (MiB)"), MIB),
            (Peak::TextureWaitFrames, plot_name!("Textures / longest published wait (frames)"), 1.0),
        ] {
            publish(plot, PEAKS[peak as usize].swap(0, Relaxed), divisor);
        }
        NONZERO.store(next, Relaxed);
        SLOT_NOTES.store(0, Relaxed);
        client.plot(plot_name!("DirectStorage / RAM resident (MiB)"), RESIDENT[Resident::RamBytes as usize].load(Relaxed) as f64 / MIB);
        client.plot(plot_name!("DirectStorage / disk occupied (MiB)"), RESIDENT[Resident::DiskBytes as usize].load(Relaxed) as f64 / MIB);
        client.plot(plot_name!("Textures / uploads ahead in flight"), uploads_ahead as f64);
        let since = LAST_DRAWS.swap(draws, Relaxed);
        if !first {
            client.plot(plot_name!("Scene draws per frame"), draws.saturating_sub(since) as f64);
        }
    }
    #[cfg(not(feature = "tracy"))]
    let _ = (draws, uploads_ahead);
}
