use super::*;

impl CardCpu {
pub(super) fn private_enabled() -> bool {
    (CPU_MIRROR_FILES.get().is_some() || crate::asked_for!("VICTORY_CARD_CPU_HEAP"))
        && crate::host::own_sends() && !crate::host::upcheck::on()
}

pub(super) fn allocate(size: u64) -> Option<(Self, *mut u8)> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    if Self::private_enabled() {
        if let Some(folder) = CPU_MIRROR_FILES.get() {
            match crate::fileback::MappedStorage::new(folder, usize::try_from(size).ok()?) {
                Ok(mut storage) => {
                    let data = storage.as_mut_ptr();
                    FILE_CPU_BYTES.fetch_add(size, Ordering::Relaxed);
                    return Some((Self::File { _storage: storage, size }, data));
                }
                Err(error) => {
                    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                    if !SAID.swap(true, Ordering::Relaxed) {
                        tracing::warn!(%error, "file-backed CPU mirror unavailable; falling back to private memory");
                    }
                }
            }
        }
        // SAFETY: fresh, zero-filled process pages owned until this mirror drops.
        let data = unsafe { VirtualAlloc(std::ptr::null(), usize::try_from(size).ok()?, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        if !data.is_null() {
            PRIVATE_CPU_BYTES.fetch_add(size, Ordering::Relaxed);
            return Some((Self::Private { address: data as usize, size }, data.cast()));
        }
    }
    let (buffer, data) = host()?.shared_buffer(size)?;
    Some((Self::Shared(buffer), data))
}

pub(super) fn shared(&self) -> Option<&ID3D12Resource> {
    match self { Self::Shared(buffer) => Some(buffer), Self::Private { .. } | Self::File { .. } => None }
}
}
