use super::*;

/// The barrier on host resources, or `None` if it names a resource the host
/// GPU does not have (buffers so far).
#[cfg(windows)]
pub(crate) fn host_barrier(list: &crate::host::HostList, b: &Barrier) -> Option<Barrier> {
    use windows::core::Interface;
    let host = |r: This| crate::resource::host_resource(r).map(|h| h.as_raw().cast_const().cast());
    match b.kind {
        0 => {
            // A split barrier's first half: its second half transitions.
            const BEGIN_ONLY: u32 = 1;
            if b.flags & BEGIN_ONLY != 0 {
                return None;
            }
            // shortcut: whole resources, from the state the list tracked
            // (`HostList::transition`); subresources are not told apart.
            let wanted = crate::host::texture_state(b.last as u32);
            let (texture, before) = list.transition(b.first, wanted)?;
            Some(Barrier {
                kind: 0,
                flags: 0,
                first: texture.as_raw().cast_const().cast(),
                second: 0xffff_ffff | (u64::from(before) << 32),
                last: u64::from(crate::host::legal_state(texture, wanted)),
            })
        }
        1 => {
            let alias = Barrier {
                first: if b.first.is_null() {
                    b.first
                } else {
                    host(b.first)?
                },
                second: if b.second == 0 {
                    0
                } else {
                    host(b.second as This)? as u64
                },
                ..*b
            };
            #[cfg(feature = "diagnostics")]
            list.note_early_rt_alias();
            Some(alias)
        }
        2 => Some(Barrier {
            first: if b.first.is_null() {
                b.first
            } else {
                // A depth texture's unordered access is its colour twin's
                // (the host gives the depth texture none): the barrier is
                // on the texture shaders write.
                match crate::resource::twin_resource(b.first) {
                    Some(twin) => twin.as_raw().cast_const().cast(),
                    None => host(b.first)?,
                }
            },
            ..*b
        }),
        _ => None,
    }
}

/// Whether a full wait recorded now in the title list `this` has anything
/// to wait for (`crate::draw::State::wait_needed`).
#[cfg(windows)]
pub(crate) fn wait_needed(this: This) -> bool {
    let mut needed = true;
    with_state(this, |list, state| needed = state.wait_needed(list));
    needed
}

/// `VICTORY_BARRIER_STATS`: the title's wait for shader writes just recorded on `this`
/// (`global`: for every resource).
#[cfg(windows)]
pub(crate) fn title_wait(this: This, global: bool) {
    // The title's wait also orders unknown producers of a mesh argument
    // buffer: only a global UAV barrier does (crate::launch).
    with_state(this, |_, state| state.title_barrier(global));
    if crate::barstat::on() {
        with_state(this, |_, state| state.bar.wait(global));
    }
}

/// `VICTORY_WAIT_SHARE=1`: a full wait of the title is left out when the
/// call recorded before it on the same host list was a full wait too, with
/// only bindings since (pipeline, tables, views, constants, fixed function
/// state): no shader ran that a second wait could order. Only in lists whose
/// calls are written down ([`thin`]), where every call between the two is
/// seen ([`thin::binds_only`]).
pub(crate) fn wait_share() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_WAIT_SHARE").as_deref() == Ok("1"))
}

/// Whether a full wait on `list` can be left out (`wait_share`). If not,
/// the one about to be recorded is noted.
#[cfg(windows)]
pub(crate) fn wait_shared(list: &crate::host::HostList) -> bool {
    use windows::core::Interface;
    let at = list.list.as_raw() as usize;
    match QUIET.get() {
        Some(q) if q == at => {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::WaitsLeftOut, 1);
            true
        }
        Some(_) => {
            QUIET.set(Some(at));
            false
        }
        None => false,
    }
}

/// `VICTORY_UAV_FOLD=1`: the unordered access barriers of one title call
/// fold into one on every resource when it has one (or names a buffer,
/// [`barrier`]), and none is kept when nothing that writes was recorded in
/// the list since our last full wait (as `VICTORY_QUIET_WAITS` for the
/// title's own). Off by default; the census is counted either way.
pub(crate) fn uav_fold() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_UAV_FOLD").as_deref() == Ok("1"))
}

/// Leaves out the unordered access barriers of `host` that `wrote` (a
/// shader, copy or clear since the last full wait) and `all` (a wait for
/// every resource asked for besides) make needless, keeping the rest in
/// order at the front. How many stay, and whether one on every resource
/// goes after them.
pub(crate) fn fold_uavs(host: &mut [Barrier], wrote: bool, all: bool) -> (usize, bool) {
    let all = wrote && (all || host.iter().any(|b| b.kind == 2 && b.first.is_null()));
    let mut n = 0;
    for i in 0..host.len() {
        if host[i].kind == 2 && (all || !wrote) {
            continue;
        }
        host[n] = host[i];
        n += 1;
    }
    (n, all)
}

/// The census of [`uav_fold`] for a call's host barriers, with a wait for
/// buffers asked for or not.
#[cfg(feature = "diagnostics")]
pub(crate) fn uav_census(host: &[Barrier], buffers: bool, wrote: bool) {
    use crate::copystat::{C, add};
    let globals = host.iter().filter(|b| b.kind == 2 && b.first.is_null()).count() as u64;
    let named = host.iter().filter(|b| b.kind == 2 && !b.first.is_null()).count() as u64;
    add(C::UavGlobals, globals);
    add(C::UavOnResources, named);
    let waits = globals + named + u64::from(buffers);
    if !wrote {
        add(C::UavQuiet, waits);
    } else if globals > 0 || buffers {
        add(C::UavFolded, waits - 1);
    }
}

/// How many of a call's host barriers stay, and whether a wait for every
/// resource goes after them: for buffers as before, or as [`uav_fold`] says.
#[cfg(windows)]
pub(crate) fn uav_waits(this: This, list: &crate::host::HostList, host: &mut [Barrier], on_buffers: bool) -> (usize, bool) {
    let named = on_buffers || host.iter().any(|b| b.kind == 2);
    let mut wrote = true;
    if named && (uav_fold() || cfg!(feature = "diagnostics")) {
        with_state(this, |list, state| wrote = state.wrote_since_wait(list));
    }
    #[cfg(feature = "diagnostics")]
    if named {
        uav_census(host, on_buffers, wrote);
    }
    if !uav_fold() {
        let all = on_buffers && wait_needed(this) && (!host.is_empty() || !wait_shared(list));
        #[cfg(feature = "diagnostics")]
        if all {
            crate::copystat::add(crate::copystat::C::WaitsForBuffers, 1);
        }
        return (host.len(), all);
    }
    let (n, all) = fold_uavs(host, wrote, on_buffers);
    let all = all && (n > 0 || !wait_shared(list));
    if all {
        with_state(this, |_, state| state.waited());
        #[cfg(feature = "diagnostics")]
        if on_buffers {
            crate::copystat::add(crate::copystat::C::WaitsForBuffers, 1);
        }
    }
    (n, all)
}

/// Returns the console's barrier "actions" (none).
pub(crate) extern "system" fn barrier(this: This, count: u32, barriers: *const Barrier) -> u32 {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && !barriers.is_null()
    {
        if count > 0 {
            with_state(this, |_, state| state.synced());
        }
        // SAFETY: the title passes `count` barriers.
        let barriers = unsafe { std::slice::from_raw_parts(barriers, count as usize) };
        // Buffers have host copies, not resources the barrier can name:
        // a barrier on one waits for every shader write before it.
        let on_buffers = barriers.iter().any(|b| {
            b.kind != 1 && !b.first.is_null() && crate::resource::buffer_bytes(b.first).is_some()
        });
        let submit = |slice: &[Barrier]| {
            if slice.iter().any(|h| h.kind == 2) {
                title_wait(this, slice.iter().any(|h| h.kind == 2 && h.first.is_null()));
            }
            if slice.is_empty() {
                return;
            }
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            const _: () = assert!(size_of::<Barrier>() == size_of::<D3D12_RESOURCE_BARRIER>());
            // SAFETY: the same layout; borrowed resource pointers, never
            // released through this slice.
            let host = unsafe {
                std::slice::from_raw_parts(
                    slice.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(),
                    slice.len(),
                )
            };
            // SAFETY: an open list and live resources.
            unsafe { crate::barstat::rb(&list.list, host) };
        };
        // With `VICTORY_NARROW_BARRIERS` (`legacy`), skip read-only buffer
        // transitions and split-barrier begins, and scope write-involving
        // buffer barriers to all overlapping host buffer copies.
        if crate::host::place::narrow_legacy() {
            let mut host: Vec<Barrier> = barriers
                .iter()
                .filter_map(|b| host_barrier(list, b))
                .collect();
            use std::sync::atomic::Ordering::Relaxed;
            use windows::Win32::Graphics::Direct3D12::*;
            use windows::core::Interface;
            const BEGIN_ONLY: u32 = 1;
            let enhanced = crate::host::host().is_some_and(crate::host::place::enhanced_barriers);
            let (mut skipped, mut narrowed, mut need_global) = (0u64, 0u64, false);
            let mut enhanced_bufs: Vec<D3D12_BUFFER_BARRIER> = Vec::new();
            let mut seen_bufs: Vec<This> = Vec::new();
            for b in barriers {
                if b.kind == 1 || b.first.is_null() {
                    continue;
                }
                let Some((data, size)) = crate::resource::buffer_bytes(b.first) else {
                    continue;
                };
                if b.kind == 0
                    && (b.flags & BEGIN_ONLY != 0
                        || !buffer_transition_needs_uav((b.second >> 32) as u32, b.last as u32))
                {
                    skipped += 1;
                    continue;
                }
                let shadows = crate::shadow::peek_overlapping(data as u64, size);
                if !shadows.is_empty() {
                    for shadow in shadows {
                        let raw = shadow.buffer.as_raw().cast_const().cast();
                        if enhanced {
                            if !seen_bufs.contains(&raw) {
                                seen_bufs.push(raw);
                                list.keep(&shadow.buffer);
                                enhanced_bufs.push(D3D12_BUFFER_BARRIER {
                                    SyncBefore: D3D12_BARRIER_SYNC_ALL,
                                    SyncAfter: D3D12_BARRIER_SYNC_ALL,
                                    AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                                    AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
                                    pResource: std::mem::ManuallyDrop::new(Some(shadow.buffer.clone())),
                                    Offset: 0,
                                    Size: u64::MAX,
                                });
                            }
                        } else if !host.iter().any(|h| h.kind == 2 && h.first == raw) {
                            list.keep(&shadow.buffer);
                            host.push(Barrier {
                                kind: 2,
                                flags: 0,
                                first: raw,
                                second: 0,
                                last: 0,
                            });
                        }
                    }
                    narrowed += 1;
                } else {
                    need_global = true;
                }
            }
            if skipped > 0 {
                crate::host::place::NARROW_STATS[4].fetch_add(skipped, Relaxed);
            }
            if narrowed > 0 {
                crate::host::place::NARROW_STATS[5].fetch_add(narrowed, Relaxed);
            }
            if !enhanced_bufs.is_empty() {
                let emitted = if let Some(list7) = list.list7() {
                    let group = [D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_BUFFER,
                        NumBarriers: enhanced_bufs.len() as u32,
                        Anonymous: D3D12_BARRIER_GROUP_0 {
                            pBufferBarriers: enhanced_bufs.as_ptr(),
                        },
                    }];
                    // SAFETY: open list; buffer resources are kept alive on `list` and in `enhanced_bufs`.
                    unsafe { list7.Barrier(&group) };
                    true
                } else {
                    false
                };
                for b in &mut enhanced_bufs {
                    // SAFETY: each entry was created with `ManuallyDrop::new(Some(clone))` once.
                    unsafe { std::mem::ManuallyDrop::drop(&mut b.pResource) };
                }
                if !emitted {
                    need_global = true;
                }
            }
            if need_global {
                host.push(UAV_BARRIER);
                crate::host::place::NARROW_STATS[6].fetch_add(1, Relaxed);
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::WaitsForBuffers, 1);
            }
            submit(&host);
        } else {
            // Every other batch goes through one list, short ones too: with
            // the second wave, a stack array for short batches made foliage
            // vanish. Seen in play, not yet understood.
            let mut host: Vec<Barrier> = barriers
                .iter()
                .filter_map(|b| host_barrier(list, b))
                .collect();
            let (kept, all) = uav_waits(this, list, &mut host, on_buffers);
            host.truncate(kept);
            if all {
                host.push(UAV_BARRIER);
            }
            submit(&host);
        }
    }
    0
}

/// Moves a title texture's host copy to `state` in the list, if needed.
#[cfg(windows)]
pub(crate) fn ensure_state(list: &crate::host::HostList, resource: This, state: u32) {
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES as State;
    if let Some((texture, before)) = list.transition(resource, state) {
        let state = crate::host::legal_state(texture, state);
        let barrier = crate::host::transition(texture, State(before as i32), State(state as i32));
        // SAFETY: an open list and a live texture.
        unsafe { crate::barstat::rb(&list.list, &[barrier]) };
    }
}


/// The waits of the submitted `lists` that are not met yet (taken from
/// them): what the console's GPU would stop at. The title orders work
/// between its queues this way (the title: the compute queue's
/// lighting passes wait for a value the graphics queue's depth pass writes
/// at the bottom of the pipe; run at once, they read a cleared depth
/// buffer and nothing was lit).
/// shortcut: a wait holds its whole list (and submission) back, not only
/// the commands after it.
pub(crate) fn unmet_waits(lists: &[This]) -> Vec<ValueWait> {
    let mut waits = VALUE_WAITS.lock().unwrap_or_else(|e| e.into_inner());
    let mut unmet = Vec::new();
    waits.retain(|&(list, wait)| {
        if !lists.iter().any(|&l| l as usize == list) {
            return true;
        }
        if !wait.met() {
            unmet.push(wait);
        }
        false
    });
    unmet
}

/// The waits each of the submitted `lists` recorded (taken from them),
/// met or not, at the list's first place in the submission.
#[cfg(windows)]
pub(crate) fn waits_by_list(lists: &[This]) -> Vec<Vec<ValueWait>> {
    let mut waits = VALUE_WAITS.lock().unwrap_or_else(|e| e.into_inner());
    let mut by = vec![Vec::new(); lists.len()];
    waits.retain(|&(list, wait)| {
        match lists.iter().position(|&l| l as usize == list) {
            Some(i) => {
                by[i].push(wait);
                false
            }
            None => true,
        }
    });
    by
}

pub(crate) fn wait_for(this: This, address: u64, comparison: u32, reference: u64, wide: bool) {
    let wait = ValueWait {
        address,
        comparison,
        reference,
        wide,
    };
    static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 12 {
        tracing::info!(
            address = format_args!("{address:#x}"),
            comparison,
            reference,
            wide,
            met = wait.met(),
            "a list waits for a memory value"
        );
    }
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(host) = host_list(this) {
        crate::capture::op(std::ptr::from_ref(host) as usize, || {
            format!(
                "WAIT VALUE at {address:#x} comparison {comparison} reference {reference:#x} wide {wide} met {}",
                wait.met()
            )
        });
    }
    // The list is cut here, and the wait stands before what follows.
    #[cfg(windows)]
    if crate::queue::cuts() {
        cut(this, wait);
        return;
    }
    VALUE_WAITS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((this as usize, wait));
}

pub(crate) extern "system" fn wait_value(this: This, address: u64, comparison: u32, reference: u64) {
    wait_for(this, address, comparison, reference, false);
}

pub(crate) extern "system" fn wait_value64(this: This, address: u64, comparison: u32, reference: u64) {
    wait_for(this, address, comparison, reference, true);
}

/// Each barrier of the groups as `(kind, [sync before, sync after, access
/// before, access after])`: barriers of all kinds begin with those four
/// (16, 64 and 40 bytes a global, texture and buffer barrier). `false` if
/// a group is not one of those kinds, and nothing more is read.
///
/// # Safety
/// `groups` holds `count` groups of the title, live for the call.
pub(crate) unsafe fn group_barriers(groups: *const u8, count: u32, mut each: impl FnMut(u32, [u32; 4])) -> bool {
    const SIZES: [usize; 3] = [16, 64, 40];
    if groups.is_null() {
        return false;
    }
    // SAFETY: the caller's.
    let groups = unsafe { std::slice::from_raw_parts(groups.cast::<Group>(), count as usize) };
    for g in groups {
        let Some(&size) = SIZES.get(g.kind as usize) else { return false };
        if g.count > 0 && g.barriers.is_null() {
            return false;
        }
        for i in 0..g.count as usize {
            // SAFETY: `count` barriers of that size, each beginning with four 32-bit values.
            each(g.kind, unsafe { g.barriers.add(i * size).cast::<[u32; 4]>().read_unaligned() });
        }
    }
    true
}

/// What the groups say of unordered access ([`GroupWrites`]).
///
/// # Safety
/// As [`group_barriers`].
pub(crate) unsafe fn group_writes(groups: *const u8, count: u32) -> GroupWrites {
    const UNORDERED: u32 = 0x10;
    let mut found = GroupWrites::Other;
    // SAFETY: the caller's.
    let known = unsafe {
        group_barriers(groups, count, |_, [_, _, before, after]| {
            if before & UNORDERED != 0 {
                found = GroupWrites::Ended;
            } else if after & UNORDERED != 0 && found == GroupWrites::Other {
                found = GroupWrites::Begun;
            }
        })
    };
    if known { found } else { GroupWrites::Ended }
}

/// Which of the title's barrier groups record a wait for every earlier
/// shader write (`VICTORY_GROUP_WAITS`): `all` of them (unset: as it was),
/// `named` (the groups that name unordered access, before or after), or
/// `ended` (only the groups that end one). With `VICTORY_AB` naming the
/// switch (diagnostics builds): `all` in its phases on, `ended` in the others.
#[cfg(windows)]
pub(crate) fn group_waits(writes: GroupWrites) -> bool {
    #[cfg(feature = "diagnostics")]
    {
        static BIT: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
        if let Some(bit) = *BIT.get_or_init(|| crate::ab::bit("VICTORY_GROUP_WAITS")) {
            return crate::ab::on(bit) || writes == GroupWrites::Ended;
        }
    }
    match group_waits_set() {
        0 => true,
        1 => writes != GroupWrites::Other,
        _ => writes == GroupWrites::Ended,
    }
}

/// `VICTORY_GROUP_WAITS`: 0 unset (`all`), 1 `named`, 2 `ended`.
#[cfg(windows)]
pub(crate) fn group_waits_set() -> u8 {
    static SET: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *SET.get_or_init(|| match std::env::var("VICTORY_GROUP_WAITS").as_deref() {
        Ok("named") => 1,
        Ok("ended") => 2,
        _ => 0,
    })
}

/// Whether a legacy buffer state transition involves a write state or `COMMON`
/// and therefore needs an ordering barrier on the host.
pub(crate) fn buffer_transition_needs_uav(before: u32, after: u32) -> bool {
    // COMMON (0), UNORDERED_ACCESS (0x8), STREAM_OUT (0x100), COPY_DEST (0x400).
    const WRITE_STATES: u32 = 0x8 | 0x100 | 0x400;
    before == 0 || after == 0 || ((before | after) & WRITE_STATES) != 0
}

/// Whether console pipeline-sync flush flags include color/depth block flushes,
/// shader execution waits, full-GPU idle, or shader cache writeback/invalidation
/// that require a host barrier. Pure front-end/PFP/KCache flushes do not.
pub(crate) fn sync_flags_need_uav(flags: u32) -> bool {
    // Color/depth block & metadata flushes (0x3F), shader partial flushes
    // (CS/VS/PS), full idle, and L1/L2 texture/shader cache writeback/invalidate bits.
    const SYNC_MASK: u32 = 0x0000_003F
        | 0x0002_0000
        | 0x0010_0000
        | 0x0100_0000
        | 0x0020_0000
        | 0x0000_0800
        | 0x0000_1000
        | 0x0000_2000
        | 0x0004_0000
        | 0x0040_0000
        | 0x0080_0000;
    flags == 0 || (flags & SYNC_MASK) != 0
}

/// Masks a title `D3D12_BARRIER_SYNC` bitfield to valid non-split PC sync bits,
/// falling back to `SYNC_ALL (1)` if unknown bits remain or the result is empty.
pub(crate) fn safe_sync(bits: u32) -> u32 {
    const KNOWN: u32 = 0x0180_FFFF;
    let masked = bits & KNOWN;
    if masked == 0 || (bits & !KNOWN & !0x8000_0000) != 0 {
        1
    } else {
        masked
    }
}

pub(crate) fn global_barrier_needs_host(sync_before: u32, sync_after: u32, access_before: u32, access_after: u32) -> bool {
    const NO_ACCESS: u32 = 0x8000_0000;
    // Any write access: RTV, UAV, DSV_WRITE, STREAM_OUT, COPY_DEST, RESOLVE_DEST, RT_AS_WRITE.
    const WRITE_ACCESS: u32 = 0x8 | 0x10 | 0x20 | 0x100 | 0x400 | 0x1000 | 0x8000;
    if sync_before == 0 || sync_after == 0 {
        return false;
    }
    // Keep COMMON (0), NO_ACCESS execution/flush barriers, and any RAW/WAR/WAW write access.
    access_before == 0
        || access_after == 0
        || access_before == NO_ACCESS
        || access_after == NO_ACCESS
        || ((access_before | access_after) & WRITE_ACCESS) != 0
}

pub(crate) fn buffer_barrier_needs_host(sync_before: u32, sync_after: u32, access_before: u32, access_after: u32) -> bool {
    const NO_ACCESS: u32 = 0x8000_0000;
    // Buffer write accesses: UAV, STREAM_OUT, COPY_DEST, RT_AS_WRITE.
    const WRITE_ACCESS: u32 = 0x10 | 0x100 | 0x400 | 0x8000;
    if sync_before == 0 || sync_after == 0 {
        return false;
    }
    // Keep COMMON (0), NO_ACCESS execution/flush barriers, and any RAW/WAR/WAW write access.
    access_before == 0
        || access_after == 0
        || access_before == NO_ACCESS
        || access_after == NO_ACCESS
        || ((access_before | access_after) & WRITE_ACCESS) != 0
}

pub(crate) fn classify_texture_barrier(
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
) -> TextureBarrierKind {
    const NO_ACCESS: u32 = 0x8000_0000;
    const UAV_ACCESS: u32 = 0x10;
    // Non-UAV texture writes: RTV, DSV_WRITE, COPY_DEST, RESOLVE_DEST.
    const NON_UAV_WRITE: u32 = 0x8 | 0x20 | 0x400 | 0x1000;
    if sync_before == 0 || sync_after == 0 {
        return TextureBarrierKind::Skip;
    }
    if access_before == NO_ACCESS
        || access_after == NO_ACCESS
        || access_before == 0
        || access_after == 0
        || ((access_before | access_after) & NON_UAV_WRITE) != 0
    {
        return TextureBarrierKind::ScopedGlobal;
    }
    if access_before == UAV_ACCESS && access_after == UAV_ACCESS {
        return TextureBarrierKind::UavOnly;
    }
    if ((access_before | access_after) & UAV_ACCESS) != 0 {
        // UAV <-> SRV / other read accesses need a full stage/cache barrier,
        // not a legacy UAV-only barrier (especially for bindless SRV reads).
        return TextureBarrierKind::ScopedGlobal;
    }
    TextureBarrierKind::Skip
}

pub(crate) fn push_scoped_global(out: &mut Vec<CompactBarrier>, sync_before: u32, sync_after: u32) {
    let sb = safe_sync(sync_before);
    let sa = safe_sync(sync_after);
    if !out.iter().any(|c| c.kind == 0 && c.sync_before == sb && c.sync_after == sa) {
        out.push(CompactBarrier {
            kind: 0,
            sync_before: sb,
            sync_after: sa,
            _pad: 0,
            resource: std::ptr::null(),
        });
    }
}

/// Classifies an enhanced `Barrier()` call while the title's `groups` pointer
/// is live on the calling thread, returning compact records for replay or
/// indicating that the call can be skipped or needs a global fallback.
pub(crate) fn pack_barrier_groups(count: u32, groups: *const u8) -> PackedGroups {
    if count == 0 {
        return PackedGroups::Skip;
    }
    if groups.is_null() || count > 256 {
        return PackedGroups::Global;
    }
    let mut out = Vec::new();
    let group_ptr = groups.cast::<TitleBarrierGroup>();
    for g in 0..count as usize {
        // SAFETY: title passed `count` barrier groups (`count <= 256`, non-null).
        let group = unsafe { group_ptr.add(g).read_unaligned() };
        if group.num == 0 {
            continue;
        }
        if group.ptr.is_null() || group.num > 4096 {
            return PackedGroups::Global;
        }
        match group.kind {
            0 => {
                let p = group.ptr.cast::<TitleGlobalBarrier>();
                for i in 0..group.num as usize {
                    // SAFETY: title passed `group.num` global barriers (`<= 4096`, non-null).
                    let b = unsafe { p.add(i).read_unaligned() };
                    if global_barrier_needs_host(b.sync_before, b.sync_after, b.access_before, b.access_after) {
                        push_scoped_global(&mut out, b.sync_before, b.sync_after);
                    }
                }
            }
            1 => {
                let p = group.ptr.cast::<TitleTextureBarrier>();
                for i in 0..group.num as usize {
                    // SAFETY: title passed `group.num` texture barriers (`<= 4096`, non-null).
                    let b = unsafe { p.add(i).read_unaligned() };
                    match classify_texture_barrier(b.sync_before, b.sync_after, b.access_before, b.access_after) {
                        TextureBarrierKind::Skip => {}
                        TextureBarrierKind::ScopedGlobal => {
                            push_scoped_global(&mut out, b.sync_before, b.sync_after);
                        }
                        TextureBarrierKind::UavOnly => {
                            if b.resource.is_null() {
                                push_scoped_global(&mut out, b.sync_before, b.sync_after);
                            } else {
                                out.push(CompactBarrier {
                                    kind: 1,
                                    sync_before: safe_sync(b.sync_before),
                                    sync_after: safe_sync(b.sync_after),
                                    _pad: 0,
                                    resource: b.resource,
                                });
                            }
                        }
                    }
                }
            }
            2 => {
                let p = group.ptr.cast::<TitleBufferBarrier>();
                for i in 0..group.num as usize {
                    // SAFETY: title passed `group.num` buffer barriers (`<= 4096`, non-null).
                    let b = unsafe { p.add(i).read_unaligned() };
                    if buffer_barrier_needs_host(b.sync_before, b.sync_after, b.access_before, b.access_after) {
                        if b.resource.is_null() {
                            return PackedGroups::Global;
                        }
                        out.push(CompactBarrier {
                            kind: 2,
                            sync_before: safe_sync(b.sync_before),
                            sync_after: safe_sync(b.sync_after),
                            _pad: 0,
                            resource: b.resource,
                        });
                    }
                }
            }
            _ => return PackedGroups::Global,
        }
    }
    if out.is_empty() {
        PackedGroups::Skip
    } else {
        PackedGroups::Narrow(out)
    }
}

/// Replays compact narrowed enhanced barriers on `this`.
#[cfg(windows)]
pub(crate) fn replay_narrow_barrier_groups(this: This, count: usize, items: *const CompactBarrier) {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::Interface;
    with_state(this, |_, state| state.synced());
    if count == 0 || items.is_null() {
        return;
    }
    let Some(list) = host_list(this) else {
        return;
    };
    // SAFETY: caller passes `count` valid `CompactBarrier` records from the thin tape or stack.
    let slice = unsafe { std::slice::from_raw_parts(items, count) };
    let enhanced = crate::host::host().is_some_and(crate::host::place::enhanced_barriers);
    let mut g = bar_scratch::take();
    let mut need_global_uav = false;
    for &b in slice {
        match b.kind {
            0 => {
                if enhanced {
                    g.globals.push(D3D12_GLOBAL_BARRIER {
                        SyncBefore: D3D12_BARRIER_SYNC(b.sync_before as i32),
                        SyncAfter: D3D12_BARRIER_SYNC(b.sync_after as i32),
                        AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                        AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
                    });
                } else {
                    need_global_uav = true;
                }
            }
            1 => {
                if crate::resource::is_aliased(b.resource) {
                    if enhanced {
                        let sb = D3D12_BARRIER_SYNC(b.sync_before as i32);
                        let sa = D3D12_BARRIER_SYNC(b.sync_after as i32);
                        if !g.globals.iter().any(|b| b.SyncBefore == sb && b.SyncAfter == sa) {
                            g.globals.push(D3D12_GLOBAL_BARRIER {
                                SyncBefore: sb,
                                SyncAfter: sa,
                                AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                                AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
                            });
                        }
                    } else {
                        need_global_uav = true;
                    }
                    continue;
                }
                let target = crate::resource::twin_resource(b.resource)
                    .or_else(|| crate::resource::host_resource(b.resource));
                if let Some(tex) = target {
                    let raw = tex.as_raw().cast_const().cast();
                    if !g.uavs.iter().any(|h| h.first == raw) {
                        list.keep(tex);
                        g.uavs.push(Barrier {
                            kind: 2,
                            flags: 0,
                            first: raw,
                            second: 0,
                            last: 0,
                        });
                    }
                } else {
                    need_global_uav = true;
                }
            }
            2 => {
                let Some((data, size)) = crate::resource::buffer_bytes(b.resource) else {
                    need_global_uav = true;
                    continue;
                };
                // The shadow tables' read locks are held here: only a clone of a
                // resource (an AddRef) is taken, never a host list's lock.
                crate::shadow::for_each_overlapping(data as u64, size, |shadow| {
                    let raw = shadow.buffer.as_raw();
                    if !g.kept.iter().any(|r| r.as_raw() == raw) {
                        g.kept.push(shadow.buffer.clone());
                    }
                });
                if g.kept.is_empty() {
                    need_global_uav = true;
                } else {
                    let bar_scratch::BarScratch { kept, buffers, seen, uavs, .. } = &mut *g;
                    for res in kept.drain(..) {
                        let raw = res.as_raw().cast_const().cast();
                        list.keep(&res);
                        if enhanced {
                            let key = (raw, b.sync_before, b.sync_after);
                            if !seen.contains(&key) {
                                seen.push(key);
                                buffers.push(D3D12_BUFFER_BARRIER {
                                    SyncBefore: D3D12_BARRIER_SYNC(b.sync_before as i32),
                                    SyncAfter: D3D12_BARRIER_SYNC(b.sync_after as i32),
                                    AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                                    AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
                                    pResource: std::mem::ManuallyDrop::new(Some(res)),
                                    Offset: 0,
                                    Size: u64::MAX,
                                });
                            }
                        } else if !uavs.iter().any(|h| h.first == raw) {
                            uavs.push(Barrier {
                                kind: 2,
                                flags: 0,
                                first: raw,
                                second: 0,
                                last: 0,
                            });
                        }
                    }
                }
            }
            _ => need_global_uav = true,
        }
        if need_global_uav {
            break;
        }
    }
    if need_global_uav {
        crate::host::place::NARROW_STATS[3].fetch_add(1, Relaxed);
        // SAFETY: the same layout; no resource named.
        let barrier = unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
        // SAFETY: an open list.
        unsafe { list.list.ResourceBarrier(&[barrier]) };
        return;
    }
    let mut emitted_enhanced = false;
    if (!g.globals.is_empty() || !g.buffers.is_empty())
        && let Some(list7) = list.list7()
    {
        let g = &mut *g;
        g.groups.clear();
        if !g.globals.is_empty() {
            g.groups.push(D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: g.globals.len() as u32,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: g.globals.as_ptr(),
                },
            });
        }
        if !g.buffers.is_empty() {
            g.groups.push(D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_BUFFER,
                NumBarriers: g.buffers.len() as u32,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pBufferBarriers: g.buffers.as_ptr(),
                },
            });
        }
        // SAFETY: open list; all buffer resources are kept alive on `list` and in `buffers`.
        unsafe { list7.Barrier(&g.groups) };
        emitted_enhanced = true;
    }
    if !emitted_enhanced && (!g.globals.is_empty() || !g.buffers.is_empty()) {
        crate::host::place::NARROW_STATS[3].fetch_add(1, Relaxed);
        // SAFETY: the same layout; no resource named.
        let barrier = unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
        // SAFETY: an open list.
        unsafe { list.list.ResourceBarrier(&[barrier]) };
        return;
    }
    if !g.uavs.is_empty() {
        // SAFETY: same layout as `D3D12_RESOURCE_BARRIER`; resources kept alive on `list`.
        let host = unsafe {
            std::slice::from_raw_parts(g.uavs.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(), g.uavs.len())
        };
        // SAFETY: open list and live resources.
        unsafe { list.list.ResourceBarrier(host) };
    }
    crate::host::place::NARROW_STATS[2].fetch_add(1, Relaxed);
}

/// The enhanced barriers `(group count, groups)`: buffer, texture and
/// global barriers with layouts instead of states. Every host use of a
/// title texture (clears, copies) moves its host copy to the state it needs
/// first, so only their ordering matters: one barrier on every shader
/// write (the title's buffer barriers order compute passes).
pub(crate) extern "system" fn barrier_groups(this: This, count: u32, groups: *const u8) {
    // The groups are read only where what they say is used: in diagnostics
    // builds, or with `VICTORY_GROUP_WAITS` set. Else every call waits, as
    // before, and nothing of them is looked at.
    #[cfg(windows)]
    let writes = if cfg!(feature = "diagnostics") || group_waits_set() != 0 {
        // SAFETY: the title's groups, for this call.
        unsafe { group_writes(groups, count) }
    } else {
        GroupWrites::Ended
    };
    // Diagnostics: counted by what they say, and left out under
    // `VICTORY_BARRIER_TEST=groups`.
    #[cfg(all(windows, feature = "diagnostics"))]
    if count > 0 {
        use crate::copystat::C;
        crate::copystat::add(C::WaitsForGroups, 1);
        crate::copystat::add(
            match writes {
                GroupWrites::Ended => C::GroupsEndWrites,
                GroupWrites::Begun => C::GroupsBeginWrites,
                GroupWrites::Other => C::GroupsOther,
            },
            1,
        );
        // SAFETY: as above.
        unsafe { group_barriers(groups, count, crate::copystat::group_barrier) };
        if crate::copystat::barrier_test() & 1 != 0 {
            return;
        }
    }
    #[cfg(windows)]
    if count > 0 {
        if crate::host::place::narrow_groups() {
            if !groups.is_null() {
                match pack_barrier_groups(count, groups) {
                    PackedGroups::Skip => {
                        with_state(this, |_, state| state.synced());
                        crate::host::place::NARROW_STATS[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                    PackedGroups::Narrow(items) => {
                        replay_narrow_barrier_groups(this, items.len(), items.as_ptr());
                        return;
                    }
                    PackedGroups::Global => {
                        crate::host::place::NARROW_STATS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            } else {
                crate::host::place::NARROW_STATS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if let Some(list) = host_list(this) {
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            with_state(this, |_, state| state.synced());
            if !crate::host::place::narrow_groups() && !group_waits(writes) {
                return;
            }
            title_wait(this, true);
            if wait_needed(this) && !wait_shared(list) {
                // SAFETY: the same layout; no resource named.
                let barrier = unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
                // SAFETY: an open list.
                unsafe { crate::barstat::rb(&list.list, &[barrier]) };
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (this, count, groups);
}

/// The bottom-of-pipe value writes `(address, value, flush, flags)`, 32 and
/// 64 bits: done when the list has run, as the GPU would. Flag 1 writes the
/// GPU timestamp instead (64-bit form), flag 2 the system timestamp.
pub(crate) extern "system" fn write32(this: This, address: u64, value: u32, _flush: u32, _flags: u32) {
    defer_write(this, address, Written::Value(u64::from(value)), 4);
    value_written(this, address, u64::from(value));
}

pub(crate) extern "system" fn write64(this: This, address: u64, value: u64, _flush: u32, flags: u32) {
    const GPU_TIMESTAMP: u32 = 1;
    const SYSTEM_TIMESTAMP: u32 = 2;
    let what = match flags {
        GPU_TIMESTAMP => Written::GpuTimestamp,
        SYSTEM_TIMESTAMP => Written::SystemTimestamp,
        _ => Written::Value(value),
    };
    defer_write(this, address, what, 8);
    if let Written::Value(value) = what {
        value_written(this, address, value);
    }
}

/// The title wrote a value at the bottom of the pipe (not a timestamp, not
/// a query result): listed (diagnostics), and with `VICTORY_CUT_WRITES=1`
/// the host list is cut right behind it, so that the value is stored when
/// the card has run the list up to there, as on the console, and not when
/// the whole list has run. Lists of other queues wait for these values
/// (the title: the compute list that builds the depth pyramid
/// waits for one, and the meshlet culling of the same frame reads that
/// pyramid). Off by default: every such write then ends a host list, and
/// each part is a submission of its own.
pub(crate) fn value_written(this: This, address: u64, value: u64) {
    #[cfg(windows)]
    {
        if address == 0 || this.is_null() {
            return;
        }
        #[cfg(not(feature = "diagnostics"))]
        let _ = value;
        #[cfg(feature = "diagnostics")]
        if let Some(host) = host_list(this) {
            crate::capture::op(std::ptr::from_ref(host) as usize, || {
                format!("WRITE VALUE at {address:#x} value {value:#x}")
            });
        }
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("VICTORY_CUT_WRITES").is_some_and(|v| v == "1"))
            || !crate::queue::cuts()
        {
            return;
        }
        // SAFETY: the title passes one of our lists; a list is recorded by
        // one thread at a time and is not submitted while it records.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        let Some(current) = list.host.as_ref() else {
            return;
        };
        let Some(fresh) = fresh_list() else {
            return;
        };
        current.close();
        if let Some(done) = list.host.replace(fresh) {
            // The part so far keeps its waits; nothing stands before the
            // next one but this part itself.
            let waits = std::mem::take(&mut list.gate);
            list.earlier.push(Part { waits, host: done });
        }
        if let Some(host) = list.host.as_ref() {
            list.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .replay(host);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, address, value);
}

pub(crate) fn defer_write(this: This, address: u64, what: Written, bytes: usize) {
    if address == 0 {
        return;
    }
    #[cfg(windows)]
    if let Some(list) = host_list(this) {
        list.defer_write(address as *mut u8, what, bytes);
        return;
    }
    let _ = this;
    // Without a host GPU nothing runs later: write now.
    what.write(address as *mut u8, bytes);
}
