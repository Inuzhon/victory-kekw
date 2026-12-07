use super::bar_scratch::{self, BarScratch};
use windows::Win32::Graphics::Direct3D12::*;

fn buffer_barrier() -> D3D12_BUFFER_BARRIER {
    D3D12_BUFFER_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_ALL,
        SyncAfter: D3D12_BARRIER_SYNC_ALL,
        AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
        AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
        pResource: std::mem::ManuallyDrop::new(None),
        Offset: 0,
        Size: u64::MAX,
    }
}

/// The vectors are emptied, their capacity is kept, and a barrier's resource
/// is dropped once: no leak, no second drop.
#[test]
fn the_scratch_is_emptied_and_keeps_its_capacity() {
    let mut s = BarScratch::default();
    s.buffers.push(buffer_barrier());
    s.globals.push(D3D12_GLOBAL_BARRIER::default());
    let cap = s.buffers.capacity();
    s.clear();
    assert!(s.buffers.is_empty() && s.globals.is_empty() && s.kept.is_empty());
    assert_eq!(s.buffers.capacity(), cap);
    s.buffers.push(buffer_barrier());
    s.clear();
    assert!(s.buffers.is_empty());
}

/// A panic in the caller leaves the scratch empty and reusable: the guard
/// drops what the vectors hold on the way out.
#[test]
fn a_panic_empties_the_scratch_too() {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut g = bar_scratch::take();
        g.buffers.push(buffer_barrier());
        g.globals.push(D3D12_GLOBAL_BARRIER::default());
        panic!("a barrier that failed");
    }));
    let mut g = bar_scratch::take();
    assert!(g.buffers.is_empty() && g.globals.is_empty() && g.uavs.is_empty());
    g.buffers.push(buffer_barrier());
    g.clear();
}
