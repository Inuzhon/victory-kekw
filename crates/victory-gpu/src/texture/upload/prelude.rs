use super::*;

/// Whether title textures that lists sample are uploaded on each list's
/// prelude at submission, when the check that refreshes the staging buffer
/// has run, if it changed or was never uploaded (`VICTORY_PRELUDE_UPLOADS=1`;
/// off: the list records the upload when it samples the texture, if the
/// staging buffer was changed then, as before; bakes and movie planes keep
/// that either way).
///
/// Ported from Belobug/VIctory-Belobug-AMD 5d6bd84 ("Upload title textures
/// in submission prelude to fix frame-order & flickering"), where it is the
/// only way. Recorded when the list samples a texture, an upload is left out
/// if the staging buffer held what the host copy holds at that moment; the
/// check at submission may then find the memory changed and detile it, and
/// only the next list that samples the texture uploads that: a frame late
/// when every list of the frame was recorded before the check (a ring of
/// video buffers then shows an old picture, a texture streamed in shows the
/// last one for a frame). Decided at submission, the copy takes what the
/// check found, in the submission that samples it. A candidate of the
/// flicker at scene loads (analysis 6.12).
pub(crate) fn prelude_uploads() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PRELUDE_UPLOADS").is_some_and(|v| v == "1"))
}


impl Last {
/// Tracks whether a linear plane's memory changed since the last check.
///
/// If the plane already changed earlier in `frame`, subsequent checks in the
/// same frame reuse `false` so every list uploads it. If the earlier check
/// in `frame` found it unchanged, re-sampling catches any mid-frame write
/// immediately rather than skipping a list on stale bytes. Four consecutive
/// changing checks enter a 30-frame video trust window.
///
/// Ported from `readmet3xt-lab/foxhound` commit `4349ab56` (GPL-3.0-or-later).
pub(crate) fn plane_step(&mut self, frame: u64, sample: impl FnOnce() -> Digest) -> bool {
    const VIDEO: u32 = 4;
    const TRUST: u64 = 30;
    if frame < self.plane_trust_until {
        return false;
    }
    if self.plane.is_some() && self.plane_frame == frame && !self.plane_same {
        return false;
    }
    let now = sample();
    let same = self.plane == Some(now);
    self.plane = Some(now);
    self.plane_frame = frame;
    self.plane_same = same;
    if same {
        self.plane_changes = 0;
    } else {
        self.plane_changes += 1;
        if self.plane_changes >= VIDEO {
            self.plane_changes = 0;
            self.plane_trust_until = frame + TRUST;
        }
    }
    same && self.plane_pending == 0 && self.plane_uploaded == Some(now)
}
}


impl PlaneUpload {
pub(crate) fn new(staging: &Arc<Staging>, reuse: bool) -> Self {
    if reuse {
        staging.last.lock().unwrap_or_else(|e| e.into_inner()).plane_pending += 1;
    }
    Self { staging: staging.clone(), reuse, pending: std::cell::Cell::new(reuse) }
}

pub(crate) fn remembers_snapshot(&self) -> bool {
    if !self.reuse {
        return false;
    }
    let last = self.staging.last.lock().unwrap_or_else(|e| e.into_inner());
    crate::frame::current() >= last.plane_trust_until
}

pub(crate) fn filled(&self, snapshot: Option<Digest>) {
    if self.reuse {
        let mut last = self.staging.last.lock().unwrap_or_else(|e| e.into_inner());
        last.plane_uploaded = snapshot;
        if self.pending.replace(false) {
            last.plane_pending -= 1;
        }
    }
    self.staging.uploaded.store(true, std::sync::atomic::Ordering::Relaxed);
}
}


impl Through {
/// Whether it was made for the two textures as they are now
/// ([`through_fits`]).
pub(crate) fn fits(&self, written: &D3D12_RESOURCE_DESC, read: &D3D12_RESOURCE_DESC) -> bool {
    through_fits(&self.parts, self.buffer.is_some(), written, read)
}
}


impl PreludeUpload {
/// The staging buffer, for the submission's check (`Step::Texture`).
pub(crate) fn staging(&self) -> Arc<Staging> {
    self.staging.clone()
}

/// On the submitting thread, once the check that refreshes the staging
/// buffer has run for this submission: `Some(first upload)` if the
/// list's prelude records the copy into the host texture, with what the
/// list's own upload noted when it was recorded (a host copy grown, the
/// levels on demand given memory, what the host copy holds).
pub(crate) fn finish_refresh(&self) -> Option<bool> {
    use std::sync::atomic::Ordering::Relaxed;
    // The host wrote the texture (a bake's copy into it) after this list
    // was recorded, on another recording thread: its title memory holds
    // what it held before, often another texture's bytes, and copying it
    // over the host's contents left them there for good (no later list
    // uploads a host-written texture): a character's baked skin drawn as
    // coloured specks or a blue face for a whole scene, in about half the
    // runs (the diner's bartender).
    if prelude_recheck() && is_host_written(self.resource) {
        static SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SKIPPED.fetch_add(1, Relaxed) + 1;
        if n <= 8 || n.is_power_of_two() {
            // SAFETY: a live texture.
            let desc = unsafe { self.copy.texture.GetDesc() };
            tracing::warn!(
                n,
                resource = format_args!("{:#x}", self.resource),
                width = desc.Width,
                height = desc.Height,
                format = desc.Format.0,
                "prelude upload left out: the host wrote the texture after the list that samples it was recorded"
            );
        }
        return None;
    }
    let Some(first_upload) = claim_upload(&self.staging.uploaded, &self.staging.dirty) else {
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexSkipped, 1);
        return None;
    };
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::TexUploads, 1);
    // A host copy that took the place of one with fewer levels: the slots
    // that show that one are made again once this upload has run.
    if self.staging.first == self.staging.level0 && self.copy.grown.swap(false, Relaxed) {
        crate::descriptor::host::levels_changed_after(self.staging.memory as u64);
    }
    // Levels on demand (`crate::tiles`): the held levels the staging
    // buffer holds as the title's are given the card's memory before the
    // prelude copies into them; else what the host copy now holds is
    // noted.
    match &self.on_demand {
        Some(on_demand) => {
            let waiting = on_demand.uploaded(self.staging.detiled.load(Relaxed), self.staging.memory as u64);
            self.staging.waiting.store(if waiting { crate::host::moment().max(1) } else { 0 }, Relaxed);
            // A texture picked by index has no staging buffer after this
            // upload: its slots are made due again by the texture pass.
            if waiting {
                crate::descriptor::host::levels_waiting(self.staging.memory as u64);
            }
        }
        None => self.staging.note_held(),
    }
    Some(first_upload)
}

/// Records the copy of the staging buffer into the host texture on
/// `list` (the prelude), the host texture in the copy destination state.
pub(crate) fn record(&self, list: &ID3D12GraphicsCommandList) {
    let texture = &self.copy.texture;
    // The staging buffer lives as long as `self.staging`, which the
    // list's steps hold until it is reset.
    for (i, footprint) in self.staging.footprints.iter().enumerate() {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: self.staging.first - self.staging.level0 + i as u32,
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(self.staging.copy_source()) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: self.staging.copy_base() + footprint.Offset,
                    ..*footprint
                },
            },
        };
        // SAFETY: an open list; both locations name live resources.
        unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
}
}
