//! Descriptor heaps: zeroed memory, with handles that are plain addresses
//! (CPU and GPU alike, as on the console).
//!
//! Descriptor sizes: views 32 bytes and samplers 16, the size of RDNA 2's
//! image and sampler descriptors, so a title that copies descriptors itself
//! moves whole ones. Render target and depth views are ours alone; 128 bytes
//! leaves room for whatever stride a title assumes.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use crate::object::{self, DESCRIPTOR_HEAP, E_INVALIDARG, HRESULT, Iid, Object, Table, This, guid};
use crate::resource::{Memory, PAGEABLE_IIDS};

mod sync;
mod types;
mod heaps;
mod views;
mod evict;

pub(crate) use sync::*;
pub(crate) use types::*;
pub(crate) use heaps::*;
pub(crate) use views::*;
pub(crate) use evict::*;

#[cfg(windows)]
pub(crate) mod host;
#[cfg(any(windows, test))]
mod places;
#[cfg(any(windows, test))]
mod slots;

thread_local! {
    /// Set while this thread runs the pass over textures picked by index
    /// (`crate::draw::State::heap_textures`): its waits for the locks below
    /// are counted apart from other threads' ([`LOCK_WAITS`]).
    pub(crate) static IN_TEXTURE_PASS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The places that take the lock of the queue of textures picked by index
/// (`host::TextureQueue`), counted apart in [`QUEUE_LOCK`].
pub(crate) mod queue_site {
    /// The pass asks what is known of a slot, or tells what came of it.
    pub(crate) const TELL: usize = 0;
    /// The pass takes the slots due and the queue's counts.
    pub(crate) const DUE: usize = 1;
    /// Slots made due by memory mapped, unmapped or written, by room on
    /// the card again, by levels waiting for it.
    pub(crate) const MADE_DUE: usize = 2;
    /// A slot's record made, copied in or made by a draw or the pass: the
    /// slot queued, kept, or taken out.
    pub(crate) const WRITE: usize = 3;
    /// A draw read the slot through a table: taken out.
    pub(crate) const TABLE: usize = 4;
    /// Slots made stale by a newer view of other memory: taken out.
    pub(crate) const STALE: usize = 5;
    /// Anything else (counts for the lines, the bakes' news).
    pub(crate) const OTHER: usize = 6;
    pub(crate) const COUNT: usize = 7;
}

impl Heap {

}

#[cfg(windows)]
impl Drop for Heap {
    fn drop(&mut self) {
        let at = std::ptr::from_ref::<Heap>(self) as usize;
        {
            let mut heaps = SHADER_HEAPS.write().unwrap_or_else(|e| e.into_inner());
            heaps.retain(|&(_, _, h)| h != at);
        }
        crate::heap_hooks::let_go(self.start);
        if let Some(Some(host)) = self.host.get() {
            crate::memory::release_heap(std::ptr::from_ref(host) as usize);
        }
    }
}

impl RtvRecord {

}

impl View {
}

impl ViewShapes {

}

impl Views {

}

thread_local! {
    /// Shape number and shape, in the slot of the number.
    static SHAPES_BY_NUMBER: std::cell::RefCell<Vec<Option<(u32, Shape)>>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Shape and its number, in the slot of the shape's hash.
    static NUMBERS_BY_SHAPE: std::cell::RefCell<Vec<Option<(Shape, u32)>>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl View {

}

// Slot eviction (`VICTORY_SLOT_EVICT=1`, `crate::resource::slot_evict`): memory stack by
// skornuta (skornuta/victory-memory-stack 57fb136, GPL-3.0), patch 06 and its base.

/// The view the record words `i` and `generation` name: the one they hold
/// whole, or the view of entry `i` if `generation` is still its own.
fn view_at(i: u32, generation: u32) -> Option<View> {
    with_view_at(i, generation, View::clone)
}

#[cfg(windows)]
pub(super) fn view_address_at(i: u32, generation: u32) -> u64 {
    match generation >> KIND_SHIFT {
        CONSTANT => payload(i, generation) & ((1 << CONSTANT_ADDRESS_BITS) - 1),
        PLACED => {
            let p = payload(i, generation);
            let shape = (p >> PLACED_ADDRESS_BITS) as usize;
            let base = p & ((1 << PLACED_ADDRESS_BITS) - 1);
            match shape_address_code(shape) {
                Some(SHAPE_ADDR_NONE) => 0,
                Some(code) if code & 3 == 3 => base.checked_add(code >> 2).unwrap_or(0),
                _ => with_view_at(i, generation, host::view_address).flatten().unwrap_or(0),
            }
        }
        0 => with_view_at(i, generation, host::view_address).flatten().unwrap_or(0),
        _ => 0,
    }
}

/// For object-backed views, keep the record live while reading the resource's
/// guest address. Resource destruction invalidates its generation under the write lock.
fn with_view_at<R>(i: u32, generation: u32, read: impl FnOnce(&View) -> R) -> Option<R> {
    match generation >> KIND_SHIFT {
        0 => {
            let views = views_read();
            let (view, current) = views.list.get(i as usize)?;
            (*current == generation).then(|| read(view))
        }
        CONSTANT => Some(read(&constant_of(i, generation))),
        PLACED if shape_cache() => {
            let payload = payload(i, generation);
            let shape = cached_shape((payload >> PLACED_ADDRESS_BITS) as u32)?;
            Some(read(&placed_from(&shape, payload)))
        }
        PLACED => shapes_read().placed_of(i, generation).as_ref().map(read),
        _ => None,
    }
}

/// The words of the record at `handle`, if they are a view's.
pub(crate) fn record_at(handle: u64) -> Option<[u32; 3]> {
    if handle == 0 {
        return None;
    }
    // SAFETY: the handle is a descriptor slot the title passes back.
    let words = unsafe { (handle as *const [u32; 3]).read_unaligned() };
    (words[0] == VIEW_TAG).then_some(words)
}

/// The view recorded at `handle`, if one is (and its resource is alive).
pub(crate) fn view(handle: u64) -> Option<View> {
    if handle == 0 {
        return None;
    }
    // SAFETY: the handle is a descriptor slot the title passes back.
    let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
    if tag != VIEW_TAG {
        return None;
    }
    view_at(i, generation)
}

/// A description of `N` words, if the title passes one.
fn words<const N: usize>(desc: *const [u32; N]) -> Option<[u32; N]> {
    // SAFETY: the title passes a description or null.
    (!desc.is_null()).then(|| unsafe { desc.read_unaligned() })
}

/// Device method.
///
/// A null `desc` writes a null constant buffer view (`Constant(0, 0)`, which
/// the host makes as a null view), as D3D12's `CreateConstantBufferView`
/// does. It left the slot as it was, so the view written there before
/// stayed live (makmatvey's fix, Marvisak/VIctory#2449).
pub(crate) extern "system" fn create_cbv(_: This, desc: *const [u32; 4], handle: u64) {
    let view = match words(desc) {
        Some([lo, hi, size, _]) => View::Constant(u64::from(lo) | u64::from(hi) << 32, size),
        None => View::Constant(0, 0),
    };
    record(handle, view);
}

/// Device method.
pub(crate) extern "system" fn create_srv(
    _: This,
    resource: This,
    desc: *const [u32; 10],
    handle: u64,
) {
    #[cfg(feature = "diagnostics")]
    if let Some(d) = words(desc) {
        off16::object(false, resource, &d);
    }
    record(handle, View::Shader(resource as usize, words(desc)));
}

/// Diagnostics (#3706, misaligned addresses on NVIDIA with the hardware
/// ray-tracing path): buffer views whose first byte is not a multiple of 16,
/// counted by first byte % 16, apart for views into the buffer the tester's
/// device loss named (0x28960000, 182,452,224 bytes) and elsewhere. One line
/// per distinct (kind, residue, element size, inside) and a line with the
/// counts each time a count reaches a power of two; the same lines with
/// both builders let a run with the title's builder be compared with one
/// with the hardware path.
#[cfg(feature = "diagnostics")]
mod off16 {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    const HEAP: (u64, u64) = (0x2896_0000, 182_452_224);
    /// [inside the heap][unordered][first byte % 16].
    static COUNTS: [[[AtomicU64; 16]; 2]; 2] = [const { [const { [const { AtomicU64::new(0) }; 16] }; 2] }; 2];
    static SEEN: Mutex<Vec<(bool, bool, u64, u64, bool)>> = Mutex::new(Vec::new());

    /// A view of a resource object: `desc` is the title's view description
    /// (ten words; the union starts at word 4 for a shader resource view and
    /// at word 2 for an unordered access view).
    pub(super) fn object(unordered: bool, resource: super::This, desc: &[u32; 10]) {
        if desc[1] != 1 {
            return;
        }
        let Some((base, _)) = crate::resource::buffer_bytes(resource) else {
            return;
        };
        note(unordered, base as u64, desc, if unordered { 2 } else { 4 });
    }

    /// A view of placed memory: its address in words 10 and 11.
    pub(super) fn placed(unordered: bool, resource: &[u32; 14], desc: &[u32; 16]) {
        if resource[0] != 1 || desc[1] != 1 {
            return;
        }
        let base = u64::from(desc[10]) | u64::from(desc[11]) << 32;
        let mut d = [0u32; 10];
        d.copy_from_slice(&desc[..10]);
        note(unordered, base, &d, if unordered { 2 } else { 4 });
    }

    fn note(unordered: bool, base: u64, desc: &[u32; 10], start: usize) {
        let first = u64::from(desc[start]) | u64::from(desc[start + 1]) << 32;
        let (stride, flags) = if unordered { (desc[5], desc[8]) } else { (desc[7], desc[8]) };
        let raw = stride == 0 && flags & 1 != 0;
        let element = if stride > 0 {
            u64::from(stride)
        } else if raw {
            4
        } else {
            crate::resource::element(desc[0]).map_or(0, |(bytes, _)| bytes)
        };
        let at = base.wrapping_add(first.wrapping_mul(element));
        let residue = at % 16;
        if residue == 0 {
            return;
        }
        let inside = (HEAP.0..HEAP.0 + HEAP.1).contains(&at);
        let n = COUNTS[usize::from(inside)][usize::from(unordered)][residue as usize].fetch_add(1, Ordering::Relaxed) + 1;
        let new = {
            let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
            let key = (inside, unordered, residue, element, raw);
            let new = seen.len() < 4096 && !seen.contains(&key);
            if new {
                seen.push(key);
            }
            new
        };
        if new {
            tracing::info!(
                kind = if unordered { "unordered" } else { "shader resource" },
                address = format_args!("{at:#x}"),
                base = format_args!("{base:#x}"),
                first,
                element,
                raw,
                residue,
                inside_0x28960000 = inside,
                "a buffer view off 16 bytes"
            );
        }
        if n.is_power_of_two() {
            let row = |i: usize, u: usize| -> Vec<u64> { COUNTS[i][u].iter().map(|c| c.load(Ordering::Relaxed)).collect() };
            tracing::info!(
                inside_srv = ?row(1, 0),
                inside_uav = ?row(1, 1),
                elsewhere_srv = ?row(0, 0),
                elsewhere_uav = ?row(0, 1),
                "buffer views off 16 bytes, by first byte % 16"
            );
        }
    }
}

/// Device method.
pub(crate) extern "system" fn create_uav(
    _: This,
    resource: This,
    counter: This,
    desc: *const [u32; 10],
    handle: u64,
) {
    #[cfg(feature = "diagnostics")]
    if let Some(d) = words(desc) {
        off16::object(true, resource, &d);
    }
    let view = View::Unordered(resource as usize, counter as usize, words(desc));
    record(handle, view);
}

/// Device methods 0x230 and 0x238: shader resource and unordered access
/// views of memory the title placed itself, `(resource desc, view desc,
/// handle)`.
pub(crate) extern "system" fn create_placed_srv(
    _: This,
    resource: *const [u32; 14],
    desc: *const [u32; 16],
    handle: u64,
) {
    if let (Some(resource), Some(desc)) = (words(resource), words(desc)) {
        #[cfg(feature = "diagnostics")]
        off16::placed(false, &resource, &desc);
        let (resource, desc) = normal_placed(false, resource, desc);
        record(handle, View::Placed(false, resource, desc));
    }
}

pub(crate) extern "system" fn create_placed_uav(
    _: This,
    resource: *const [u32; 14],
    desc: *const [u32; 16],
    handle: u64,
) {
    if let (Some(resource), Some(desc)) = (words(resource), words(desc)) {
        #[cfg(feature = "diagnostics")]
        off16::placed(true, &resource, &desc);
        let (resource, desc) = normal_placed(true, resource, desc);
        record(handle, View::Placed(true, resource, desc));
    }
}

/// A placed view as the title gives it carries bytes no view reads: the
/// padding of the resource description (words 1 and 13), of a shader
/// resource view's description (word 3), and the union's words past the
/// member of the view's dimension. The title leaves them as its stack held
/// them, so nearly every view of placed memory was a shape of its own: run
/// leak1 filled the 4,194,304 shapes the records can name in 20 minutes on
/// the water, then made 5.6 million table entries that nothing lets go
/// (3.3 GB), and the frame time doubled; the reported slow-down, white
/// picture and stuttering sound after long play. Those bytes are cleared.
/// With `VICTORY_PLACED_FOLD=1`, a buffer view's first element is folded
/// into its address and its buffer's width made the view's own length, so
/// views of one ring of buffers at many offsets are one shape (off: it
/// swapped clothing for single frames).
/// `VICTORY_PLACED_NORMAL=0`: kept as the title gave them, as before.
/// `VICTORY_PLACED_FOLD=1`: [`normal_placed`] also folds a buffer view's
/// first element into its address.
fn placed_fold() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PLACED_FOLD").is_some_and(|v| v == "1"))
}

fn normal_placed(unordered: bool, mut resource: [u32; 14], mut desc: [u32; 16]) -> ([u32; 14], [u32; 16]) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_PLACED_NORMAL").is_none_or(|v| v != "0")) {
        return (resource, desc);
    }
    resource[1] = 0;
    resource[13] = 0;
    // The union's first word, and the words of the dimension's member
    // (unknown dimensions keep all of them).
    let (start, used) = if unordered {
        (2, match desc[1] {
            1 => 7,
            2 => 1,
            3 => 3,
            4 => 2,
            5 => 4,
            6 => 1,
            7 => 2,
            8 => 3,
            _ => 8,
        })
    } else {
        desc[3] = 0;
        (4, match desc[1] {
            1 => 5,
            2 => 3,
            3 => 5,
            4 => 4,
            5 => 6,
            6 => 1,
            7 => 2,
            8 => 3,
            9 => 3,
            10 => 5,
            11 => 2,
            _ => 6,
        })
    };
    for w in &mut desc[(start + used).min(10)..10] {
        *w = 0;
    }
    // A buffer view of a buffer: its first element into its address
    // (`VICTORY_PLACED_FOLD=1`; off by default). With it on, characters'
    // clothing and caps changed to other variants of theirs for single frames
    // in cutscenes (the boat ride, RTX 5070, 2026-11-27): views the title
    // keeps apart were taken for one. `VICTORY_PLACED_NORMAL=0` (no
    // clearing either) had it gone too; the clearing above alone was our
    // own before this merge, and keeps the shapes from leaking.
    if resource[0] == 1 && desc[1] == 1 && placed_fold() {
        let (count, stride, flags) = if unordered { (desc[4], desc[5], desc[8]) } else { (desc[6], desc[7], desc[8]) };
        // (Raw: a flag of 1 in both kinds of view.)
        let element = if stride > 0 {
            u64::from(stride)
        } else if flags & 1 != 0 {
            4
        } else {
            crate::resource::element(desc[0]).map_or(0, |(bytes, _)| bytes)
        };
        if element > 0 {
            let first = u64::from(desc[start]) | u64::from(desc[start + 1]) << 32;
            let address = (u64::from(desc[10]) | u64::from(desc[11]) << 32).wrapping_add(first.wrapping_mul(element));
            let len = u64::from(count) * element;
            (desc[start], desc[start + 1]) = (0, 0);
            (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
            (resource[4], resource[5]) = (len as u32, (len >> 32) as u32);
        }
    }
    (resource, desc)
}

/// Device method.
pub(crate) extern "system" fn create_sampler(_: This, desc: *const [u32; 13], handle: u64) {
    if let Some(desc) = words(desc) {
        record(handle, View::Sampler(desc));
    }
}

/// Device method 0x1e8.
pub(crate) extern "system" fn create_sampler_x(_: This, desc: *const [u32; 27], handle: u64) {
    if let Some(desc) = words(desc) {
        record(handle, View::ConsoleSampler(desc));
    }
}

/// Device method: `count` descriptors of `kind` from `src` to `dst`.
pub(crate) extern "system" fn copy_simple(_: This, count: u32, dst: u64, src: u64, kind: u32) {
    let Some(step) = increment(kind).map(u64::from) else {
        return;
    };
    let len = u64::from(count) * step;
    if dst != 0 && src != 0 && count != 0 {
        // SAFETY: both ranges are descriptor slots the title owns.
        // (Into the hooked view heap: through our view, and noted.)
        #[cfg(windows)]
        unsafe {
            if !crate::heap_hooks::copy(dst, src, len as usize) {
                crate::titlewrite::put(dst as *mut u8, src as *const u8, len as usize)
            }
        };
        // SAFETY: as above.
        #[cfg(not(windows))]
        unsafe {
            std::ptr::copy(src as *const u8, dst as *mut u8, len as usize)
        };
        #[cfg(windows)]
        mirror_range(dst, count, step);
    }
}

/// Device method: ranges of descriptors (start and count each) gathered
/// from the sources and scattered to the destinations, in order.
#[allow(clippy::too_many_arguments)] // the method's own arguments
pub(crate) extern "system" fn copy(
    _: This,
    dst_ranges: u32,
    dst_starts: *const u64,
    dst_sizes: *const u32,
    src_ranges: u32,
    src_starts: *const u64,
    src_sizes: *const u32,
    kind: u32,
) {
    let Some(step) = increment(kind).map(u64::from) else {
        return;
    };
    if dst_starts.is_null() || src_starts.is_null() || dst_ranges == 0 || src_ranges == 0 {
        return;
    }
    // SAFETY: the title passes `n` starts and sizes (or null sizes meaning 1 per range).
    let range_at = |starts: *const u64, sizes: *const u32, i: usize| unsafe {
        (*starts.add(i), if sizes.is_null() { 1 } else { *sizes.add(i) })
    };
    // One range into one range: as `copy_simple` (the common case).
    if src_ranges == 1 && dst_ranges == 1 {
        let (from, left) = range_at(src_starts, src_sizes, 0);
        let (to, room) = range_at(dst_starts, dst_sizes, 0);
        let count = left.min(room);
        if count != 0 {
            copy_simple(std::ptr::null(), count, to, from, kind);
        }
        return;
    }
    let copy_bytes = |to: u64, from: u64, bytes: usize| {
        // SAFETY: both ranges are descriptor slots the title owns.
        #[cfg(windows)]
        unsafe {
            crate::titlewrite::put(to as *mut u8, from as *const u8, bytes)
        };
        // SAFETY: as above.
        #[cfg(not(windows))]
        unsafe {
            std::ptr::copy(from as *const u8, to as *mut u8, bytes)
        };
    };
    // The ranges as they are now: the title's arrays may lie in the slots this copy writes
    // (`general_path_snapshots_metadata_before_overwriting_it`).
    let dst: Vec<(u64, u32)> = (0..dst_ranges as usize).map(|i| range_at(dst_starts, dst_sizes, i)).collect();
    let src: Vec<(u64, u32)> = (0..src_ranges as usize).map(|i| range_at(src_starts, src_sizes, i)).collect();
    let mut di = 0usize;
    let (mut to, mut room) = dst[0];
    di += 1;
    #[cfg(windows)]
    let mut copied_total = 0u64;
    #[cfg(windows)]
    let mut skipped_any = false;
    #[cfg(windows)]
    let mut written_segments: Vec<(u64, u32)> = Vec::new();
    'outer: for si in 0..src_ranges as usize {
        let (mut from, mut left) = src[si];
        while left > 0 {
            while room == 0 {
                if di >= dst_ranges as usize {
                    break 'outer;
                }
                (to, room) = dst[di];
                di += 1;
            }
            let n = left.min(room);
            let bytes = u64::from(n) * step;
            if to != 0 && from != 0 {
                copy_bytes(to, from, bytes as usize);
                #[cfg(windows)]
                if skipped_any {
                    written_segments.push((to, n));
                } else {
                    copied_total += u64::from(n);
                }
            } else {
                #[cfg(windows)]
                if !skipped_any {
                    skipped_any = true;
                    let mut rem = copied_total;
                    for j in 0..dst_ranges as usize {
                        if rem == 0 {
                            break;
                        }
                        let (d, c) = dst[j];
                        let take = rem.min(u64::from(c)) as u32;
                        if take > 0 && d != 0 {
                            written_segments.push((d, take));
                        }
                        rem -= u64::from(take);
                    }
                }
            }
            (to, from, room, left) = (to + bytes, from + bytes, room - n, left - n);
        }
    }
    #[cfg(windows)]
    if skipped_any {
        if !written_segments.is_empty() {
            mirror_ranges(step, written_segments.into_iter());
        }
    } else if copied_total > 0 {
        let mut rem = copied_total;
        mirror_ranges(
            step,
            (0..dst_ranges as usize).map_while(|j| {
                if rem == 0 {
                    return None;
                }
                let (d, c) = dst[j];
                let take = rem.min(u64::from(c)) as u32;
                rem -= u64::from(take);
                Some((d, take))
            }),
        );
    }
}

/// The view recorded at `handle`, if one is.
pub(crate) fn rtv_record(handle: u64) -> Option<RtvRecord> {
    tagged_record(handle, RTV_TAG)
}

/// The depth view recorded at `handle`, if one is.
pub(crate) fn dsv_record(handle: u64) -> Option<RtvRecord> {
    tagged_record(handle, DSV_TAG)
}

fn tagged_record(handle: u64, tag: u32) -> Option<RtvRecord> {
    if handle == 0 {
        return None;
    }
    // SAFETY: the handle is a descriptor slot the title passes back.
    let record = unsafe { (handle as *const RtvRecord).read_unaligned() };
    (record.tag == tag).then_some(record)
}

/// Device method.
pub(crate) extern "system" fn create_heap(
    _: This,
    desc_ptr: *const HeapDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc_ptr.as_ref() }) else {
        return E_INVALIDARG;
    };
    let Some(size) = increment(desc.kind).map(|i| u64::from(i) * u64::from(desc.count.max(1)))
    else {
        return E_INVALIDARG;
    };
    // SAFETY: read only as a hint: a title that passes the plain
    // description has its own stack or data after it.
    let placement = unsafe { desc_ptr.add(1).cast::<Placement>().read_unaligned() };
    // shortcut: a placement is recognised by its size matching the count,
    // since the plain and extended descriptions share the slot and the
    // interface version; find the flag that tells them apart if a title
    // trips over this.
    let placed = placement.address != 0 && placement.size == size;
    tracing::debug!(?desc, placed, "descriptor heap");
    let (start, memory) = if placed {
        if placement.address.checked_add(size).is_none() {
            return E_INVALIDARG;
        }
        (placement.address, None)
    } else {
        match Memory::zeroed(size, 64) {
            Ok(memory) => (memory.address(), Some(memory)),
            Err(hr) => return hr,
        }
    };
    let visible = desc.flags & SHADER_VISIBLE != 0 && matches!(desc.kind, VIEWS_KIND | SAMPLERS);
    let heap = Box::new(Heap {
        object: Object::new(&FUNCTIONS),
        desc,
        start,
        memory,
        #[cfg(windows)]
        host: std::sync::OnceLock::new(),
        #[cfg(windows)]
        pending: Default::default(),
        #[cfg(windows)]
        written: (placed && visible)
            .then(|| crate::watch::track(start as usize, size as usize, true))
            .flatten(),
    });
    // Descriptor heap hooks: the title's hooked writers tell this heap's slots.
    #[cfg(windows)]
    if placed && visible && desc.kind == VIEWS_KIND {
        crate::heap_hooks::adopt(start, desc.count);
    }
    #[cfg(windows)]
    if visible {
        let at = std::ptr::from_ref::<Heap>(&heap) as usize;
        let mut heaps = SHADER_HEAPS.write().unwrap_or_else(|e| e.into_inner());
        heaps.push((start, start + size, at));
    }
    #[cfg(not(windows))]
    let _ = visible;
    object::hand_out(DESCRIPTOR_HEAP, heap, iid, &HEAP_IIDS, out)
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &HEAP_IIDS).then_some(this);
    object::answer(DESCRIPTOR_HEAP, iid, found, out)
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Heap>(this)
}
extern "system" fn desc(this: This, out: *mut HeapDesc) {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a description.
        unsafe { out.write(heap(this).desc) };
    }
}
/// The same address for the CPU and the GPU start.
extern "system" fn start(this: This) -> u64 {
    heap(this).start
}

#[cfg(all(test, windows))]
mod safety_tests;

#[cfg(test)]
mod tests;

#[cfg(all(test, windows))]
mod audit_regressions;

#[cfg(all(test, windows))]
mod dynamic_slots_tests;

#[cfg(all(test, windows))]
pub(crate) fn test_view_heap(count: u32) -> (This, u64) {
    let desc = HeapDesc { kind: VIEWS_KIND, count, flags: SHADER_VISIBLE, nodes: 0 };
    #[repr(C)]
    struct Extended(HeapDesc, Placement);
    let extended = Extended(desc, Placement { address: 0, size: 0 });
    let mut h = std::ptr::null();
    assert_eq!(create_heap(std::ptr::null(), &extended.0, &HEAP_IIDS[0], &mut h), crate::object::S_OK);
    let start = heap(h).start;
    (h, start)
}

#[cfg(all(test, windows))]
pub(crate) fn test_release_heap(h: This) {
    release(h);
}
