use super::*;

#[cfg(windows)]
pub(crate) fn ask_flush(kind: u8) {
    FLUSH_ASKED.fetch_max(kind, std::sync::atomic::Ordering::Relaxed);
}

/// What a copy must have been idle for to go at a flush of `kind`: one only
/// its texture holds, and one that slots show (by their tables' stamps;
/// longer, as for those a copy in use does not say so itself). Never nothing:
/// a slot the card is reading at this moment must not be written.
#[cfg(windows)]
pub(crate) fn flush_idle_ms(kind: u8) -> (u64, u64) {
    if kind == FLUSH_HARD {
        (1_000, 3_000)
    } else {
        (3_000, 10_000)
    }
}

/// Gives the process's working set back to the system: what is touched again
/// comes back from memory (or the page file) by a fault each.
#[cfg(windows)]
pub(crate) fn empty_working_set() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn K32EmptyWorkingSet(process: windows_sys::Win32::Foundation::HANDLE) -> i32;
    }
    // SAFETY: this process's pseudo handle.
    unsafe { K32EmptyWorkingSet(windows_sys::Win32::System::Threading::GetCurrentProcess()) != 0 }
}

/// `VICTORY_TEXTURE_SOFT_MB`: past this many bytes of host copies of
/// textures the title fills, the sweep lets go of those idle
/// [`SOFT_IDLE_MS`] and more down to it ([`soft_keep`]). Unset: none.
/// Unlike `VICTORY_TEXTURE_BUDGET_MB` it never refuses a new copy: at 5,000
/// that limit turned the cafe black (run f-l12: 4,731 passes made none for
/// lack of room) while copies idle for seconds stayed.
pub(crate) fn soft_budget() -> Option<u64> {
    static SOFT: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *SOFT.get_or_init(|| {
        let mb = std::env::var("VICTORY_TEXTURE_SOFT_MB").ok()?.trim().parse::<u64>().ok()?;
        (mb > 0).then_some(mb << 20)
    })
}

/// The sweep's idle time and bytes at most (`kept`) with `filled` bytes of
/// copies against a soft budget of `soft`: under it as they are; over it,
/// the copies idle [`SOFT_IDLE_MS`] go down to it at least, and what the
/// card's own rule lets go as well.
pub(crate) fn soft_keep(filled: u64, soft: u64, kept: (u64, u64)) -> (u64, u64) {
    let (idle_ms, most) = kept;
    if filled <= soft {
        return kept;
    }
    let over = filled - soft;
    if idle_ms > SOFT_IDLE_MS { (SOFT_IDLE_MS, over) } else { (idle_ms, most.max(over)) }
}
