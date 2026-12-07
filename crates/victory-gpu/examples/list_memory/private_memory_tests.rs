use super::*;

#[test]
fn distinguishes_private_bytes_from_the_region_sum() {
    let region_bytes = 32 << 20;
    assert_eq!(private_label(Some(48 << 20), region_bytes), "private       48 MB");
    for missing in [None, Some(0)] {
        assert_eq!(private_label(missing, region_bytes), "private unavailable (32 MB in committed MEM_PRIVATE regions)");
        assert_eq!(private_label(missing, 0), "private unavailable");
    }
}

#[test]
fn reports_committed_private_storage() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
    let bytes = 32 << 20;
    // SAFETY: the OS chooses the address, and the allocation is released exactly once.
    let allocation = unsafe { VirtualAlloc(std::ptr::null(), bytes, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
    assert!(!allocation.is_null());
    let regions = private_regions();
    let label = private_label(private_bytes(), regions.committed);
    let freed = unsafe { VirtualFree(allocation, 0, MEM_RELEASE) };
    assert_ne!(freed, 0);
    assert!(regions.committed >= bytes as u64);
    println!("{label}");
}
