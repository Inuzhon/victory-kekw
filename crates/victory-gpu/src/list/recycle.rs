use super::*;

/// Runs `f` with the host list and draw state of a title list, if there
/// is a host GPU.
#[cfg(windows)]
pub(crate) fn with_state(
    this: This,
    f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State),
) {
    with_state_on(host_list(this), this, std::any::type_name_of_val(&f), f);
}

/// As [`with_state`], for a call that only changes what the next draw or
/// dispatch binds, which records nothing until then: not counted as a title
/// call ([`crate::host::HostList::title_call`]); an indirect execution held
/// back may still be joined if the binding stays as it was
/// ([`crate::indirect::merge`]).
#[cfg(windows)]
pub(crate) fn with_binding(this: This, f: impl FnOnce(&mut crate::draw::State)) {
    with_state_on(host_list_held(this), this, std::any::type_name_of_val(&f), |_, s| f(s));
}

/// As [`with_state`], for a call that sets state straight onto the host
/// list and records no work (viewports, scissors, targets, the topology): a
/// mesh pipeline bound stays bound (`crate::mesh_rest`), so the state set
/// between mesh dispatches binds nothing again.
#[cfg(windows)]
pub(crate) fn with_set_state(this: This, f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State)) {
    let list = host_list_held(this);
    if let Some(list) = list {
        list.title_call_keeping_mesh();
    }
    with_state_on(list, this, std::any::type_name_of_val(&f), f);
}

/// As [`with_state`], with `list`, the host list of `this` as it was taken.
/// `method`: the type name of the call's closure, which names the method
/// (`VICTORY_CALL_STATS=1`, [`crate::copystat::by_method`]).
#[cfg(windows)]
pub(crate) fn with_state_on(
    list: Option<&crate::host::HostList>,
    this: This,
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))] method: &'static str,
    f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State),
) {
    let Some(list) = list else { return };
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    // SAFETY: the title passes one of our lists.
    let state = unsafe { &(*this.cast::<List>()).state };
    f(list, &mut state.lock().unwrap_or_else(|e| e.into_inner()));
    #[cfg(feature = "diagnostics")]
    {
        crate::copystat::recorded(started);
        crate::copystat::by_method(method, started);
    }
}

/// Runs `work` at this place of title list `this`: now, or, with
/// `VICTORY_THIN=1`, when the list's calls are translated (in their order).
/// False if the list records nowhere.
#[cfg(windows)]
pub(crate) fn external(this: This, work: External) -> bool {
    if this.is_null() {
        return false;
    }
    let work = match thin::put_external(this, work) {
        Ok(()) => return true,
        Err(work) => work,
    };
    if host_list(this).is_none() {
        return false;
    }
    run_external(this, work);
    true
}

/// A hardware ray-tracing structure operation (`VICTORY_HW_RT=1`,
/// [`crate::hwrt`]) at this place of title list `this`: [`external`] work, so
/// it runs in the list's order with `VICTORY_THIN=1` and the title's binding
/// is set again after the instance remapping's dispatch. (Ported from
/// Leslie-d-a/VIctory-NVIDIA-HWRT 61e389e0, which gave it an op of its own.)
#[cfg(windows)]
pub(crate) fn record_hwrt(this: This, op: crate::hwrt::HwRtOp) {
    external(this, Box::new(move |host| crate::hwrt::execute_op(host, op)));
}

/// [`external`]'s work on the list that records `this`'s calls.
#[cfg(windows)]
pub(crate) fn run_external(this: This, work: External) {
    with_state(this, |host, state| {
        if work(host) {
            state.replay(host);
        }
    });
}

/// The submission of `lists` has run: each gives its descriptor tables'
/// slots back ([`crate::draw::State::tables_done`]). A list cut at waits
/// keeps them: its state goes with its last part.
#[cfg(windows)]
pub(crate) fn tables_done(lists: &[This]) {
    for &this in lists {
        if this.is_null() {
            continue;
        }
        // SAFETY: the title passes our lists.
        let list = unsafe { &*this.cast::<List>() };
        if list.earlier.is_empty() {
            // An attached recording can still be submitted again. Preserve
            // owners until the recycled slots are overwritten, as before.
            list.state.lock().unwrap_or_else(|e| e.into_inner()).tables_done(false);
        }
    }
}

/// The host list behind a title list, if there is a host GPU, for a call
/// that records into it: counted as a title call, which records an
/// indirect execution held back first ([`crate::host::HostList::title_call`]).
#[cfg(windows)]
pub(crate) fn host_list<'a>(this: This) -> Option<&'a crate::host::HostList> {
    let list = host_list_held(this)?;
    list.title_call();
    Some(list)
}

/// As [`host_list`], not counted as a title call and recording nothing:
/// for an indirect execution, which may join the one held back
/// ([`crate::indirect::merge`]), and for calls that only change the binding
/// ([`with_binding`]).
#[cfg(windows)]
pub(crate) fn host_list_held<'a>(this: This) -> Option<&'a crate::host::HostList> {
    if this.is_null() {
        return None;
    }
    // SAFETY: the title passes one of our lists.
    unsafe { (*this.cast::<List>()).host.as_ref() }
}

/// For the memory bench (`crate::host::membench`): the host lists idle in
/// [`IDLE`] and the scratch bytes they keep.
#[cfg(all(windows, test))]
pub(crate) fn idle() -> (usize, u64) {
    let idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
    (idle.0.len(), idle.1)
}

/// Drop old excess lists only under pressure. Recent lists and a small warm
/// reserve stay reusable; only reset, GPU-complete lists are in IDLE.
#[cfg(windows)]
pub(crate) fn trim_idle(now: u64) {
    const WARM: usize = 16;
    const REST_MS: u64 = 2_000;
    let retired = {
        let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        // Share the upstream age calculation; pressure adds a warm reserve.
        let n = stale(idle.0.iter().map(|entry| entry.2), now, REST_MS)
            .min(idle.0.len().saturating_sub(WARM));
        let retired: Vec<Idle> = idle.0.drain(..n).collect();
        idle.1 -= retired.iter().map(|entry| entry.1).sum::<u64>();
        retired
    };
    TRIMMED_LISTS.fetch_add(retired.len() as u64, std::sync::atomic::Ordering::Relaxed);
    // Releasing D3D12 objects and returning scratch must not hold the pool lock.
    drop(retired);
}

/// After how many seconds an idle list nobody took is destroyed, with its
/// command allocators: `VICTORY_LIST_POOL_IDLE_S=<seconds>`, or with
/// `VICTORY_ALLOCATOR_TRIM=1` its time (`crate::host::allocator_trim`);
/// neither: never, as before. The pool is last in, first out, so the
/// oldest entries are the surplus of a spike.
#[cfg(windows)]
pub(crate) fn idle_trim() -> Option<u64> {
    static S: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *S.get_or_init(|| {
        std::env::var("VICTORY_LIST_POOL_IDLE_S")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|&s| s > 0)
            .or_else(crate::host::allocator_trim)
    })
}

/// How many of the first of `pushed_at` (oldest first) are older than
/// `max_age` at `now`.
#[cfg(windows)]
pub(crate) fn stale(pushed_at: impl Iterator<Item = u64>, now: u64, max_age: u64) -> usize {
    pushed_at.take_while(|&t| now.saturating_sub(t) > max_age).count()
}

/// Whether host lists that have run are used again (on by default;
/// `VICTORY_LIST_POOL=0`: each is made new and thrown away, as before).
#[cfg(windows)]
pub(crate) fn pools() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIST_POOL").is_none_or(|v| v != "0"))
}

/// Whether a submitted list is left without a host list until the title
/// resets it (`VICTORY_LIST_LAZY=1`; off: it gets a new one at once, as
/// before). Every title list held one at all times, recording or not, each
/// with two command allocators that keep their largest recording over a
/// reset. Left without one, the lists the title keeps and does not reset
/// for a while hold nothing, and the pool ([`IDLE_MOST`]) caps the rest.
#[cfg(windows)]
pub(crate) fn lazy() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_LIST_LAZY").is_some_and(|v| v == "1");
        if on {
            tracing::info!("submitted lists keep no host list until their reset (VICTORY_LIST_LAZY)");
        }
        on
    })
}

/// A host list open for recording: one that has run, as a title's list is
/// after its reset, or a new one.
#[cfg(windows)]
pub(crate) fn fresh_list() -> Option<crate::host::HostList> {
    let idle = {
        let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        let taken = idle.0.pop();
        if let Some(Idle(_, bytes, _)) = &taken {
            idle.1 -= bytes;
        }
        taken
    };
    match idle {
        Some(Idle(list, _, _)) => Some(list),
        None => crate::host::host().and_then(|h| h.new_list().ok()),
    }
}

/// The host sides of lists whose submission has run (submissions are
/// waited for; `ran` names the ones it ran, by their place in `lists`):
/// what they held is let go, as before, and the host lists are reset and
/// kept for [`fresh_list`].
#[cfg(windows)]
pub(crate) fn recycle(lists: Vec<Detached>, ran: &[usize]) {
    if !pools() {
        for &i in ran {
            if let Some(item) = lists.get(i) {
                item.host.recycle_read_backs();
            }
        }
        return;
    }
    for (i, Detached { host, _uploads, _state }) in lists.into_iter().enumerate() {
        // The descriptor slots and the upload memory its commands named.
        drop(_state);
        drop(_uploads);
        if !ran.contains(&i) {
            continue;
        }
        if IDLE.lock().unwrap_or_else(|e| e.into_inner()).0.len() >= IDLE_MOST.0 {
            // Its submission has run: its prelude and read-backs serve another list.
            host.give_prelude();
            host.recycle_read_backs();
            continue;
        }
        // As the title's reset does: what the list kept for its commands
        // goes, its allocators stay.
        host.reset();
        let bytes = host.scratch_kept();
        let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        if idle.0.len() < IDLE_MOST.0 && idle.1 + bytes <= IDLE_MOST.1 {
            let now = crate::host::now_ms();
            idle.0.push(Idle(host, bytes, now));
            idle.1 += bytes;
            // With `VICTORY_ALLOCATOR_TRIM=1` (memory stack by skornuta,
            // skornuta/victory-memory-stack 57fb136, GPL-3.0): lists the
            // frames did not need for that long are destroyed, with their
            // allocators. Their submissions have run, as every idle list's.
            if let Some(secs) = idle_trim() {
                let n = stale(idle.0.iter().map(|i| i.2), now, secs * 1000);
                let gone: Vec<Idle> = idle.0.drain(..n).collect();
                idle.1 -= gone.iter().map(|i| i.1).sum::<u64>();
                TRIMMED_LISTS.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                drop(idle);
                drop(gone);
            }
        }
    }
}

/// A wait for a memory value recorded into list `this`, with waits cut
/// into lists (`crate::queue::cuts`). On the console the queue runs the
/// list up to the wait, stands there until the value is in memory, and
/// runs on; the list's bottom-of-pipe writes before the wait are done by
/// then, and other queues may be waiting for exactly those. So the
/// recording is cut here: the host list so far is closed and kept as a
/// part of its own ([`Part`]), the title's calls record into a new host
/// list from here on, and the wait stands before that one. A submission
/// then gives the queue the parts in order ([`detach_parts`]).
///
/// A wait before any work (the first call after a reset, or a wait right
/// after another) cuts nothing: it joins the waits before the current
/// host list.
/// shortcut: a bottom-of-pipe write is done when its part has run, not at
/// its place in the part: a queue waiting for it starts later than on the
/// console, never earlier, and nothing can wait for itself that way (a
/// part has no wait after its first work).
#[cfg(windows)]
pub(crate) fn cut(this: This, wait: ValueWait) {
    if this.is_null() {
        return;
    }
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time and is not submitted while it records.
    let list = unsafe { &mut *this.cast_mut().cast::<List>() };
    let Some(current) = list.host.as_ref() else {
        return;
    };
    if current.untouched() {
        list.gate.push(wait);
        return;
    }
    let Some(fresh) = fresh_list() else {
        // shortcut: without a new host list the wait stands before the part
        // it was recorded in.
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!("no host list for the part after a wait: the wait moves to the part's start"));
        list.gate.push(wait);
        return;
    };
    current.close();
    static CUTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if CUTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
        tracing::info!(parts = list.earlier.len() + 2, "a list is cut at a wait for a memory value");
    }
    if let Some(done) = list.host.replace(fresh) {
        let waits = std::mem::replace(&mut list.gate, vec![wait]);
        list.earlier.push(Part { waits, host: done });
    }
    // What the title set so far, on the new host list.
    if let Some(host) = list.host.as_ref() {
        list.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replay(host);
    }
}

/// Whether list `this` recorded a wait for a memory value (with waits cut
/// into lists).
#[cfg(windows)]
pub(crate) fn cut_list(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    // SAFETY: one of our lists, closed and submitted: nothing records
    // into it.
    let list = unsafe { &*this.cast::<List>() };
    !list.earlier.is_empty() || !list.gate.is_empty()
}


impl Detached {
pub(crate) fn host(&self) -> &crate::host::HostList {
    &self.host
}

/// Releases only dynamic descriptor slots after the host fence completes.
pub(crate) fn release_landed_slots(&mut self) {
    self._state.release_landed_slots();
}

/// Releases this list's dynamic descriptor slots once its GPU submission
/// has completed, without waiting for the full `bury_lag` allocator delay.
pub(crate) fn release_tables(&mut self) {
    // The submitted host recording was taken from the title list.
    self._state.tables_done(true);
}

/// Gives the list's scratch chunks to the next lists once its submission has landed
/// ([`crate::host::HostList::release_scratch`]), like [`Self::release_tables`].
pub(crate) fn release_scratch(&self) {
    self.host.release_scratch();
}
}


impl Noted {
pub(super) const fn new() -> Noted {
    Noted {
        last: std::sync::atomic::AtomicU64::new(0),
        any: std::sync::atomic::AtomicBool::new(false),
        seen: std::sync::Mutex::new(Vec::new()),
    }
}

/// True the first time `value` is set, for the first eight values.
pub(super) fn first(&self, value: u64) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    if self.any.load(Relaxed) && self.last.load(Relaxed) == value {
        return false;
    }
    self.last.store(value, Relaxed);
    self.any.store(true, Relaxed);
    let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() >= 8 || seen.contains(&value) {
        return false;
    }
    seen.push(value);
    true
}
}


impl ValueWait {
/// Whether the memory holds what is waited for now.
/// shortcut: the comparison codes are taken to be the comparison
/// functions' (1 never .. 8 always, value against reference); one not
/// known counts as met, and so does memory that is not mapped.
///
/// The value is read through the kernel, which reports memory that is
/// not there instead of faulting (as the copies of title memory are
/// read, `crate::host::copy_mapped`). Asking Windows first whether the
/// memory is committed (`VirtualQuery`) walks the page tables to the
/// end of the region: the title keeps these values in a 1.1 GB
/// allocation (0xd00000000), where one question took about 8 ms, and a
/// queue asks at every submission and every signal, for each queue that
/// stands at a wait (the title has five queues). That was
/// 1.0-2.2 s of every cutscene frame on the thread that submits (runs
/// 36-49: "between its submissions ... kernel"; 47 of 110 looks at
/// that thread in run 49 found it in this question).
/// `VICTORY_WAIT_ASK=1` asks first, as before.
pub(crate) fn met(&self) -> bool {
    #[cfg(all(windows, feature = "diagnostics"))]
    let started = std::time::Instant::now();
    let met = self.holds();
    #[cfg(all(windows, feature = "diagnostics"))]
    {
        use crate::copystat::{C, add};
        add(C::WaitChecks, 1);
        add(C::WaitCheckNs, started.elapsed().as_nanos() as u64);
    }
    met
}

pub(super) fn holds(&self) -> bool {
    let bytes = if self.wide { 8 } else { 4 };
    if self.address == 0 {
        return true;
    }
    static ASK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ASK.get_or_init(|| std::env::var_os("VICTORY_WAIT_ASK").is_some_and(|v| v == "1"))
        && !crate::texture::committed(self.address as *const u8, bytes)
    {
        return true;
    }
    // The low `bytes` bytes; the rest stays zero.
    let mut raw = [0u8; 8];
    if !crate::host::read_into(self.address as *const u8, &mut raw[..bytes]) {
        return true;
    }
    self.holds_for(u64::from_le_bytes(raw))
}

/// Where the value waited for is: address and bytes.
#[cfg(windows)]
pub(crate) fn place(&self) -> (usize, usize) {
    (self.address as usize, if self.wide { 8 } else { 4 })
}

/// Whether the wait is met with `value` at its address (its low half
/// for a 32-bit wait).
pub(crate) fn holds_for(&self, value: u64) -> bool {
    let (value, reference) = if self.wide {
        (value, self.reference)
    } else {
        (value & 0xFFFF_FFFF, self.reference & 0xFFFF_FFFF)
    };
    match self.comparison {
        1 => false,
        2 => value < reference,
        3 => value == reference,
        4 => value <= reference,
        5 => value > reference,
        6 => value != reference,
        7 => value >= reference,
        _ => true,
    }
}
}
