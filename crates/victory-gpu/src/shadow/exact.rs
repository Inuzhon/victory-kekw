use super::*;

impl ExactStore {
pub(super) const fn new() -> Self {
    Self {
        map: RwLock::new(BTreeMap::new()),
        pool: Mutex::new(ExactPool::new()),
        count: std::sync::atomic::AtomicUsize::new(0),
        tick: AtomicU64::new(0),
        next_prune: AtomicU64::new(0),
        pruning: std::sync::atomic::AtomicBool::new(false),
        stats: [const { AtomicU64::new(0) }; 3],
    }
}

/// Evicts idle, unreferenced entries from `map` (at most one thread at a
/// time, throttled by `next_prune`), sampling the GPU retirement watermark
/// after removal so submissions begun before eviction are covered, then
/// moving entries into quarantine up to `policy.pool_limit` and retiring
/// any overflow outside all locks.
pub(super) fn maybe_prune(
    &self,
    now_tick: u64,
    now_frame: u64,
    policy: ExactPolicy,
    sample_retired: impl FnOnce() -> u64,
) {
    if self.count.load(Ordering::Relaxed) < policy.many
        || now_tick < self.next_prune.load(Ordering::Relaxed)
        || self
            .pruning
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let _guard = PruneGuard(&self.pruning);
    let dead: Vec<Arc<Shadow>> = {
        let mut map = self.map.write().unwrap_or_else(|e| e.into_inner());
        if map.len() < policy.many {
            self.count.store(map.len(), Ordering::Relaxed);
            return;
        }
        let keys: Vec<(u64, u64)> = map
            .iter()
            .filter_map(|(&key, (shadow, last_frame))| {
                let idle = now_frame
                    >= last_frame.load(Ordering::Relaxed).saturating_add(EXACT_IDLE_FRAMES);
                (idle
                    && Arc::strong_count(shadow) == 1
                    && crate::host::references(&shadow.buffer) == 1)
                    .then_some(key)
            })
            .collect();
        let mut removed = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some((shadow, _)) = map.remove(&key) {
                removed.push(shadow);
            }
        }
        let remaining = map.len();
        self.count.store(remaining, Ordering::Relaxed);
        let step = (remaining as u64 / 2).max(policy.many as u64);
        self.next_prune.store(now_tick.saturating_add(step), Ordering::Relaxed);
        removed
    };
    if dead.is_empty() {
        return;
    }
    // Sample after `map.remove` + write-lock release so no lookup can hand
    // out any entry in `dead` again and any submission begun in between is
    // included in `retired_sub`.
    let retired_sub = sample_retired();
    let mut to_retire: Vec<Arc<Shadow>> = Vec::new();
    if policy.pool_limit > 0 {
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        for shadow in dead {
            let bucket = exact_bucket(shadow.len);
            let dirty_len = shadow.len.next_multiple_of(256).min(bucket);
            if pool.bytes.saturating_add(bucket) <= policy.pool_limit {
                let recycled = RecycledBuffer {
                    buffer: shadow.buffer.clone(),
                    data: shadow.data as usize,
                    dirty_len,
                };
                drop(shadow);
                let _ = pool.push_quarantine(
                    now_frame,
                    retired_sub,
                    bucket,
                    recycled,
                    policy.pool_limit,
                );
            } else {
                to_retire.push(shadow);
            }
        }
    } else {
        to_retire = dead;
    }
    for shadow in to_retire {
        crate::host::retire(shadow);
    }
}

pub(super) fn get_or_create(
    &self,
    address: u64,
    len: u64,
    now_frame: u64,
    policy: ExactPolicy,
    sample_retired: impl FnOnce() -> u64,
    finished_sub: impl FnOnce() -> u64,
) -> Option<Arc<Shadow>> {
    if len == 0 || len > EXACT_MOST || !address.is_multiple_of(4) {
        return None;
    }
    self.stats[0].fetch_add(1, Ordering::Relaxed);

    // Fast path: concurrent read hits take only the shared lock.
    {
        let map = self.map.read().unwrap_or_else(|e| e.into_inner());
        if let Some((shadow, last_frame)) = map.get(&(address, len)) {
            last_frame.store(now_frame, Ordering::Relaxed);
            shadow.used.store(crate::host::moment(), Ordering::Relaxed);
            return Some(shadow.clone());
        }
    }

    let alloc_size = if policy.pool_limit > 0 {
        exact_bucket(len)
    } else {
        len.next_multiple_of(256)
    };
    let now_tick = self.tick.fetch_add(1, Ordering::Relaxed) + 1;
    self.maybe_prune(now_tick, now_frame, policy, sample_retired);

    let pooled = if policy.pool_limit > 0 {
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        pool.pop_ready(alloc_size, now_frame, finished_sub())
    } else {
        None
    };

    let (shadow, from_pool) = if let Some(recycled) = pooled {
        let data = recycled.data as *mut u8;
        if recycled.dirty_len > 0 {
            let clear = (recycled.dirty_len as usize).min(alloc_size as usize);
            // SAFETY: `data` is persistently mapped for `alloc_size` bytes
            // and this buffer graduated past frame quarantine and GPU
            // submission completion with no remaining references.
            unsafe { std::ptr::write_bytes(data, 0, clear) };
        }
        crate::host::name(&recycled.buffer, || format!("title view {address:#x}+{len:#x}"));
        // SAFETY: a live buffer recycled after GPU retirement.
        let gpu = unsafe { recycled.buffer.GetGPUVirtualAddress() };
        (Arc::new(Shadow::new(recycled.buffer, data, gpu, address, len)), true)
    } else {
        // Allocate completely outside all locks so list threads never
        // serialize on D3D12 resource creation.
        let (buffer, data) = host()?.shared_buffer(alloc_size)?;
        crate::host::name(&buffer, || format!("title view {address:#x}+{len:#x}"));
        // SAFETY: a live buffer.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        (Arc::new(Shadow::new(buffer, data, gpu, address, len)), false)
    };

    let mut lost_race: Option<Arc<Shadow>> = None;
    let out = {
        let mut map = self.map.write().unwrap_or_else(|e| e.into_inner());
        if let Some((existing, last_frame)) = map.get(&(address, len)) {
            last_frame.store(now_frame, Ordering::Relaxed);
            existing.used.store(crate::host::moment(), Ordering::Relaxed);
            lost_race = Some(shadow);
            existing.clone()
        } else {
            map.insert((address, len), (shadow.clone(), AtomicU64::new(now_frame)));
            self.count.store(map.len(), Ordering::Relaxed);
            if from_pool {
                self.stats[2].fetch_add(1, Ordering::Relaxed);
            } else {
                self.stats[1].fetch_add(1, Ordering::Relaxed);
                if policy.count_global {
                    OWN_MADE.fetch_add(1, Ordering::Relaxed);
                }
            }
            shadow
        }
    };

    if let Some(unused) = lost_race {
        // Never seen by any GPU command: return directly to the ready pool
        // (already zeroed), or drop outside locks if the pool is full.
        if policy.pool_limit > 0 {
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            if pool.bytes.saturating_add(alloc_size) <= policy.pool_limit {
                let recycled = RecycledBuffer {
                    buffer: unused.buffer.clone(),
                    data: unused.data as usize,
                    dirty_len: 0,
                };
                drop(unused);
                let _ = pool.push_ready(alloc_size, recycled, policy.pool_limit);
            } else {
                drop(pool);
                drop(unused);
            }
        } else {
            drop(unused);
        }
    }

    Some(out)
}

/// Graduates retired entries and, under host memory pressure, drops ready
/// pooled buffers outside the lock to return RAM to the OS.
pub(super) fn trim(&self, now_frame: u64, finished_sub: u64, pressured: bool) {
    let drained = {
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        pool.graduate(now_frame, finished_sub);
        if pressured {
            pool.drain_ready()
        } else {
            Vec::new()
        }
    };
    drop(drained);
}

pub(super) fn snapshot(&self) -> (usize, usize, u64) {
    let kept = self.count.load(Ordering::Relaxed);
    let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
    (kept, pool.quarantined_count(), pool.bytes)
}
}


impl<B> ExactPool<B> {
pub(super) const fn new() -> Self {
    Self {
        quarantine: std::collections::VecDeque::new(),
        ready: BTreeMap::new(),
        bytes: 0,
    }
}

/// Moves quarantined buffers whose frame quarantine AND GPU submissions
/// have both completed into the ready pool.
pub(super) fn graduate(&mut self, now_frame: u64, finished_sub: u64) {
    while let Some(front) = self.quarantine.front() {
        if now_frame < front.evicted_frame.saturating_add(EXACT_QUARANTINE_FRAMES)
            || finished_sub < front.retired_sub
        {
            break;
        }
        if let Some(done) = self.quarantine.pop_front() {
            self.ready.entry(done.bucket).or_default().push(done.item);
        }
    }
}

/// Places a newly evicted buffer into quarantine if `limit` allows; returns
/// `Err(item)` if the pool is at capacity (caller must retire it).
pub(super) fn push_quarantine(
    &mut self,
    evicted_frame: u64,
    retired_sub: u64,
    bucket: u64,
    item: B,
    limit: u64,
) -> Result<(), B> {
    if self.bytes.saturating_add(bucket) > limit {
        return Err(item);
    }
    self.bytes += bucket;
    self.quarantine.push_back(Quarantined {
        evicted_frame,
        retired_sub,
        bucket,
        item,
    });
    Ok(())
}

/// Returns a buffer that was never exposed to any GPU command (e.g. lost an
/// insert race) directly to the ready pool if `limit` allows.
pub(super) fn push_ready(&mut self, bucket: u64, item: B, limit: u64) -> Result<(), B> {
    if self.bytes.saturating_add(bucket) > limit {
        return Err(item);
    }
    self.bytes += bucket;
    self.ready.entry(bucket).or_default().push(item);
    Ok(())
}

/// Pops a ready buffer of exact `bucket` bytes after graduating eligible
/// quarantined entries.
pub(super) fn pop_ready(&mut self, bucket: u64, now_frame: u64, finished_sub: u64) -> Option<B> {
    self.graduate(now_frame, finished_sub);
    let item = self.ready.get_mut(&bucket).and_then(Vec::pop)?;
    self.bytes = self.bytes.saturating_sub(bucket);
    Some(item)
}

/// Drains all already-retired ready buffers (used under host memory
/// pressure), leaving still-quarantined entries safely untouched.
pub(super) fn drain_ready(&mut self) -> Vec<B> {
    let mut drained = Vec::new();
    for (bucket, items) in std::mem::take(&mut self.ready) {
        self.bytes = self.bytes.saturating_sub(bucket.saturating_mul(items.len() as u64));
        drained.extend(items);
    }
    drained
}

pub(super) fn quarantined_count(&self) -> usize {
    self.quarantine.len()
}
}
