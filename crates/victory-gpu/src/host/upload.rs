use super::*;

impl Host {
/// The queue everything of ours runs on, for a call that must go to it
/// in order with the lists (`crate::tiles`: a texture's levels are
/// given memory ahead of the list that uploads them).
pub(crate) fn queue(&self) -> &ID3D12CommandQueue {
    &self.queue
}

/// A pooled, persistently mapped read-back buffer of at least `size`
/// bytes (`crate::texback::ReadBack`).
pub(crate) fn read_back(&self, size: u64) -> Option<crate::texback::ReadBack> {
    crate::texback::take_read_back(self, size)
}

/// A buffer in the upload heap, mapped for writing.
/// A buffer of `size` bytes the card writes and we read (a read back),
/// in the state copies into it need. One made before is given again when
/// nobody else holds it: every holder keeps its buffer until the list
/// that copies into it has run (`defer_read_back`, `texback::Back`), so
/// a buffer only the pool holds is not in use. A capture showed about two
/// CreateCommittedResource calls a frame here.
/// Behind `VICTORY_READ_BACK_POOL=1`; off, a new buffer each time, as
/// before.
///
/// Buffers up to 16 MiB were kept, 32 at most, never let go: in an
/// open world run 12 a frame were still made against 6 given
/// again, and the textures-read-back step of the lists' close was slow
/// for it. Now buffers up to
/// `LARGEST` are kept, up to `KEPT_BYTES` in all, and one nobody holds
/// makes room for a new size when the pool is full.
pub(crate) fn read_back_buffer(&self, size: u64) -> Option<ID3D12Resource> {
    /// Buffers up to this size are kept: up to 16 MiB rounded up to a
    /// power of two from 64 KiB, larger ones to a multiple of 8 MiB.
    const LARGEST: u64 = 256 << 20;
    const KEPT: usize = 48;
    const KEPT_BYTES: u64 = 1 << 30;
    static POOL: Mutex<Vec<(u64, ID3D12Resource)>> = Mutex::new(Vec::new());
    static ON: OnceLock<bool> = OnceLock::new();
    // SAFETY: a live buffer of the pool's; the count before the
    // reference taken here tells whether anyone else holds it, and only
    // the pool hands it out, under its lock.
    let idle = |buffer: &ID3D12Resource| unsafe {
        let vtable = Interface::vtable(buffer);
        let count = (vtable.base__.base__.base__.base__.AddRef)(buffer.as_raw());
        (vtable.base__.base__.base__.base__.Release)(buffer.as_raw());
        count == 2
    };
    let pooled = size <= LARGEST && *ON.get_or_init(|| std::env::var_os("VICTORY_READ_BACK_POOL").is_some_and(|v| v == "1"));
    let size = match size {
        _ if !pooled => size,
        0..=0x100_0000 => size.max(64 << 10).next_power_of_two(),
        _ => size.next_multiple_of(8 << 20),
    };
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if pooled
        && let Some((_, buffer)) = pool.iter().find(|(kept, buffer)| *kept == size && idle(buffer))
    {
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::ReadBacksReused, 1);
        return Some(buffer.clone());
    }
    #[cfg(feature = "diagnostics")]
    {
        crate::copystat::add(crate::copystat::C::ReadBacksMade, 1);
        crate::copystat::add(crate::copystat::C::ReadBacksMadeBytes, size);
    }
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    let create = |buffer: &mut Option<ID3D12Resource>| {
        // SAFETY: plain creation of a read-back buffer.
        unsafe {
            self.device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                buffer,
            )
        }
    };
    let mut made = create(&mut buffer);
    if made.is_err() && crate::fetchmem::on() {
        // A small buffer must not cost the title its life: one more try after a moment, while the card
        // retires what it holds; the caller goes on without a read back.
        std::thread::sleep(std::time::Duration::from_millis(5));
        buffer = None;
        made = create(&mut buffer);
    }
    match made {
        Ok(()) => {
            if let Some(buffer) = &buffer {
                crate::residency::placed(buffer, size);
            }
            if pooled && let Some(buffer) = &buffer {
                let full = |pool: &Vec<(u64, ID3D12Resource)>| {
                    pool.len() >= KEPT || pool.iter().map(|(kept, _)| kept).sum::<u64>() + size > KEPT_BYTES
                };
                while full(&pool) {
                    let Some(i) = pool.iter().position(|(_, b)| idle(b)) else {
                        break;
                    };
                    pool.swap_remove(i);
                }
                if !full(&pool) {
                    pool.push((size, buffer.clone()));
                }
            }
            buffer
        }
        Err(e) => {
            tracing::warn!(error = %e, size, "no read-back buffer");
            None
        }
    }
}

/// A committed upload buffer of `size` bytes, mapped.
///
/// Refused for want of memory (`0x8007000E`), it is asked again once after every spare no
/// list holds is freed ([`free_all_spares`]): the scratch chunks and the pooled copy
/// sources are buffers in the same budget, and while a sweep frees them only once the
/// PC's own memory is short, and keeps some when plenty of it is free, that budget can
/// run out first. With 15.7 GB of RAM, 368 buffers of 256 KiB were refused in 4 s at
/// world load and the run ended there (#944).
pub(crate) fn upload_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    // (cut from a block, if it is small enough: `crate::pool::cpu_buffer`)
    if let Some(cut) = crate::pool::cpu_buffer(&self.device, crate::pool::CpuBuffer::Upload, size) {
        return Some(cut);
    }
    self.upload_buffer_own(size)
}

/// [`Host::upload_buffer`] as an allocation of its own.
pub(crate) fn upload_buffer_own(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    self.try_upload_buffer_own(size)
        .inspect_err(|e| Self::report_upload_error(size, e))
        .ok()
}

pub(crate) fn report_upload_error(size: u64, error: &windows::core::Error) {
    crate::residency::allocation_error(error);
    tracing::warn!(%error, size, "no upload buffer");
}

pub(crate) fn try_upload_buffer_own(&self, size: u64) -> windows::core::Result<(ID3D12Resource, *mut u8)> {
    MADE[0].fetch_add(1, Ordering::Relaxed);
    MADE[1].fetch_add(size, Ordering::Relaxed);
    let (made, freed) = make_or_free_and_retry(|| self.make_upload_buffer(size), free_all_spares);
    if freed > 0 && made.is_ok() {
        let times = UPLOAD_RETRIED.fetch_add(1, Ordering::Relaxed) + 1;
        if times.is_power_of_two() {
            tracing::warn!(
                size,
                freed_mb = freed >> 20,
                times,
                "an upload buffer refused for want of memory (0x8007000E) was made once the spares were freed"
            );
        }
    }
    made
}

/// [`Host::upload_buffer`]'s one try.
pub(super) fn make_upload_buffer(&self, size: u64) -> windows::core::Result<(ID3D12Resource, *mut u8)> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    let mut data = std::ptr::null_mut();
    // SAFETY: plain creation and mapping of an upload buffer.
    unsafe {
        self.device
            .CreateCommittedResource(
                &heap,
                buffer_not_resident(),
                &desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut buffer,
            )
            .and_then(|()| {
                let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                buffer_resident(&self.device, b)?;
                b.Map(0, None, Some(&mut data))
            })
    }?;
    let buffer = buffer.ok_or_else(windows::core::Error::empty)?;
    #[cfg(feature = "diagnostics")]
    crate::book::made(&buffer, || "an upload buffer".into());
    crate::residency::placed(&buffer, size);
    Ok((buffer, data.cast()))
}

/// CPU-cached (`WRITE_BACK`, `L0`) GPU buffer in `COMMON` state; returns
/// the raw error so [`Host::upload_buffer_maybe_wb`] can fall back cleanly.
pub(crate) fn writeback_upload_buffer(&self, size: u64) -> windows::core::Result<(ID3D12Resource, *mut u8)> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    let mut data = std::ptr::null_mut();
    // SAFETY: plain creation and mapping of a CPU write-back L0 buffer.
    let made = unsafe {
        self.device
            .CreateCommittedResource(
                &heap,
                buffer_not_resident(),
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
            .and_then(|()| {
                let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                buffer_resident(&self.device, b)?;
                b.Map(0, None, Some(&mut data))
            })
    };
    #[cfg(feature = "diagnostics")]
    if made.is_ok()
        && let Some(b) = &buffer
    {
        crate::book::made(b, || "a write-back upload buffer".into());
    }
    match made {
        Ok(()) => {
            MADE[0].fetch_add(1, Ordering::Relaxed);
            MADE[1].fetch_add(size, Ordering::Relaxed);
            Ok((buffer.ok_or_else(windows::core::Error::empty)?, data.cast()))
        }
        Err(e) => {
            tracing::debug!(error = %e, size, "write-back upload buffer failed; falling back to upload heap");
            Err(e)
        }
    }
}

/// Allocates a write-back `L0` buffer when `wb` is requested and supported,
/// otherwise falls back to [`Host::upload_buffer`]. Returns `(buffer, ptr, is_wb)`.
pub(crate) fn upload_buffer_maybe_wb(&self, size: u64, wb: bool) -> Option<(ID3D12Resource, *mut u8, bool)> {
    use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL};
    static WB_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
    if wb && WB_OK.load(Ordering::Relaxed) {
        match self.writeback_upload_buffer(size) {
            Ok((buffer, data)) => return Some((buffer, data, true)),
            Err(e) if matches!(e.code(), E_INVALIDARG | E_NOTIMPL | DXGI_ERROR_UNSUPPORTED) => {
                tracing::warn!(error = %e, "write-back upload memory unsupported; using upload heap");
                WB_OK.store(false, Ordering::Relaxed);
            }
            Err(_) => {}
        }
    }
    let (buffer, data) = self.upload_buffer(size)?;
    Some((buffer, data, false))
}
}
