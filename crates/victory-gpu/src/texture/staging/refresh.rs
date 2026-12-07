use super::*;

impl Staging {
/// Levels on demand: what says, beside the mapping, which levels of
/// the texture are the title's now. First the lowest level a live view
/// of the texture shows (0 without a view that says): the title's own
/// word, a texture it holds from level 3 on is viewed from level 3.
/// Then where the next texture placed in this one's span starts, in
/// bytes from this one's start (`u64::MAX`: none does): for a texture
/// viewed from level 0 although a neighbour sits where its large
/// levels would be.
pub(crate) fn judgement(&self) -> [u64; 2] {
    let start = self.memory as u64;
    let first = crate::descriptor::host::first_viewed(start).map_or(0, u64::from);
    let limit = crate::descriptor::host::next_start(start, start.saturating_add(self.layout.size))
        .map_or(u64::MAX, |at| at - start);
    [first, limit]
}

/// What [`Staging::judgement`] said at the last detiling.
pub(crate) fn judged(&self) -> [u64; 2] {
    use std::sync::atomic::Ordering::Relaxed;
    [self.judged[0].load(Relaxed), self.judged[1].load(Relaxed)]
}

/// Levels on demand: the levels that are the title's now, a bit a
/// level. A level is held if no view starts above it, its bytes end
/// before the next texture starts, and all of them are mapped. The
/// smallest levels share the texture's first block and are held
/// together. (The console layout: that block first, then the other
/// levels from the smallest up, level 0 last:
/// `victory_formats::texture::Layout`.) A texture this cannot tell
/// the levels of holds them all.
pub(crate) fn held_levels(&self, [first, limit]: [u64; 2]) -> u32 {
    let mips = &self.layout.mips;
    if self.layout.slices != 1 || mips.is_empty() || mips.len() > 32 {
        return u32::MAX;
    }
    let tail = (self.layout.first_tail_mip as usize).min(mips.len());
    let there = |from: u64, to: u64| {
        to > from && to <= limit && committed(self.memory.wrapping_add(from as usize), (to - from) as usize)
    };
    let mut held = 0u32;
    for (level, m) in mips.iter().enumerate().take(tail) {
        let end = if level == 0 { self.layout.slice_size } else { mips[level - 1].offset };
        if level as u64 >= first && there(m.offset, end) {
            held |= 1 << level;
        }
    }
    if tail < mips.len() && there(0, self.layout.alignment.min(self.layout.slice_size)) {
        for level in tail..mips.len() {
            if level as u64 >= first {
                held |= 1 << level;
            }
        }
    }
    held
}

/// Forgets what the staging buffer was last filled from: the next
/// refresh detiles anew, whether the memory changed or not.
pub(crate) fn forget(&self) {
    let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
    *last = Last { plane_pending: last.plane_pending, ..Last::default() };
}

/// The title memory the texture is read from: address and bytes.
pub(crate) fn memory(&self) -> (usize, usize) {
    (self.memory as usize, self.read)
}

/// The title's level and the array slice of the staging buffer's part
/// `i`.
pub(crate) fn part(&self, i: usize) -> (u32, u32) {
    let mips = self.mips - self.first;
    (self.first + i as u32 % mips, i as u32 / mips)
}

/// The host copy holds what the staging buffer was filled from
/// ([`unchanged`]).
pub(crate) fn note_held(&self) {
    let hash = self.last.lock().unwrap_or_else(|e| e.into_inner()).hash;
    *self.holds.lock().unwrap_or_else(|e| e.into_inner()) = hash.map(|hash| (self.first, hash));
}

/// Detiles the texture memory into the staging buffer if it changed
/// since the last time (and is mapped at all).
pub(crate) fn refresh(&self) {
    use std::sync::atomic::Ordering::Relaxed;
    let started = std::time::Instant::now();
    let _texture = crate::timeline::span("a texture's refresh");
    let read = self.refresh_now();
    let preparing = &crate::host::PREPARING;
    preparing[2].fetch_add(started.elapsed().as_micros() as u64, Relaxed);
    preparing[3].fetch_add(read as u64, Relaxed);
}

pub(crate) fn movie_plane(&self) -> bool {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8_UNORM;
    let desc = &self.layout.desc;
    let first = self.footprints.first();
    let plane = !self.on_demand
        && desc.dimension == victory_formats::texture::Dimension::Tex2d
        && desc.swizzle.0 == 0
        && desc.depth == 1
        && desc.mips == 1
        && desc.samples == 1
        && first.is_some_and(|f| f.Offset == 0 && f.Footprint.Format == DXGI_FORMAT_R8_UNORM);
    if plane {
        return true;
    }
    // Do not widen the upload path on a guess. A close match keeps its
    // old upload; only Bink's alpha plane is known to be a real decoder
    // plane, so it extends the movie gate on its own (the 2026-11-27
    // 22:12:09 near-miss was A8_UNORM and had only the Bink signal).
    let near = desc.dimension == victory_formats::texture::Dimension::Tex2d
        && desc.swizzle.0 == 0
        && desc.element_bytes == 1
        && desc.block == 1
        && first.is_some();
    if near {
        let f = first.expect("a first footprint");
        if movie_alpha_plane_format(f.Footprint.Format) {
            // Only an open Bink movie's alpha plane is a movie plane.
            // Ordinary CPU-written A8 UI textures refresh every frame and
            // would otherwise keep the four-present lease renewed forever
            // (and, through `note_movie_plane`, the 1,200-present Bink idle
            // lease too), leaving frame generation retired after a movie.
            crate::streamline::note_alpha_plane();
            once!(
                format = f.Footprint.Format.0,
                size = ?[desc.width, desc.height],
                "a CPU-written alpha movie plane was recognised by the movie gate"
            );
        } else {
            once!(
                on_demand = self.on_demand,
                depth = desc.depth,
                mips = desc.mips,
                samples = desc.samples,
                footprints = self.footprints.len(),
                offset = f.Offset,
                format = f.Footprint.Format.0,
                size = ?[desc.width, desc.height],
                "a CPU-written plane nearly matched the movie plane upload; frame generation is held off only by the Bink signal"
            );
        }
    }
    false
}

/// Whether the plane matches the last snapshot filled for a submission.
pub(crate) fn plane_unchanged(&self, len: usize) -> bool {
    let frame = crate::frame::current();
    let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
    last.plane_step(frame, || with_title(self.memory, len, digest))
}

/// Returns the bytes of title memory read.
pub(crate) fn refresh_now(&self) -> usize {
    let whole = std::time::Instant::now();
    let read = self.refresh_timed();
    REFRESH_WAITS[3].fetch_add(whole.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
    read
}

pub(crate) fn refresh_timed(&self) -> usize {
    let size = self.read;
    let start = self.memory as usize;
    let mut last = waited(0, || self.last.lock().unwrap_or_else(|e| e.into_inner()));
    let last = &mut *last;
    let exact = self.exact.swap(false, std::sync::atomic::Ordering::Relaxed);
    let alone = self.once.load(std::sync::atomic::Ordering::Relaxed);
    if alone && !exact && last.hash.is_some() {
        return 0;
    }
    if !alone && let Some((now, changed)) = waited(1, || crate::watch::writes_since(start, start + size, false, last.asked)) {
        if !exact && last.asked != 0 && !changed {
            return 0;
        }
        last.asked = now;
        // Read through the copy, which stands unmapped pages: memory of
        // big pools is too slow to ask page by page.
        with_read(size, |read| {
            crate::host::copy_mapped(read.as_mut_ptr(), self.memory, size, false);
            self.detile(read);
        });
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexWatched, size as u64);
        return size;
    }
    // View memory has no write-watch, and a texture there was hashed
    // whole at every check: 229 MB and 51 ms a frame in a gameplay view
    // where two textures change (run 58). It is guarded now, as buffers
    // in view memory are: a write of the title's to it faults once and
    // is noted, a mapping is announced by the runtime. While neither
    // happened the texture is as it was. What the guard cannot see (a
    // write to the same pages through another view) is still found by
    // the hash, which is taken every eighth frame only, by the
    // texture's address, so the textures take turns.
    // `VICTORY_TEXTURE_GUARD=0` hashes at every check, as before.
    static GUARD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // The guard saw no write: a change the hash finds came another way.
    let mut blind = false;
    // The guard saw a write since the last check.
    let mut seen = false;
    if !alone
        && *GUARD.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_GUARD").is_none_or(|v| v != "0"))
        && let Some((now, changed)) = waited(1, || crate::watch::writes_since(start, start + size, true, last.asked))
    {
        const HASH_EVERY: u64 = 8;
        let unwritten = last.asked != 0 && !changed;
        last.asked = now;
        let frame = crate::frame::current();
        let turn = frame
            .wrapping_add(turn_phase(start))
            .is_multiple_of(HASH_EVERY);
        // A texture starts hot: one written that way from its first
        // frames on changes before the hash has ever caught it.
        if last.hot_until == 0 {
            last.hot_until = frame + HOT_FRAMES;
        }
        let hot = hot_textures() && frame < last.hot_until;
        if !exact && unwritten && !turn && !hot {
            return 0;
        }
        blind = unwritten;
        seen = !unwritten && partial_written();
    }
    // A change the guard did not see: hashed at every check for a while.
    let found_blind = |last: &mut Last| {
        if blind && hot_textures() {
            last.hot_until = crate::frame::current() + HOT_FRAMES;
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexHot, 1);
        }
    };
    // From here on the texture's memory may be read in place. Held until
    // that read is done: the runtime changes what title memory shows
    // only with this taken alone, so what `committed` finds mapped
    // stays mapped (see `crate::watch::title_memory_reading`; without
    // it a page went between the asking and the read in runs 71 and
    // 74).
    static LOCKLESS: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("VICTORY_REFRESH_LOCKLESS").is_some_and(|v| v == "1")
    });
    if *LOCKLESS {
        let epoch = crate::watch::changes();
        if epoch.is_multiple_of(2) && with_read(size, |bytes| {
            if !crate::host::read_into(self.memory, bytes) || epoch != crate::watch::changes() {
                return false;
            }
            let hash = digest(bytes);
            if last.hash != Some(hash) {
                // Streamed mip selection still needs the mapping guard.
                if self.on_demand {
                    return false;
                }
                last.hash = Some(hash);
                found_blind(last);
                self.detile(bytes);
            }
            true
        }) {
            return size;
        }
    }
    let _mapped = if no_wait() && !exact {
        // Not waited for: while the runtime remaps title memory the
        // texture is read through the kernel instead, whole or not at
        // all (`no_wait`).
        let Some(mapped) = crate::watch::title_memory_reading_of_now(self.memory as usize, size) else {
            return self.refresh_unlocked(last, size);
        };
        mapped
    } else if exact && exact_unlocked() {
        match crate::watch::title_memory_reading_of_now(self.memory as usize, size) {
            Some(mapped) => mapped,
            None => match self.refresh_exact_unlocked(last, size) {
                Some(read) => {
                    if read {
                        found_blind(last);
                    }
                    return size;
                }
                None => waited(2, || crate::watch::title_memory_reading_of(self.memory as usize, size)),
            },
        }
    } else {
        waited(2, || crate::watch::title_memory_reading_of(self.memory as usize, size))
    };
    if !committed(self.memory, size) {
        // Partly mapped: a streamed texture with only some mips' pages
        // there, the usual state while it streams in. Read through the
        // copy, which stands unmapped pages (zeros), and upload what
        // is there; nothing at all mapped changes nothing.
        // shortcut: read again at most every 30 frames while the guards
        // see no write ([`partial_due`]): a change they miss shows up
        // to 30 frames late.
        let frame = crate::frame::current();
        if !exact && !partial_due(last.partial, frame, seen) {
            if seen {
                // Read in the next frame: the write is not forgotten.
                last.asked = 0;
            }
            return 0;
        }
        last.partial = Some(frame);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
        let changed = with_read(size, |read| {
            crate::host::copy_mapped(read.as_mut_ptr(), self.memory, size, false);
            let hash = digest(read);
            if last.hash == Some(hash) {
                return false;
            }
            last.hash = Some(hash);
            if read.iter().all(|&b| b == 0) {
                return false;
            }
            self.detile(read);
            true
        });
        #[cfg(feature = "diagnostics")]
        if changed {
            crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
        }
        if changed {
            found_blind(last);
        }
        return size;
    }
    // (A texture with pages in views the runtime keeps in its books
    // alone, `VICTORY_SOFT_VIEWS`, has no memory to read in place: its
    // bytes come from the pages, through the copy. `_mapped` is held: no
    // view becomes one of those before the read in place below is done.)
    if through_copy() || !crate::watch::soft_runs(start, size).is_empty() {
        return with_title(self.memory, size, |tiled| {
            let hash = digest(tiled);
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
            if last.hash == Some(hash) {
                return size;
            }
            last.hash = Some(hash);
            found_blind(last);
            self.detile(tiled);
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
            size
        });
    }
    // SAFETY: committed memory of the texture's layout size, and it
    // stays committed while `_mapped` is held.
    let tiled = unsafe { std::slice::from_raw_parts(self.memory, size) };
    let hash = digest(tiled);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
    if last.hash == Some(hash) {
        return size;
    }
    last.hash = Some(hash);
    found_blind(last);
    self.detile(tiled);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
    size
}

/// A refresh while the runtime is remapping title memory ([`no_wait`]):
/// the texture is read through the kernel, which fails if a page of it
/// is not there at this moment. Then a staging buffer that was filled
/// before keeps what it holds and the texture is looked at again at its
/// next refresh (what was learnt about writes to it is forgotten, so
/// that it is not passed over as unwritten); one never filled takes the
/// pages that are there ([`Staging::fill`]). Returns the bytes read.
pub(crate) fn refresh_unlocked(&self, last: &mut Last, size: usize) -> usize {
    use std::sync::atomic::Ordering::Relaxed;
    let read = with_read(size, |read| {
        if !crate::host::read_into(self.memory, read) {
            return false;
        }
        let hash = digest(read);
        if last.hash != Some(hash) {
            last.hash = Some(hash);
            self.detile(read);
        }
        true
    });
    if read {
        UNLOCKED[0].fetch_add(1, Relaxed);
        size
    } else if last.hash.is_none() && fill_unlocked() {
        self.fill(last, size)
    } else {
        UNLOCKED[1].fetch_add(1, Relaxed);
        last.asked = 0;
        0
    }
}

/// An exact refresh (for a bake) that finds the runtime remapping
/// title memory ([`exact_unlocked`]): the texture is read whole through
/// the kernel, which needs no lock and fails if a page of it is not
/// there; read, it is what title memory holds now, as a read under the
/// lock would be. `Some(changed)` if read (and detiled if it changed),
/// `None` if a page was missing: then the refresh waits for the lock
/// as before.
pub(crate) fn refresh_exact_unlocked(&self, last: &mut Last, size: usize) -> Option<bool> {
    use std::sync::atomic::Ordering::Relaxed;
    let mut changed = false;
    let read = with_read(size, |read| {
        if !crate::host::read_into(self.memory, read) {
            return false;
        }
        let hash = digest(read);
        if last.hash != Some(hash) {
            last.hash = Some(hash);
            self.detile(read);
            changed = true;
        }
        true
    });
    EXACT_UNLOCKED[usize::from(!read)].fetch_add(1, Relaxed);
    read.then_some(changed)
}

/// The first filling of the staging buffer while the runtime is
/// remapping title memory, of a texture not all of which can be read:
/// with the pages that are there, zeros for the others, as a partly
/// mapped texture is filled under the lock. Pages that are away only
/// for the moment of a change (the runtime unmaps the rest of a view to
/// change one page of it) are read when that change is over. If less
/// was read than was mapped when the upload was recorded, or is mapped
/// now, the texture's slots are looked at again.
pub(crate) fn fill(&self, last: &mut Last, size: usize) -> usize {
    use std::sync::atomic::Ordering::Relaxed;
    let start = self.memory as u64;
    let mut there = 0;
    let got = with_read(size, |read| {
        let mut got = 0;
        for _ in 0..4 {
            got = crate::host::read_there(self.memory, read) as u64;
            there = mapped_bytes(self.memory, size);
            if got >= there.max(self.expected.load(Relaxed)) {
                break;
            }
            crate::watch::change_over();
        }
        if got != 0 {
            last.hash = Some(digest(read));
            self.detile(read);
        }
        got
    });
    last.partial = Some(crate::frame::current());
    UNLOCKED[2].fetch_add(1, Relaxed);
    if got < there.max(self.expected.load(Relaxed)) {
        UNLOCKED[3].fetch_add(1, Relaxed);
        last.asked = 0;
        crate::descriptor::host::read_short(start);
    } else {
        crate::descriptor::host::read_all(start);
    }
    size
}

/// Whether this staging buffer is detiled on the card (`VICTORY_GPU_DETILE`).
pub(crate) fn is_gpu(&self) -> bool {
    self.gpu.is_some()
}

/// The buffer the list copies the texture's subresources from.
pub(crate) fn copy_source(&self) -> &ID3D12Resource {
    self.gpu.as_ref().map_or(&self.buffer, |g| &g.linear)
}

/// Offset in [`Staging::copy_source`] where the footprints begin.
pub(crate) fn copy_base(&self) -> u64 {
    if self.gpu.is_some() { 0 } else { self.base }
}

/// On the card's way: records in `list` (the prelude of a list of
/// submission `submission`) the detiling of the staging buffer, unless
/// a prelude of the same submission already did. False if nothing was
/// recorded.
pub(crate) fn record_detile(&self, list: &ID3D12GraphicsCommandList, submission: u64) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let (Some(gpu), Some(detiler)) = (&self.gpu, crate::gpudetile::detiler()) else {
        return false;
    };
    if gpu.recorded.swap(submission, Relaxed) == submission {
        return false;
    }
    crate::gpudetile::record(list, detiler, &self.buffer, &gpu.linear, &gpu.jobs);
    crate::gpudetile::STATS[0].fetch_add(1, Relaxed);
    crate::gpudetile::STATS[1].fetch_add(gpu.jobs.len() as u64, Relaxed);
    true
}

/// Detiles `tiled` (the texture's memory) into the staging buffer.
pub(crate) fn detile(&self, tiled: &[u8]) {
    self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
    // Levels on demand: which levels are the title's is judged here,
    // once, for what the staging buffer holds from now on. The step
    // that gives levels their memory goes by this answer.
    let held = if self.on_demand {
        use std::sync::atomic::Ordering::Relaxed;
        let judged = self.judgement();
        self.judged[0].store(judged[0], Relaxed);
        self.judged[1].store(judged[1], Relaxed);
        let held = self.held_levels(judged);
        self.detiled.store(held, Relaxed);
        held
    } else {
        u32::MAX
    };
    #[cfg(feature = "diagnostics")]
    if tiled.iter().all(|&b| b == 0) {
        tracing::debug!(
            memory = ?self.memory,
            desc = ?self.layout.desc,
            "a sampled texture's memory is all zero (not streamed yet, or a failed BCPack read)"
        );
    }
    use std::sync::atomic::Ordering::Relaxed;
    let started = std::time::Instant::now();
    let size = (self.layout.size as usize).min(tiled.len());
    if let Some(mode) = BY_MODE.get(self.layout.desc.swizzle.0 as usize) {
        mode.fetch_add(size as u64, Relaxed);
    }
    if let Some(gpu) = &self.gpu {
        // The card's way: the bytes as they are, and which levels are
        // the title's; the prelude's shader does the rest.
        // SAFETY: the staging buffer's mapping holds `gpu.raw.bytes`
        // (the layout's size, then the mask and the tables), written
        // only here, under `last`'s lock.
        unsafe {
            std::ptr::copy_nonoverlapping(tiled.as_ptr(), self.data, size);
            crate::gpudetile::write_mask(&gpu.raw, self.data, held);
        }
        crate::gpudetile::STATS[2].fetch_add(size as u64, Relaxed);
        crate::gpudetile::STATS[3].fetch_add(started.elapsed().as_micros() as u64, Relaxed);
        return;
    }
    DETILED[1].fetch_add(size as u64, Relaxed);
    DETILED[2].fetch_add(1, Relaxed);
    let _timed = DetileTimed(started);
    for (i, (footprint, &rows)) in self.footprints.iter().zip(&self.rows).enumerate() {
        let (mip, slice) = self.part(i);
        let f = footprint.Footprint;
        let pitch = f.RowPitch as usize;
        // The last row of the last subresource is not padded to its pitch
        // (VIctory 4fc9d70): to the end of the buffer at most, where a
        // block of the pool goes on with another texture's.
        let len = (pitch * rows as usize * f.Depth as usize)
            .min(self.bytes.saturating_sub(footprint.Offset) as usize);
        // SAFETY: the subresource's part of the mapped staging buffer.
        let linear = unsafe {
            std::slice::from_raw_parts_mut(self.data.add(footprint.Offset as usize), len)
        };
        if mip < 32 && held & (1 << mip) == 0 {
            // Not the title's: zeros, not what lies in that memory.
            linear.fill(0);
            continue;
        }
        if let Err(e) =
            self.layout
                .detile(tiled, mip, slice, linear, pitch, pitch * rows as usize)
        {
            tracing::warn!(?e, mip, slice, "texture not detiled");
            return;
        }
    }
}
}
