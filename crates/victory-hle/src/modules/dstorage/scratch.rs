use super::*;

/// A compressed request's source: borrowed from memory, or read from the
/// file.
pub(crate) fn read_source(request: &Request) -> Result<Held, HRESULT> {
    let size = request.source_size as usize;
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `size` bytes until completion.
        let bytes = unsafe { std::slice::from_raw_parts(request.source.cast(), size) };
        return Ok(Held::Borrowed(bytes));
    }
    let mut bytes = Scratch::zeroed(size);
    read_into_owned(request, &mut bytes.bytes)?;
    Ok(Held::Scratch(bytes))
}

/// The bytes all workers together keep in spare buffers
/// (`VICTORY_DSTORAGE_BUFFER_BUDGET`: megabytes, 256 unless set; `0`: no
/// bound). A worker per core (16 on a PC of 31 GB) keeping three buffers of
/// up to 32 MB is 1.5 GB held for the run, in a process the PC has little
/// memory left for; reuse past a few hundred megabytes between them saves
/// little (a request's buffer is faulted in again, as every buffer was before
/// the spare ones). A buffer that does not fit is freed at the end of its
/// request, as a larger read's is. What a request sees is the same: a buffer
/// is zeroed before it is used either way.
pub(crate) fn spare_budget() -> u64 {
    static MB: OnceLock<u64> = OnceLock::new();
    *MB.get_or_init(|| {
        let mb = std::env::var("VICTORY_DSTORAGE_BUFFER_BUDGET").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(256);
        tracing::info!(mb, "dstorage: spare buffers kept by the workers, all together, at most (VICTORY_DSTORAGE_BUFFER_BUDGET; 0: no bound)");
        mb
    }) << 20
}

/// Whether `more` bytes fit under `budget` beside `kept` (0: no bound).
pub(crate) fn within(kept: u64, more: u64, budget: u64) -> bool {
    budget == 0 || kept.saturating_add(more) <= budget
}

/// A spare buffer of `capacity` bytes may be kept if that leaves at most
/// `budget` bytes kept in all (0: no bound). True: it is counted as kept and
/// the caller keeps it; [`scratch_left`] is called when it leaves the spare
/// ones.
pub(crate) fn scratch_keep(kept: &AtomicU64, capacity: u64, budget: u64) -> bool {
    let mut now = kept.load(Ordering::Relaxed);
    loop {
        if !within(now, capacity, budget) {
            return false;
        }
        match kept.compare_exchange_weak(now, now + capacity, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(seen) => now = seen,
        }
    }
}

/// A spare buffer of `capacity` bytes that [`scratch_keep`] counted is not
/// kept any more (taken for a request, or dropped with its thread).
pub(crate) fn scratch_left(kept: &AtomicU64, capacity: u64) {
    kept.fetch_sub(capacity, Ordering::Relaxed);
}

pub(crate) fn buffers_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DSTORAGE_BUFFERS").is_none_or(|v| v != "0"))
}
