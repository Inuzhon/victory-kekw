//! The pipeline's public contract: one converter, a content-addressed cache.
//! The same input is converted once, the second caller reads the published
//! file, and a changed converter version is a different entry.

use std::sync::atomic::{AtomicUsize, Ordering};

use victory_pipeline::{Cache, CacheKey, Converter};

struct Reverse {
    version: u32,
    runs: AtomicUsize,
}

impl Converter for Reverse {
    fn id(&self) -> &'static str {
        "test.reverse"
    }

    fn version(&self) -> u32 {
        self.version
    }

    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.runs.fetch_add(1, Ordering::Relaxed);
        Ok(input.iter().rev().copied().collect())
    }
}

fn converter(version: u32) -> Reverse {
    Reverse { version, runs: AtomicUsize::new(0) }
}

#[test]
fn a_conversion_is_cached_by_input_and_converter_version() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::open(dir.path()).unwrap();
    let first = converter(1);

    let path = cache.get_or_convert(&first, b"abc").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"cba");
    assert_eq!(first.runs.load(Ordering::Relaxed), 1);

    let again = cache.get_or_convert(&first, b"abc").unwrap();
    assert_eq!(again, path);
    assert_eq!(first.runs.load(Ordering::Relaxed), 1, "the second caller converts nothing");

    let key = CacheKey::new(&first, b"abc");
    assert_eq!(cache.peek(&key), Some(path));
    assert!(cache.peek(&CacheKey::new(&first, b"other")).is_none());
}

#[test]
fn a_new_converter_version_makes_a_new_entry() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::open(dir.path()).unwrap();
    let one = converter(1);
    let two = converter(2);

    let first = cache.get_or_convert(&one, b"abc").unwrap();
    let second = cache.get_or_convert(&two, b"abc").unwrap();
    assert_ne!(first, second);
    assert_eq!(two.runs.load(Ordering::Relaxed), 1);
}

#[test]
fn the_same_input_through_chunks_matches_one_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::open(dir.path()).unwrap();
    let reverse = converter(1);

    let whole = cache.get_or_convert(&reverse, b"abcdef").unwrap();
    let chunks = cache.get_or_convert_chunks(&reverse, &[b"abc", b"def"]).unwrap();
    assert_eq!(whole, chunks, "chunked input is one cache key");
    assert_eq!(std::fs::read(&whole).unwrap(), b"fedcba");
}
