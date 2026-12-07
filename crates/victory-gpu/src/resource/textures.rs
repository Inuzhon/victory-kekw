use super::*;

/// The bytes of title memory a placed texture with the resource description
/// `desc` is read from for a view that starts at level `first`; `None` as
/// [`placed_bytes`]. Remembered: asked for every slot that is looked at.
#[cfg(windows)]
pub(crate) fn placed_bytes_from(desc: &[u32; 14], first: u32) -> Option<u64> {
    if first == 0 || !held_only() {
        return placed_bytes(desc);
    }
    type Known = std::collections::HashMap<([u32; 14], u32), Option<u64>>;
    thread_local! {
        static KNOWN: std::cell::RefCell<Known> = std::cell::RefCell::default();
    }
    KNOWN.with(|known| {
        *known.borrow_mut().entry((*desc, first)).or_insert_with(|| {
            let whole = placed_bytes(desc)?;
            // SAFETY: 56 bytes in the description's layout.
            let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
            let Some(t) = texture_layout(&d).filter(|t| t.planes.len() == 1) else {
                return Some(whole);
            };
            let layout = &t.planes[0].layout;
            Some(layout.bytes_from(read_from(layout, first)).min(whole))
        })
    })
}

/// A view of the placed texture `this` that starts at level `first` is made
/// or brought up to date: a host copy without that level is replaced by one
/// with it (made and filled at the next use; the slots that show the old
/// one go on showing it until that is done).
#[cfg(windows)]
pub(crate) fn want_level(this: This, first: u32) {
    use std::sync::atomic::Ordering::Relaxed;
    if this.is_null() || !(held_only() || held_per_texture()) {
        return;
    }
    let r = resource(this);
    if r.desc.dimension == BUFFER || !r.host.placed.load(Relaxed) {
        return;
    }
    let mut made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    let Some((host, _)) = made.as_ref() else {
        r.host.wanted.fetch_min(first, Relaxed);
        return;
    };
    // A copy made small (for want of room, or shrunk) keeps its small levels
    // until `grow_small` lets it have more: replaced here, it was made small
    // again at once, and again at the next view of it, each old copy held for
    // a second before it went (runs lt1 and lt2: 18 GB of the card's 11 in
    // use within a minute, then a list that would not close).
    if r.host.small.load(Relaxed) != 0 {
        r.host.wanted.fetch_min(first, Relaxed);
        return;
    }
    if host.base == 0 || host.base <= base_level(&r.desc, first) {
        return;
    }
    // One the host GPU wrote holds what title memory does not: made again
    // from title memory it lost it (a baked make-up copied into such a
    // view's resource went black when the face came closer; ScarlettPort,
    // 2026-11-27). Kept; the copies into it make it whole first
    // (`crate::list`, [`placed_twins`]).
    if placed_copied() && crate::texture::host_wrote(this as usize) {
        return;
    }
    r.host.wanted.store(first, Relaxed);
    // Under the lock, as in `let_go_idle`.
    crate::texture::unstage(this);
    r.host.grown.store(true, Relaxed);
    HELD[2].fetch_add(1, Relaxed);
    if let Some(old) = made.take() {
        REPLACED.lock().unwrap_or_else(|e| e.into_inner()).push((crate::host::moment(), old));
    }
}

/// Whether a new texture the title fills is made from its small levels when
/// the card has no room ([`make_small`]) instead of waiting for room
/// (`VICTORY_SMALL_WHEN_FULL=0`: it waits, as before). Waiting, a slot of it
/// showed the neutral texture (black surfaces, indoors above all) or went on
/// showing the texture it showed before (`VICTORY_KEEP_SHOWN`: wrong
/// textures, the whole world in long sessions): the card stays full in play
/// (run lc1: over the line from the second minute on, 109,242 slots shown
/// neutral and 167,450 kept on another texture by then). A texture streamer
/// shows a texture from its small levels until the large ones are in; so
/// does this.
#[cfg(windows)]
pub(crate) fn small_when_full() -> bool {
    crate::toggled!("VICTORY_SMALL_WHEN_FULL") && (held_only() || held_per_texture())
}

/// The most bytes of the console layout a host copy made for want of room
/// may take (`VICTORY_SMALL_COPY_KB`, 256 KiB by default: a 256x256 texture
/// of a byte a texel and its smaller levels).
#[cfg(windows)]
pub(crate) fn small_copy_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_SMALL_COPY_KB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(256).max(16) << 10
    })
}

/// The level a small host copy of a texture described by `desc` begins at:
/// the first level whose levels from it on take at most `most` bytes of the
/// console layout, as the host can have it as level 0 ([`base_level`]); 0:
/// the texture cannot be cut so (one level, not 2D, an XOR layout ...).
#[cfg(windows)]
pub(crate) fn small_base(desc: &ResourceDesc, most: u64) -> u32 {
    let levels = u32::from(desc.mip_levels);
    if levels <= 1 {
        return 0;
    }
    let Some(t) = texture_layout(desc).filter(|t| t.planes.len() == 1) else {
        return 0;
    };
    let layout = &t.planes[0].layout;
    let first = (1..levels).find(|&level| layout.bytes_from(read_from(layout, level)) <= most).unwrap_or(levels - 1);
    base_level(desc, first)
}

/// Textures made small for want of room and not grown yet.
#[cfg(windows)]
pub(crate) fn small_waiting() -> usize {
    SMALL.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// The card has no room for new textures (`room`): title texture `this`,
/// which has no host copy yet, gets one of its small levels only
/// ([`small_base`]), and is grown when there is room ([`grow_small`]).
/// False if it cannot be (not a placed 2D texture the title fills with
/// several levels, it has a host copy, the switch is off): it waits for room
/// as before.
#[cfg(windows)]
pub(crate) fn make_small(this: This) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let why = |reason: usize| {
        SMALL_WHY[reason].fetch_add(1, Relaxed);
        false
    };
    if this.is_null() || !small_when_full() {
        return why(0);
    }
    let r = resource(this);
    if r.desc.dimension == BUFFER || !fills(&r.desc) {
        return why(1);
    }
    if !r.host.placed.load(Relaxed) {
        return why(2);
    }
    if alias_of(this).is_some() {
        return why(3);
    }
    let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    // It has a host copy already (a slot written with another view of it, or
    // a new record of the same view): shown from that copy, which takes no
    // more of the card. Held instead, the slot showed the neutral texture
    // while the card was full (run lt6: 31,402 such refusals, black models
    // indoors). A copy without all its levels is marked small, so that its
    // views do not replace it (`want_level`) before there is room.
    if let Some((host, _)) = made.as_ref() {
        SMALL_WHY[4].fetch_add(1, Relaxed);
        if host.base > 0 && r.host.small.load(Relaxed) == 0 {
            r.host.small.store(host.base, Relaxed);
            drop(made);
            SMALL.lock().unwrap_or_else(|e| e.into_inner()).push(this as usize);
            SMALL_COUNTS[0].fetch_add(1, Relaxed);
        }
        return true;
    }
    if r.host.creation.load(Relaxed) == CREATION_REFUSED {
        return why(5);
    }
    if r.host.small.load(Relaxed) != 0 {
        return true;
    }
    let base = small_base(&r.desc, small_copy_most());
    if base == 0 {
        // No smaller level to begin at (one level, a layout not cut so),
        // but small whole: all of it, as cheap as a small copy (run lt6:
        // 267,009 such refusals, each slot neutral while the card was full).
        if footprint(&r.desc).is_some_and(|f| f.size <= small_copy_most()) {
            SMALL_COUNTS_WHOLE.fetch_add(1, Relaxed);
            return true;
        }
        return why(6);
    }
    r.host.small.store(base, Relaxed);
    drop(made);
    SMALL.lock().unwrap_or_else(|e| e.into_inner()).push(this as usize);
    SMALL_COUNTS[0].fetch_add(1, Relaxed);
    true
}

/// With room again: textures made small ([`make_small`]) get the levels
/// their views ask for, the oldest first, up to `most` bytes of their whole
/// console layouts this call. A host copy made small is replaced (as by
/// [`want_level`]: made and uploaded at the next texture pass, its slots
/// showing the small one until that upload has run); one not made yet just
/// loses the mark. Returns how many grew.
#[cfg(windows)]
pub(crate) fn grow_small(most: u64) -> usize {
    use std::sync::atomic::Ordering::Relaxed;
    let list = std::mem::take(&mut *SMALL.lock().unwrap_or_else(|e| e.into_inner()));
    if list.is_empty() {
        return 0;
    }
    let mut keep = Vec::new();
    let mut grew = 0;
    let mut bytes = 0u64;
    {
        // (Not waited for: the sweep holds the table a while; see
        // `copy_state_now`.)
        let Some(all) = textures_now() else {
            SMALL.lock().unwrap_or_else(|e| e.into_inner()).extend(list);
            return 0;
        };
        for at in list {
            if !all.contains(&at) {
                SMALL_COUNTS[2].fetch_add(1, Relaxed);
                continue;
            }
            // SAFETY: in the table, under its lock: a texture leaves it
            // before it is freed.
            let r = unsafe { &*(at as *const Resource) };
            if r.host.small.load(Relaxed) == 0 {
                continue;
            }
            if bytes >= most {
                keep.push(at);
                continue;
            }
            let mut made = match r.host.made.try_lock() {
                Ok(made) => made,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    keep.push(at);
                    continue;
                }
            };
            r.host.small.store(0, Relaxed);
            SMALL_COUNTS[1].fetch_add(1, Relaxed);
            // (A copy that holds the levels its views asked for, as one made
            // small for having a copy already may: kept, not made again.)
            let asked = r.host.wanted.load(Relaxed);
            if made
                .as_ref()
                .is_some_and(|(host, _)| host.base > 0 && (asked == u32::MAX || host.base > base_level(&r.desc, asked)))
            {
                crate::texture::unstage(at as This);
                r.host.grown.store(true, Relaxed);
                if let Some(old) = made.take() {
                    REPLACED.lock().unwrap_or_else(|e| e.into_inner()).push((crate::host::moment(), old));
                }
                drop(made);
                // Its slots are due at the next pass, which makes the copy
                // with the levels their views show and shows it once its
                // upload has run (`HostHeap::texture_slot_flip`): until then
                // they show the small one.
                remade_due(r);
            }
            bytes += footprint(&r.desc).map_or(0, |f| f.size);
            grew += 1;
        }
    }
    SMALL.lock().unwrap_or_else(|e| e.into_inner()).extend(keep);
    grew
}

/// The slots of title texture `r`, whose host copy was taken out to be made
/// again with other levels, are due at the next texture pass (as if its
/// memory had been mapped again: `descriptor::host::remapped`).
#[cfg(windows)]
pub(crate) fn remade_due(r: &Resource) {
    // Its first byte alone: the slots of views that begin there. The title
    // packs other textures where its larger levels would be, and a range of
    // its whole size made theirs due as well.
    crate::descriptor::host::remapped(r.data() as usize, 1);
}

/// Whether the card may still take small copies ([`make_small`]) while it has
/// no room for whole ones: what is in use, less the free part of the texture
/// blocks (a small copy is cut from those first: `crate::pool`), under 97
/// hundredths of its budget (past the budget the system moves the card's
/// memory into the PC's). Counted without the blocks' free part, the card
/// in play stood at 99 % of its budget with 1.7 GB free in them, and not one
/// small copy was made (run lt3).
#[cfg(windows)]
pub(crate) fn small_room(memory: Option<[u64; 4]>) -> bool {
    match memory {
        Some([budget, used, ..]) => used.saturating_sub(crate::pool::texture_room()) < budget / 100 * 97,
        None => true,
    }
}

#[cfg(windows)]
pub(crate) fn textures() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<usize>> {
    TEXTURES.lock().unwrap_or_else(|e| e.into_inner())
}

/// [`textures`], or None while another thread holds the table.
#[cfg(windows)]
pub(crate) fn textures_now() -> Option<std::sync::MutexGuard<'static, std::collections::BTreeSet<usize>>> {
    match TEXTURES.try_lock() {
        Ok(all) => Some(all),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

/// For `this`, a texture made for a view the title placed in memory
/// ([`texture_at`]): the title texture the host writes that lies in the
/// same memory, if there is one of the same size, levels and layers with
/// texels of the same width. The console reads such a texture through the
/// view as it is
/// (the title packs light as R9G9B9E5 into R32_UINT textures
/// with compute shaders, which cannot write R9G9B9E5, and samples them
/// through R9G9B9E5 views placed at the textures' addresses: the sky, the
/// sky and light probes, the bounced light the lighting pass adds). On the
/// host the two are two textures and what the shaders wrote exists in one
/// of them only: the other was filled from title memory, which nothing
/// writes, so everything read through such a view was black.
/// Textures of several levels or layers count too (the screen probes'
/// light atlas has four levels, the camera's sky light cache six layers,
/// the cloud and sky tables are volumes): only textures of one level and
/// one layer were found at first, and the programs behind the others read
/// the title's unwritten memory - the sky light cache's second stage wrote
/// all zeros from a first stage that held light (run 88).
/// `VICTORY_ALIAS_COPY=0`: none is found, as before; `=1`: only textures
/// of one level and one layer, as at first.
///
/// The texture is pinned under the table's lock and handed back held: once
/// the lock is let go the title can drop its last reference, and the
/// caller's alias copy still needs it (use-after-free, or a copy from the
/// next texture at the same address). One already being released is not
/// returned. Fork PR #1336 (CwWwWwW, f8fab6fb).
#[cfg(windows)]
pub(crate) fn alias_of(this: This) -> Option<Held> {
    alias_with(this, |other| crate::object::add_ref_alive(other).then(|| Held(other))).flatten()
}

/// Match a read-only placed RGB9E5 view to the same-sized live uint target
/// whose allocation explicitly allows that SRV. Keep both identities alive
/// while a descriptor or a command list starts using the target.
#[cfg(windows)]
pub(crate) fn direct_rgb9e5_alias(this: This) -> Option<(Held, std::sync::Arc<HostTexture>)> {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R9G9B9E5_SHAREDEXP;
    if !rgb9e5_zero_copy()
        || this.is_null()
        || pc_format(resource(this).desc.format) != DXGI_FORMAT_R9G9B9E5_SHAREDEXP.0 as u32
    {
        return None;
    }
    let source = alias_of(this)?;
    let copy = host_copy(source.get())?;
    copy.rgb9e5_cast.then_some((source, copy))
}

/// Whether [`alias_of`] would find a live texture for `this`, for callers
/// that only ask: checks liveness under the table lock without bumping or
/// dropping the texture's reference count.
#[cfg(windows)]
pub(crate) fn is_aliased(this: This) -> bool {
    alias_with(this, crate::object::is_alive).unwrap_or(false)
}

/// The lookup behind [`alias_of`]: `found` runs on the texture while the
/// table's lock is still held.
#[cfg(windows)]
pub(crate) fn alias_with<R>(this: This, found: impl FnOnce(This) -> R) -> Option<R> {
    use std::sync::atomic::Ordering::Relaxed;
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if this.is_null()
        || !*ON.get_or_init(|| std::env::var_os("VICTORY_ALIAS_COPY").is_none_or(|v| v != "0"))
    {
        return None;
    }
    static WHOLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let whole =
        *WHOLE.get_or_init(|| std::env::var_os("VICTORY_ALIAS_COPY").is_none_or(|v| v != "1"));
    let r = resource(this);
    // A level count of 0 asks for a full chain: not counted here.
    let one = |d: &ResourceDesc| {
        d.dimension != BUFFER
            && d.mip_levels >= 1
            && d.depth_or_array_size >= 1
            && (whole || (d.mip_levels == 1 && d.depth_or_array_size == 1))
            && d.sample_count <= 1
    };
    if !r.host.placed.load(Relaxed) || !fills(&r.desc) || !one(&r.desc) {
        return None;
    }
    // Under the table's lock: a texture leaves it before it is freed.
    let targets = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner());
    let other = *targets.get(&(r.data() as u64))? as This;
    let o = resource(other);
    const DEPTH: u32 = 0x2;
    let same = one(&o.desc)
        && o.desc.dimension == r.desc.dimension
        && o.desc.width == r.desc.width
        && o.desc.height == r.desc.height
        && o.desc.mip_levels == r.desc.mip_levels
        && o.desc.depth_or_array_size == r.desc.depth_or_array_size
        && o.desc.flags & DEPTH == 0
        && target_format(o.desc.format) == o.desc.format
        && element(o.desc.format).is_some_and(|e| e.1 == 1 && Some(e) == element(r.desc.format));
    if !same && r.desc.sample_count <= 1 {
        // What shaders wrote there is on the card in the other texture; this
        // one is filled from title memory, which they never reached. Each
        // kind of pair is said once.
        static SAID: std::sync::Mutex<std::collections::BTreeSet<[u32; 6]>> =
            std::sync::Mutex::new(std::collections::BTreeSet::new());
        let pair = [
            r.desc.width as u32,
            r.desc.height,
            r.desc.format,
            o.desc.width as u32,
            o.desc.height,
            o.desc.format,
        ];
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if said.len() < 64 && said.insert(pair) {
            tracing::warn!(
                view = ?this,
                texture = ?other,
                "a placed texture lies where a texture the host writes does, and is not like it (width, height, format of each): {pair:?}, levels {} and {}, layers {} and {}",
                r.desc.mip_levels, o.desc.mip_levels, r.desc.depth_or_array_size, o.desc.depth_or_array_size
            );
        }
    }
    // (Still under `targets`: a texture leaves the table before it is freed.)
    same.then(|| found(other))
}

/// Says (once per kind of pair, at most 64 lines) that the texture the
/// title placed at `address` ([`texture_at`]), `this`, lies inside the
/// memory of a texture the host renders to or writes without starting
/// where that texture starts. [`alias_of`] finds only a view at the very
/// start; one placed further in (a level, a layer, a corner of an atlas) is
/// filled from title memory, which the host's writes never reach: what
/// lay there before (another texture's bytes) or zeros. Diagnostics for
/// textures that read as noise or black where the title rendered them.
#[cfg(windows)]
pub(crate) fn placed_inside_target(address: u64, this: This) {
    let hit = {
        let targets = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner());
        targets.range(..address).next_back().map(|(&start, &other)| (start, other))
    };
    let Some((start, other)) = hit else {
        return;
    };
    let (r, o) = (resource(this), resource(other as This));
    let Some(size) = footprint(&o.desc).map(|f| f.size) else {
        return;
    };
    if address >= start.saturating_add(size) {
        return;
    }
    static SAID: std::sync::Mutex<std::collections::BTreeSet<[u32; 8]>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let pair = [
        r.desc.width as u32,
        r.desc.height,
        r.desc.format,
        u32::from(r.desc.mip_levels),
        o.desc.width as u32,
        o.desc.height,
        o.desc.format,
        u32::from(o.desc.mip_levels),
    ];
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.len() < 64 && said.insert(pair) {
        tracing::warn!(
            view = ?this,
            texture = ?other,
            offset = format_args!("{:#x}", address - start),
            target_bytes = size,
            target_flags = format_args!("{:#x}", o.desc.flags),
            "a placed texture lies inside the memory of a texture the host writes, not at its start: it is filled from title memory, which the host's writes never reach (width, height, format, levels of each): {pair:?}"
        );
    }
}

/// Whether host copies are made on first use. On by default;
/// `VICTORY_LAZY_TEXTURES=0` makes each when the title creates its texture,
/// as before.
#[cfg(windows)]
pub(crate) fn lazy() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LAZY_TEXTURES").is_none_or(|v| v != "0"))
}

/// Whether a texture described by `desc` takes its contents from title
/// memory: one the host neither renders to nor writes (no target, depth or
/// unordered access flag). Its host copy can be made again from that
/// memory; any other texture's contents exist on the host alone.
#[cfg(windows)]
pub(crate) fn fills(desc: &ResourceDesc) -> bool {
    const TARGET_DEPTH_UNORDERED: u32 = 0x7;
    desc.dimension != BUFFER && desc.flags & TARGET_DEPTH_UNORDERED == 0
}

/// Whether the title fills texture `this` itself ([`fills`]).
#[cfg(windows)]
pub(crate) fn title_fills(this: This) -> bool {
    !this.is_null() && fills(&resource(this).desc)
}

/// Whether a texture described by `desc` gets its host copy when a view of
/// it is written into a view heap, instead of on its first use: one the
/// host writes through unordered access alone (no target or depth flag)
/// whose texels take `most` bytes or fewer.
///
/// A host copy is made when a list names its texture. A target or a depth
/// texture is always named, by the list that binds it. A texture written
/// through unordered access may never be: the title's programs can take
/// both the view they write and the view they read from the view heap by an
/// index they read from a buffer, and then no list names it. The terrain's
/// virtual texture does: its page table (256x256 R16_UINT, six levels) is
/// written by `terrain_indirection_texture:CS_UpdateIndirection` and read
/// by the tessellated terrain's `PS_TexturedDeferred` that way. Its slot
/// waited for a whole run and read as nothing, so every lookup gave page 0:
/// one tile of the atlas repeated over the ground next to water, and
/// changed as the title drew that page again.
///
/// The size keeps this to tables. Of the 39 such textures nothing else had
/// made after 4,200 frames at a beach, 33 were under 1 MiB (1.9 MiB
/// together, the page table among them); the other six took 91 MiB.
#[cfg(windows)]
pub(crate) fn made_with_view(desc: &ResourceDesc, most: u64) -> bool {
    const TARGET_DEPTH_UNORDERED: u32 = 0x7;
    const UNORDERED: u32 = 0x4;
    if desc.dimension == BUFFER || desc.flags & TARGET_DEPTH_UNORDERED != UNORDERED {
        return false;
    }
    let Some((bytes, block_width, block_height)) = texel_block(desc.format) else {
        return false;
    };
    let mips = mip_count(desc);
    if mips > u64::BITS {
        return false;
    }
    let (width, height) = (desc.width, u64::from(desc.height));
    let layers = u64::from(desc.depth_or_array_size.max(1));
    let samples = u64::from(desc.sample_count.max(1));
    let mut remaining = most;
    for mip in 0..mips {
        let depth = if desc.dimension == TEXTURE_3D { (layers >> mip).max(1) } else { layers };
        let size = (width >> mip).max(1).div_ceil(block_width)
            .saturating_mul((height >> mip).max(1).div_ceil(block_height))
            .saturating_mul(bytes)
            .saturating_mul(depth)
            .saturating_mul(samples);
        let Some(after) = remaining.checked_sub(size) else { return false };
        remaining = after;
    }
    true
}

/// Whether texture `this` gets its host copy when a view of it is written
/// into a view heap ([`made_with_view`]). `VICTORY_UNORDERED_NOW_KB` is the
/// most its texels take, 1024 by default; 0: none does, as before.
#[cfg(windows)]
pub(crate) fn made_with_its_view(this: This) -> bool {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let most = *MOST.get_or_init(|| {
        std::env::var("VICTORY_UNORDERED_NOW_KB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .and_then(|kb| kb.checked_mul(1024))
            .unwrap_or(1 << 20)
    });
    !this.is_null() && most > 0 && made_with_view(&resource(this).desc, most)
}

/// Whether `this` is a texture whose host copy is not made yet (and may
/// still be): a descriptor slot written with a view of it waits
/// (`crate::descriptor::make_waiting`).
#[cfg(windows)]
pub(crate) fn host_waits(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    let r = resource(this);
    let state = r.host.creation.load(std::sync::atomic::Ordering::Relaxed);
    r.desc.dimension != BUFFER
        && state != CREATION_REFUSED
        && (lazy() || state == CREATION_PRESSURED)
        && r.host.made.lock().unwrap_or_else(|e| e.into_inner()).is_none()
}

/// The host side of title texture `this`: made now if it is not there and
/// `make` says so. `None` for buffers and for textures the host refuses.
#[cfg(windows)]
pub(crate) fn hosted(this: This, make: bool) -> Option<Made> {
    hosted_with(this, make, try_host_texture).ok().flatten()
}

#[cfg(windows)]
pub(crate) fn hosted_with(
    this: This,
    make: bool,
    create: impl FnOnce(&ResourceDesc, u32, *const c_void, bool, Option<(usize, u64)>) -> TextureAllocation,
) -> Result<Option<Made>, TextureDeferred> {
    use std::sync::atomic::Ordering::Relaxed;
    let r = resource(this);
    if r.desc.dimension == BUFFER {
        return Ok(None);
    }
    let mut made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    if made.is_none() {
        let state = r.host.creation.load(Relaxed);
        if !make || state == CREATION_REFUSED {
            return Ok(None);
        }
        if state == CREATION_PRESSURED && crate::residency::upload_refused() {
            return Err(TextureDeferred);
        }
        let clear = r
            .host
            .clear
            .as_ref()
            .map_or(std::ptr::null(), |c| std::ptr::from_ref(c).cast::<c_void>());
        // Levels on demand (`crate::tiles`): a texture the title places in
        // memory and fills, of a megabyte or more, that does not hold all
        // its levels now, is made without memory and given it level by
        // level. It does not hold them all if its memory is not all
        // mapped, if the next texture starts inside its span, or if a
        // view of it starts below level 0. Every other texture, and this
        // one if the card will not have it so, is made as before.
        const TEXTURE_2D: u32 = 3;
        let mut tiled = None;
        let mut texture = None;
        let shape_fits = fills(&r.desc)
            && r.desc.dimension == TEXTURE_2D
            && r.desc.depth_or_array_size == 1
            && r.desc.mip_levels > 1
            && r.desc.sample_count <= 1;
        if shape_fits
            && r.host.placed.load(Relaxed)
            && crate::tiles::wanted()
            && (!held_per_texture() || r.host.small.load(Relaxed) == 0)
        {
            let bytes = footprint(&r.desc).map_or(0, |f| f.size);
            let start = r.data() as u64;
            // What the upload can read: a console layout, no XOR mode
            // (`crate::texture` `staging`).
            let readable = texture_layout(&r.desc).is_some_and(|t| !t.planes[0].layout.desc.swizzle.xor());
            let partly = readable
                && bytes >= crate::tiles::floor()
                && (!crate::texture::committed(r.data().cast_const(), bytes as usize)
                    || crate::descriptor::host::next_start(start, start.saturating_add(bytes)).is_some()
                    || crate::descriptor::host::first_viewed(start).is_some_and(|first| first > 0));
            let reserved = if partly { host_texture_as(&r.desc, r.host.state, clear, true) } else { None };
            let cut = reserved
                .as_ref()
                .zip(crate::host::host())
                .and_then(|(t, host)| crate::tiles::Tiled::make(&host.device, t, u32::from(r.desc.mip_levels)));
            // (Both or neither: a reserved texture the card will not cut
            // into tiles is dropped here, and the old kind is made below.)
            if cut.is_some() {
                tiled = cut;
                texture = reserved;
            }
        }
        // A tiled copy keeps the title's mip numbering. An ordinary copy
        // can start at the first level used by any of its views.
        let mut base = 0;
        if shape_fits
            && r.host.placed.load(Relaxed)
            && (held_only() || held_per_texture() && tiled.is_none())
            && !is_aliased(this)
        {
            let wanted = r.host.wanted.load(Relaxed);
            let viewed = crate::descriptor::host::first_viewed(r.data() as u64).unwrap_or(u32::MAX);
            let first = wanted.min(viewed);
            if first != u32::MAX {
                base = base_level(&r.desc, first);
            }
            // Made small for want of room ([`make_small`]): from that level
            // on (a level the host can have as level 0, as `base` is).
            base = base.max(r.host.small.load(Relaxed));
        }
        let alias = (!fills(&r.desc)).then(|| (r.data() as usize, footprint(&r.desc).map_or(0, |f| f.size)));
        let created = match texture {
            Some(texture) => Ok(Some(TextureMade { texture, aliased_rt: None, rgb9e5_cast: false })),
            None => create(&r.desc.levels_from(base), r.host.state, clear, false, alias),
        };
        let TextureMade { texture, aliased_rt, rgb9e5_cast } = match created {
            Ok(Some(texture)) => texture,
            Err(error) if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY => {
                crate::residency::allocation_error(&error);
                r.host.creation.store(CREATION_PRESSURED, Relaxed);
                return Err(TextureDeferred);
            }
            _ => {
                r.host.creation.store(CREATION_REFUSED, Relaxed);
                return Ok(None);
            }
        };
        if state == CREATION_PRESSURED {
            r.host.creation.store(0, Relaxed);
        }
        r.host.twin_tried.store(false, Relaxed);
        let state = if rgb9e5_cast {
            0 // CreateCommittedResource3 used COMMON layout.
        } else {
            crate::host::legal_state(&texture, crate::host::texture_state(r.host.state))
        };
        let mut host = match (tiled, aliased_rt) {
            (Some(tiled), _) => HostTexture::new_tiled(texture, state, tiled),
            (None, Some((fp, overflow))) => HostTexture::new_aliased_rt(texture, state, fp, overflow),
            (None, None) => HostTexture::new(texture, state),
        };
        host.rgb9e5_cast = rgb9e5_cast;
        host.base = base;
        host.grown.store(r.host.grown.swap(false, Relaxed), Relaxed);
        if base > 0 {
            HELD[0].fetch_add(1, Relaxed);
            HELD[1].fetch_add(host.bytes, Relaxed);
            HELD[3].fetch_add(footprint(&r.desc).map_or(0, |f| f.size), Relaxed);
        }
        host.filled = fills(&r.desc);
        if host.filled {
            KINDS[0].fetch_add(1, Relaxed);
            KINDS[1].fetch_add(host.bytes, Relaxed);
        }
        if r.host.gone.load(Relaxed) {
            KINDS[4].fetch_add(1, Relaxed);
            KINDS[5].fetch_add(host.bytes, Relaxed);
        }
        KINDS[6].fetch_add(1, Relaxed);
        *made = Some((std::sync::Arc::new(host), None));
        // Slots the title wrote with views of it while it had no host copy
        // are made before the next submission runs.
        crate::descriptor::texture_made(this as usize);
        // Let go by `slot_evict` (`VICTORY_SLOT_EVICT=1`) and back: counted,
        // and not taken so again for a while (memory stack by skornuta,
        // skornuta/victory-memory-stack 57fb136, GPL-3.0).
        let evicted = r.host.slot_evicted.swap(0, Relaxed);
        if evicted != 0 {
            let now = crate::host::moment();
            SLOT_EVICT[3].fetch_add(1, Relaxed);
            SLOT_EVICT[4].fetch_add(u64::from(!crate::host::long_ago(evicted, FAST_BACK_MS, 0)), Relaxed);
            SLOT_EVICT[5].fetch_add(now.wrapping_sub(evicted) & 0xffff_ffff, Relaxed);
            r.host.slot_returned.store(now.max(1), Relaxed);
        }
    }
    let now = crate::host::moment();
    if r.host.used.load(Relaxed) != now {
        r.host.used.store(now, Relaxed);
    }
    Ok(made.clone())
}
