use super::super::*;

/// Whether the slots looked at again for no write are a part of them at
/// every pass, each slot at every sixteenth (`VICTORY_HEAP_SPREAD=0`: all of
/// them at every sixteenth pass, as before).
///
/// All at once was some 115 ms on a thread that records the frame, every
/// sixteenth frame (72,000 slots; run record-1: 11 ms a pass in the lines
/// without such a pass, 22 in those of ten frames with one). A slot is
/// looked at as often as before.
pub(crate) fn heap_spread() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_SPREAD").is_none_or(|v| v != "0"))
}

pub(crate) fn idle_reclaim_due(now: u64, last: u64) -> bool {
    now.saturating_sub(last) >= 250
}

pub(crate) fn request_idle_reclaim() {
    let now = crate::host::now_ms();
    let last = LAST_IDLE_RECLAIM.load(Ordering::Relaxed);
    if idle_reclaim_due(now, last)
        && LAST_IDLE_RECLAIM
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        IDLE_RECLAIM_REQUESTED.store(true, Ordering::Relaxed);
    }
}

pub(crate) fn take_idle_reclaim_request() -> bool {
    IDLE_RECLAIM_REQUESTED.swap(false, Ordering::Relaxed)
}

/// First uploads are bounded in one window so a whole frame of faces cannot
/// commit together. The room check charges the texture's actual bytes: a
/// 12 KiB face must not reserve 64 MiB and shut out the other faces before
/// either the window or the 80% ceiling is near.
pub(crate) fn first_upload_window_ms() -> u64 {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(5000)
            .max(1)
    })
}

pub(crate) fn first_upload_window_bytes() -> u64 {
    static MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MB.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(128)
            .saturating_mul(1 << 20)
    })
}

pub(crate) fn first_upload_reserve(bytes: u64, memory: Option<[u64; 4]>, has_commit: bool) -> WindowAdmission {
    let now = crate::host::now_ms() / first_upload_window_ms();
    let cap = first_upload_window_cap(memory);
    let mut window = FIRST_UPLOAD_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    first_upload_admission(&mut window, now, bytes, cap, has_commit)
}

/// Without an explicit `VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB`, the window
/// spends the real headroom under the hard guards, not a flat 128 MiB. Each
/// upload is still checked against `room_for_first_upload`, so the 72% line
/// and 80% ceiling remain the binding limits as the window drains.
pub(crate) fn first_upload_window_cap(memory: Option<[u64; 4]>) -> u64 {
    static EXPLICIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *EXPLICIT.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB").is_some()) {
        first_upload_window_bytes()
    } else {
        crate::resource::first_upload_headroom(memory)
    }
}

/// The accounting in [`first_upload_reserve`], kept separate so a test can
/// prove that small faces do not use a 64 MiB room-check floor as their cost.
pub(crate) fn first_upload_admission(
    window: &mut (u64, u64),
    now: u64,
    bytes: u64,
    cap: u64,
    has_commit: bool,
) -> WindowAdmission {
    if window.0 != now {
        *window = (now, 0);
    }
    let Some(spent) = window.1.checked_add(bytes).filter(|&spent| spent <= cap) else {
        return WindowAdmission::Full;
    };
    if !has_commit {
        return WindowAdmission::CommitDeferred;
    }
    window.1 = spent;
    WindowAdmission::Admitted
}

/// How many frames apart a texture picked by index is looked at once a look
/// found it changed with nothing to tell of it (`VICTORY_PAINTED_EVERY=<frames>`;
/// 0 or unset: as before, by [`RECHECK_FRAMES`], and no more after the last).
///
/// Such a texture is one the title paints through another view of its pages
/// (all of 191 in a run on an RTX 3080 Ti had blocks shown elsewhere): six
/// slots, changed again and again 13 to 53 frames after their upload, the
/// next looks of the schedule after one at the next frame. Between looks it
/// was shown as it was up to 40 frames before (three seconds at 12 frames a
/// second), and after the fifth look found it as it was, until its slot was
/// written again. A look reads 48 KiB.
pub(crate) fn painted_every() -> u64 {
    static EVERY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *EVERY.get_or_init(|| std::env::var("VICTORY_PAINTED_EVERY").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0).min(120))
}

/// `at` holds a texture a look found painted ([`PAINTED_AT`]).
pub(crate) fn painted_at(at: u64) {
    let mut set = PAINTED_AT.lock().unwrap_or_else(|e| e.into_inner());
    let set = set.get_or_insert_with(Default::default);
    if set.len() >= PAINTED_AT_MOST {
        set.clear();
    }
    set.insert(at);
}

/// The wait and look count of an upload's first look: at [`painted_every`]'s
/// pace for memory found painted before ([`PAINTED_AT`]), else as given.
pub(crate) fn first_look(at: u64, wait: u64, looks: u8) -> (u64, u8) {
    if painted_every() > 0
        && PAINTED_AT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|set| set.contains(&at))
    {
        (painted_every(), PAINTED)
    } else {
        (wait, looks)
    }
}

/// Whether a pass over the textures picked by index on a full card holds
/// back the slots that need a new host copy (`VICTORY_FULL_CARD_PASS=0`:
/// no, as before: they stay due, each pass looks at the same ones again
/// and stops at the 257th). Held back, such a slot is looked at again
/// after about four seconds or as soon as the card has room, and the pass
/// goes on to the slots behind it: the ones whose host copy exists and
/// only wants bringing up to date, and the ones whose memory went (letting
/// their host copies go is what makes room). What is uploaded while the
/// card has room is the same either way.
pub(crate) fn full_card_pass() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FULL_CARD_PASS").is_none_or(|v| v != "0"))
}

/// Whether a texture that has its host copy is still brought up to date
/// while the card has no room for new ones (`VICTORY_REUPLOAD_WHEN_FULL=0`:
/// no).
pub(crate) fn reupload_when_full() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_REUPLOAD_WHEN_FULL").is_none_or(|v| v != "0"))
}

/// Whether textures picked by index are looked at again after their upload
/// (`VICTORY_HEAP_RECHECK=0`: no).
pub(crate) fn heap_recheck() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_RECHECK").is_none_or(|v| v != "0"))
}

/// `f`'s result, its time added to [`HEAP_TEXTURE_NANOS`]' place `slot`.
pub(crate) fn timed<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    HEAP_TEXTURE_NANOS[slot].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    out
}

/// `f`'s result, its time added to [`HEAP_TEXTURE_REST`]' place `slot`.
pub(crate) fn rest<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    HEAP_TEXTURE_REST[slot].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    out
}

pub(crate) fn outcome(which: usize) {
    HEAP_TEXTURE_SLOTS[which].fetch_add(1, Ordering::Relaxed);
}

/// Whether the pass over textures picked by index tells the queue what came
/// of its slots a batch at a time ([`Tells`]), and takes what the queue
/// knows of a slot looked at again with the slots due
/// (`HostHeap::texture_slots_due_known`; `VICTORY_QUEUE_BATCH=0`: each told
/// and asked at its turn, a take of the queue's lock each, as before).
pub(crate) fn queue_batch() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUEUE_BATCH").is_none_or(|v| v != "0"))
}

/// `f`'s result, its time added to [`HEAP_TEXTURE_REST`]' place 4 and to
/// [`HEAP_TEXTURE_SHOWN`]' place `which`.
pub(crate) fn shown<T>(which: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    let ns = started.elapsed().as_nanos() as u64;
    HEAP_TEXTURE_REST[4].fetch_add(ns, Ordering::Relaxed);
    HEAP_TEXTURE_SHOWN[which].fetch_add(ns, Ordering::Relaxed);
    HEAP_TEXTURE_SHOWN[3 + which].fetch_add(1, Ordering::Relaxed);
    out
}

/// `f`'s result, its time added to [`HEAP_TEXTURE_BEFORE`]' place `slot`.
pub(crate) fn before<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    HEAP_TEXTURE_BEFORE[slot].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    out
}

/// Direct and indirect bind calls dropped because a fresh descriptor table
/// could not obtain its contiguous dynamic slots, since the last report.
pub(crate) fn take_table_slot_drops() -> u64 {
    TABLE_SLOT_DROPS.swap(0, Ordering::Relaxed)
}

/// Marks the last traced draw as not run on the host.
#[cfg(feature = "diagnostics")]
pub(crate) fn dropped(pipeline: usize) {
    crate::pipeline::note_drop(pipeline as This);
    if let Some(last) = FRAME.lock().unwrap_or_else(|e| e.into_inner()).last_mut() {
        last.push_str(" DROPPED");
    }
}

pub(crate) fn dispatched() -> u64 {
    DISPATCHED.load(Ordering::Relaxed)
}

/// Resolve each descriptor once per stage. Use the same address for page
/// preparation and both words bound to the shader, including split pairs.
pub(crate) fn snapshot_view_addresses(user_data: &[UserData], mut resolve: impl FnMut(u8, u32) -> u64) -> ViewAddresses {
    let mut addresses = ViewAddresses::default();
    for u in user_data {
        let RootType::Other(kind) = u.root else { continue };
        if !(USER_VIEW_ADDRESS..=USER_VIEW_ADDRESS + 1).contains(&kind) {
            continue;
        }
        let key = (u.slot, u.dword);
        if !addresses.iter().any(|&(found, _)| found == key) {
            addresses.push((key, resolve(u.slot, u.dword)));
        }
    }
    addresses
}

/// The host address of a root view: its buffer's host copy, or for a
/// constant buffer not 256-byte aligned there (the console needs 16) a
/// copy in upload memory.
/// shortcut: a root view has no size; constant buffers are taken as 64 KiB
/// (cut at their buffer's end), other views as all that is left of their
/// buffer. (They were taken as 1 MiB: 1,452 of the 2,021 mesh vertex
/// streams of a cutscene frame reach further, and what lay past the first
/// megabyte was never brought up to date - meshes without bodies, exploded
/// triangles. `VICTORY_ROOT_VIEW_MB` sets a limit again.)
pub(crate) fn root_view(list: &HostList, address: u64, srv: bool) -> Option<u64> {
    root_view_len(list, address, srv).map(|(gpu, _)| gpu)
}

/// [`root_view`], with the bytes asked to be brought up to date (none for a
/// constant buffer copied to scratch).
pub(crate) fn root_view_len(list: &HostList, address: u64, srv: bool) -> Option<(u64, Option<u64>)> {
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let limit = *LIMIT.get_or_init(|| {
        std::env::var("VICTORY_ROOT_VIEW_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(u64::MAX, |mb| mb << 20)
    });
    let (shadow, len) = if srv {
        let shadow = crate::shadow::find(address, 1)?;
        let len = shadow.root_left(address).min(limit);
        (Some(shadow), len)
    } else {
        match crate::shadow::find_root_cbv(address)? {
            crate::shadow::RootCbv::Shadow(shadow) => {
                let len = shadow.root_left(address).min(crate::shadow::ROOT_CBV_LEN);
                (Some(shadow), len)
            }
            crate::shadow::RootCbv::Scratch(len) => (None, len),
        }
    };
    if let Some(shadow) = shadow {
        let gpu = shadow.gpu(address);
        if srv || gpu % 256 == 0 {
            shadow.refresh(list, address, len);
            #[cfg(feature = "diagnostics")]
            crate::book::root(gpu, len);
            return Some((gpu, Some(len)));
        }
    }
    if let Some((_, gpu)) = list.place_constant(address as usize, len as usize) {
        return Some((gpu, None));
    }
    list.fill_scratch(address as *const u8, len).map(|gpu| (gpu, None))
}

/// Sets root argument `slot`: whether that changed it.
pub(crate) fn set(roots: &mut Vec<Root>, slot: u32, root: Root) -> bool {
    let slot = slot as usize;
    if roots.len() <= slot {
        roots.resize(slot + 1, Root::None);
    }
    let changed = roots[slot] != root;
    roots[slot] = root;
    changed
}
