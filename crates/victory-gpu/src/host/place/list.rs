use super::*;

impl HostList {
    /// Copies `len` bytes of title memory at `src` to `dst`, at this place of
    /// the list (see the file). `false` if it is to be done at submission.
    pub(crate) fn place_copy(&self, dst: usize, src: usize, len: usize) -> bool {
        if !on() {
            return false;
        }
        let Some(host) = host() else {
            return false;
        };
        let Some(to) = crate::shadow::peek(dst as u64, len as u64).filter(|s| !s.in_place()) else {
            return false;
        };
        let own = shaders_own(src, len);
        let scratch = match &own {
            Some(_) => None,
            None if len <= MOST => match self.scratch_at(len as u64) {
                Some(scratch) => Some(scratch),
                None => return false,
            },
            None => return false,
        };
        let at = to.offset(dst as u64);
        // What the title's CPU wrote around and under it so far goes first.
        to.refresh(self, dst as u64, len as u64);
        let narrow = narrow_place() && enhanced_barriers(host);
        // SAFETY (both): an open list; live buffers (the list holds the
        // copies and its scratch memory), ranges inside them.
        if narrow {
            let mut pre = Vec::with_capacity(2);
            if let Some(from) = &own {
                if from.buffer.as_raw() == to.buffer.as_raw() {
                    pre.push(buf_barrier(
                        &to.buffer,
                        D3D12_BARRIER_SYNC_ALL,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_ACCESS_COMMON,
                        D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    ));
                } else {
                    pre.push(buf_barrier(
                        &from.buffer,
                        D3D12_BARRIER_SYNC_ALL,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_ACCESS_COMMON,
                        D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    ));
                    pre.push(buf_barrier(
                        &to.buffer,
                        D3D12_BARRIER_SYNC_ALL,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_ACCESS_COMMON,
                        D3D12_BARRIER_ACCESS_COPY_DEST,
                    ));
                }
            } else {
                pre.push(buf_barrier(
                    &to.buffer,
                    D3D12_BARRIER_SYNC_ALL,
                    D3D12_BARRIER_SYNC_COPY,
                    D3D12_BARRIER_ACCESS_COMMON,
                    D3D12_BARRIER_ACCESS_COPY_DEST,
                ));
            }
            let ok = unsafe { buffer_barriers(self, &pre) };
            drop_buf_barriers(&mut pre);
            if !ok {
                unsafe { wait_for_all(host, self) };
            }
        } else {
            unsafe { wait_for_all(host, self) };
        }
        match (&own, &scratch) {
            (Some(from), _) => {
                from.refresh(self, src as u64, len as u64);
                let offset = from.offset(src as u64);
                if from.buffer.as_raw() == to.buffer.as_raw() {
                    let Some(between) = self.between(host, len as u64) else {
                        return false;
                    };
                    unsafe {
                        self.list.CopyBufferRegion(&between, 0, &from.buffer, offset, len as u64);
                        if narrow {
                            let mut mid = [
                                buf_barrier(
                                    &between,
                                    D3D12_BARRIER_SYNC_COPY,
                                    D3D12_BARRIER_SYNC_COPY,
                                    D3D12_BARRIER_ACCESS_COPY_DEST,
                                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                                ),
                                buf_barrier(
                                    &to.buffer,
                                    D3D12_BARRIER_SYNC_COPY,
                                    D3D12_BARRIER_SYNC_COPY,
                                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                                    D3D12_BARRIER_ACCESS_COPY_DEST,
                                ),
                            ];
                            let ok = buffer_barriers(self, &mid);
                            drop_buf_barriers(&mut mid);
                            if !ok {
                                crate::barstat::rb(&self.list, &[transition(
                                    &between,
                                    D3D12_RESOURCE_STATE_COPY_DEST,
                                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                                )]);
                                wait_for_all(host, self);
                            }
                        } else {
                            crate::barstat::rb(&self.list, &[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                            wait_for_all(host, self);
                        }
                        self.list.CopyBufferRegion(&to.buffer, at, &between, 0, len as u64);
                    }
                } else {
                    unsafe { self.list.CopyBufferRegion(&to.buffer, at, &from.buffer, offset, len as u64) };
                }
                STATS[2].fetch_add(1, Ordering::Relaxed);
            }
            (None, Some((from, offset, _))) => unsafe {
                self.list.CopyBufferRegion(&to.buffer, at, from, *offset, len as u64);
            },
            (None, None) => return false,
        }
        if narrow {
            let mut post = Vec::with_capacity(2);
            post.push(buf_barrier(
                &to.buffer,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_SYNC_ALL,
                D3D12_BARRIER_ACCESS_COPY_DEST,
                D3D12_BARRIER_ACCESS_COMMON,
            ));
            // Order subsequent writes to `from.buffer` after this copy finishes reading it (WAR).
            if let Some(from) = &own
                && from.buffer.as_raw() != to.buffer.as_raw()
            {
                post.push(buf_barrier(
                    &from.buffer,
                    D3D12_BARRIER_SYNC_COPY,
                    D3D12_BARRIER_SYNC_ALL,
                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    D3D12_BARRIER_ACCESS_COMMON,
                ));
            }
            // SAFETY: an open list; live destination (and source) buffers.
            let ok = unsafe { buffer_barriers(self, &post) };
            drop_buf_barriers(&mut post);
            if !ok {
                // SAFETY: an open list.
                unsafe { wait_for_all(host, self) };
            }
        } else {
            // SAFETY: an open list.
            unsafe { wait_for_all(host, self) };
        }
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(len as u64, Ordering::Relaxed);
        to.gpu_writes(self, dst as u64, len as u64);
        let mut deferred = self.deferred();
        deferred.placed_written.push((dst, dst + len, to.clone()));
        deferred.copies.push(Step::Placed(Placed {
            dst,
            src,
            len,
            shadow: to,
            from: scratch.map(|s| s.2 as usize),
        }));
        deferred.title_written();
        self.has_placed.store(true, Ordering::Relaxed);
        self.changed_something();
        true
    }

    /// Snapshots `[src, src + len)` on the card when the most recent write to
    /// those bytes in this recording is a [`HostList::place_copy`] that
    /// covers the whole range, returning `(buffer, gpu_address)` in
    /// `D3D12_RESOURCE_STATE_GENERIC_READ`.
    pub(crate) fn place_constant(&self, src: usize, len: usize) -> Option<(ID3D12Resource, u64)> {
        if !placed_constants() || len == 0 || !self.has_placed.load(Ordering::Relaxed) {
            return None;
        }
        let end = src.checked_add(len)?;
        let host = host()?;
        let alloc = (len as u64).next_multiple_of(256);
        let (from, mut cbv_slot) = {
            let mut deferred = self.deferred();
            let mut matched = None;
            for (p_dst, p_end, shadow) in deferred.placed_written.iter().rev() {
                if *p_end <= src || *p_dst >= end {
                    continue;
                }
                if *p_dst <= src && end <= *p_end {
                    let (start, shadow_len) = shadow.span();
                    if !shadow.in_place() && (src as u64) >= start && (end as u64) <= start + shadow_len {
                        matched = Some(shadow.clone());
                    }
                }
                break;
            }
            let from = matched?;
            let slot = match deferred.placed_cbv.as_mut() {
                Some((buf, cap, used)) if *used + alloc <= *cap => {
                    let at = *used;
                    *used += alloc;
                    Some((buf.clone(), at, true))
                }
                _ => None,
            };
            (from, slot)
        };
        if cbv_slot.is_none() {
            let cap = alloc.max(64 << 10);
            let buf = host.uav_buffer(cap)?;
            name(&buf, || "placed constants on the card".into());
            let old = {
                let mut deferred = self.deferred();
                match deferred.placed_cbv.as_mut() {
                    Some((existing, existing_cap, used)) if *used + alloc <= *existing_cap => {
                        let at = *used;
                        *used += alloc;
                        cbv_slot = Some((existing.clone(), at, true));
                        None
                    }
                    _ => {
                        cbv_slot = Some((buf.clone(), 0, false));
                        deferred.placed_cbv.replace((buf, cap, alloc)).map(|(b, _, _)| b)
                    }
                }
            };
            if let Some(old) = old {
                self.keep(&old);
            }
        }
        let (cbv_buf, at, was_used) = cbv_slot?;
        // SAFETY: `self.list` is open; `cbv_buf` is kept alive in `Deferred`
        // until reset, `from` is a live host copy covering `[src, end)`, and
        // `at..at + len` fits in `cbv_buf`.
        unsafe {
            if was_used {
                crate::barstat::rb(&self.list, &[transition(
                    &cbv_buf,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )]);
            }
            wait_for_all(host, self);
            self.list.CopyBufferRegion(&cbv_buf, at, &from.buffer, from.offset(src as u64), len as u64);
            crate::barstat::rb(&self.list, &[transition(
                &cbv_buf,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )]);
            let gpu = cbv_buf.GetGPUVirtualAddress() + at;
            CONSTANTS.fetch_add(1, Ordering::Relaxed);
            Some((cbv_buf, gpu))
        }
    }

    /// For a copy of `[src, src + len)` into a texture: a buffer (readable by
    /// copies) that holds what shaders wrote there, at this place of the list.
    /// `None` where shaders do not write it.
    pub(crate) fn place_source(&self, src: usize, len: usize) -> Option<ID3D12Resource> {
        if !on() {
            return None;
        }
        let host = host()?;
        let from = shaders_own(src, len)?;
        let between = self.between(host, len as u64)?;
        from.refresh(self, src as u64, len as u64);
        STATS[3].fetch_add(1, Ordering::Relaxed);
        let narrow = narrow_place() && enhanced_barriers(host);
        // SAFETY: an open list; live buffers, ranges inside them.
        unsafe {
            if narrow {
                let mut pre = [buf_barrier(
                    &from.buffer,
                    D3D12_BARRIER_SYNC_ALL,
                    D3D12_BARRIER_SYNC_COPY,
                    D3D12_BARRIER_ACCESS_COMMON,
                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                )];
                let ok = buffer_barriers(self, &pre);
                drop_buf_barriers(&mut pre);
                if !ok {
                    wait_for_all(host, self);
                }
                self.list.CopyBufferRegion(&between, 0, &from.buffer, from.offset(src as u64), len as u64);
                let mut post = [
                    buf_barrier(
                        &between,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_ACCESS_COPY_DEST,
                        D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    ),
                    // Order subsequent writes to `from.buffer` after this copy finishes reading it (WAR).
                    buf_barrier(
                        &from.buffer,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_SYNC_ALL,
                        D3D12_BARRIER_ACCESS_COPY_SOURCE,
                        D3D12_BARRIER_ACCESS_COMMON,
                    ),
                ];
                let ok = buffer_barriers(self, &post);
                drop_buf_barriers(&mut post);
                if !ok {
                    crate::barstat::rb(&self.list, &[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    wait_for_all(host, self);
                }
            } else {
                wait_for_all(host, self);
                self.list.CopyBufferRegion(&between, 0, &from.buffer, from.offset(src as u64), len as u64);
                crate::barstat::rb(&self.list, &[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                wait_for_all(host, self);
            }
        }
        Some(between)
    }

    /// A buffer on the card for this recording alone.
    pub(crate) fn between(&self, host: &Host, len: u64) -> Option<ID3D12Resource> {
        let size = uav_pool::uav_bucket_size(len);
        let buffer = uav_pool::take_uav(host, size)?;
        name(&buffer, || "bytes between copies".into());
        self.deferred().between_uavs.push((buffer.clone(), size));
        Some(buffer)
    }
}
