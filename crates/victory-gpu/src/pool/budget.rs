use super::*;

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// [`SPARE_KEPT`] below 85 % ([`crate::host::keep_freed`]), else [`SPARE`].
/// `VICTORY_POOL_SPARES` limits the empty blocks retained by each pool.
/// Asked once a second.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    static SPARE_LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let spare_limit = *SPARE_LIMIT.get_or_init(|| {
        std::env::var("VICTORY_POOL_SPARES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(SPARE_KEPT)
    });
    let pressure = crate::residency::pressured();
    let host_low = crate::residency::host_room_low();
    let limit = if host_low { SPARE } else { spares(memory, crate::host::keep_freed() && !pressure) };
    let texture_limit = texture_spares(memory, limit, spare_scale().then(ahead)).min(spare_limit);
    SPARES.store(texture_limit, Ordering::Relaxed);
    let critical = crate::residency::critical_commit();
    let (staging_limit, buffers_limit) = host_spares(limit, pressure, host_low, critical);
    let staging_limit = staging_limit.min(spare_limit);
    let buffers_limit = buffers_limit.min(spare_limit);
    STAGING_SPARES.store(staging_limit, Ordering::Relaxed);
    BUFFER_SPARES.store(buffers_limit, Ordering::Relaxed);
    let tick = now();
    // A full pool can become idle while another subsystem needs the VRAM.
    // A busy allocator observes the new limit on its next allocation or tick.
    for textures in [&TEXTURES, &SMALL] {
        if let Ok(mut pool) = textures.try_lock() {
            pool.reclaim(tick, texture_limit, true);
        }
    }
    if let Ok(mut pool) = STAGING.try_lock() {

        pool.reclaim(tick, staging_limit, true);
    }
    for buffers in [&UPLOADS, &SHARED] {
        if let Ok(mut pool) = buffers.try_lock() {
            pool.reclaim(tick, buffers_limit, true);
        }
    }
    if stats_on() {
        static ASKED: AtomicU64 = AtomicU64::new(0);
        if ASKED.fetch_add(1, Ordering::Relaxed).is_multiple_of(5) {
            stats();
        }
    }
}

/// Caps empty texture blocks by the DXGI budget only with VICTORY_SPARE_SCALE=1.
pub(crate) fn spare_scale() -> bool {
    static SCALE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SCALE.get_or_init(|| std::env::var_os("VICTORY_SPARE_SCALE").is_some_and(|v| v == "1"))
}

pub(crate) fn texture_spares(memory: Option<[u64; 4]>, limit: usize, ripe_ahead: Option<usize>) -> usize {
    match (memory, ripe_ahead) {
        (Some([budget, ..]), Some(ripe_ahead)) => {
            // Ripe::now and Pool::rested share SPARES. Keep the ripe target and the
            // staging ceiling; the upload and shared buffer ceilings are lower still.
            let scaled = (budget / 32 / BLOCK)
                .max(ripe_ahead as u64)
                .max(STAGING_KEPT as u64)
                .min(SPARE_KEPT as u64);
            limit.min(scaled as usize)
        }
        _ => limit,
    }
}

/// The independent idle-block budgets for CPU-visible storage. No live
/// allocations or pieces still within REST are affected.
pub(crate) fn host_spares(texture_limit: usize, pressure: bool, host_low: bool, critical: bool) -> (usize, usize) {
    if critical {
        (0, 0)
    } else if pressure || host_low {
        (1, 1)
    } else {
        (texture_limit.min(STAGING_KEPT), BUFFERS_KEPT)
    }
}

pub(crate) fn spares(memory: Option<[u64; 4]>, keep: bool) -> usize {
    match memory {
        Some([budget, used, ..]) if keep && u128::from(used) * 100 < u128::from(budget) * 85 => spare_kept(),
        _ => SPARE,
    }
}

/// Empty blocks let go to Windows, and their bytes, since the start (both
/// pools: a texture block and a staging block are the PC's memory alike).
pub(crate) static LET_GO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn let_go() -> [u64; 2] {
    [LET_GO[0].load(Ordering::Relaxed), LET_GO[1].load(Ordering::Relaxed)]
}

/// [`SPARE_KEPT`], or `VICTORY_SPARE_BLOCKS` (from [`SPARE`] to it): the
/// empty blocks of textures kept while the card has room. They are the
/// card's memory, which the system counts against the PC's commit: 64 of
/// them are 4 GiB.
pub(crate) fn spare_kept() -> usize {
    static KEPT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *KEPT.get_or_init(|| {
        std::env::var("VICTORY_SPARE_BLOCKS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map_or(SPARE_KEPT, |n| n.clamp(SPARE, SPARE_KEPT))
    })
}

/// How many empty blocks of textures are kept now, for the log.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn spares_now() -> usize {
    SPARES.load(Ordering::Relaxed)
}

/// Milliseconds until a piece given back is used again. (It was three
/// frames, a tenth of a second while the title shows a loading screen at 30
/// a second, with up to 18 submissions in the air.)
pub(crate) const REST: u64 = 2500;

pub(crate) fn now() -> u64 {
    crate::host::now_ms()
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_POOL").is_none_or(|v| v != "0"))
}

pub(crate) const DEFAULT_RIPE_BLOCKS: usize = 12;

/// Whether textures' uploads take their memory from the staging pool
/// (`VICTORY_STAGING_POOL`; default on, even with `VICTORY_TEXTURE_POOL=0`;
/// `0`: as the texture pool is). With the texture pool off it was off too, and
/// every upload made a committed upload buffer of its own in system memory and
/// waited for it to be resident: on a 16 GB PC 157,000-175,000 residency waits
/// (52 s) against 31,000 (25 s) in the same room, 34.6 s of making staging
/// buffers against 0.3 s, and 18,000-21,000 hard faults a second against 2,600
/// (runs t1, t2, t4, 2026-11-29). The staging pool's pieces are only buffers;
/// the aliasing of textures cut from blocks stays with [`on`].
pub(crate) fn staging_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_STAGING_POOL").as_deref() {
        Ok("0") => on(),
        _ => true,
    })
}

/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken (`VICTORY_RIPE_BLOCKS`, 12;
/// 0: none, and new blocks are used at once, as before).
///
/// A page fault of lists already on the card, in a texture made the same
/// tenth of a second as the first piece of a block made for it, lost the
/// device in runs n08 and n11 (2026-11-25): the title gives a slot that
/// those lists read by index a new texture. Why the card does not have the
/// new block's addresses yet is not known (n11 waited for `MakeResident`;
/// `indirect::tests::new_blocks_under_readers` never loses it). A block that
/// every submission begun before its making has left behind ([`Ripe`]) has
/// no such lists: pieces are cut from those first.
pub(crate) fn ahead() -> usize {
    static AHEAD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *AHEAD.get_or_init(|| {
        std::env::var("VICTORY_RIPE_BLOCKS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_RIPE_BLOCKS)
    })
}
