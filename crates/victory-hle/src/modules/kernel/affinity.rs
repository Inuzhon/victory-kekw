use super::*;

/// The title's thread priorities, but for the lowest two, which become
/// "below normal". Six of the title's threads run at "idle", the streaming
/// pager's among them; on the console they have what the rest of the title
/// leaves of its cores. A PC's processors are also wanted by other programs
/// and by our own workers (sixteen when pipelines are made): with every
/// one of them busy such a thread ran once in four seconds or so, when the
/// host's scheduler took pity, and the loading that waits for it with it
/// (run stream-3: loads seen to be done 1.1 s late on average, 4.8 s at
/// worst). `VICTORY_TITLE_PRIORITIES=0`: as the title sets them.
///
/// `VICTORY_STARTUP_PRIORITIES=<seconds>` (off by default) raises them for
/// the first seconds of the run only, while the title loads beside the
/// pipeline library's loads, and gives them back what they asked for after
/// (with `VICTORY_TITLE_PRIORITIES=0`; without it they stay raised). It
/// also holds every title thread at normal at most, for the whole run: the
/// process runs above normal, and a title thread at "highest" or "time
/// critical" would be level with or above the normal threads of another program
/// in the high class that must not wait for us.
pub(crate) fn title_priority(asked: i32, raise: bool, cap: bool) -> i32 {
    const IDLE: i32 = -15;
    const LOWEST: i32 = -2;
    const BELOW_NORMAL: i32 = -1;
    const NORMAL: i32 = 0;
    const TIME_CRITICAL: i32 = 15;
    match asked {
        IDLE..=LOWEST if raise => BELOW_NORMAL,
        1..=TIME_CRITICAL if cap => NORMAL,
        other => other,
    }
}

/// Whether idle and lowest asks are raised, and asks above normal held at
/// normal, `elapsed` into the run: see [`title_priority`].
pub(crate) fn priority_rules(
    as_set: bool,
    startup: Option<std::time::Duration>,
    elapsed: std::time::Duration,
) -> (bool, bool) {
    match startup {
        None => (!as_set, false),
        Some(window) => (!as_set || elapsed < window, true),
    }
}

/// `VICTORY_STARTUP_PRIORITIES`, in seconds.
pub(crate) fn startup_window() -> Option<std::time::Duration> {
    static WINDOW: std::sync::OnceLock<Option<std::time::Duration>> = std::sync::OnceLock::new();
    *WINDOW.get_or_init(|| {
        let window = std::env::var("VICTORY_STARTUP_PRIORITIES")
            .ok()?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|s| s.is_finite() && *s > 0.0)
            .map(std::time::Duration::from_secs_f64)?;
        tracing::info!(
            seconds = window.as_secs_f64(),
            "title threads raised at startup, and held at normal at most"
        );
        std::thread::Builder::new()
            .name("startup-priorities".into())
            .spawn(move || {
                std::thread::sleep(window.saturating_sub(run_time()));
                give_back_startup_raises();
            })
            .ok();
        Some(window)
    })
}

/// How long the process has run.
pub(crate) fn run_time() -> std::time::Duration {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let [mut created, mut exited, mut kernel, mut user, mut now] = [zero; 5];
    // SAFETY: plain calls on our own process, into locals.
    let ok = unsafe {
        GetSystemTimeAsFileTime(&mut now);
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    } != 0;
    if !ok {
        return std::time::Duration::ZERO;
    }
    std::time::Duration::from_nanos(ticks(now).saturating_sub(ticks(created)) * 100)
}

/// Title threads raised only by `VICTORY_STARTUP_PRIORITIES`, each with the
/// priority it asked for; `None` once they were given it back.
pub(crate) static STARTUP_RAISED: std::sync::Mutex<Option<Vec<(usize, i32)>>> =
    std::sync::Mutex::new(Some(Vec::new()));

/// Ends the startup raise: each thread it raised gets what it asked for.
pub(crate) fn give_back_startup_raises() {
    use windows_sys::Win32::Foundation::CloseHandle;
    let Some(raised) = STARTUP_RAISED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    else {
        return;
    };
    let threads = raised.len();
    for (thread, asked) in raised {
        // SAFETY: our own duplicate of the thread's handle, closed once.
        unsafe {
            windows_sys::Win32::System::Threading::SetThreadPriority(thread as _, asked);
            CloseHandle(thread as _);
        }
    }
    tracing::info!(
        threads,
        at = run_time().as_secs_f64(),
        "startup raise of title threads ended"
    );
}

/// [`title_priority`]. Each value the title asks for is logged once.
pub extern "system" fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32 {
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    static AS_SET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static ASKED: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());
    let as_set = *AS_SET
        .get_or_init(|| std::env::var_os("VICTORY_TITLE_PRIORITIES").is_some_and(|v| v == "0"));
    let startup = startup_window();
    let (mut raise, cap) = priority_rules(as_set, startup, run_time());
    if raise
        && as_set
        && title_priority(priority, true, cap) != title_priority(priority, false, cap)
    {
        // Raised for startup only: kept to be given back, unless that was
        // done already.
        let mut raised = STARTUP_RAISED.lock().unwrap_or_else(|e| e.into_inner());
        let mut kept = std::ptr::null_mut();
        // SAFETY: a duplicate of the title's handle (a real one also for
        // the current thread's pseudo handle), closed when given back.
        raise = raised.is_some()
            && unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    thread,
                    GetCurrentProcess(),
                    &mut kept,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            } != 0;
        if let Some(raised) = raised.as_mut().filter(|_| raise) {
            raised.push((kept as usize, priority));
        }
    }
    let given = title_priority(priority, raise, cap);
    let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
    if !asked.contains(&priority) {
        asked.push(priority);
        tracing::info!(
            asked = priority,
            given,
            "a title thread asks for this priority (logged once per value)"
        );
    }
    drop(asked);
    // SAFETY: the title passes a thread handle.
    unsafe { windows_sys::Win32::System::Threading::SetThreadPriority(thread, given) }
}

/// How the title's thread affinities are applied (`VICTORY_TITLE_AFFINITY`):
/// `fast` (the default) maps the title's processor numbers onto the host's
/// fastest processors first, `free` leaves the title's threads to the host's
/// scheduler, `keep` applies them as asked.
///
/// The title pins its threads by processor number, as on the console's eight
/// cores that are all alike: its busiest workers (at "highest") to 0-7, one
/// thread at "time critical" to 13 alone. On a processor with two kinds of
/// core those numbers are a mix: on an Intel Core Ultra 7 265K the fast
/// cores are 0, 1, 6-9, 18 and 19, so 0-7 held four slow ones and 13 is a
/// slow one (thread dump in the prison cell, 2026-11-27). With `fast` the
/// title's 0-7 are the eight fast cores there; where all cores are alike the
/// order is the host's own and nothing changes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TitleAffinity {
    Fast,
    Free,
    Keep,
}

pub(crate) fn title_affinity() -> TitleAffinity {
    static MODE: std::sync::OnceLock<TitleAffinity> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        match std::env::var("VICTORY_TITLE_AFFINITY")
            .ok()
            .as_deref()
            .map(str::trim)
        {
            Some("free") => TitleAffinity::Free,
            Some("keep") => TitleAffinity::Keep,
            _ => TitleAffinity::Fast,
        }
    })
}

/// The host's logical processors of group 0, fastest first: by efficiency
/// class (higher is faster), then by number; and how many are of the fastest
/// kind. `None` if they could not be read.
#[cfg(windows)]
pub(crate) fn fast_first() -> Option<(&'static [u8], usize)> {
    static ORDER: std::sync::OnceLock<Option<(Vec<u8>, usize)>> = std::sync::OnceLock::new();
    ORDER
        .get_or_init(|| {
            use windows_sys::Win32::System::SystemInformation::{
                GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION,
            };
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            let mut bytes = 0u32;
            // SAFETY: a size query, then the call into a buffer of that size.
            unsafe {
                GetSystemCpuSetInformation(
                    std::ptr::null_mut(),
                    0,
                    &mut bytes,
                    GetCurrentProcess(),
                    0,
                )
            };
            let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
            // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
            let ok = unsafe {
                GetSystemCpuSetInformation(
                    buffer.as_mut_ptr().cast(),
                    bytes,
                    &mut bytes,
                    GetCurrentProcess(),
                    0,
                )
            };
            if ok == 0 {
                return None;
            }
            let mut cores = Vec::new();
            let mut at = 0usize;
            while at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
                // SAFETY: a record inside the buffer; each says its own size.
                let info = unsafe {
                    &*(buffer
                        .as_ptr()
                        .cast::<u8>()
                        .add(at)
                        .cast::<SYSTEM_CPU_SET_INFORMATION>())
                };
                if info.Size == 0 {
                    break;
                }
                // SAFETY: the record's type is CpuSet (the only one there is).
                let set = unsafe { &info.Anonymous.CpuSet };
                if set.Group == 0 {
                    cores.push((set.LogicalProcessorIndex, set.EfficiencyClass));
                }
                at += info.Size as usize;
            }
            Some((order_fast_first(&cores), fastest(&cores)))
        })
        .as_ref()
        .map(|(order, fast)| (order.as_slice(), *fast))
}

/// Logical processor numbers ordered fastest first (stable by number), from
/// `(number, efficiency class)` pairs.
pub(crate) fn order_fast_first(cores: &[(u8, u8)]) -> Vec<u8> {
    let mut cores = cores.to_vec();
    cores.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    cores.into_iter().map(|c| c.0).collect()
}

/// How many of the host's logical processors are of its fastest kind (the
/// highest efficiency class): all of them where they are alike.
pub(crate) fn fastest(cores: &[(u8, u8)]) -> usize {
    let top = cores.iter().map(|c| c.1).max();
    cores.iter().filter(|c| Some(c.1) == top).count()
}

/// `VICTORY_TITLE_SLOW_SPREAD=1` (with the `fast` affinity): a pool of title
/// processors that lands on slow cores may run on any slow core
/// ([`spread_mask`]).
///
/// Why: the title pins its workers to pools of its processors (8-12 and 8-13,
/// masks 0x1f00 and 0x3f00), which `fast` makes five or six slow cores. Five
/// of those workers were runnable but put aside for 130-145 ms a second each,
/// by our list translators that roam the slow cores at a higher priority,
/// while the slow cores were 27-45 % idle, and the title's thread that waits
/// for them waited 340 ms a second (kernel trace of thread switches and
/// wakes, Core Ultra 7 265KF, 2026-11-29). With the pools on all twelve slow
/// cores, two in-run A/B runs of 5 minutes (`VICTORY_AB=10,` this switch, the
/// opening's house): frame time -5.3 % in the median of 20 phases against
/// the two around each (14 of 20 faster), p90 -9 % and -16 %.
pub(crate) fn title_slow_spread() -> bool {
    #[cfg(all(windows, any(feature = "ab", feature = "diagnostics")))]
    if let Some(on) = victory_gpu::ab_pick("VICTORY_TITLE_SLOW_SPREAD") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TITLE_SLOW_SPREAD").is_some_and(|v| v == "1"))
}

/// A/B builds: the title's threads and the processors each asked for (its
/// own numbers), so that a change of [`title_slow_spread`] while the title
/// runs places them again; each thread by its id, with a handle of ours.
#[cfg(all(windows, any(feature = "ab", feature = "diagnostics")))]
pub(crate) static ASKED_PROCESSORS: std::sync::Mutex<Vec<(u32, usize, usize)>> = std::sync::Mutex::new(Vec::new());

/// Notes that `thread` asked for `mask` (A/B builds), and hangs the placing
/// again on the switch's changes once.
#[cfg(all(windows, any(feature = "ab", feature = "diagnostics")))]
pub(crate) fn note_asked_processors(thread: *mut c_void, mask: usize) {
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetThreadId};
    static HUNG: std::sync::Once = std::sync::Once::new();
    HUNG.call_once(|| victory_gpu::ab_on_change(place_again));
    // SAFETY: the title's thread handle, as it passed it.
    let id = unsafe { GetThreadId(thread) };
    if id == 0 {
        return;
    }
    let mut asked = ASKED_PROCESSORS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = asked.iter_mut().find(|e| e.0 == id) {
        entry.2 = mask;
        return;
    }
    let mut kept = std::ptr::null_mut();
    // SAFETY: a duplicate of the title's handle (a real one also for the
    // current thread's pseudo handle), kept for the run.
    let ok = unsafe {
        DuplicateHandle(GetCurrentProcess(), thread, GetCurrentProcess(), &mut kept, 0, 0, DUPLICATE_SAME_ACCESS)
    } != 0;
    if ok {
        asked.push((id, kept as usize, mask));
    }
}

/// [`note_asked_processors`]: on a change of `VICTORY_TITLE_SLOW_SPREAD`, each
/// title thread is placed again as the switch now has it.
#[cfg(all(windows, any(feature = "ab", feature = "diagnostics")))]
pub(crate) fn place_again(switch: &str, spread: bool) {
    use windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY;
    use windows_sys::Win32::System::Threading::SetThreadGroupAffinity as host_set;
    if switch != "VICTORY_TITLE_SLOW_SPREAD" {
        return;
    }
    let Some((order, fast)) = fast_first() else {
        return;
    };
    let asked = ASKED_PROCESSORS.lock().unwrap_or_else(|e| e.into_inner());
    let mut placed = 0;
    for &(_, thread, mask) in asked.iter() {
        let mapped = if spread { spread_mask(mask, order, fast) } else { remap_mask(mask, order) };
        if mapped == 0 {
            continue;
        }
        let affinity = GROUP_AFFINITY { Mask: mapped, Group: 0, Reserved: [0; 3] };
        // SAFETY: our duplicate of a title thread's handle, and an affinity of ours.
        placed += usize::from(unsafe { host_set(thread as _, &affinity, std::ptr::null_mut()) } != 0);
    }
    tracing::info!(spread, threads = asked.len(), placed, "the title's threads placed again (VICTORY_TITLE_SLOW_SPREAD)");
}

/// [`remap_mask`], except that a pool of title processors (more than one)
/// past the `fast` first of `order` may run on any processor past them: on
/// the slow cores together. A thread pinned to one processor stays on its one
/// core: the title's one at "time critical", let roam the slow cores, came
/// with all five of the 130-140 ms a frame phases of two in-run A/B runs.
pub(crate) fn spread_mask(mask: usize, order: &[u8], fast: usize) -> usize {
    if mask.count_ones() < 2 {
        return remap_mask(mask, order);
    }
    let slow = order
        .iter()
        .skip(fast)
        .filter(|&&p| u32::from(p) < usize::BITS)
        .fold(0usize, |m, &p| m | 1 << p);
    let mut out = 0usize;
    for i in 0..usize::BITS as usize {
        if mask & (1 << i) == 0 {
            continue;
        }
        out |= if i >= fast && i < order.len() {
            slow
        } else {
            remap_mask(1 << i, order)
        };
    }
    out
}

/// The title's processor mask with its processor `i` taken as the `i`-th of
/// `order`; bits past `order` stay as they are.
pub(crate) fn remap_mask(mask: usize, order: &[u8]) -> usize {
    let mut out = 0usize;
    for i in 0..usize::BITS as usize {
        if mask & (1 << i) == 0 {
            continue;
        }
        let to = order.get(i).map_or(i, |&p| p as usize);
        if to < usize::BITS as usize {
            out |= 1 << to;
        }
    }
    out
}

/// [`title_affinity`].
#[cfg(windows)]
pub extern "system" fn SetThreadGroupAffinity(
    thread: *mut c_void,
    affinity: *const windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY,
    previous: *mut windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY,
) -> i32 {
    use windows_sys::Win32::System::Threading::{
        GetThreadGroupAffinity, SetThreadGroupAffinity as host_set,
    };
    let mode = title_affinity();
    if affinity.is_null() || mode == TitleAffinity::Keep {
        // SAFETY: the title's arguments, as given.
        return unsafe { host_set(thread, affinity, previous) };
    }
    if mode == TitleAffinity::Free {
        // As if it were done: the thread keeps what it has, and the title is
        // told that as before.
        if !previous.is_null() {
            // SAFETY: the title's thread handle and its out pointer.
            return unsafe { GetThreadGroupAffinity(thread, previous) };
        }
        return 1;
    }
    // SAFETY: the title passes a valid affinity to read.
    let mut asked = unsafe { *affinity };
    if asked.Group == 0
        && let Some((order, fast)) = fast_first()
    {
        let mapped = if title_slow_spread() {
            spread_mask(asked.Mask, order, fast)
        } else {
            remap_mask(asked.Mask, order)
        };
        static SAID: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if said.len() < 64 && !said.contains(&asked.Mask) {
            said.push(asked.Mask);
            tracing::info!(
                asked = format_args!("{:#x}", asked.Mask),
                given = format_args!("{mapped:#x}"),
                "a title thread asks for these processors (logged once per mask)"
            );
        }
        drop(said);
        #[cfg(any(feature = "ab", feature = "diagnostics"))]
        note_asked_processors(thread, asked.Mask);
        if mapped != 0 {
            asked.Mask = mapped;
        }
    }
    // SAFETY: the title's thread handle and out pointer, our copy of its affinity.
    unsafe { host_set(thread, &asked, previous) }
}
