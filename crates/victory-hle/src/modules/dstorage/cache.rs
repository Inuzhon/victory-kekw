//! Hot tier for decoded reads. The lifetime is measured from the last use.
//! A block dropped from RAM remains available on disk. A decode from the source
//! is retained on its second request so a one-pass scan does not fill the hot tier.
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use victory_trace::tracy::streaming::{self, Count, Resident};

use super::{BCPACK, File, Instance, MEMORY_SOURCE, Request, ZLIB, disk_cache};

const HISTORY: usize = 16_384;
const MAX_ENTRY: usize = 8 << 20;

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    generation: u64,
    offset: u64,
    compressed: u32,
    decoded: u32,
    intermediate: u32,
    codec: u64,
}

impl Key {
    fn disk(self, file: disk_cache::Key) -> disk_cache::Key {
        let mut hash = blake3::Hasher::new();
        hash.update(file.as_bytes());
        hash.update(&self.offset.to_le_bytes());
        for field in [self.compressed, self.decoded, self.intermediate] {
            hash.update(&field.to_le_bytes());
        }
        hash.update(&self.codec.to_le_bytes());
        hash.finalize()
    }
}

pub(super) enum Access {
    Skip,
    Store(Admission),
    Hit(Arc<Vec<u8>>),
}

pub(super) struct Admission {
    memory: Option<Key>,
    disk: Option<disk_cache::Key>,
}

struct Entry {
    bytes: Arc<Vec<u8>>,
    last_used: Instant,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, Entry>,
    order: BTreeSet<(Instant, Key)>,
    seen: HashSet<Key>,
    history: VecDeque<Key>,
    bytes: usize,
    hits: u64,
    avoided: u64,
    logged_hits: u64,
}

impl Cache {
    fn find(&mut self, key: Key, now: Instant, ttl: Duration) -> Option<Arc<Vec<u8>>> {
        self.expire(now, ttl);
        if let Some(entry) = self.entries.get_mut(&key) {
            self.hits += 1;
            self.avoided += u64::from(key.compressed);
            self.order.remove(&(entry.last_used, key));
            entry.last_used = now;
            self.order.insert((now, key));
            return Some(Arc::clone(&entry.bytes));
        }
        None
    }

    fn repeated(&mut self, key: Key) -> bool {
        if !self.seen.insert(key) {
            return true;
        }
        self.history.push_back(key);
        if self.history.len() > HISTORY {
            self.seen.remove(&self.history.pop_front().unwrap());
        }
        false
    }

    fn insert(&mut self, key: Key, bytes: Arc<Vec<u8>>, now: Instant, ttl: Duration, budget: usize) {
        self.expire(now, ttl);
        let size = bytes.capacity();
        if size > budget || ttl.is_zero() || self.entries.contains_key(&key) {
            return;
        }
        let before = self.bytes;
        while self.bytes + size > budget || self.order.len() >= HISTORY {
            let Some((_, oldest)) = self.order.pop_first() else { break };
            self.remove(oldest);
        }
        streaming::add(Count::BudgetEvictedBytes, (before - self.bytes) as u64);
        self.bytes += size;
        streaming::resident(Resident::RamBytes, self.bytes as u64);
        self.order.insert((now, key));
        self.entries.insert(key, Entry { bytes, last_used: now });
    }

    fn remove(&mut self, key: Key) {
        if let Some(old) = self.entries.remove(&key) {
            self.bytes -= old.bytes.capacity();
        }
    }

    fn expire(&mut self, now: Instant, ttl: Duration) {
        let before = self.bytes;
        while let Some(&(last, key)) = self.order.first() {
            if now.saturating_duration_since(last) < ttl { break; }
            self.order.pop_first();
            self.remove(key);
        }
        if self.bytes != before {
            streaming::add(Count::TtlExpiredBytes, (before - self.bytes) as u64);
            streaming::resident(Resident::RamBytes, self.bytes as u64);
        }
    }
}

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

fn budget() -> usize {
    static BYTES: OnceLock<usize> = OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_CACHE_MB")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(256)
            .min(2048)
            << 20
    })
}

fn ttl() -> Duration {
    static TTL: OnceLock<Duration> = OnceLock::new();
    *TTL.get_or_init(|| Duration::from_secs(std::env::var("VICTORY_DSTORAGE_CACHE_TTL_SECONDS")
        .ok().and_then(|s| s.parse::<u64>().ok()).unwrap_or(120).min(86_400)))
}

fn memory() -> &'static Mutex<Cache> {
    CACHE.get_or_init(Mutex::default)
}

fn promote(key: Key, bytes: Arc<Vec<u8>>) {
    if victory_gpu::host_memory_pressure() {
        trim();
        return;
    }
    memory().lock().unwrap_or_else(|e| e.into_inner())
        .insert(key, bytes, Instant::now(), ttl(), budget());
    static REAPER: OnceLock<()> = OnceLock::new();
    REAPER.get_or_init(|| {
        let interval = ttl().min(Duration::from_secs(5));
        if let Err(error) = std::thread::Builder::new().name("dstorage cache expiry".into()).spawn(move || loop {
            std::thread::sleep(interval);
            if victory_gpu::host_memory_pressure() {
                trim();
            } else {
                memory().lock().unwrap_or_else(|e| e.into_inner()).expire(Instant::now(), ttl());
            }
        }) {
            tracing::warn!(%error, "dstorage: cache will expire on its next access");
        }
    });
}

fn trim() {
    if let Some(cache) = CACHE.get() {
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        if !cache.seen.is_empty() || !cache.entries.is_empty() {
            streaming::add(Count::PressureEvictedBytes, cache.bytes as u64);
            streaming::resident(Resident::RamBytes, 0);
            *cache = Cache {
                hits: cache.hits,
                avoided: cache.avoided,
                logged_hits: cache.logged_hits,
                ..Cache::default()
            };
        }
    }
}

pub(super) fn access(request: &Request) -> Access {
    if request.options & MEMORY_SOURCE != 0 {
        return Access::Skip;
    }
    if victory_gpu::host_memory_pressure() {
        trim();
        return Access::Skip;
    }
    let size = request.destination_size as usize;
    if size == 0 || size > MAX_ENTRY {
        return Access::Skip;
    }
    // execute validated the non-null file instance. OpenFile allows shared reads only,
    // and reopening a path gets a fresh generation even if its title pointer is reused.
    let file = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
    let key = Key {
        generation: file.files.generation,
        offset: request.offset,
        compressed: request.source_size,
        decoded: request.destination_size,
        intermediate: request.intermediate_size,
        codec: request.options & (BCPACK | ZLIB),
    };
    let memory_allowed = size <= budget() && !ttl().is_zero();
    let repeated = if memory_allowed {
        let mut cache = memory().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(bytes) = cache.find(key, Instant::now(), ttl()) {
            streaming::add(Count::RamHits, 1);
            return Access::Hit(bytes);
        }
        cache.repeated(key)
    } else {
        false
    };
    let disk = file.disk_identity.filter(|_| request.options & BCPACK != 0).map(|id| key.disk(id));
    if let Some(bytes) = disk.and_then(|id| disk_cache::read(id, size)) {
        streaming::add(Count::DiskHits, 1);
        if memory_allowed { promote(key, Arc::clone(&bytes)); }
        return Access::Hit(bytes);
    }
    let admission = Admission {
        memory: repeated.then_some(key),
        disk: disk.filter(|_| disk_cache::writable()),
    };
    if admission.memory.is_some() || admission.disk.is_some() {
        Access::Store(admission)
    } else {
        Access::Skip
    }
}

pub(super) fn store(admission: Admission, bytes: Vec<u8>) {
    let bytes = Arc::new(bytes);
    if let Some(id) = admission.disk {
        disk_cache::enqueue(id, Arc::clone(&bytes));
    }
    if let Some(key) = admission.memory {
        promote(key, bytes);
    }
}

pub(super) fn log_activity() {
    disk_cache::log_activity();
    if victory_gpu::host_memory_pressure() {
        trim();
    }
    if let Some(cache) = CACHE.get() {
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.hits != cache.logged_hits {
            cache.logged_hits = cache.hits;
            tracing::info!(
                hits = cache.hits,
                file_bytes_avoided = cache.avoided,
                decoded_bytes_held = cache.bytes,
                "dstorage: decoded file cache"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_ranges_are_bounded_and_file_reopens_are_distinct() {
        let mut cache = Cache::default();
        let now = Instant::now();
        let ttl = Duration::from_secs(2);
        let first = Key {
            generation: 1,
            offset: 0,
            compressed: 2,
            decoded: 3,
            intermediate: 0,
            codec: ZLIB,
        };
        let reopened = Key {
            generation: 2,
            ..first
        };
        assert!(!cache.repeated(first));
        assert!(cache.repeated(first));
        cache.insert(first, Arc::new(vec![1, 2, 3]), now, ttl, 3);
        let old = cache.find(first, now, ttl).expect("missing retained range");
        assert!(!cache.repeated(reopened));
        cache.insert(reopened, Arc::new(vec![4, 5, 6]), now, ttl, 3);
        assert_eq!(&**old, &[1, 2, 3]);
        assert_eq!(cache.bytes, 3);
        assert_eq!(cache.avoided, 2);
        assert!(!cache.entries.contains_key(&first));
        let disk_id = blake3::hash(b"one file");
        assert_eq!(first.disk(disk_id), reopened.disk(disk_id));
        assert_ne!(first.disk(disk_id), Key { offset: 1, ..first }.disk(disk_id));
    }

    #[test]
    fn a_hit_extends_only_its_own_lifetime() {
        let mut cache = Cache::default();
        let now = Instant::now();
        let second = Duration::from_secs(1);
        let ttl = second * 3;
        let key = Key { generation: 1, offset: 0, compressed: 2, decoded: 2, intermediate: 0, codec: BCPACK };
        let cold = Key { offset: 2, ..key };
        for range in [key, cold] {
            cache.insert(range, Arc::new(vec![1, 2]), now, ttl, 8);
        }
        assert!(cache.find(key, now + second, ttl).is_some());
        cache.expire(now + ttl, ttl);
        assert!(!cache.entries.contains_key(&cold));
        assert!(cache.entries.contains_key(&key));
        cache.expire(now + ttl + second, ttl);
        assert_eq!(cache.bytes, 0);
    }
}
