use super::super::*;

impl HwRtManager {
/// `bytes` of [`Work`] (16-byte aligned): a new piece when the one being
/// filled is full. Its GPU address.
pub fn work(&self, list: &HostList, work: &mut Work, bytes: u64) -> Option<u64> {
    let bytes = bytes.next_multiple_of(16);
    if let Some((buffer, va, cap)) = &work.piece
        && work.used + bytes <= *cap
    {
        let (buffer, at) = (buffer.clone(), va + work.used);
        work.used += bytes;
        if !work.touched.iter().any(|b| b.as_raw() == buffer.as_raw()) {
            work.touched.push(buffer);
        }
        return Some(at);
    }
    let size = bytes.max(4 << 20);
    let (buffer, va) = self.lease(list, size)?;
    work.piece = Some((buffer.clone(), va, LeasePool::<ID3D12Resource>::bucket(size)));
    work.used = bytes;
    work.touched.push(buffer);
    Some(va)
}

/// A copy (or compaction) from `src` to `dest`: a build of `src` that
/// waits is given now, before it; one of `dest` is dropped (the copy
/// replaces it).
pub fn copy_waiting(&self, list: &HostList, bound: &mut bool, dest: u64, src: u64) {
    let (from, dropped) = {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let from = q.waiting.remove(src);
        if let Some((_, job, bytes)) = &from {
            q.budget.force(*job, *bytes);
            BUDGET[5].fetch_add(1, Ordering::Relaxed);
        }
        (from, q.waiting.remove(dest).is_some())
    };
    if from.is_some() || dropped {
        self.as_map_version.fetch_add(1, Ordering::Release);
    }
    if let Some((b, _, _)) = from {
        BUDGET[4].fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        list.note_op(|| format!("hardware RT: BLAS chunk for a copy: 1 waiting build {src:#x} (to {dest:#x})"));
        self.execute_blas_batch(list, bound, std::slice::from_ref(&b));
    }
}

pub fn execute_copy(&self, dest: u64, src: u64, _mode: u32) {
    if dest == 0 || src == 0 || dest == src {
        return;
    }
    let mut is_blas = false;
    {
        let mut map = self.as_map.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(&src).cloned() {
            is_blas = existing.kind == AsKind::Blas;
            // Zero-overhead Arc copy; `alloc_or_reuse_as` checks `Arc::strong_count`
            // so a future build/update at `src` allocates a fresh buffer without
            // mutating `dest`!
            map.insert(dest, existing);
            STATS[4].fetch_add(1, Ordering::Relaxed);
        }
    }
    if is_blas {
        self.as_map_version.fetch_add(1, Ordering::Release);
    }
    if is_blas {
        self.lru.lock().unwrap_or_else(|e| e.into_inner()).copied(dest, src, crate::frame::current());
    }
}
}
