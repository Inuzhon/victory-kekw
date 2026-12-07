use super::*;
use super::super::types::Barrier;
#[cfg(windows)]
use crate::upload::Upload;
#[cfg(not(windows))]
use super::super::types::Upload;
use windows::core::HRESULT;
use windows::Win32::Foundation::*;
use crate::object::This;
use super::super::List;

pub(crate) fn hold_query_objects(this: This, heap: This, kind: u32, buffer: This) {
    if kind > 1 || !crate::query::enabled() {
        return;
    }
    if let Some(recording) = &front(this).recording {
        let mut inner = held(&recording.inner);
        if !heap.is_null() {
            inner.query_objects.entry(heap as usize).or_insert_with(|| crate::query::Reference::heap(heap));
        }
        if !buffer.is_null() {
            inner.query_objects.entry(buffer as usize).or_insert_with(|| crate::query::Reference::buffer(buffer));
        }
    }
}

pub(crate) extern "system" fn begin_query(this: This, heap: This, kind: u32, index: u32) {
    hold_query_objects(this, heap, kind, std::ptr::null());
    record_begin_query(this, heap, kind, index);
}

pub(crate) extern "system" fn end_query(this: This, heap: This, kind: u32, index: u32) {
    hold_query_objects(this, heap, kind, std::ptr::null());
    record_end_query(this, heap, kind, index);
}

pub(crate) extern "system" fn resolve_queries(this: This, heap: This, kind: u32, first: u32, count: u32, buffer: This, offset: u64) {
    hold_query_objects(this, heap, kind, buffer);
    record_resolve_queries(this, heap, kind, first, count, buffer, offset);
}

pub(crate) const fn after(n: u64) -> u64 {
    Plain::END as u64 + n
}
pub(crate) const RESET: u64 = after(0);
pub(crate) const CLOSE: u64 = after(1);
pub(crate) const UPLOAD: u64 = after(2);
pub(crate) const BARRIER: u64 = after(3);
pub(crate) const BARRIER_GROUPS: u64 = after(4);
pub(crate) const VIEWPORTS: u64 = after(5);
pub(crate) const SCISSORS: u64 = after(6);
pub(crate) const BLEND_FACTOR: u64 = after(7);
pub(crate) const HEAPS: u64 = after(8);
pub(crate) const COMPUTE_CONSTANTS: u64 = after(9);
pub(crate) const GRAPHICS_CONSTANTS: u64 = after(10);
pub(crate) const INDEX_BUFFER: u64 = after(11);
pub(crate) const VERTEX_BUFFERS: u64 = after(12);
pub(crate) const TARGETS: u64 = after(13);
pub(crate) const CLEAR_RTV: u64 = after(14);
pub(crate) const CLEAR_DSV: u64 = after(15);
pub(crate) const COPY_TEXTURE: u64 = after(16);
/// Work of ours (`super::super::external`), boxed.
pub(crate) const EXTERNAL: u64 = after(17);

/// Writes down work of ours at this place of a title list's stream
/// ([`super::super::external`]); gives it back if the list is not written down.
pub(crate) fn put_external(this: This, work: super::super::External) -> Result<(), super::super::External> {
    if !wanted() || !on() {
        return Err(work);
    }
    let front = front(this);
    if front.closed || front.recording.is_none() {
        return Err(work);
    }
    front.put(EXTERNAL, &[Box::into_raw(Box::new(work)) as u64]);
    Ok(())
}

/// The bytes of `count` things at `items` (none if null).
pub(crate) fn bytes_of<'a, T>(items: *const T, count: usize) -> &'a [u8] {
    if items.is_null() || count == 0 {
        return &[];
    }
    // SAFETY: the title passes `count` items.
    unsafe { std::slice::from_raw_parts(items.cast(), count * size_of::<T>()) }
}

/// Where the things are in a stream (null for none).
pub(crate) fn at<T>(w: &[u64], from: usize, count: usize) -> *const T {
    if count == 0 || from >= w.len() { std::ptr::null() } else { w[from..].as_ptr().cast() }
}

/// [`at`] where an empty array is not null.
pub(crate) fn at_or<T>(w: &[u64], from: usize) -> *const T {
    // SAFETY: at most one past the end.
    unsafe { w.as_ptr().add(from.min(w.len())).cast() }
}

/// A view's record as it is now (zeros for no view), so that its slot may be
/// written again: the copy stands for the handle.
pub(crate) fn record(handle: u64) -> [u64; RECORD] {
    let mut words = [0u64; RECORD];
    if handle != 0 {
        // SAFETY: a descriptor slot the title passes (they are larger).
        unsafe {
            std::ptr::copy_nonoverlapping(handle as *const u8, words.as_mut_ptr().cast(), size_of::<RtvRecord>())
        };
    }
    words
}
pub(crate) const RECORD: usize = size_of::<RtvRecord>().div_ceil(8);

pub(crate) extern "system" fn set_pipeline(this: This, pipeline: This) {
    // Before it is written down: the bind is the first call translated at
    // the call, or the first written down again ([`in_order`]).
    front(this).bound(bakes(pipeline));
    put_pipeline(this, pipeline);
}
pub(crate) extern "system" fn clear_state(this: This, pipeline: This) {
    front(this).bound(bakes(pipeline));
    put_clear_state(this, pipeline);
}
pub(crate) extern "system" fn list_close(this: This) -> HRESULT {
    front(this).close();
    S_OK
}
pub(crate) extern "system" fn list_reset(this: This, allocator: This, pipeline: This) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes one of our lists.
    let kind = unsafe { (*this.cast::<List>()).kind };
    front(this).begin(kind, pipeline);
    S_OK
}
pub(crate) extern "system" fn list_reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> HRESULT {
    list_reset(this, allocator, pipeline)
}
pub(crate) extern "system" fn allocate_upload(this: This, size: u64, alignment: u64) -> *mut u8 {
    let align = usize::try_from(alignment).unwrap_or(0).max(16);
    let Some(len) = usize::try_from(size).ok().and_then(|s| s.checked_add(align)) else {
        return std::ptr::null_mut();
    };
    if this.is_null() || !align.is_power_of_two() {
        return std::ptr::null_mut();
    }
    let front = front(this);
    if front.closed || front.recording.is_none() {
        return std::ptr::null_mut();
    }
    let Some(mut block) = Upload::new(len) else {
        return std::ptr::null_mut();
    };
    let start = block.start();
    // SAFETY: the offset is below `align`, so `size` bytes fit after it.
    let place = unsafe { start.add(start.align_offset(align)) };
    front.put(UPLOAD, &[Box::into_raw(Box::new(block)) as u64]);
    place
}
pub(crate) extern "system" fn barrier(this: This, count: u32, barriers: *const Barrier) -> u32 {
    if !barriers.is_null() {
        front(this).put_with(BARRIER, &[u64::from(count)], &[bytes_of(barriers, count as usize)]);
    }
    0
}
pub(crate) extern "system" fn barrier_groups(this: This, count: u32, groups: *const u8) {
    if count > 0 && crate::host::place::narrow_groups() {
        match super::super::pack_barrier_groups(count, groups) {
            super::super::PackedGroups::Skip => {
                crate::host::place::NARROW_STATS[1].fetch_add(1, Relaxed);
                // Keep a zero-item marker so replay still invokes `state.synced()`.
                front(this).put(BARRIER_GROUPS, &[1u64 << 63]);
                return;
            }
            super::super::PackedGroups::Narrow(items) => {
                front(this).put_with(
                    BARRIER_GROUPS,
                    &[u64::from(items.len() as u32) | (1u64 << 63)],
                    &[bytes_of(items.as_ptr(), items.len())],
                );
                return;
            }
            super::super::PackedGroups::Global => {}
        }
    }
    front(this).put(BARRIER_GROUPS, &[u64::from(count)]);
}
pub(crate) extern "system" fn viewports(this: This, count: u32, items: *const D3D12_VIEWPORT) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(VIEWPORTS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
pub(crate) extern "system" fn scissors(this: This, count: u32, items: *const RECT) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(SCISSORS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
pub(crate) extern "system" fn blend_factor(this: This, factor: *const [f32; 4]) {
    let given = !factor.is_null();
    front(this).put_with(BLEND_FACTOR, &[u64::from(given)], &[bytes_of(factor, usize::from(given))]);
}
pub(crate) extern "system" fn heaps(this: This, count: u32, items: *const This) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(HEAPS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
