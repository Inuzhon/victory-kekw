use super::*;

/// The host copy of title texture `this` if it is made, without making it
/// (for diagnostics, which must not count as a use).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn host_made<'a>(
    this: This,
) -> Option<&'a windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    if this.is_null() {
        return None;
    }
    let (host, _) = hosted(this, false)?;
    // SAFETY: as in `host_resource`.
    Some(unsafe { &*std::ptr::from_ref(&host.texture) })
}

/// Unconditional host-texture floor for a given local VRAM budget (`None` when
/// the adapter does not report one): up to 2 GiB, capped at a quarter of the
/// reported budget so 4–6 GiB cards do not bypass the budget check early.
#[cfg(any(windows, test))]
pub(crate) fn texture_floor_bytes(vram_budget: Option<u64>) -> u64 {
    const MAX_FLOOR: u64 = 2 << 30;
    match vram_budget {
        Some(budget) => MAX_FLOOR.min(budget / 4),
        None => MAX_FLOOR,
    }
}

/// The byte limit on host copies of title textures, if
/// `VICTORY_TEXTURE_BUDGET_MB` is set.
#[cfg(windows)]
pub(crate) fn texture_budget_limit() -> Option<u64> {
    static LIMIT: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        let mb = std::env::var("VICTORY_TEXTURE_BUDGET_MB").ok()?;
        mb.trim().parse::<u64>().ok().map(|mb| mb << 20)
    })
}

/// Byte size of title texture object `this`'s console layout, for upload
/// headroom accounting when a `View::Shader` has no host copy yet.
#[cfg(windows)]
pub(crate) fn object_texture_bytes(this: This) -> Option<u64> {
    if this.is_null() {
        return None;
    }
    footprint(&resource(this).desc).map(|f| f.size)
}

/// Whether more host copies of textures the title fills may be made for
/// shaders that pick textures by index (`draw.rs` `heap_textures`): always
/// up to [`texture_floor_bytes`] bytes of them, beyond that while the card's
/// memory in use by this process is under nine tenths of the budget the system
/// gives it ([`room_percent`] says another share; `VICTORY_TEXTURE_BUDGET_MB`
/// sets a limit on those copies' bytes instead). The default reserve is 3 GiB,
/// or 2.5 GiB when the DXGI budget is at most 8 GiB. Past the budget the system
/// moves the card's memory into the PC's,
/// which ended runs 20 and 24.
#[cfg(windows)]
pub(crate) fn room(memory: Option<[u64; 4]>) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    const WITHOUT_BUDGET: u64 = 4 << 30;
    let limit = texture_budget_limit();
    // (With the tiles of the copies made level by level, whose own bytes
    // count as none: `crate::tiles`.)
    let filled = KINDS[1].load(Relaxed) + crate::tiles::given_total();
    if let Some(limit) = limit {
        return filled < limit;
    }
    let floor = texture_floor_bytes(memory.map(|[budget, ..]| budget));
    if filled < floor {
        return true;
    }
    match memory {
        // What is kept for card copies of title buffers not made yet
        // (`crate::shadow::card_room_kept`) and for the render targets a
        // world makes in its first frame ([`targets_room_kept`]) counts as
        // used.
        Some([budget, used, ..]) => {
            // Keep a bounded part of the line for slots that have never had a
            // host texture: those draw black while the normal queue fills the
            // line. The 72% setting is unchanged; this only reserves headroom
            // inside it.
            let line = room_line(budget).saturating_sub(face_headroom_bytes());
            let credited = queue_use(memory, used) < line;
            // The card's memory in use as the system counts it, with what
            // lies free in texture blocks (`VICTORY_ROOM_REAL`, on by default;
            // `=0` as before). Ported from readmet3xt-lab/foxhound commit
            // 4349ab56 (GPL-3.0-or-later). The room above takes that free space
            // for room, which it is only for a texture that fits a hole: when
            // fragmented holes let `used - free_in_blocks` stay below `line`
            // even though process usage is within 256 MiB of `budget` (or over
            // it), new heap allocations push card memory into system RAM and
            // risk TDRs.
            if real_budget_blocks(credited, budget, used) {
                let n = ROOM_REAL[0].fetch_add(1, Relaxed) + 1;
                let on = crate::toggled!("VICTORY_ROOM_REAL");
                if n == 1 || n.is_multiple_of(20_000) {
                    tracing::info!(
                        times = n,
                        in_use_mb = used >> 20,
                        budget_mb = budget >> 20,
                        free_in_blocks_mb = crate::pool::texture_room() >> 20,
                        refused = on,
                        "room for textures by what lies free in texture blocks alone: the card's memory in use is at its budget (VICTORY_ROOM_REAL, on unless =0, says no room then)"
                    );
                }
                return room_allowed(credited, budget, used, on);
            }
            credited
        }
        None => filled < WITHOUT_BUDGET,
    }
}

/// The card's memory in use as the texture queue counts it ([`room`]) and
/// slot eviction with it ([`slot_evict`]): `used` as the system says, less
/// what lies free in texture blocks, plus what is kept for card copies of
/// title buffers not made yet and for render targets.
#[cfg(windows)]
pub(crate) fn queue_use(memory: Option<[u64; 4]>, used: u64) -> u64 {
    counted_use(used, crate::pool::texture_room(), crate::shadow::card_room_kept() + targets_room_kept(memory))
}

/// [`queue_use`] from its parts.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn counted_use(used: u64, free_in_blocks: u64, kept: u64) -> u64 {
    used.saturating_sub(free_in_blocks) + kept
}

/// Whether `credited` found room only by subtracting fragmented free space in
/// texture blocks while process VRAM usage is within [`REAL_MARGIN`] of
/// `budget` (inclusive) or over it.
///
/// Ported from `readmet3xt-lab/foxhound` commit `4349ab56` (GPL-3.0-or-later).
#[cfg(any(windows, test))]
pub(crate) fn real_budget_blocks(credited: bool, budget: u64, used: u64) -> bool {
    credited && used >= budget.saturating_sub(REAL_MARGIN)
}

/// Applies the `VICTORY_ROOM_REAL` guard decision when `guard_on` is enabled.
#[cfg(any(windows, test))]
pub(crate) fn room_allowed(credited: bool, budget: u64, used: u64, guard_on: bool) -> bool {
    credited && !(guard_on && real_budget_blocks(credited, budget, used))
}

/// `VICTORY_TEXTURE_FIRST_UPLOAD_MB` (default 128, 0..=512), the bounded
/// allowance over the normal 72% line for slots that draw black until they
/// have a host texture. 0 keeps the old strict line.
#[cfg(windows)]
/// The bytes of the card's budget first uploads leave free
/// (`VICTORY_TEXTURE_KEEP_FREE_MB`, default 512; 0: no such reserve, as
/// before). A run that ran to its budget had the driver refuse a command
/// list and end the run (2026-11-30, 8 GiB card); 512 MB was the free space
/// a run that did not end there had. More free space makes the idle sweep
/// take copies the scene is using.
#[cfg(windows)]
pub(crate) fn keep_free_bytes() -> u64 {
    static KEEP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *KEEP.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_KEEP_FREE_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(512 << 20, |mb| mb.min(8192) << 20)
    })
}

/// The bytes of host texture copies the dynamic reserve leaves room for:
/// the card's budget less \`VICTORY_TEXTURE_KEEP_FREE_MB\` and the bytes the
/// title holds on the card that are not host copies (render targets,
/// buffers, scratch). \`None\` with the reserve off or no card query.
#[cfg(windows)]
pub(crate) fn dynamic_texture_cap(memory: Option<[u64; 4]>) -> Option<u64> {
    let keep = keep_free_bytes();
    if keep == 0 {
        return None;
    }
    let [budget, used, ..] = memory?;
    let total = HOST_TEXTURES[1].load(std::sync::atomic::Ordering::Relaxed);
    let others = used.saturating_sub(total);
    Some(budget.saturating_sub(keep).saturating_sub(others))
}

pub(crate) fn first_upload_allowance_mb() -> u64 {
    static ALLOWANCE_MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *ALLOWANCE_MB.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_FIRST_UPLOAD_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(128)
            .clamp(0, 512)
    })
}
