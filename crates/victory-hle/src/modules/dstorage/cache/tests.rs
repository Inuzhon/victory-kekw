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
