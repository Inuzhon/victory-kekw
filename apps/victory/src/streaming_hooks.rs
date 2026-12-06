//! Placement and release notifications from the retail streaming pager.
//! The three entry points and the resource-map layout are from LARP cf5e530.
//! Our hooks leave the title's pager and its original instructions in place.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use victory_gpu::streamed;
use victory_loader::LoadedImage;
use victory_loader::callhook::{self, Regs};

const RETAIL: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const PAGER_GLOBALS: usize = 0x9E1_DAC0;
const PLACE: (usize, &[u8]) = (0x50F_75C0, &[0x48, 0x8B, 0x05, 0xF9, 0x64, 0xD2, 0x04]);
const FREE_CHUNK: (usize, &[u8]) = (0x4F8_EB60, &[0x48, 0x81, 0xEC, 0x98, 0, 0, 0]);
const FREE_MAP: (usize, &[u8]) = (0x4F8_EA40, &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53]);
static GLOBALS: OnceLock<usize> = OnceLock::new();
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// # Safety
/// No thread is executing this mapped title yet.
pub(crate) unsafe fn install(image: &LoadedImage, original_hash: &str) {
    if !original_hash.eq_ignore_ascii_case(RETAIL)
        || std::env::var_os("VICTORY_STREAMED_RANGES").is_some_and(|s| s == "0")
    {
        return;
    }

    let size = image.info().size_of_image as usize;
    if PAGER_GLOBALS + 3 * size_of::<usize>() > size
        || [PLACE, FREE_CHUNK, FREE_MAP].iter().any(|(rva, bytes)| rva + bytes.len() > size)
    {
        return;
    }
    let base = image.base();
    if GLOBALS.set(base + PAGER_GLOBALS).is_err() { return; }
    // SAFETY: the passed hash identifies this ABI and every hook verifies
    // its original instructions. Until the last install succeeds, the
    // callbacks return without announcing or invalidating any range.
    let result = unsafe {
        callhook::hook_entry(base + FREE_CHUNK.0, FREE_CHUNK.1, release_chunk)
            .and_then(|()| callhook::hook_entry(base + FREE_MAP.0, FREE_MAP.1, release_map))
            .and_then(|()| callhook::hook_entry_rip_relative(base + PLACE.0, PLACE.1, placed))
    };
    match result {
        Ok(()) => {
            ACTIVE.store(true, Ordering::Release);
            println!("streamed buffers: retail pager placement and release hooks active");
        }
        Err(error) => eprintln!("streamed buffers: pager hooks inactive: {error:#}"),
    }
}

/// Each map starts with byte counts of virtual and physical chunks. Entries
/// are 24 bytes, starting at +16. Only the physical entries name ready data.
///
/// # Safety
/// The title has supplied its live map with the retail layout.
unsafe fn for_physical_chunks(map: *const u8, mut use_chunk: impl FnMut(usize, usize)) {
    // SAFETY: the first two bytes and the entries they count are in the map.
    unsafe {
        let first = usize::from(map.read());
        let end = first + usize::from(map.add(1).read());
        for index in first..end {
            let entry = map.add(16 + 24 * index).cast::<usize>();
            let at = entry.add(1).read_unaligned();
            let len = entry.add(2).read_unaligned();
            if at != 0 { use_chunk(at, len); }
        }
    }
}

unsafe extern "C" fn placed(registers: *mut Regs) {
    if !ACTIVE.load(Ordering::Acquire) { return; }
    let Some(&globals) = GLOBALS.get() else { return };
    // SAFETY: the loader supplies Regs. In this routine rcx is the live map.
    // At entry the bytes are already written. The original function only
    // writes back their CPU cache lines.
    unsafe {
        let map = (*registers).rcx as *const u8;
        if map.is_null() { return; }
        let base = globals as *const usize;
        let windows = streamed::Windows { cpu: base.read_volatile(), len: base.add(1).read_volatile(), gpu: base.add(2).read_volatile() };
        for_physical_chunks(map, |at, len| streamed::ready(windows, at, len));
    }
}

unsafe extern "C" fn release_chunk(registers: *mut Regs) {
    if !ACTIVE.load(Ordering::Acquire) { return; }
    // SAFETY: the loader supplies the three arguments of the retail free.
    let args = unsafe { &*registers };
    if args.r8 as u8 != 0 {
        streamed::invalidate(args.rcx as usize, (args.rdx as usize).max(1));
    }
}

unsafe extern "C" fn release_map(registers: *mut Regs) {
    if !ACTIVE.load(Ordering::Acquire) { return; }
    // SAFETY: rdx is the live map in the retail release routine. A map
    // with an inline page count, and the tiny slab's chunks, can bypass
    // the single-chunk free, so handle those here before reallocation.
    unsafe {
        let map = (*registers).rdx as *const u8;
        if map.is_null() { return; }
        let whole = map.add(2).cast::<u16>().read_unaligned() != 0;
        for_physical_chunks(map, |at, len| {
            if whole || len < 0x801 { streamed::invalidate(at, len.max(1)); }
        });
    }
}
