//! The title's stores into its shader-visible view heap, hooked
//! (`VICTORY_HEAP_HOOKS=1`; `victory-gpu`'s `heap_hooks` holds the switch, the
//! journal and the guard).
//!
//! The heap's memory stays read-only, as a guard that names any writer the
//! hooks miss. Each store of [`sites`] becomes a jump to code of ours that
//! writes the same bytes through our own view of the same pages, then notes
//! the 32-byte slots it wrote in a journal: the heap's sync reads those slots
//! and no others. What a store notes ([`Note`]): a record written; other
//! bytes (the frame allocator's own lists, which share its memory); or a
//! slot handed back to the title's pool of persistent slots, whose first
//! word is then the pool's link and no record.
//!
//! The cells the code reads ([`CELLS_LEN`] bytes, `#[repr(C)]` in
//! `victory-gpu`): the heap's first byte (64 KiB aligned) and its length in
//! bytes (0: nothing is hooked, every store is done as the title does it);
//! per 64 KiB block of the heap, what to add to a title address for ours (0:
//! not known yet, asked for by a call into `victory-gpu`; 1: there is none,
//! the store goes to the title's address); a byte per slot, the note; a mark
//! per block for the sync, and one for the write watch (the heap shares
//! memory with a buffer of the title's whose copy the watch keeps), each in a
//! cache line of its own ([`LINE`] bytes); a byte that says some block was
//! marked for the watch, written only when a block's mark was not set (every
//! recording thread writing one byte would pass its line around at every
//! store).
//!
//! Every site's window is compared before any is written. A table row keeps the
//! place, the length and the BLAKE3-64 of what was there when it was made — not
//! the title's code: [`Site::window`] reads the bytes from the mapped image and
//! gives them back only when they hash to the recorded ones. If one window
//! differs (another build of the title), none is written, and the log says which.
//!
//! What a row hashes is the image as it lies before our writes reach it. The title's own
//! `tls::redirect` is the one place where the running image is not the file's: it makes every
//! TLS-array load a call of its thunk, and that call's displacement is where the page it lives
//! on landed. So a row holds no bytes such a call would change: it names the load in `tls`,
//! which takes its nine whole bytes, or its window stops before the load begins. The one row
//! of `OWN` whose window ran into a load (+0x325bbf3) does the latter, and
//! `no_row_holds_bytes_the_tls_redirect_changes` holds the tables to it.

/// Bytes of the cells the stubs read.
pub const CELLS_LEN: usize = 56;

/// Bytes between two blocks' marks.
pub const LINE: usize = 64;

/// What a hooked store says of the slots it wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Note {
    /// A descriptor record (or bytes that may be one).
    Record = 1,
    /// Bytes that are no record: the frame allocator's own lists.
    Other = 2,
    /// The slot went back to the title's pool: its first word is a link.
    Freed = 3,
    /// A link of a pool's free list into a slot just released (the pool
    /// hooks): the store is a call to `victory-gpu`, which checks the slot is
    /// free and stores through our view; nothing is noted.
    Link = 4,
}

/// An instruction of a patched span: left as it is (`Plain`, which must not
/// depend on where it is), one whose 4 bytes at `.1` are a displacement from
/// its end (`Relative`, moved to point where it pointed), or a store that is
/// hooked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Insn {
    Plain(usize),
    Relative(usize, usize),
    Store(usize, Note),
}

impl Insn {
    fn len(self) -> usize {
        match self {
            Insn::Plain(n) | Insn::Relative(n, _) | Insn::Store(n, _) => n,
        }
    }
}

/// One of the title's TLS-array loads in a window: its offset in the window and
/// the register it loads into. `crate::tls` makes such a load a call of its
/// own thunk; these two numbers say what the title had there, so a window is
/// still recognized when the image shows the call, without the title's bytes
/// kept in the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tls {
    pub at: u16,
    pub reg: u8,
}

/// The title's load of its thread's TLS array into `reg` (`mov r, gs:[58h]`),
/// made from the register alone: an instruction of the kind every such image
/// has, which [`tls_load`] recognizes. Not a place in the title's code, so it
/// is ours to write down.
fn tls_load_insn(reg: u8) -> [u8; 9] {
    [
        0x65,
        if reg >= 8 { 0x4c } else { 0x48 },
        0x8b,
        0x04 | (reg & 7) << 3,
        0x25,
        0x58,
        0,
        0,
        0,
    ]
}

/// A place in the title's code: the window compared (its offset in the image,
/// its length and the BLAKE3-64 of its bytes), the span in it that is replaced
/// (from `span`, the lengths of `insns`), and whether the flags the span leaves
/// are read after it (then the stub keeps them). The title's bytes are not in
/// the table: [`Site::window`] reads them from the mapped image and gives them
/// back only when they are the recorded ones.
#[derive(Debug, Clone, Copy)]
pub struct Site {
    pub name: &'static str,
    pub window: usize,
    pub len: u16,
    pub digest: u64,
    pub tls: &'static [Tls],
    pub span: usize,
    pub insns: &'static [Insn],
    pub flags_live: bool,
}

impl Site {
    fn span_len(&self) -> usize {
        self.insns.iter().map(|i| i.len()).sum()
    }

    /// What a window is in these tables: the low eight bytes of its
    /// BLAKE3-256 digest, little-endian. Long enough to tell one build of the
    /// title from another, which is all a table is asked to tell.
    pub fn tag(bytes: &[u8]) -> u64 {
        let digest = blake3::hash(bytes);
        u64::from_le_bytes(digest.as_bytes()[..8].try_into().unwrap())
    }

    /// The bytes the row stands for, taken from `there` (the image's bytes at
    /// the site's window, as many as the row's `len`). None when the image
    /// shows anything else — a build of the title this table was not made for,
    /// of which nothing is patched.
    ///
    /// A load of the title's TLS array is the one place where the image may
    /// differ and still be the title's, because `crate::tls` turns those into
    /// calls of its thunk wherever it finds them. Such a call is put back as
    /// the load the row names, so what comes out here are the title's own
    /// bytes and the stubs are made of what they were made of before.
    pub fn window(&self, there: &[u8]) -> Option<Vec<u8>> {
        recorded(self.len, self.digest, self.tls, there)
    }
}

/// The bytes a table row records, read from `there`: the image's bytes at the row's window,
/// as many as its `len`. None when the image shows anything else. [`Site::window`]'s rules,
/// given the row's parts one by one, for the pool hooks' places — which are windows of their
/// own and not sites.
fn recorded(len: u16, digest: u64, tls: &[Tls], there: &[u8]) -> Option<Vec<u8>> {
    if there.len() != usize::from(len) {
        return None;
    }
    let mut bytes = there.to_vec();
    for t in tls {
        let (at, load) = (usize::from(t.at), tls_load_insn(t.reg));
        match bytes.get(at..at + load.len()) {
            Some(here) if here == load => {}
            Some(here) if tls_call(here, 0).is_some() => {
                bytes[at..at + load.len()].copy_from_slice(&load);
            }
            _ => return None,
        }
    }
    (Site::tag(&bytes) == digest).then_some(bytes)
}

const RECORD5: &[Insn] = &[Insn::Store(5, Note::Record)];
const RECORD6: &[Insn] = &[Insn::Store(6, Note::Record)];

/// The stores of game_scarlett_master.exe 1.0.2.1 (image offsets) that write
/// its view heap, as far as the guard has named them.
///
/// - The six record stores of the table fillers (+0x4d9efd0 graphics,
///   +0x4eec8e0 compute), as renderer port #2 has them (`descriptor_sites`):
///   `vmovups [table + slot], ymm0`, flags set again by the `cmp` after.
/// - +0x18849c and its copy +0x2474afc: a 24-byte node the frame allocator
///   (+0x4d9f400) just handed out is pushed on the list of the allocator's
///   page it lies in (`mov rdx, [header + 48h]; mov [node], rdx`). The node
///   lies in the heap's memory, as everything the frame allocator hands out
///   does; it is no record. The load before the store is part of the span.
/// - +0x4fb05b8: a slot of the pool of persistent slots (the first megabytes
///   of the heap, where views made by calls live) goes back to the pool: its
///   first word becomes the index of the next free one (`mov [slot], edx`),
///   then a `lock cmpxchg` makes it the head. The `mov rax, rdx` after is part
///   of the span; the `and` after that sets the flags.
/// - +0x4e9b4e2: a 24-byte node `{0, object, value}` of the frame
///   allocator's, in two spans: the first two stores (a call follows, after
///   which no flag is read), then the `add` and the third store (a jump
///   follows: the flags are kept).
/// - The writers the lane book saw open the heap's blocks next (four records
///   at once in the graphics table filler; objects, matrices and entries the
///   frame allocator's users fill): every store into the same object in a
///   span, each said at its site in [`OWN`].
pub fn sites() -> Vec<Site> {
    let mut all: Vec<Site> = crate::descriptor_sites::SITES
        .iter()
        .enumerate()
        .map(|(n, s)| Site {
            name: [
                "records, graphics 1",
                "records, graphics 2",
                "records, graphics 3",
                "records, compute 1",
                "records, compute 2",
                "records, compute 3",
            ][n],
            window: s.window,
            len: s.len,
            digest: s.digest,
            tls: s.tls,
            span: s.store,
            insns: if s.store_len == 5 { RECORD5 } else { RECORD6 },
            flags_live: false,
        })
        .collect();
    all.extend(OWN);
    all.extend(frame_users::sites());
    all
}

/// The stores of the frame allocator's users, made by a generator from the
/// title's code (see the file).
mod own;
mod store;
mod asm;
mod hook;

pub(crate) use own::*;
pub(crate) use store::*;
pub(crate) use asm::*;
pub(crate) use hook::*;

mod frame_users;

/// The pool hooks' places, made by a script from the title's code.
mod pool_users;

/// What became of a site that was hooked: its span in the image, and its
/// stub's code (address, bytes).
#[derive(Debug, Clone, Copy)]
pub struct Hooked {
    pub name: &'static str,
    pub span: usize,
    pub stub: usize,
    pub len: usize,
}

/// Hooks every site of `sites` in the image at `base` (`size` bytes), or
/// none: the stubs read the cells at `cells` and ask `resolve` for a block's
/// way to our view. What each became, or why none was hooked (a site whose
/// window differs is named with its place, its length and the tag found there,
/// never with the title's bytes).
///
/// # Safety
/// The image stays mapped and no thread runs its code yet; `cells` and
/// `resolve` stay valid for as long as the image runs.
#[cfg(windows)]
pub unsafe fn apply(
    base: usize,
    size: usize,
    cells: usize,
    resolve: usize,
    sites: &[Site],
) -> Result<(Vec<Hooked>, usize), String> {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut differ = Vec::new();
    for site in sites {
        let len = usize::from(site.len);
        if site.window.checked_add(len).is_none_or(|end| end > size)
            || site.span + site.span_len() > len
            || site.span_len() < 5
        {
            return Err(format!(
                "{} (title+{:#x}) is not a span of the image",
                site.name, site.window
            ));
        }
        // SAFETY: inside the mapped image (checked above).
        let there = unsafe { std::slice::from_raw_parts((base + site.window) as *const u8, len) };
        if site.window(there).is_none() {
            differ.push(format!(
                "{} (title+{:#x}: {} bytes whose BLAKE3-64 is {:016x}, not the recorded {:016x})",
                site.name,
                site.window,
                len,
                Site::tag(there),
                site.digest
            ));
        }
    }
    if !differ.is_empty() {
        return Err(format!(
            "the title's bytes differ at {} of {} places (another build?): {}",
            differ.len(),
            sites.len(),
            differ.join(", ")
        ));
    }
    if !std::is_x86_feature_detected!("avx") {
        return Err("the CPU has no AVX, which the stubs keep the vector registers with".into());
    }
    // No two spans meet. (Named with their places: the generator's sites share one name, and
    // it is the place that says which store is meant.)
    let mut spans: Vec<(usize, usize, &str, usize)> = sites
        .iter()
        .map(|s| (s.window + s.span, s.window + s.span + s.span_len(), s.name, s.window))
        .collect();
    spans.sort_unstable();
    if let Some(w) = spans.windows(2).find(|w| w[1].0 < w[0].1) {
        return Err(format!(
            "{} (title+{:#x}) and {} (title+{:#x}) overlap",
            w[0].2, w[0].3, w[1].2, w[1].3
        ));
    }
    // The mirror of the heap's place (16 bytes), the call, then the stubs.
    let place = room(base, AREA).ok_or("no room for code near the title's")?;
    let mirror = place;
    let slow_at = place + 64;
    let slow = slow(slow_at, resolve).ok_or("the call's code could not be made")?;
    let mut used = (64 + slow.len()).next_multiple_of(16);
    let mut made: Vec<(Hooked, Vec<u8>, [u8; 5])> = Vec::new();
    for site in sites {
        let at = base + site.window + site.span;
        let to = place + used;
        // SAFETY: inside the mapped image (checked above).
        let there = unsafe {
            std::slice::from_raw_parts((base + site.window) as *const u8, usize::from(site.len))
        };
        // The window again: a stub is made of the title's own bytes, which the table no
        // longer carries, and they are only taken when they are what its tag stands for.
        let Some(table) = site.window(there) else {
            return Err(format!(
                "{} (title+{:#x}): the image's bytes there are not the recorded ones",
                site.name, site.window
            ));
        };
        let (Some(body), Some(jump)) = (
            stub_with(site, &table, there, at, to, cells, slow_at, mirror, 0),
            crate::console_insn::jump(at, to),
        ) else {
            return Err(format!(
                "{} (title+{:#x}): not a store the stubs take, or out of reach",
                site.name,
                site.window + site.span
            ));
        };
        if used + body.len() > AREA {
            return Err("no room for code near the title's".into());
        }
        used += body.len().next_multiple_of(16);
        made.push((
            Hooked {
                name: site.name,
                span: site.window + site.span,
                stub: to,
                len: body.len(),
            },
            body,
            jump,
        ));
    }
    // SAFETY: our own code memory, which nothing runs yet.
    unsafe { std::ptr::copy_nonoverlapping(slow.as_ptr(), slow_at as *mut u8, slow.len()) };
    for (hooked, body, _) in &made {
        // SAFETY: as above.
        unsafe { std::ptr::copy_nonoverlapping(body.as_ptr(), hooked.stub as *mut u8, body.len()) };
    }
    for (site, (hooked, _, jump)) in sites.iter().zip(&made) {
        let (at, len) = (base + hooked.span, site.span_len());
        let mut old = 0;
        // SAFETY: the span, in the title's code, which nothing runs yet; made
        // writable for this and put back.
        unsafe {
            if VirtualProtect(at as *const _, len, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
                // (Those before stay hooked: the image is not run.)
                return Err(format!(
                    "{}: Windows would not make the title's code writable",
                    site.name
                ));
            }
            std::ptr::write_bytes(at as *mut u8, 0x90, len);
            std::ptr::copy_nonoverlapping(jump.as_ptr(), at as *mut u8, jump.len());
            VirtualProtect(at as *const _, len, old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), at as *const _, len);
        }
    }
    tracing::info!(
        sites = made.len(),
        stores = sites
            .iter()
            .flat_map(|s| s.insns)
            .filter(|i| matches!(i, Insn::Store(..)))
            .count(),
        code = used,
        "heap hooks: the title's stores into its view heap go through our view and are noted (VICTORY_HEAP_HOOKS)"
    );
    Ok((made.into_iter().map(|m| m.0).collect(), mirror))
}

/// What the pool hooks' places became: the stubs (as [`apply`]'s), and the
/// mirror of the special pool's place the stubs compare first.
#[derive(Debug, Clone)]
pub struct PoolHooked {
    pub stubs: Vec<Hooked>,
    pub mirror: usize,
}

/// The pool hooks (`VICTORY_POOL_HOOKS=1`; `victory-gpu`'s `pool_hooks`), all
/// of them or none: the general pools' fill (`memcpy` at +0x4f3f877) becomes a
/// call of `copy` (`extern "system" fn(dest, src, len) -> dest`); the two free
/// lists' links calls of `link(address, value)`; the special pool's stores
/// stores through our view, noted in the cells at `special` (whose way to our
/// view `resolve` gives), the switch's cases by its table's entries. What became
/// of them, or why none was hooked (a place whose window differs is named with
/// the tag found there, never with the title's bytes).
///
/// # Safety
/// As [`apply`]'s; `copy`, `link` and `resolve` stay valid while the image runs.
#[cfg(windows)]
pub unsafe fn apply_pools(
    base: usize,
    size: usize,
    special: usize,
    resolve: usize,
    link: usize,
    copy: usize,
) -> Result<PoolHooked, String> {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{
        PAGE_EXECUTE_READWRITE, PAGE_READWRITE, VirtualProtect,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let there = |at: usize, len: usize| -> Option<&[u8]> {
        // SAFETY: inside the mapped image (checked).
        (at.checked_add(len)? <= size)
            .then(|| unsafe { std::slice::from_raw_parts((base + at) as *const u8, len) })
    };
    let mut differ = Vec::new();
    let mut check = |name: &str, at: usize, len: u16, digest: u64, tls: &[Tls]| {
        match there(at, usize::from(len)) {
            Some(found) if recorded(len, digest, tls, found).is_some() => {}
            Some(found) => differ.push(format!(
                "{name} (title+{at:#x}: {len} bytes whose BLAKE3-64 is {:016x}, not the recorded {digest:016x})",
                Site::tag(found)
            )),
            None => differ.push(format!("{name} (title+{at:#x}: outside the image)")),
        }
    };
    let (copy_at, copy_len, copy_digest, copy_tls, call) = pool_users::COPY;
    check("pool copy", copy_at, copy_len, copy_digest, copy_tls);
    for s in pool_users::LINKS.iter().chain(pool_users::SPECIAL) {
        check(s.name, s.window, s.len, s.digest, s.tls);
    }
    let (table_at, table_len, table_digest) = pool_users::TABLE;
    check("pool switch table", table_at, table_len, table_digest, &[]);
    for (_, s) in pool_users::CASES {
        check(s.name, s.window, s.len, s.digest, s.tls);
    }
    if !differ.is_empty() {
        return Err(format!(
            "the title's bytes differ at {} places (another build?): {}",
            differ.len(),
            differ.join(", ")
        ));
    }
    if !std::is_x86_feature_detected!("avx") {
        return Err("the CPU has no AVX, which the stubs keep the vector registers with".into());
    }
    let place = room(base, 1 << 20).ok_or("no room for code near the title's")?;
    let mirror = place;
    let slow_at = place + 64;
    let slow = slow(slow_at, resolve).ok_or("the call's code could not be made")?;
    let tramp = (slow_at + slow.len()).next_multiple_of(16);
    // mov rax, copy ; jmp rax
    let mut jump_copy = vec![0x48, 0xb8];
    jump_copy.extend((copy as u64).to_le_bytes());
    jump_copy.extend([0xff, 0xe0]);
    let mut used = (tramp - place + jump_copy.len()).next_multiple_of(16);
    let mut code: Vec<(usize, Vec<u8>)> = vec![(slow_at, slow), (tramp, jump_copy)];
    let mut stubs = Vec::new();
    let mut make =
        |s: &Site, used: &mut usize, code: &mut Vec<(usize, Vec<u8>)>| -> Result<usize, String> {
            let (at, to) = (base + s.window + s.span, place + *used);
            let here = there(s.window, usize::from(s.len)).ok_or("outside the image")?;
            // As in the heap's own sites: the title's bytes, from the image, once the
            // tag says they are the ones this row stands for.
            let table = s.window(here).ok_or("not the recorded bytes")?;
            let body =
                stub_with(s, &table, here, at, to, special, slow_at, mirror, link).ok_or_else(|| {
                    format!(
                        "{} (title+{:#x}): not a store the stubs take",
                        s.name, s.window
                    )
                })?;
            *used += body.len().next_multiple_of(16);
            stubs.push(Hooked {
                name: s.name,
                span: s.window + s.span,
                stub: to,
                len: body.len(),
            });
            code.push((to, body));
            Ok(to)
        };
    let mut spans = Vec::new();
    for s in pool_users::LINKS.iter().chain(pool_users::SPECIAL) {
        let to = make(s, &mut used, &mut code)?;
        let jump = crate::console_insn::jump(base + s.window + s.span, to).ok_or("out of reach")?;
        spans.push((base + s.window + s.span, s.span_len(), jump));
    }
    let table = base + pool_users::TABLE.0;
    let mut entries = Vec::new();
    for (index, s) in pool_users::CASES {
        let to = make(s, &mut used, &mut code)?;
        let rel = i32::try_from(to as i64 - table as i64)
            .map_err(|_| "the switch's table cannot reach the stubs")?;
        entries.push((table + 4 * index, rel));
    }
    let call_at = base + copy_at + call;
    let rel = i32::try_from(tramp as i64 - (call_at + 5) as i64)
        .map_err(|_| "the copy's call cannot reach its stub")?;
    if used > 1 << 20 {
        return Err("no room for code near the title's".into());
    }
    for (at, body) in &code {
        // SAFETY: our own code memory, which nothing runs yet.
        unsafe { std::ptr::copy_nonoverlapping(body.as_ptr(), *at as *mut u8, body.len()) };
    }
    // SAFETY (all below): the title's code and its table, which nothing runs
    // yet, each made writable for this and put back.
    let write = |at: usize, bytes: &[u8], protect: u32| -> Result<(), String> {
        let mut old = 0;
        unsafe {
            if VirtualProtect(at as *const _, bytes.len(), protect, &mut old) == 0 {
                return Err(format!(
                    "Windows would not make title+{:#x} writable",
                    at - base
                ));
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len());
            VirtualProtect(at as *const _, bytes.len(), old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), at as *const _, bytes.len());
        }
        Ok(())
    };
    for (at, len, jump) in spans {
        let mut bytes = vec![0x90; len];
        bytes[..5].copy_from_slice(&jump);
        write(at, &bytes, PAGE_EXECUTE_READWRITE)?;
    }
    for (at, rel) in entries {
        write(at, &rel.to_le_bytes(), PAGE_READWRITE)?;
    }
    let mut call_bytes = vec![0xe8];
    call_bytes.extend(rel.to_le_bytes());
    write(call_at, &call_bytes, PAGE_EXECUTE_READWRITE)?;
    tracing::info!(
        stubs = stubs.len(),
        code = used,
        "pool hooks: the pools' fill, their free lists' links and the special pool's stores are hooked (VICTORY_POOL_HOOKS)"
    );
    Ok(PoolHooked { stubs, mirror })
}

/// Bytes of code memory for the stubs.
#[cfg(windows)]
const AREA: usize = 4 << 20;

/// `len` bytes of memory for code within reach of a `jmp rel32` at `at`.
#[cfg(windows)]
fn room(at: usize, len: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc,
    };
    let at = at & !0xffff;
    (0x100_0000..0x6000_0000)
        .step_by(0x100_0000)
        .flat_map(|d| [at.checked_sub(d), at.checked_add(d)])
        .flatten()
        .find_map(|place| {
            // SAFETY: reserves free memory at that address or fails.
            let got = unsafe {
                VirtualAlloc(
                    place as *const _,
                    len,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_EXECUTE_READWRITE,
                )
            } as usize;
            (got != 0).then_some(got)
        })
}

#[cfg(test)]
mod tests;

/// Executed tests of the stubs (Windows: the calls use its conventions).
#[cfg(all(test, windows))]
mod stub_tests;
