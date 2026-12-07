use super::*;

impl HostHeap {
/// Slot `index` is made from record `key` and stays so (0: not). Under
/// the lock of `made`.
pub(crate) fn quick_is(&self, index: u32, key: u64) {
    if let Some(quick) = self.quick.get(index as usize) {
        quick.store(key, std::sync::atomic::Ordering::Release);
    }
}

pub(crate) fn raw_in(&self, index: u32) -> Option<usize> {
    use windows::core::Interface;
    let kept = self.kept.get(index as usize)?.lock().unwrap_or_else(|e| e.into_inner());
    Some(kept.as_ref()?.as_raw() as usize)
}

/// What slot `index` views (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn shown(&self, index: u32) -> Option<ID3D12Resource> {
    self.kept_in(index)
}
}
