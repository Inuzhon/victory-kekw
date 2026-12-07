use super::*;

/// A write fault at `at` from the instruction at `rip`, on a block the watch
/// guards. If it is the hooked heap's (at its address, or at another the
/// title shows the same page at), no hook took that write: it is traced and
/// taken ([`dynamic`]), or with `VICTORY_HEAP_HOOKS_STRICT=1` the process
/// stops, naming the writer, its caller and the slot.
pub(crate) fn guard_fault(
    at: usize,
    rip: usize,
    context: *const windows_sys::Win32::System::Diagnostics::Debug::CONTEXT,
) {
    let (base, len) = heap();
    if len == 0 || !HOOKED.load(Relaxed) {
        return;
    }
    let heap_at = if at.wrapping_sub(base) < len {
        Some(at)
    } else {
        crate::inplace::pages_of(at / BLOCK * BLOCK)
            .into_iter()
            .find(|page| page.wrapping_sub(base) < len)
            .map(|page| page + at % BLOCK)
    };
    let Some(heap_at) = heap_at else {
        return;
    };
    if !strict() {
        dynamic(rip, context, heap_at);
        return;
    }
    let slot = (heap_at - base) / SLOT;
    let writer = place(rip);
    let caller = place(caller(context));
    let through = if heap_at == at {
        String::new()
    } else {
        format!(" (through another address of its page, {at:#x})")
    };
    tracing::error!(
        writer,
        caller,
        slot,
        at = format_args!("{heap_at:#x}"),
        "heap hooks: a write into the hooked view heap that no hook took{through}; the process stops (VICTORY_HEAP_HOOKS=1: hook this writer, or turn the hooks off)"
    );
    crate::host::fail(format_args!(
        "heap hooks: {writer} (called from {caller}) wrote slot {slot} of the hooked view heap at {heap_at:#x}{through}, and no hook took it"
    ));
}

/// Where `address` is: a hooked store's stub, the title's image, another
/// module, or none.
pub(crate) fn place(address: usize) -> String {
    if let Some(image) = IMAGE.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if let Some(&(span, _, _)) = image
            .stubs
            .iter()
            .find(|&&(_, stub, n)| address.wrapping_sub(stub) < n)
        {
            return format!("the stub of the hooked store at title+{span:#x}");
        }
        if address.wrapping_sub(image.base) < image.size {
            return format!("title+{:#x}", address - image.base);
        }
    }
    match crate::titlewrite::place(address) {
        Some((image, offset)) => format!("{image}+{offset:#x}"),
        None => format!("{address:#x}"),
    }
}

/// The return address of the function the fault is in, by its unwind data;
/// the word at the stack pointer where it has none.
pub(crate) fn caller(
    context: *const windows_sys::Win32::System::Diagnostics::Debug::CONTEXT,
) -> usize {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        RtlLookupFunctionEntry, RtlVirtualUnwind, UNW_FLAG_NHANDLER,
    };
    if context.is_null() {
        return 0;
    }
    // SAFETY: the context the system passed for the faulting thread.
    let mut copy = unsafe { *context };
    let mut base = 0u64;
    // SAFETY: a lookup in the loaded images' tables.
    let entry = unsafe { RtlLookupFunctionEntry(copy.Rip, &mut base, std::ptr::null_mut()) };
    if entry.is_null() {
        let mut back = 0usize;
        // SAFETY: eight bytes into a local; a stack that is not there fails the copy.
        let read = crate::host::read_into(copy.Rsp as *const u8, unsafe {
            std::slice::from_raw_parts_mut((&raw mut back).cast::<u8>(), 8)
        });
        return if read { back } else { 0 };
    }
    let (mut data, mut frame) = (std::ptr::null_mut(), 0u64);
    // SAFETY: the function's own unwind data, over a copy of its context.
    unsafe {
        RtlVirtualUnwind(
            UNW_FLAG_NHANDLER,
            base,
            copy.Rip,
            entry,
            &mut copy,
            &mut data,
            &mut frame,
            std::ptr::null_mut(),
        )
    };
    copy.Rip as usize
}

/// Since the last line: slots taken as records, as no records, as given
/// back; blocks looked at, runs, takings; blocks guarded again; ranges
/// changed by others; our own writes, the title's copies into the heap; ways
/// to our view found, not found; blocks told to the watch.
pub(crate) static COUNTS: [AtomicU64; 14] = [const { AtomicU64::new(0) }; 14];
pub(crate) const RECORDS: usize = 0;
pub(crate) const OTHERS: usize = 1;
pub(crate) const FREES: usize = 2;
pub(crate) const BLOCKS: usize = 3;
pub(crate) const RUNS: usize = 4;
pub(crate) const TAKES: usize = 5;
pub(crate) const REGUARDED: usize = 6;
pub(crate) const CHANGED: usize = 7;
pub(crate) const OURS: usize = 8;
pub(crate) const COPIES: usize = 9;
pub(crate) const WAYS: usize = 10;
pub(crate) const NO_WAY: usize = 11;
pub(crate) const TOLD: usize = 12;
pub(crate) const DYNAMIC: usize = 13;

/// With the frame line: what the hooks did per frame over `frames`.
pub(crate) fn line(frames: f64) {
    if !on() {
        return;
    }
    if !working() {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::info!("heap hooks (VICTORY_HEAP_HOOKS=1): not working, the title's stores were not hooked (the launcher's log says why)"));
        return;
    }
    let c: [f64; 14] = std::array::from_fn(|i| COUNTS[i].swap(0, Relaxed) as f64 / frames);
    tracing::info!(
        "heap hooks (VICTORY_HEAP_HOOKS=1) per frame: slots taken {:.0} records, {:.0} no records, {:.0} given back; {:.1} blocks in {:.0} runs, {:.1} takings; \
         {:.2} blocks guarded again, {:.1} ranges changed by others; {:.0} records of ours, {:.0} title copies into the heap; {:.2} ways to our view found, {:.2} not; {:.1} blocks told to the watch",
        c[RECORDS],
        c[OTHERS],
        c[FREES],
        c[BLOCKS],
        c[RUNS],
        c[TAKES],
        c[REGUARDED],
        c[CHANGED],
        c[OURS],
        c[COPIES],
        c[WAYS],
        c[NO_WAY],
        c[TOLD]
    );
    // The writes no hook took, by writer: once a line, and their trace every
    // ten lines.
    let writers = writers_line(HEAP_WRITER);
    if !writers.is_empty() {
        tracing::info!(
            "heap hooks: writes no hook took, {:.1} per frame, taken and traced (VICTORY_HEAP_HOOKS_STRICT=1: stop instead): {writers}",
            c[DYNAMIC]
        );
    }
    static LINES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if LINES.fetch_add(1, Relaxed) % 10 == 9 {
        write_trace();
    }
}
