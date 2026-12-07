use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(crate) const NO_BUFFERING: u32 = 0x2000_0000;
pub(crate) const RANDOM_ACCESS: u32 = 0x1000_0000;
pub(crate) const OVERLAPPED: u32 = 0x4000_0000;
/// GENERIC_WRITE, GENERIC_ALL, FILE_WRITE_DATA, FILE_APPEND_DATA.
pub(crate) const WRITES: u32 = 0x4000_0000 | 0x1000_0000 | 0x0000_0002 | 0x0000_0004;

pub(crate) fn buffered() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_FILE_BUFFERED").is_none_or(|v| v != "0");
        tracing::info!(on, "title files: read-only opens go through the host's file cache (VICTORY_FILE_BUFFERED)");
        on
    })
}

/// The flags a read-only open goes to the host with when `on`.
pub(crate) fn sent(access: u32, flags: u32, on: bool) -> u32 {
    if on && access & WRITES == 0 && flags & OVERLAPPED == 0 {
        flags & !(NO_BUFFERING | RANDOM_ACCESS)
    } else {
        flags
    }
}

/// The flags an open goes to the host with; the first open of each kind
/// of flags is logged with its path.
pub(crate) fn flags(path: &str, access: u32, flags: u32) -> u32 {
    let out = sent(access, flags, buffered());
    let read_only = access & WRITES == 0;
    static KINDS: Mutex<Vec<(u32, bool)>> = Mutex::new(Vec::new());
    let mut kinds = KINDS.lock().unwrap_or_else(|e| e.into_inner());
    let kind = (flags & 0xFFFF_0000, read_only);
    if !kinds.contains(&kind) {
        kinds.push(kind);
        tracing::info!(
            flags = format_args!("{flags:#010x}"),
            sent = format_args!("{out:#010x}"),
            access = format_args!("{access:#010x}"),
            path,
            "title file opened, the first with these flags"
        );
    }
    out
}

/// Since the last line: calls, bytes, nanoseconds in the host's
/// `ReadFile`, and of the calls those of 4 KiB or less.
pub(crate) static READS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
pub(crate) static LAST: AtomicU64 = AtomicU64::new(0);

/// A `ReadFile` of the title's, timed. A line every 2 s or more, when
/// at least 1,000 calls came since the last (the loading bursts).
pub(crate) fn read(len: u32, ns: u64) {
    READS[0].fetch_add(1, Relaxed);
    READS[1].fetch_add(u64::from(len), Relaxed);
    READS[2].fetch_add(ns, Relaxed);
    if len <= 4096 {
        READS[3].fetch_add(1, Relaxed);
    }
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let now = START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64;
    let last = LAST.load(Relaxed);
    if now.saturating_sub(last) < 2000
        || LAST.compare_exchange(last, now, Relaxed, Relaxed).is_err()
    {
        return;
    }
    let v: [u64; 4] = std::array::from_fn(|i| READS[i].swap(0, Relaxed));
    if v[0] >= 1000 {
        let secs = (now - last).max(1) as f64 / 1000.0;
        tracing::info!(
            "title ReadFile, last {secs:.1} s: {} calls ({} of 4 KiB or less), {:.1} MB, {:.0} us a call in the host's ReadFile",
            v[0],
            v[3],
            v[1] as f64 / 1e6,
            v[2] as f64 / v[0] as f64 / 1e3,
        );
    }
}

#[test]
pub(crate) fn read_only_opens_lose_no_buffering_and_random_access() {
    const READ: u32 = 0x8000_0000;
    assert_eq!(sent(READ, NO_BUFFERING, true), 0);
    assert_eq!(sent(READ, NO_BUFFERING | RANDOM_ACCESS | 0x80, true), 0x80);
    // An overlapped open keeps its flags (`ReadFileScatter` needs no buffering).
    assert_eq!(
        sent(READ, OVERLAPPED | NO_BUFFERING, true),
        OVERLAPPED | NO_BUFFERING
    );
    assert_eq!(sent(READ, NO_BUFFERING, false), NO_BUFFERING);
    // An open that may write keeps its flags.
    assert_eq!(sent(READ | 0x4000_0000, NO_BUFFERING, true), NO_BUFFERING);
    assert_eq!(sent(0x0000_0002, NO_BUFFERING, true), NO_BUFFERING);
}
