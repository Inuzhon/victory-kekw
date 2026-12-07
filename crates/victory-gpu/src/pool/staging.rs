use super::*;

impl Drop for StagingPiece {
    fn drop(&mut self) {
        lock(&STAGING).give(self.0, now());
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct StagingGrowth {
    pub(crate) preferred: u64,
    pub(crate) retry_full_at: u64,
}

impl StagingGrowth {
    /// Reuse a successful smaller size during the pool's backoff interval.
    /// Below 16 MiB, try just the rounded request to bound driver calls.
    pub(crate) fn make<T>(
        &mut self,
        bytes: u64,
        now: u64,
        mut make: impl FnMut(u64) -> windows::core::Result<T>,
    ) -> Result<(T, u64), (u64, windows::core::Error)> {
        let minimum = bytes.next_multiple_of(64 << 10);
        let mut size = if now >= self.retry_full_at {
            BLOCK
        } else if self.preferred >= minimum {
            self.preferred
        } else {
            minimum.next_power_of_two()
        };
        let starting_size = size;
        loop {
            match make(size) {
                Ok(memory) => {
                    if size < starting_size {
                        self.preferred = size;
                        self.retry_full_at = now.saturating_add(GROWTH_BACKOFF_MS);
                    }
                    return Ok((memory, size));
                }
                Err(error) if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY && size > minimum => {
                    size = if size > (16 << 20) { (size / 2).max(minimum) } else { minimum };
                }
                Err(error) => return Err((size, error)),
            }
        }
    }
}

pub(crate) static STAGING_GROWTH: Mutex<StagingGrowth> = Mutex::new(StagingGrowth { preferred: BLOCK, retry_full_at: 0 });

/// `bytes` of upload memory, all zeros: the buffer it lies in, where in
/// that buffer, and its mapping. `None`: not pooled.
pub(crate) fn staging(host: &crate::host::Host, bytes: u64) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8)> {
    if !staging_on() {
        return None;
    }
    // Copies from a buffer begin at multiples of 512.
    let bytes = bytes.checked_next_multiple_of(512)?;
    let (piece, memory, again) = take_from_with_growth(&STAGING, bytes, 512, || Ripe::ALL, || {
        // Only gate speculative bindless prefetch on staging-pool growth
        // headroom; table-bound textures and decoration bakes are sampled
        // immediately and would otherwise read uninitialized/reused VRAM.
        let speculative = crate::texture::PICKING.get().is_some() && !crate::texture::BAKING.get();
        if speculative && !crate::residency::allow_staging_growth(false) {
            return BlockGrowth::Deferred;
        }
        // Copy the growth preference so neither lock is held across D3D12 calls.
        let previous = *lock(&STAGING_GROWTH);
        let mut growth = previous;
        BlockGrowth::Attempted(match growth.make(bytes, now(), |size| host.try_upload_buffer_own(size)) {
            Ok(((buffer, data), size)) => {
                if growth != previous {
                    growth.retry_full_at = now().saturating_add(GROWTH_BACKOFF_MS);
                    *lock(&STAGING_GROWTH) = growth;
                }
                crate::host::name(&buffer, || "staging of textures (a block)".into());
                Some((Upload(buffer, data), size))
            }
            Err((size, error)) => {
                crate::host::Host::report_upload_error(size, &error);
                None
            }
        })
    })?;
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.0, piece.start, data))
}
