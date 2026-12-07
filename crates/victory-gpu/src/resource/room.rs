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

/// A small, hard-capped allowance over the normal texture room line, spent
/// only on a slot that has never had a host texture: that slot draws black
/// while it waits ([`draw.rs`](crate::draw)'s face-texture note). It never
/// crosses 80% of the card's budget. Render-target and buffer-copy reserves
/// still have to fit in the remaining budget, so a burst that would exhaust
/// the card as a whole shuts it off.
/// `VICTORY_TEXTURE_FIRST_UPLOAD_MB` (default 128, 0..=512) sets it; 0 keeps
/// the old strict line.
#[cfg(windows)]
pub(crate) fn room_for_first_upload(memory: Option<[u64; 4]>, reserve: u64) -> bool {
    let mb = first_upload_allowance_mb();
    let filled = KINDS[1].load(std::sync::atomic::Ordering::Relaxed) + crate::tiles::given_total();
    // `VICTORY_TEXTURE_BUDGET_MB` was checked only once the normal room line
    // had refused, so a card with room took textures past it. An explicit
    // budget is a hard limit: no first upload may take the host copies past
    // it, whatever the card still has free.
    if let Some(limit) = texture_budget_limit() {
        // Every host texture, not only the copies the title fills: the memory
        // line's `host textures` bytes are what the card and the PC pay for.
        let total = HOST_TEXTURES[1].load(std::sync::atomic::Ordering::Relaxed);
        if total.saturating_add(reserve) > limit {
            FIRST_UPLOAD_REASONS[FirstUpload::ExplicitBudget as usize]
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return false;
        }
    }
    // A card that runs out of its budget mid-frame has the driver refuse a
    // command list and the run ends there (2026-11-30: 8 GiB card, texture
    // copies 5.1 GiB of 7.4 GiB, "a host command list did not reset
    // (0x8007000E)"). Keep `VICTORY_TEXTURE_KEEP_FREE_MB` (1 GiB by
    // default, 0: off as before) of the card's budget free: the cap for the
    // host copies is what the budget leaves after the other card bytes
    // (render targets, buffers, scratch) and that reserve, so it moves with
    // the scene instead of a fixed byte count.
    if let Some(cap) = dynamic_texture_cap(memory) {
        let total = HOST_TEXTURES[1].load(std::sync::atomic::Ordering::Relaxed);
        if total.saturating_add(reserve) > cap {
            FIRST_UPLOAD_REASONS[FirstUpload::ExplicitBudget as usize]
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return false;
        }
    }
    // One look at the free part of the texture heaps: the same bytes are
    // subtracted from `used` below, and are what a placed texture takes before
    // a new block is asked for (pool.rs `texture_room`).
    let free_blocks = crate::pool::texture_room();
    let counted = memory.map_or(0, |[_, used, ..]| {
        used.saturating_sub(free_blocks) + crate::shadow::card_room_kept() + targets_room_kept(memory)
    });
    let why = first_upload_decision(
        memory,
        reserve,
        room(memory),
        texture_budget_limit().is_some(),
        mb,
        filled,
        counted,
        free_blocks,
        // Only looked at over budget (issue #1496); a walk of every block's
        // ranges under the pool's lock otherwise.
        // ponytail: a scan per over-budget decision; keep a running widest in
        // pool.rs if it shows in a profile.
        if memory.is_some_and(|[budget, used, ..]| used >= budget) { crate::pool::texture_widest_free() } else { 0 },
    );
    FIRST_UPLOAD_REASONS[why as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    why == FirstUpload::Allow
}

/// The decision [`room_for_first_upload`] makes, with every input passed in
/// so it can be replayed against a log line in a test.
#[cfg(any(windows, test))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn first_upload_decision(
    memory: Option<[u64; 4]>,
    reserve: u64,
    room_ok: bool,
    explicit_limit: bool,
    allowance_mb: u64,
    filled: u64,
    _counted: u64,
    free_blocks: u64,
    widest_free: u64,
) -> FirstUpload {
    if room_ok {
        return FirstUpload::Allow;
    }
    // An explicit byte limit on texture copies stays absolute.
    if explicit_limit {
        return FirstUpload::ExplicitBudget;
    }
    let Some([budget, used, ..]) = memory else { return FirstUpload::NoMemory; };
    if allowance_mb == 0 {
        return FirstUpload::AllowanceOff;
    }
    let ceiling = room_line(budget).saturating_add(allowance_mb << 20).min(budget / 100 * 80);
    // The 80% ceiling is on bytes held by host copies of textures, not on
    // every byte the title has on the card. Using `used - free texture
    // blocks` here counted the title's render targets twice: at 22:41:23
    // they held 2,663 MB of the 6,016 MB weighed, and at 22:44:24 the target
    // reserve was gone but 6,156 MB was still weighed against a 5,204 MB
    // face ceiling. In both cases only 5,023 MB was in texture copies, so
    // no black slot could ever be admitted. Count the texture copies; keep
    // the whole-card guard below so a burst that would exhaust the budget
    // still shuts off.
    if filled.saturating_add(reserve) >= ceiling {
        return FirstUpload::FilledCeiling;
    }
    // A placed texture takes the free part of the texture heaps first (pool.rs
    // `texture`), so an upload that fits there commits no more card memory at
    // all. The fresh 2026-11-28 00:47:46 line had 893 MB free in those blocks
    // while `used - free + reserves` was 7,316 MB against a 7,070 MB budget:
    // charging the upload to that sum refused 60,000 faces in five seconds,
    // though nothing they needed would have grown the card's use. Only bytes
    // past the free blocks can ask for a new heap; those still have to fit
    // under the budget. `counted` is kept for diagnostics and the line, not
    // charged twice.
    //
    // `free_blocks` overstates that room, though: it counts pieces given back
    // that rest for 2.5 s (pool.rs `REST`) and free space split into ranges
    // too small for the texture. Issue #1496 had 17,043 MiB in use against a
    // 14,767 MiB budget with 16 MiB "free": each small first upload fit that
    // sum and was allowed (71,820, none refused at the whole card), though
    // one that finds no usable range makes the pool ask for a new block. So
    // over budget an upload must fit in a free range that exists now
    // (`widest_free`).
    let new_card_bytes = reserve.saturating_sub(free_blocks);
    let needs_new_block = new_card_bytes > 0 || reserve > widest_free;
    if needs_new_block && used.saturating_add(new_card_bytes) >= budget {
        return FirstUpload::WholeCard;
    }
    FirstUpload::Allow
}

/// How many more bytes of first uploads the hard guards can take now: the
/// smaller of the room under the 80% texture-copy ceiling and the room under
/// the whole-card budget, before charging the current upload. `draw.rs` uses
/// this in place of a flat rate cap for its per-window admission, so a slot
/// that [`room_for_first_upload`] allows is not held back by an arbitrary
/// number. The guards themselves, the 72% line, and the explicit
/// `VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB` override are unchanged.
#[cfg(windows)]
pub(crate) fn first_upload_headroom(memory: Option<[u64; 4]>) -> u64 {
    let filled = KINDS[1].load(std::sync::atomic::Ordering::Relaxed) + crate::tiles::given_total();
    let free_blocks = crate::pool::texture_room();
    first_upload_headroom_from(memory, first_upload_allowance_mb(), filled, free_blocks)
}

/// The headroom calculation with every input passed in, so a test can replay
/// a room line from a log.
#[cfg(any(windows, test))]
pub(crate) fn first_upload_headroom_from(
    memory: Option<[u64; 4]>,
    allowance_mb: u64,
    filled: u64,
    free_blocks: u64,
) -> u64 {
    let Some([budget, used, ..]) = memory else { return 0 };
    let ceiling = room_line(budget)
        .saturating_add(allowance_mb << 20)
        .min(budget / 100 * 80);
    // first_upload_decision uses strict limits for texture bytes and any
    // growth in card use. All existing pool space can still be reused.
    let texture_room = ceiling.saturating_sub(filled).saturating_sub(1);
    let new_card_room = budget.saturating_sub(used).saturating_sub(1);
    texture_room.min(free_blocks.saturating_add(new_card_room))
}

/// Takes the first-upload decision counters for the frame-rate line.
#[cfg(windows)]
pub(crate) fn first_upload_reasons() -> [u64; 6] {
    use std::sync::atomic::Ordering::Relaxed;
    FIRST_UPLOAD_REASONS
        .iter()
        .map(|c| c.swap(0, Relaxed))
        .collect::<Vec<_>>()
        .try_into()
        .unwrap()
}

/// The bytes of the card's memory the texture queue leaves free for
/// render targets and other host copies the host itself writes that are
/// not made yet: `VICTORY_CARD_ROOM_FOR_TARGETS_MB` (3,072; 0: none, as
/// before) less what such copies hold now.
///
/// Measured (runs 193, 197, 198): 652 MB of them before the world, 2,255
/// to 2,352 MB right after its first frame, 2,800 to 3,100 MB two minutes
/// on, none of them idle (run 198's census). They are made with no room
/// test, in the same frame as the card copies of title buffers (762 MB),
/// after the texture queue has filled the card to its line with textures
/// written while the world loaded (7.3 GB of them at the first world frame
/// of run 193, of which 2.3 GB were let go again within 13 seconds). The
/// card then stood at 99 to 100.5 % of its budget, buffer copies were
/// turned down for good (31 of 95 made: the frame 355 ms where 95 give
/// 238), and the queue was refused from the first world frame on. With
/// their room kept, the queue stops that much earlier while the world
/// loads and gets it back as the targets are made.
///
/// Once the world has made a real set of targets (a quarter of the reserve
/// or more) and they have not grown by 64 MiB for
/// `VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS` (20,000; 0: kept for the run,
/// as before), nothing is kept: at 1440p the targets level off at 2.1-2.9
/// GB, and at the 1706x960 Quality render scale they level off at about
/// 1,402 MB. The rest of the 3,072 MB stayed reserved for targets that
/// never came while thousands of textures waited for room (fresh retest
/// 2026-11-28 00:06:25: 1,532 MB kept, 53,235 first uploads refused at
/// the whole-card budget in five seconds). The reserve comes back when
/// the targets grow by 64 MiB again (a new scene's), for as long again.
#[cfg(windows)]
pub(crate) fn targets_room_kept(memory: Option<[u64; 4]>) -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    // Eight-GiB cards commonly expose a DXGI budget near 7 GiB. Keeping the
    // larger-card 3-GiB render-target reserve on them can starve texture
    // uploads while targets are still growing. Keep 2.5 GiB by default on
    // those cards; actual target allocations still count against the budget.
    static REQUESTED: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    let requested = *REQUESTED.get_or_init(|| {
        std::env::var("VICTORY_CARD_ROOM_FOR_TARGETS_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|mb| mb.min(8192) << 20)
    });
    let most = requested.unwrap_or(match memory {
        Some([budget, ..]) if budget <= (8u64 << 30) => 2560 << 20,
        _ => 3072 << 20,
    });
    static SETTLE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let settle = *SETTLE.get_or_init(|| {
        std::env::var("VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(20_000)
    });
    // Every host texture's bytes less those of the copies the title fills,
    // plus the physical heap bytes held by aliased transient targets.
    let targets = HOST_TEXTURES[1]
        .load(Relaxed)
        .saturating_sub(KINDS[1].load(Relaxed))
        .saturating_add(crate::alias_rt::allocated_bytes());
    // The most the targets have held this run: what the room is sized by
    // (`targets_kept_from_peak`), unless the switch above set it flat.
    static PEAK: AtomicU64 = AtomicU64::new(0);
    let peak = PEAK.fetch_max(targets, Relaxed).max(targets);
    // The targets' bytes at their last change of 64 MiB or more, and when
    // they last grew by that much.
    static GREW: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    let now = crate::host::now_ms();
    let (last, since) = (GREW[0].load(Relaxed), GREW[1].load(Relaxed));
    let (last, since) = targets_seen(last, since, targets, now);
    GREW[0].store(last, Relaxed);
    GREW[1].store(since, Relaxed);
    static FLAT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *FLAT.get_or_init(|| std::env::var_os("VICTORY_CARD_ROOM_FOR_TARGETS_MB").is_some()) {
        return targets_kept(most, targets, now.saturating_sub(since), settle);
    }
    targets_kept_from_peak(most, targets, peak)
}

/// [`targets_room_kept`]'s record of the targets' bytes (`last`) and of
/// when they last grew by 64 MiB (`since`, ms), with `targets` now: a fall
/// of 64 MiB lowers the record (so that growing back counts as growth), a
/// growth of 64 MiB raises it and restarts the clock.
#[cfg(any(windows, test))]
pub(crate) fn targets_seen(last: u64, since: u64, targets: u64, now: u64) -> (u64, u64) {
    const STEP: u64 = 64 << 20;
    if targets >= last.saturating_add(STEP) {
        (targets, now)
    } else if targets.saturating_add(STEP) <= last {
        (targets, since)
    } else {
        (last, since)
    }
}

/// What [`targets_room_kept`] keeps of `most`: what the targets do not
/// hold yet, or nothing once a real set of targets has stopped growing for
/// `settle` ms (`still_ms`; `settle` 0: always kept).
///
/// The earlier half-of-the-reserve floor was wrong at the 1706x960 render
/// scale of DLSS Quality. The world's targets levelled off at 1,402 MiB,
/// just under half of the 3,072 MiB reserve, so 1,670 MiB stayed kept for
/// targets that never came. `room_for_first_upload` then refused every
/// never-before-seen texture at the whole-card budget (53,235 in five
/// seconds at 00:06:25), leaving their slots black. A quarter of the
/// reserve still proves the world made its targets; once they have stopped
/// growing, the unused reserve is returned. If a new scene grows them by
/// 64 MiB, [`targets_seen`] starts the clock and the reserve comes back.
#[cfg(any(windows, test))]
pub(crate) fn targets_kept(most: u64, targets: u64, still_ms: u64, settle: u64) -> u64 {
    if settle > 0 && targets >= most / 4 && still_ms >= settle {
        0
    } else {
        most.saturating_sub(targets)
    }
}

/// What [`targets_room_kept`] keeps of `most` without the flat switch: half
/// as much again as the targets have held at their most (`peak`), and at
/// least 256 MiB, never more than `most`.
///
/// The flat 3,072 MB is only ever given back once the targets hold half of
/// it, which the runtime's own targets of a 720p world (the SeriesS and
/// SeriesX2 profiles) never do: measured on an 8 GB card (RTX 4060 Laptop,
/// 2026-11-27) the targets held 390 MB, so 2,675 MB stayed reserved for
/// them for the whole run, and the texture queue weighed 6,182 MB against a
/// line of 6,181 MB with the card 41 % used ("no room, new textures wait"):
/// the skin textures of passers-by and the coffee shop's waitress were never
/// uploaded (black faces, the phone's screen empty) until the reserve was
/// cut by hand. Sized by the peak, the same run keeps 195 MB, and the
/// targets of a 1440p world (peak 2.9 GB) still get what they had.
#[cfg(any(windows, test))]
pub(crate) fn targets_kept_from_peak(most: u64, targets: u64, peak: u64) -> u64 {
    /// Room for targets to grow into while they are still being made.
    const LEAST: u64 = 256 << 20;
    peak.saturating_add(peak / 2).max(LEAST).min(most).saturating_sub(targets)
}

/// What [`room`] weighs now, in MB, for the log: the card's budget, its
/// use, the free part of the texture blocks, what is kept for card copies
/// of title buffers and for render targets, and the line. `None` without
/// the system's numbers, or under `VICTORY_TEXTURE_BUDGET_MB` (which
/// weighs the textures' own bytes instead).
#[cfg(windows)]
pub(crate) fn room_terms(memory: Option<[u64; 4]>) -> Option<[u64; 8]> {
    if std::env::var_os("VICTORY_TEXTURE_BUDGET_MB").is_some() {
        return None;
    }
    let [budget, used, ..] = memory?;
    Some(
        [
            budget,
            used,
            crate::pool::texture_room(),
            crate::shadow::card_room_kept(),
            targets_room_kept(memory),
            room_line(budget),
            // What `room()` actually compares against, after the headroom
            // kept inside the 72% line, and the texture bytes that count
            // toward first uploads. Logging only the raw line made the
            // starvation look like it began 20 seconds later than it did.
            room_line(budget).saturating_sub(face_headroom_bytes()),
            KINDS[1].load(std::sync::atomic::Ordering::Relaxed) + crate::tiles::given_total(),
        ]
        .map(|bytes| bytes >> 20),
    )
}

/// [`room`] as it was at most a tenth of a second ago, for a question
/// asked of many textures a frame ([`room`] asks the system each time).
#[cfg(windows)]
pub(crate) fn room_lately() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    // The tenth of a second of the last asking, counted from 1, and its
    // answer in the lowest bit.
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tenth = crate::host::now_ms() / 100 + 1;
    let last = LAST.load(Relaxed);
    if last >> 1 == tenth {
        return last & 1 != 0;
    }
    let room = room(crate::host::host().and_then(|h| h.video_memory()));
    LAST.store((tenth << 1) | u64::from(room), Relaxed);
    room
}

/// The share of the card's budget, in percent, up to which host copies of
/// textures picked by index are made ([`room`]): 90 unless
/// `VICTORY_TEXTURE_ROOM_PERCENT` says another (50 to 97). At 90 about a
/// tenth of the budget, 1,020 MB of 10,200, stays unused while thousands of
/// textures wait (runs 170-174); the card copies of title buffers from
/// 1 MiB up take 449 MB more of the card than before (941 against 492),
/// and 94 gives the textures about that much back.
///
/// Unless that switch is set the line is [`line_for`] the budget instead.
#[cfg(windows)]
pub(crate) fn room_percent() -> u64 {
    static PERCENT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *PERCENT.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_ROOM_PERCENT")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(90, |percent| percent.clamp(50, 97))
    })
}

/// Headroom left inside the normal texture line for first uploads of slots
/// that draw black until they have a host texture (`VICTORY_FACE_HEADROOM_MB`,
/// default 256, 0..=512). This does not change
/// `VICTORY_TEXTURE_ROOM_PERCENT`; it stops the ordinary queue from spending
/// the whole allowance before a face gets one.
#[cfg(windows)]
pub(crate) fn face_headroom_bytes() -> u64 {
    static MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MB.get_or_init(|| {
        std::env::var("VICTORY_FACE_HEADROOM_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(256)
            .clamp(0, 512)
            << 20
    })
}

/// The line [`room`] weighs the card's use against, in bytes of a budget
/// of `budget`: `VICTORY_TEXTURE_ROOM_PERCENT`'s share of it if set, else
/// [`line_for`] it. An automatic frame-generation setting without an
/// available backend caps this at 80 % to leave more room for other GPU work.
#[cfg(windows)]
pub(crate) fn room_line(budget: u64) -> u64 {
    static SET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let percent = if *SET.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_ROOM_PERCENT").is_some()) {
        Some(room_percent())
    } else {
        None
    };
    let framegen_reserve = std::env::var_os("VICTORY_FRAMEGEN_ROOM_RESERVE").is_some();
    room_line_for(budget, percent, framegen_reserve, crate::streamline::framegen_available())
}

#[cfg(any(windows, test))]
pub(crate) fn room_line_for(budget: u64, percent: Option<u64>, framegen_reserve: bool, framegen_available: bool) -> u64 {
    if framegen_reserve && !framegen_available {
        return budget / 100 * percent.unwrap_or(80).min(80);
    }
    percent.map_or_else(|| line_for(budget), |p| budget / 100 * p.clamp(50, 97))
}

/// The budget less what is left free for the host's own needs that are
/// made with no room test (render target bursts, buffer copies, upload
/// buffers): 768 MiB or a twentieth of the budget, whichever is more; never
/// under 90 % of it. A flat 90 % left 1,060 MB of a 10,600 MB budget unused
/// while new textures waited (2026-11-26 16:52 run: "no room" at 9,526 to
/// 9,881 MB weighed against 9,519 to 9,583); this gives about 290 MB of it
/// to textures there, and keeps 90 % on cards of 7.5 GB or less.
#[cfg(any(windows, test))]
pub(crate) fn line_for(budget: u64) -> u64 {
    budget.saturating_sub((768u64 << 20).max(budget / 20)).max(budget / 100 * 90)
}

/// Whether the card can give `len` more bytes to a copy of title memory (a ray-tracing arena or a
/// window's card side) now, with `used` of the budget in use: the use with it must stay at or
/// under the line the texture queue keeps ([`room_line`]). That leaves the room the queue, the
/// render targets and DLSS's scratch need: a flat 97 % left 3 % (about 200 MB of an 8 GB card's
/// budget) and the card went over its budget after two minutes with ray tracing, DLSS recording
/// no upscale for want of VRAM (RTX 3070, `VICTORY_MEMORY_CARD_MB=768`, #971).
#[cfg(windows)]
pub(crate) fn card_copy_fits(budget: u64, used: u64, len: u64) -> bool {
    under_line(room_line(budget), used, len)
}

#[cfg(any(windows, test))]
pub(crate) fn under_line(line: u64, used: u64, len: u64) -> bool {
    used.saturating_add(len) <= line
}

/// For the card accounting line ([`card_accounting`]): the title texture
/// made for a view of memory at `address` with the resource description
/// `desc`, if there is one ([`texture_at`] makes it; this does not).
#[cfg(windows)]
pub(crate) fn placed_known(address: u64, desc: &[u32; 14]) -> Option<This> {
    // Without the filler words and with them: whichever `texture_at` keeps.
    let mut key = *desc;
    key[1] = 0;
    key[13] = 0;
    let map = PLACED_TEXTURES.lock().unwrap_or_else(|e| e.into_inner());
    map.get(&(address, key)).or_else(|| map.get(&(address, *desc))).map(|&r| r as This)
}

/// For the card accounting line: whether title texture `this` has a host
/// copy now (2), had one that was let go and not made again (1), or never
/// had one (0); the bytes (its host copy's on the card, or without one
/// what its console layout takes in title memory); and where its title
/// memory is. `None` for buffers. Not a use of the texture.
#[cfg(windows)]
pub(crate) fn copy_state(this: This) -> Option<(u8, u64, u64)> {
    use std::sync::atomic::Ordering::Relaxed;
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    if r.desc.dimension == BUFFER {
        return None;
    }
    let memory = r.data() as u64;
    let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    Some(match made.as_ref() {
        Some((host, _)) => (2, host.bytes, memory),
        None => (u8::from(r.host.gone.load(Relaxed)), footprint(&r.desc).map_or(0, |f| f.size), memory),
    })
}

/// One line of where the card's memory is and what the queue of textures
/// picked by index would need (`VICTORY_CARD_ACCOUNTING=1`; `draw.rs`
/// `card_accounting` says when, and hands over the queue's side: `room`
/// as the pass found it, `due` its counts, `never` and `gone` the memory
/// of the due textures without a host copy). The line holds
/// - the host copies of textures the title fills that are alive: how
///   many, their bytes, and the bytes of the levels whose title memory is
///   not mapped (a host copy is made with every level of the description;
///   a texture streaming in has its small levels only). A copy's bytes
///   are shared out to its levels by their texels, so that part is an
///   estimate;
/// - the due slots: how many, and their textures by what they have on
///   the card (a host copy alive: no card memory needed; never one; one
///   that was let go), with the bytes the last two would need and how
///   much of their memory is mapped now;
/// - the host copies let go, made again and made since the line before.
///
/// The textures are noted under the table's lock (their memory, their
/// description, their copy's bytes: about a millisecond for 18,000) and
/// the kernel is asked about their memory on a thread of its own, after
/// the lock is given back: one question for a texture that is all there
/// (up to 256 pages each; 18,000 textures of 5.5 GB are 1.4 million
/// pages, some 20,000 questions), one per level and array slice more for
/// one that is not. Not measured: a tenth to half a second is expected,
/// and the line says what it took. No line is begun while one is walking.
#[cfg(windows)]
pub(crate) fn card_accounting(room: bool, due: [u64; 5], never: Vec<(u64, u64)>, gone: Vec<(u64, u64)>) {
    use std::sync::atomic::Ordering::Relaxed;
    static WALKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    // Host copies let go and their bytes, made again and their bytes, and
    // made in all, at the line before.
    static BEFORE: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];
    if WALKING.swap(true, Relaxed) {
        return;
    }
    let began = std::time::Instant::now();
    // (The last: made level by level, its bytes are those of its tiles.)
    let mut copies: Vec<(usize, ResourceDesc, u64, bool)> = Vec::new();
    // Textures the title fills without a host copy: never one, one let go.
    let mut without = [0u64; 2];
    {
        let all = textures();
        for &at in all.iter() {
            // SAFETY: as in `let_go_idle`.
            let r = unsafe { &*(at as *const Resource) };
            if !fills(&r.desc) {
                continue;
            }
            let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
            match made.as_ref() {
                Some((host, _)) => copies.push(match &host.tiled {
                    Some(tiled) => (r.data() as usize, r.desc, tiled.given_bytes(), true),
                    None => (r.data() as usize, r.desc, host.bytes, false),
                }),
                None => without[usize::from(r.host.gone.load(Relaxed))] += 1,
            }
        }
    }
    let kinds = KINDS.each_ref().map(|k| k.load(Relaxed));
    let mut since = [0u64; 5];
    for ((slot, now), before) in since.iter_mut().zip([kinds[2], kinds[3], kinds[4], kinds[5], kinds[6]]).zip(&BEFORE) {
        *slot = now.saturating_sub(before.swap(now, Relaxed));
    }
    let video = crate::host::host().and_then(|h| h.video_memory());
    let noted_us = began.elapsed().as_micros() as u64;
    let walk = move || {
        fn texels(m: &texture::Mip) -> u64 {
            u64::from(m.width) * u64::from(m.height) * u64::from(m.depth)
        }
        let began = std::time::Instant::now();
        // Copies; their bytes; the bytes of levels not mapped; copies with
        // a level not mapped; with the largest level not mapped; with no
        // level mapped; copies without a console layout (not asked).
        let mut c = [0u64; 7];
        // Of the copies: made level by level, and the bytes of their tiles.
        let mut on_demand = [0u64; 2];
        for &(memory, desc, bytes, by_level) in &copies {
            c[0] += 1;
            c[1] += bytes;
            if by_level {
                on_demand[0] += 1;
                on_demand[1] += bytes;
                continue;
            }
            let Some(layout) = texture_layout(&desc).map(|t| t.planes[0].layout.clone()) else {
                c[6] += 1;
                continue;
            };
            if layout.size == 0 || crate::texture::committed(memory as *const u8, layout.size as usize) {
                continue;
            }
            c[3] += 1;
            // Every slice holds the whole chain: the levels of the tail in
            // its first block, the others after it from the smallest up
            // (`victory_formats::texture::Layout`).
            let mips = &layout.mips;
            let tail = (layout.first_tail_mip as usize).min(mips.len());
            let there = |from: u64, to: u64| {
                (0..u64::from(layout.slices)).all(|slice| {
                    let at = memory as u64 + slice * layout.slice_size + from;
                    crate::texture::committed(at as *const u8, (to - from) as usize)
                })
            };
            let all: u64 = mips.iter().map(texels).sum::<u64>().max(1);
            let (mut missing, mut any) = (0u64, false);
            for (level, m) in mips.iter().enumerate().take(tail) {
                let end = if level == 0 { layout.slice_size } else { mips[level - 1].offset };
                if end <= m.offset {
                    continue;
                }
                if there(m.offset, end) {
                    any = true;
                } else {
                    missing += texels(m);
                    c[4] += u64::from(level == 0);
                }
            }
            if tail < mips.len() {
                if there(0, layout.alignment.min(layout.slice_size).max(1)) {
                    any = true;
                } else {
                    missing += mips[tail..].iter().map(texels).sum::<u64>();
                }
            }
            c[2] += (u128::from(bytes) * u128::from(missing) / u128::from(all)) as u64;
            c[5] += u64::from(!any);
        }
        // Of the due textures without a host copy: how many; the bytes of
        // their memory; with all of it mapped, and those bytes; with part
        // of it mapped, and the bytes that are; with none of it mapped.
        let mapped = |list: &[(u64, u64)]| {
            let mut n = [0u64; 7];
            for &(at, len) in list {
                n[0] += 1;
                n[1] += len;
                let there = crate::texture::mapped_bytes(at as *const u8, len as usize);
                if len > 0 && there >= len {
                    n[2] += 1;
                    n[3] += len;
                } else if there > 0 {
                    n[4] += 1;
                    n[5] += there;
                } else {
                    n[6] += 1;
                }
            }
            n
        };
        let (never, gone) = (mapped(&never), mapped(&gone));
        let [budget_mb, used_mb] = video.map_or([0, 0], |v| [v[0] >> 20, v[1] >> 20]);
        let [copies_n, copies_mb, unmapped_mb, partly, largest, nothing, unknown] =
            [c[0], c[1] >> 20, c[2] >> 20, c[3], c[4], c[5], c[6]];
        let [without_never, without_gone] = without;
        let [due_slots, due_uploaded, due_other, alive_n, alive_mb] = [due[0], due[1], due[2], due[3], due[4] >> 20];
        let [never_n, never_mb, never_whole, never_whole_mb, never_part, never_part_mb, never_none] =
            [never[0], never[1] >> 20, never[2], never[3] >> 20, never[4], never[5] >> 20, never[6]];
        let [gone_n, gone_mb, gone_whole, gone_whole_mb, gone_part, gone_part_mb, gone_none] =
            [gone[0], gone[1] >> 20, gone[2], gone[3] >> 20, gone[4], gone[5] >> 20, gone[6]];
        let [let_go, let_go_mb, again, again_mb, made] = [since[0], since[1] >> 20, since[2], since[3] >> 20, since[4]];
        let walk_ms = began.elapsed().as_millis() as u64;
        let [by_level_n, by_level_mb] = [on_demand[0], on_demand[1] >> 20];
        tracing::info!(
            "card accounting: room {room}, the card {used_mb} MB in use of a budget of {budget_mb} MB; host copies of textures the title \
             fills: {copies_n} alive {copies_mb} MB, of which {unmapped_mb} MB are levels whose title memory is not mapped ({partly} copies \
             with such a level, {largest} of them the largest level, {nothing} with no level mapped; {unknown} without a console layout, not \
             asked); title textures without a host copy: {without_never} never had one, {without_gone} had one let go; due slots: \
             {due_slots} ({due_uploaded} uploaded before, {due_other} of nothing the title fills), their textures: {alive_n} with a host \
             copy alive ({alive_mb} MB, no card memory needed); {never_n} that never had one ({never_mb} MB of title memory: {never_whole} \
             all mapped {never_whole_mb} MB, {never_part} in part {never_part_mb} MB mapped, {never_none} not mapped); {gone_n} whose host \
             copy was let go ({gone_mb} MB: {gone_whole} all mapped {gone_whole_mb} MB, {gone_part} in part {gone_part_mb} MB mapped, \
             {gone_none} not mapped); since the line before: {let_go} host copies let go {let_go_mb} MB, {again} made again {again_mb} MB, \
             {made} made in all; noting took {noted_us} us on the frame's thread, the walk {walk_ms} ms on its own; of the host \
             copies {by_level_n} are made level by level and hold {by_level_mb} MB of tiles (in the MB alive, not in the levels not mapped)"
        );
        WALKING.store(false, Relaxed);
    };
    if std::thread::Builder::new().name("card accounting".into()).spawn(walk).is_err() {
        WALKING.store(false, Relaxed);
    }
}
