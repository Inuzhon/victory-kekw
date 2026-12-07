use super::*;

/// This thread's set.
#[inline]
pub(crate) fn bank() -> usize {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    thread_local!(static MINE: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) });
    // (Asked by the allocator too: nothing here allocates.)
    MINE.try_with(|mine| {
        if mine.get() == usize::MAX {
            mine.set(NEXT.fetch_add(1, Relaxed) % BANKS);
        }
        mine.get()
    })
    .unwrap_or(0)
}

pub(crate) fn add(c: C, n: u64) {
    COUNT[bank()].0[c as usize].fetch_add(n, Relaxed);
}

/// Counter `i`, all sets together, from now on 0.
pub(crate) fn taken(i: usize) -> u64 {
    COUNT.iter().map(|b| b.0[i].swap(0, Relaxed)).sum()
}

/// How copies run: 0 guarded (as always), 1 plain, 2 not at all.
pub(crate) fn mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_COPY_MODE").as_deref() {
        Ok("plain") => 1,
        Ok("none") => 2,
        _ => 0,
    })
}

/// `len` bytes at `src`, memory that is not watched, were copied whole in
/// `us`.
pub(crate) fn whole(src: usize, len: usize, us: u64) {
    add(C::WholeUs, us);
    let mut map = WHOLE.lock().unwrap_or_else(|e| e.into_inner());
    let e = map.get_or_insert_with(HashMap::new).entry((src, len)).or_insert((0, 0));
    e.0 += 1;
    e.1 += us;
}

/// A command took `ms` on the card (timing run). `op` is its note: the
/// kind and size first, then the pipeline in brackets, then what it binds.
pub(crate) fn command_took(op: &str, ms: f64) {
    let us = (ms * 1e3) as u64;
    let key = command_key(op);
    let mut sizes = COMMAND_SIZES.lock().unwrap_or_else(|e| e.into_inner());
    let e = sizes.get_or_insert_with(HashMap::new).entry(key.clone()).or_default();
    let e = e.entry(command_size(op)).or_insert((0, 0));
    e.0 += 1;
    e.1 += us;
    drop(sizes);
    let mut by = COMMANDS_BY_WORK.lock().unwrap_or_else(|e| e.into_inner());
    let e = by.get_or_insert_with(HashMap::new).entry(key).or_insert((0, 0, 0));
    e.0 += 1;
    e.1 += us;
    e.2 = e.2.max(us);
}

/// The size in a command's note: the words after the first, up to the
/// pipeline, without an address.
pub(crate) fn command_size(op: &str) -> String {
    let head = op.split(" | ").next().unwrap_or(op);
    let head = head.split('[').next().unwrap_or(head);
    let head = head.split(" at ").next().unwrap_or(head);
    head.split(' ').skip(1).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// What a command's note is summed under: its pipeline (`[compute ...]`,
/// `[mesh ..., pixel ...]`) with the command's first word, or without a
/// pipeline its first two words.
pub(crate) fn command_key(op: &str) -> String {
    let head = op.split(" | ").next().unwrap_or(op);
    let word = head.split(' ').next().unwrap_or("");
    match (head.find('['), head.find(']')) {
        (Some(a), Some(b)) if a < b => format!("{word} {}", &head[a..=b]),
        _ => head.split(' ').take(2).collect::<Vec<_>>().join(" "),
    }
}

/// The card was waited for `us` for a submission; `what` names it if it is
/// the longest since the last line.
pub(crate) fn card_waited(us: u64, what: impl FnOnce() -> String) {
    let (n, t) = match us {
        0..2_000 => (C::CardUnder2, C::CardUnder2Us),
        2_000..8_000 => (C::Card2To8, C::Card2To8Us),
        8_000..32_000 => (C::Card8To32, C::Card8To32Us),
        _ => (C::CardOver32, C::CardOver32Us),
    };
    add(n, 1);
    add(t, us);
    // Every submission is named (some forty a frame): the same lists run
    // every frame, and the eight longest waits of a line were one list
    // eight times.
    let text = what();
    {
        let mut by = WAITS_BY_WORK.lock().unwrap_or_else(|e| e.into_inner());
        let e = by.get_or_insert_with(HashMap::new).entry(text.clone()).or_insert((0, 0));
        e.0 += 1;
        e.1 += us;
    }
    let mut longest = LONGEST.lock().unwrap_or_else(|e| e.into_inner());
    if us > longest.0 {
        *longest = (us, text);
    }
}

/// A barrier of one of the title's groups.
pub(crate) fn group_barrier(kind: u32, values: [u32; 4]) {
    let mut seen = GROUP_BARRIERS.lock().unwrap_or_else(|e| e.into_inner());
    *seen.get_or_insert_with(HashMap::new).entry((kind, values)).or_default() += 1;
}

/// Whether an experiment on barriers is on (`VICTORY_BARRIER_TEST`): bit 0
/// for `groups` (the title's barrier groups record no wait for earlier
/// shader writes), bit 1 for `indirect` (the pass that bounds an indirect
/// command runs without its two such waits; its state changes stay), both
/// bits for `both`. `cycle` runs off, groups, indirect and both in turn,
/// `VICTORY_BARRIER_TEST_SECS` (90) each, changing only where a counter line
/// is logged, so each line was counted under the one mode it names. For
/// timing only: without the waits a shader may read what another has not
/// finished writing.
pub(crate) fn barrier_test() -> u8 {
    barrier_cycle();
    BARRIER_TEST.load(Relaxed)
}

/// The seconds each mode of `VICTORY_BARRIER_TEST=cycle` runs, and the
/// fixed mode set otherwise.
pub(crate) fn barrier_cycle() -> Option<u64> {
    static CYCLE: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *CYCLE.get_or_init(|| {
        let mode = match std::env::var("VICTORY_BARRIER_TEST").as_deref() {
            Ok("groups") => 1,
            Ok("indirect") => 2,
            Ok("both") => 3,
            Ok("cycle") => {
                let secs = std::env::var("VICTORY_BARRIER_TEST_SECS").ok().and_then(|v| v.parse().ok());
                return Some(secs.unwrap_or(90).max(1));
            }
            _ => 0,
        };
        BARRIER_TEST.store(mode, Relaxed);
        None
    })
}

/// After a counter line: the mode the next lines run under, for `cycle`.
pub(crate) fn barrier_next() {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let Some(secs) = barrier_cycle() else {
        return;
    };
    let start = *START.get_or_init(std::time::Instant::now);
    let mode = (start.elapsed().as_secs() / secs % 4) as u8;
    if BARRIER_TEST.swap(mode, Relaxed) != mode {
        tracing::info!("barrier experiment {mode} from here (cycle of {secs} s each)");
    }
}

/// `len` bytes at `src` were compared after a submission and `written` of
/// them put back into title memory.
pub(crate) fn compared(src: usize, len: usize, written: usize) {
    let mut map = COMPARED.lock().unwrap_or_else(|e| e.into_inner());
    let e = map.get_or_insert_with(HashMap::new).entry((src, len)).or_insert((0, 0));
    e.0 += 1;
    e.1 += written as u64;
}

/// A copy of `len` bytes from `src` (memory type `kind`) took `us`.
pub(crate) fn range(src: usize, len: usize, us: u64, kind: u32) {
    let mut map = RANGES.lock().unwrap_or_else(|e| e.into_inner());
    let e = map
        .get_or_insert_with(HashMap::new)
        .entry((src, len))
        .or_insert((0, 0, 0, kind));
    e.0 += 1;
    e.1 += len as u64;
    e.2 += us;
}

/// Count `i` of [`OWN`], all sets together (a block made by one thread and
/// released by another leaves one set below zero: the sum is right).
pub(crate) fn owned(i: usize) -> u64 {
    OWN.iter().fold(0u64, |sum, b| sum.wrapping_add(b.0[i].load(Relaxed)))
}

/// The class of [`OWN`] a block of `size` bytes counts in.
pub(crate) fn block_class(size: usize) -> usize {
    match size {
        0..0x1000 => 0,
        0x1000..0x1_0000 => 1,
        0x1_0000..0x10_0000 => 2,
        _ => 3,
    }
}

pub(crate) fn own(size: usize, made: bool) {
    let class = block_class(size);
    let own = &OWN[bank()].0;
    if made {
        own[class].fetch_add(size as u64, Relaxed);
        own[4 + class].fetch_add(1, Relaxed);
    } else {
        own[class].fetch_sub(size as u64, Relaxed);
        own[4 + class].fetch_sub(1, Relaxed);
    }
}

/// A block of [`BIG`] bytes or more was made at `at`, or released there.
pub(crate) fn big(at: *mut u8, size: usize, made: bool) {
    if size < BIG {
        return;
    }
    if made && size >= 64 << 20 {
        name_big(size);
    }
    for (place, bytes) in BIG_AT.iter().zip(&BIG_BYTES) {
        if made {
            if place.compare_exchange(0, at as usize, Relaxed, Relaxed).is_ok() {
                bytes.store(size as u64, Relaxed);
                return;
            }
        } else if place.load(Relaxed) == at as usize {
            bytes.store(0, Relaxed);
            place.store(0, Relaxed);
            return;
        }
    }
}

/// Logs where a block of ours of 64 MB or more is made, for the first 24:
/// the memory census lists their sizes alone (one of 401 MB in run leak3).
pub(crate) fn name_big(size: usize) {
    if NAMING_BIG.with(|n| n.replace(true)) {
        return;
    }
    static NAMED: AtomicU64 = AtomicU64::new(0);
    if NAMED.fetch_add(1, Relaxed) < 24 {
        let trace = std::backtrace::Backtrace::force_capture();
        tracing::info!(mb = size >> 20, "a block of ours of 64 MB or more made:
{trace}");
    }
    NAMING_BIG.with(|n| n.set(false));
}

/// The sizes of our own big blocks alive, largest first, in MB.
pub(crate) fn big_blocks() -> String {
    let mut sizes: Vec<u64> = BIG_BYTES.iter().map(|b| b.load(Relaxed)).filter(|&b| b != 0).collect();
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    let text: Vec<String> = sizes.iter().map(|b| format!("{:.2}", *b as f64 / (1 << 20) as f64)).collect();
    if text.is_empty() { "none".into() } else { text.join(", ") }
}
