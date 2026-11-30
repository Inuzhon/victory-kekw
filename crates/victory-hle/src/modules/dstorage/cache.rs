//! Retain decoded, read-only file ranges on their second request. A streaming pass
//! through a level consumes only a bounded history of keys; mutable memory bypasses it.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use super::{BCPACK, File, Instance, MEMORY_SOURCE, Request, ZLIB};

const HISTORY: usize = 16_384;
const MAX_ENTRY: usize = 8 << 20;

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(super) struct Key {
    generation: u64,
    offset: u64,
    compressed: u32,
    decoded: u32,
    intermediate: u32,
    codec: u64,
}

pub(super) enum Access {
    Skip,
    Store(Key),
    Hit(Arc<Vec<u8>>),
}

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, Arc<Vec<u8>>>,
    order: VecDeque<Key>,
    seen: HashSet<Key>,
    history: VecDeque<Key>,
    bytes: usize,
    hits: u64,
    avoided: u64,
    logged_hits: u64,
}

impl Cache {
    fn access(&mut self, key: Key) -> Access {
        if let Some(bytes) = self.entries.get(&key) {
            self.hits += 1;
            self.avoided += u64::from(key.compressed);
            return Access::Hit(bytes.clone());
        }
        if !self.seen.insert(key) {
            return Access::Store(key);
        }
        self.history.push_back(key);
        if self.history.len() > HISTORY {
            self.seen.remove(&self.history.pop_front().unwrap());
        }
        Access::Skip
    }

    fn insert(&mut self, key: Key, bytes: Vec<u8>, budget: usize) {
        let size = bytes.capacity();
        if size > budget || self.entries.contains_key(&key) {
            return;
        }
        while self.bytes + size > budget || self.order.len() >= HISTORY {
            let oldest = self.order.pop_front().unwrap();
            if let Some(old) = self.entries.remove(&oldest) {
                self.bytes -= old.capacity();
            }
        }
        self.bytes += size;
        self.order.push_back(key);
        self.entries.insert(key, Arc::new(bytes));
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

fn trim() {
    if let Some(cache) = CACHE.get() {
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        if !cache.seen.is_empty() || !cache.entries.is_empty() {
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
    if budget() == 0 || request.options & MEMORY_SOURCE != 0 {
        return Access::Skip;
    }
    if victory_gpu::host_memory_pressure() {
        trim();
        return Access::Skip;
    }
    let size = request.destination_size as usize;
    if size == 0 || size > budget().min(MAX_ENTRY) {
        return Access::Skip;
    }
    // execute validated the non-null file instance. OpenFile allows shared reads only,
    // and reopening a path gets a fresh generation even if its title pointer is reused.
    let generation = unsafe { &*request.source.cast::<Instance<File>>() }
        .state
        .files
        .generation;
    let key = Key {
        generation,
        offset: request.offset,
        compressed: request.source_size,
        decoded: request.destination_size,
        intermediate: request.intermediate_size,
        codec: request.options & (BCPACK | ZLIB),
    };
    CACHE
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .access(key)
}

pub(super) fn store(key: Key, bytes: Vec<u8>) {
    if victory_gpu::host_memory_pressure() {
        trim();
        return;
    }
    if let Some(cache) = CACHE.get() {
        cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, bytes, budget());
    }
}

pub(super) fn log_activity() {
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
        assert!(matches!(cache.access(first), Access::Skip));
        assert!(matches!(cache.access(first), Access::Store(_)));
        cache.insert(first, vec![1, 2, 3], 3);
        let Access::Hit(old) = cache.access(first) else {
            panic!("missing retained range")
        };
        assert!(matches!(cache.access(reopened), Access::Skip));
        cache.insert(reopened, vec![4, 5, 6], 3);
        assert_eq!(&**old, &[1, 2, 3]);
        assert_eq!(cache.bytes, 3);
        assert_eq!(cache.avoided, 2);
        assert!(!cache.entries.contains_key(&first));
    }
}
