use super::*;

/// A write at `at` that no hook took, of the kind `kind` ([`HEAP_WRITER`],
/// [`POOL_WRITER`]), by the instruction at `rip` (the stack of the fault in
/// `context`): kept for its trace; `region` says where `at` lies, asked at its
/// writer's first fault.
pub(crate) fn traced(
    kind: u8,
    rip: usize,
    context: *const windows_sys::Win32::System::Diagnostics::Debug::CONTEXT,
    at: usize,
    region: impl FnOnce() -> Option<String>,
) {
    let frame = crate::frame::current();
    let caller = caller(context);
    let mut writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
    let w = writers
        .entry((kind, rip, caller))
        .or_insert_with(|| Writer {
            stack: Vec::new(),
            count: 0,
            recent: 0,
            blocks: Default::default(),
            first: frame,
            last: frame,
            at,
            region: region(),
        });
    // (The stack of its first few faults: walking it costs.)
    if w.count < 4 && w.stack.len() < 2 {
        w.stack = stack(context, 16);
    }
    w.count += 1;
    w.recent += 1;
    w.last = frame;
    if w.blocks.len() < 4096 {
        w.blocks.insert(at / BLOCK);
    }
}

/// The return addresses of the stack of the fault in `context`, from the
/// faulting instruction on, by the images' unwind data (the word at the stack
/// pointer where a function has none), at most `most`.
pub(crate) fn stack(
    context: *const windows_sys::Win32::System::Diagnostics::Debug::CONTEXT,
    most: usize,
) -> Vec<usize> {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        RtlLookupFunctionEntry, RtlVirtualUnwind, UNW_FLAG_NHANDLER,
    };
    let mut out = Vec::new();
    if context.is_null() {
        return out;
    }
    // SAFETY: the context the system passed for the faulting thread.
    let mut copy = unsafe { *context };
    while out.len() < most && copy.Rip != 0 {
        out.push(copy.Rip as usize);
        let mut base = 0u64;
        // SAFETY: a lookup in the loaded images' tables.
        let entry = unsafe { RtlLookupFunctionEntry(copy.Rip, &mut base, std::ptr::null_mut()) };
        if entry.is_null() {
            let mut back = 0usize;
            // SAFETY: eight bytes into a local; a stack that is not there fails the copy.
            let read = crate::host::read_into(copy.Rsp as *const u8, unsafe {
                std::slice::from_raw_parts_mut((&raw mut back).cast::<u8>(), 8)
            });
            if !read {
                break;
            }
            copy.Rip = back as u64;
            copy.Rsp += 8;
            continue;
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
    }
    out
}

/// The writers of kind `kind` no hook took, most often first: (place, caller,
/// count since the last call, in all, blocks).
pub(crate) fn writers_line(kind: u8) -> String {
    let mut writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
    let mut v: Vec<(u64, u64, usize, usize, usize)> = writers
        .iter()
        .filter(|(key, _)| key.0 == kind)
        .map(|(&(_, rip, caller), w)| (w.recent, w.count, rip, caller, w.blocks.len()))
        .collect();
    writers
        .iter_mut()
        .filter(|(key, _)| key.0 == kind)
        .for_each(|(_, w)| w.recent = 0);
    drop(writers);
    v.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    v.iter()
        .filter(|w| w.0 != 0)
        .take(12)
        .map(|&(recent, count, rip, caller, blocks)| {
            format!(
                "{} from {} {recent} ({count} in all, {blocks} blocks)",
                place(rip),
                place(caller)
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Writes the traces of the writers no hook took: the heap's
/// (`heap-writers.tsv`) and the pools' (`pool-writers.tsv` beside it, of
/// `crate::pool_hooks`).
pub fn write_trace() {
    let Some(path) = TRACE.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return;
    };
    write_trace_of(HEAP_WRITER, &path);
    write_trace_of(POOL_WRITER, &path.with_file_name("pool-writers.tsv"));
}

/// The trace of the writers of kind `kind`, to `path`: place, caller, stack,
/// count, blocks, first and last frame, and where the address it wrote lies
/// (the heap's: in a buffer of the title's too, the frame allocator's memory,
/// "tail", or not, "persistent"; the pools': which pool).
pub(crate) fn write_trace_of(kind: u8, path: &std::path::Path) {
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        usize,
        usize,
        Vec<usize>,
        u64,
        usize,
        u64,
        u64,
        usize,
        Option<String>,
    )> = WRITERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(key, _)| key.0 == kind)
        .map(|(&(_, rip, caller), w)| {
            (
                rip,
                caller,
                w.stack.clone(),
                w.count,
                w.blocks.len(),
                w.first,
                w.last,
                w.at,
                w.region.clone(),
            )
        })
        .collect();
    if rows.is_empty() {
        return;
    }
    let buffers: Vec<(u64, u64, bool)> = crate::shadow::spans()
        .into_iter()
        .filter(|s| !s.2)
        .collect();
    let mut out =
        String::from("site\tcaller\tstack\tcount\tblocks\tfirst_frame\tlast_frame\tregion\n");
    for (rip, caller, stack, count, blocks, first, last, at, region) in rows {
        let region = match region {
            Some(region) => region,
            None if buffers
                .iter()
                .any(|&(s, n, _)| (at as u64).wrapping_sub(s) < n) =>
            {
                "tail".into()
            }
            None => "persistent".into(),
        };
        let stack: Vec<String> = stack.iter().map(|&a| place(a)).collect();
        out.push_str(&format!(
            "{}\t{}\t{}\t{count}\t{blocks}\t{first}\t{last}\t{region}\n",
            place(rip),
            place(caller),
            stack.join(" < ")
        ));
    }
    if let Err(e) = std::fs::write(path, out) {
        tracing::warn!(path = %path.display(), %e, "heap hooks: the writers' trace could not be written");
    }
}
