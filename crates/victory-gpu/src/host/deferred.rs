use super::*;

impl Deferred {
/// Holds `buffer` (`size` bytes of upload memory) until the list is
/// reset.
pub(super) fn hold_upload(&mut self, buffer: ID3D12Resource, size: u64) {
    ALIVE[6].fetch_add(1, Ordering::Relaxed);
    ALIVE[7].fetch_add(size, Ordering::Relaxed);
    self.upload_bytes += size;
    self.uploads.push(buffer);
}

/// The steps recorded last write title memory: what was brought up to
/// date before them is not any more.
pub(super) fn title_written(&mut self) {
    self.refreshed.clear();
    self.gpu_written.clear();
    self.filled.clear();
    self.constants.clear();
}

/// Clears all recorded entries while preserving heap allocations for reuse.
pub(super) fn clear(&mut self) {
    give_chunks(std::mem::take(&mut self.plane_uploads));
    give_uploads(std::mem::take(&mut self.pooled));
    // As on drop: the list's device-local scratch buffers go back to
    // the pool (`uav_pool`).
    let mut uavs = std::mem::take(&mut self.retired_uavs);
    uavs.append(&mut self.between_uavs);
    uav_pool::retire_uavs(uavs);
    ALIVE[6].fetch_sub(self.uploads.len() as u64, Ordering::Relaxed);
    ALIVE[7].fetch_sub(self.upload_bytes, Ordering::Relaxed);
    self.copies.clear();
    self.uploads.clear();
    self.prelude_uploads.clear();
    self.upload_bytes = 0;
    self.kept.clear();
    self.bound.clear();
    self.refreshed.clear();
    self.gpu_written.clear();
    self.filled.clear();
    self.constants.clear();
    self.batch_writes = None;
    self.textures.clear();
    self.writes.clear();
    self.backs.clear();
    self.back_wanted.clear();
    self.texture_backs.clear();
    #[cfg(feature = "diagnostics")]
    {
        self.dlss_capture.clear();
        self.material_probes.clear();
        self.gbuffer_capture.clear();
        self.gbuffer_depth = None;
        self.gbuffer_pre_resolve = None;
        self.gbuffer_pre_resolve_attempted = false;
        self.gbuffer_cbv.clear();
        self.gbuffer_early_alias = false;
        self.gbuffer_native_mesh_calls = 0;
        self.gbuffer_third_draw = None;
    }
    self.budget_zeroed = false;
    self.indirect_readable = 0;
    self.framegen_camera = Default::default();
    self.detiles.clear();
    self.placed_written.clear();
    self.placed_cbv = None;
    self.held.clear();
}
}
