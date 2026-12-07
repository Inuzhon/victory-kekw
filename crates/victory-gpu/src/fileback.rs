//! Owned CPU bytes backed by a temporary file. The optional CPU sides of
//! two-sided GPU buffers can otherwise add several GiB of private commit.
//! These mappings are never imported into D3D12;
//! submission snapshots still carry the bytes the GPU consumes. The caller
//! validates the destination with the asset-policy guard before using it.

use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};

pub(crate) struct MappedStorage {
    at: MEMORY_MAPPED_VIEW_ADDRESS,
    // Unmapped before this handle closes and deletes the temporary file.
    _file: File,
}

impl MappedStorage {
    pub(crate) fn new(folder: &Path, len: usize) -> io::Result<Self> {
        if len == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty file-backed CPU storage"));
        }
        let file = tempfile::tempfile_in(folder)?;
        file.set_len(len as u64)?;
        // SAFETY: our open, writable file has len zero-initialised bytes.
        // The view remains valid until Drop; the file stays open meanwhile.
        let at = unsafe {
            let section = CreateFileMappingW(file.as_raw_handle(), std::ptr::null(), PAGE_READWRITE, 0, 0, std::ptr::null());
            if section.is_null() {
                return Err(io::Error::last_os_error());
            }
            let at = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len);
            let error = at.Value.is_null().then(io::Error::last_os_error);
            CloseHandle(section);
            if let Some(error) = error {
                return Err(error);
            }
            at
        };
        Ok(Self { at, _file: file })
    }

    /// The caller must restrict concurrent writes to disjoint ranges and
    /// keep this storage alive while using the returned pointer.
    pub(crate) fn as_mut_ptr(&mut self) -> *mut u8 {
        self.at.Value.cast()
    }
}

impl Drop for MappedStorage {
    fn drop(&mut self) {
        // SAFETY: this is the live view created by new, owned by this value.
        unsafe { UnmapViewOfFile(self.at); }
    }
}

#[cfg(test)]
mod tests;
