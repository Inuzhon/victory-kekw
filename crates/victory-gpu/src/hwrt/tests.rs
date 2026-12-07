use super::{FAR_BITS, LEASE_MIN, LEASE_SPARE, LeasePool, NAN_BITS, SANITIZE_HLSL, lift_class, sane_position, sane_triangle};
use super::{Backlog, BlasJob, Budget, Caps, Remap, chunks, remap_lookup, table_entries};
use std::collections::HashSet;
use victory_shader::emit::RayQueries;

const SMALL: Caps = Caps { builds: 2, bytes: 100, refits: 3 };

/// #3706: every size the title is told, at prebuild and after a build,
/// is a multiple of 256, so what the title places after a structure
/// keeps its alignment, whatever the host's own numbers are.
#[test]
fn every_size_told_to_the_title_is_a_multiple_of_256() {
    use super::{PostbuildAnswer, postbuild_answer, told_size};
    for host in [0, 1, 8, 200, 256, 257, 0x1234_5678, 0x1_0000_0008] {
        let told = told_size(host);
        assert!(told >= host.max(256) && told.is_multiple_of(256) && told - host.max(256) < 256, "{host:#x} -> {told:#x}");
        for kind in [0, 3] {
            assert_eq!(postbuild_answer(kind, host), PostbuildAnswer::Size(told), "kind {kind}");
        }
    }
    // A compacted size is never more than the size told at prebuild.
    assert_eq!(postbuild_answer(0, told_size(1000)), PostbuildAnswer::Size(told_size(1000)));
    assert!(matches!(postbuild_answer(2, 0x1234), PostbuildAnswer::Host(_, 16)));
    for kind in [1, 0x10, 7] {
        assert_eq!(postbuild_answer(kind, 0x1234), PostbuildAnswer::Skip);
    }
}

fn order(taken: Vec<(u64, u64, BlasJob)>) -> Vec<u64> {
    taken.into_iter().map(|(k, _, _)| k).collect()
}

#[test]
fn waiting_builds_go_oldest_first_and_none_waits_for_ever() {
    let mut budget = Budget::new(SMALL);
    let mut q: Backlog<u64> = Backlog::new();
    for k in 1..=5 {
        q.push(k, k, BlasJob::Build, 10);
    }
    budget.roll(1);
    assert_eq!(order(q.take(&mut budget)), [1, 2]);
    // A newer request for one waiting keeps its first place.
    assert!(!q.push(4, 40, BlasJob::Rehydrate, 10));
    q.push(6, 6, BlasJob::Build, 10);
    assert_eq!(order(q.take(&mut budget)), Vec::<u64>::new(), "the frame's budget is spent");
    budget.roll(2);
    let taken = q.take(&mut budget);
    assert_eq!(taken.iter().map(|t| (t.0, t.1)).collect::<Vec<_>>(), [(3, 3), (4, 40)]);
    budget.roll(3);
    assert_eq!(order(q.take(&mut budget)), [5, 6]);
    assert_eq!(q.len(), 0);
}

#[test]
fn one_build_past_the_byte_cap_still_goes_alone_and_none_passes_it() {
    let mut budget = Budget::new(SMALL);
    let mut q: Backlog<u64> = Backlog::new();
    q.push(1, 1, BlasJob::Build, 10);
    q.push(2, 2, BlasJob::Build, 1_000);
    q.push(3, 3, BlasJob::Build, 1);
    budget.roll(1);
    // 2 does not fit after 1; 3 would, but does not pass it.
    assert_eq!(order(q.take(&mut budget)), [1]);
    budget.roll(2);
    assert_eq!(order(q.take(&mut budget)), [2], "alone in its frame, whatever its size");
    budget.roll(3);
    assert_eq!(order(q.take(&mut budget)), [3]);
}

#[test]
fn refits_have_their_own_budget_and_order() {
    let mut budget = Budget::new(SMALL);
    let mut q: Backlog<u64> = Backlog::new();
    for k in 1..=3 {
        q.push(k, k, BlasJob::Build, 10);
    }
    for k in 10..=14 {
        q.push(k, k, BlasJob::Refit, 0);
    }
    budget.roll(1);
    assert_eq!(order(q.take(&mut budget)), [1, 2, 10, 11, 12]);
    budget.roll(2);
    assert_eq!(order(q.take(&mut budget)), [3, 13, 14]);
    assert_eq!(budget.roll(3), Some((1, 0)));
}

#[test]
fn a_freed_structure_stops_waiting() {
    let mut q: Backlog<u64> = Backlog::new();
    for k in [0x100, 0x200, 0x300] {
        q.push(k, k, BlasJob::Build, 1);
    }
    assert_eq!(q.retain(|k| k != 0x200), 1);
    assert_eq!(q.keys().collect::<Vec<_>>(), [0x100, 0x300]);
    assert!(q.remove(0x100).is_some());
    assert_eq!(q.keys().collect::<Vec<_>>(), [0x300]);
}

#[test]
fn instances_of_a_blas_not_built_yet_are_masked_never_given_its_old_structure() {
    let live = [(0x1000, 0xA000), (0x2000, 0xB000)];
    // 0x2000 has an old structure but its new build waits; 0x3000 has none yet.
    let waiting: HashSet<u64> = [0x2000, 0x3000].into_iter().collect();
    let (table, named) = table_entries(4096, &live, &waiting);
    assert_eq!(remap_lookup(&table, 0x1000), Remap::Host(0xA000));
    assert_eq!(remap_lookup(&table, 0x2000), Remap::NotReady);
    assert_eq!(remap_lookup(&table, 0x3000), Remap::NotReady);
    assert_eq!(remap_lookup(&table, 0x4000), Remap::Missing);
    assert_eq!(named, [0], "the table keeps alive only what it names");
    // Built: named again.
    let (table, _) = table_entries(4096, &live, &HashSet::new());
    assert_eq!(remap_lookup(&table, 0x2000), Remap::Host(0xB000));
}

#[test]
fn the_remap_masks_and_counts_a_blas_not_built_yet_and_compiles() {
    assert!(super::REMAP_HLSL.contains("not_ready = !found;"));
    assert!(super::REMAP_HLSL.contains("g_stats.InterlockedAdd(16, 1, seen)"));
    let code = crate::host::compile(super::REMAP_HLSL, windows::core::s!("remap"), windows::core::s!("cs_5_1"));
    assert!(code.is_ok_and(|c| !c.is_empty()), "REMAP_HLSL compiles");
}

#[test]
fn blas_work_is_cut_into_chunks_by_count_and_bytes_in_order() {
    assert_eq!(chunks(&[], 4, 100), Vec::<std::ops::Range<usize>>::new());
    assert_eq!(chunks(&[1; 10], 4, 100), [0..4, 4..8, 8..10]);
    assert_eq!(chunks(&[60, 60, 30, 10, 500, 1], 4, 100), [0..1, 1..4, 4..5, 5..6]);
}

#[test]
fn positions_not_finite_or_past_1e10_become_nan_and_others_stay() {
    assert_eq!(FAR_BITS, 1e10f32.to_bits(), "the bound is 1e10");
    let kept = [[0.0, -0.0, 1.0], [1e10, -1e10, 5e9], [f32::MIN_POSITIVE, -3.5, 123_456.78]];
    for p in kept {
        assert_eq!(sane_position(p).map(f32::to_bits), p.map(f32::to_bits), "{p:?} kept as is");
    }
    let far = f32::from_bits(FAR_BITS + 1);
    for p in [[f32::INFINITY, 0.0, 0.0], [0.0, f32::NEG_INFINITY, 0.0], [0.0, 0.0, f32::NAN], [far, 0.0, 0.0], [0.0, -far, 0.0], [1.0, 2.0, -3e38]] {
        let s = sane_position(p);
        assert!(s.iter().all(|c| c.to_bits() == NAN_BITS), "{p:?} becomes NaN (an inactive triangle), got {s:?}");
    }
}

#[test]
fn triangles_naming_a_vertex_past_the_count_become_0_0_0_in_their_place() {
    assert_eq!(sane_triangle([0, 1, 2], 3), [0, 1, 2]);
    assert_eq!(sane_triangle([2, 2, 2], 3), [2, 2, 2]);
    assert_eq!(sane_triangle([0, 1, 3], 3), [0, 0, 0], "one index at the count");
    assert_eq!(sane_triangle([u32::MAX, 0, 1], 3), [0, 0, 0]);
    assert_eq!(sane_triangle([0, 0, 0], 0), [0, 0, 0], "no vertex: degenerate");
    // A buffer keeps one triangle per triangle: `PrimitiveIndex` stays.
    let ib = [0u32, 1, 2, 7, 1, 2, 3, 4, 5];
    let out: Vec<[u32; 3]> = ib.chunks(3).map(|t| sane_triangle([t[0], t[1], t[2]], 6)).collect();
    assert_eq!(out, [[0, 1, 2], [0, 0, 0], [3, 4, 5]]);
}

#[test]
fn the_card_copies_follow_the_cpu_rules_and_compile() {
    assert!(SANITIZE_HLSL.contains("0x501502F9u"), "copy_vb compares FAR_BITS");
    assert!(SANITIZE_HLSL.contains("0x7FC00000u"), "copy_vb writes NAN_BITS");
    assert!(SANITIZE_HLSL.contains("tri.x >= limit || tri.y >= limit || tri.z >= limit"));
    for entry in [windows::core::s!("clamp_ib"), windows::core::s!("copy_vb")] {
        let code = crate::host::compile(SANITIZE_HLSL, entry, windows::core::s!("cs_5_1"));
        assert!(code.is_ok_and(|c| !c.is_empty()), "SANITIZE_HLSL compiles");
    }
}

#[test]
fn a_lease_is_never_handed_out_twice_while_held_and_is_reused_once_given_back() {
    let mut pool: LeasePool<u32> = LeasePool::new();
    assert_eq!(LeasePool::<u32>::bucket(1), LEASE_MIN);
    assert_eq!(LeasePool::<u32>::bucket(LEASE_MIN + 1), LEASE_MIN * 2);
    assert_eq!(LeasePool::<u32>::bucket(3 << 20), 4 << 20);
    let b = LeasePool::<u32>::bucket(1 << 20);
    // Two builds in flight (two lists): neither finds a spare, both make
    // their own.
    assert_eq!(pool.take(b), None);
    assert_eq!(pool.take(b), None);
    // The first list is reset: its piece is the next build's.
    assert_eq!(pool.give(b, 1), None);
    assert_eq!(pool.take(LeasePool::<u32>::bucket(2 << 20)), None, "another size: not that piece");
    assert_eq!(pool.take(b), Some(1));
    assert_eq!(pool.take(b), None, "taken: not handed out again");
    // Past the spare bound a piece given back is let go.
    let big = LEASE_SPARE / 2;
    assert_eq!(pool.give(big, 2), None);
    assert_eq!(pool.give(big, 3), None);
    assert_eq!(pool.give(b, 4), Some(4), "over the spare bound: let go");
    assert_eq!(pool.free_bytes, LEASE_SPARE);
    assert!(pool.take(big).is_some());
    assert_eq!(pool.free_bytes, big);
}

#[test]
fn a_program_is_counted_by_how_many_of_its_loops_were_lifted() {
    let q = |found: [u16; 2], lifted: [u16; 2]| RayQueries { found, lifted, ..Default::default() };
    assert_eq!(lift_class(&RayQueries::default()), None, "no traversal loop: not counted");
    assert_eq!(lift_class(&q([2, 3], [2, 3])), Some(0), "all lifted");
    assert_eq!(lift_class(&q([2, 3], [1, 3])), Some(1), "partly");
    assert_eq!(lift_class(&q([0, 4], [0, 0])), Some(2), "none: the software walk");
}

// --- BLAS budget, least recently used out (#3706) ---

use super::{BlasLru, BlasMemory, Ledger, LiveBlas, OwnedBuild, OwnedGeometry, blas_budget, marked};

fn blas(dest: u64, flags: u32) -> OwnedBuild {
    OwnedBuild {
        dest_va: dest,
        source_va: dest,
        is_tlas: false,
        is_rehydrate: false,
        flags,
        num_descs: 1,
        instance_descs_va: 0,
        geometries: vec![OwnedGeometry::Aabbs { flags: 0, count: 1, start_address: 0x1000, stride: 24 }],
        postbuild: vec![(0x2000, 0)],
    }
}

fn live(keys: &[u64]) -> Vec<LiveBlas> {
    keys.iter().map(|&k| LiveBlas { keys: vec![k], bytes: 100 }).collect()
}

fn keys_of(live: &[LiveBlas], picked: Vec<usize>) -> Vec<u64> {
    picked.into_iter().map(|i| live[i].keys[0]).collect()
}

#[test]
fn the_budget_is_a_tenth_of_the_cards_capped_at_1_5_gb() {
    assert_eq!(blas_budget(0), 256 << 20, "unknown: the least");
    assert_eq!(blas_budget(10_000 << 20), 1000 << 20);
    assert_eq!(blas_budget(22_000 << 20), 1536 << 20, "RTX 4090: capped");
}

/// Nothing is judged on a frame whose TLASes have not come back: a BLAS
/// a TLAS in flight may name stays, however old its last known use.
#[test]
fn a_blas_a_tlas_in_flight_may_name_is_never_evicted() {
    let mut lru = BlasLru::new(100);
    lru.asked(&blas(0xA, 0), 5);
    let l = live(&[0xA]);
    let stamp = lru.submit(10);
    assert!(lru.victims(300, &l, 1, 8, |_| false).is_empty(), "the TLAS of frame 10 is in flight");
    // It came back naming 0xA: used at 10.
    lru.complete(stamp, [0xA]);
    let stamp2 = lru.submit(100);
    assert!(lru.victims(300, &l, 1, 8, |_| false).is_empty(), "horizon 100: used at 10, kept 100 frames");
    lru.complete(stamp2, []);
    assert_eq!(keys_of(&l, lru.victims(300, &l, 1, 8, |_| false)), vec![0xA], "all back, unused since 10");
    // One whose list was never reset stops holding the judgement back.
    let mut lru = BlasLru::new(100);
    lru.asked(&blas(0xA, 0), 5);
    let _lost = lru.submit(10);
    assert!(lru.victims(500, &l, 1, 8, |_| false).is_empty());
    assert_eq!(lru.victims(10 + super::FEEDBACK_LOST_FRAMES, &l, 1, 8, |_| false).len(), 1);
}

#[test]
fn the_least_recently_named_go_first_and_only_as_many_as_needed() {
    let mut lru = BlasLru::new(10);
    for (k, f) in [(0xA, 50), (0xB, 20), (0xC, 30), (0xD, 95)] {
        lru.asked(&blas(k, 0), f);
    }
    let l = live(&[0xA, 0xB, 0xC, 0xD]);
    assert_eq!(keys_of(&l, lru.victims(100, &l, 250, 8, |_| false)), vec![0xB, 0xC, 0xA], "oldest first; 0xD too recent");
    assert_eq!(keys_of(&l, lru.victims(100, &l, 150, 8, |_| false)), vec![0xB, 0xC], "enough bytes");
    assert_eq!(keys_of(&l, lru.victims(100, &l, 1000, 1, |_| false)), vec![0xB], "at most one");
    assert_eq!(keys_of(&l, lru.victims(100, &l, 1000, 8, |k| k == 0xB)), vec![0xC, 0xA], "one waiting stays");
    // A mark of use moves one to the back.
    let s = lru.submit(95);
    lru.complete(s, [0xB]);
    assert_eq!(keys_of(&l, lru.victims(100, &l, 1000, 8, |_| false)), vec![0xC, 0xA]);
    // One with no request to build it from again never goes.
    let mut l2 = live(&[0xE]);
    l2[0].keys.push(0xC);
    assert!(lru.victims(100, &l2, 1000, 8, |_| false).is_empty(), "0xE has no request");
}

/// Bytes stay counted (pinned) while the lookup table, a TLAS or a list
/// in flight holds them, and freed only once the last holder is let go
/// past its fence.
#[test]
fn memory_is_counted_freed_only_past_the_last_fence() {
    let ledger: &'static Ledger = Box::leak(Box::default());
    let memory = std::sync::Arc::new(BlasMemory::new(4096, ledger));
    let in_tlas = memory.clone();
    assert_eq!(ledger.alive.load(super::Ordering::Relaxed), 4096);
    memory.evicted.store(true, super::Ordering::Relaxed);
    // Out of the lookup table: retired with its buffer (here, a list of
    // what waits for the fences).
    let mut retired = vec![memory];
    drop(in_tlas);
    assert_eq!(ledger.freed.load(super::Ordering::Relaxed), 0, "still retired, under a fence");
    assert_eq!(ledger.alive.load(super::Ordering::Relaxed), 4096);
    retired.clear();
    assert_eq!(ledger.alive.load(super::Ordering::Relaxed), 0);
    assert_eq!(ledger.freed.load(super::Ordering::Relaxed), 4096);
    assert_eq!(ledger.freed_evicted.load(super::Ordering::Relaxed), 4096);
    // The other way round: the fence passes first, a TLAS holds it on.
    let memory = std::sync::Arc::new(BlasMemory::new(512, ledger));
    let in_tlas = memory.clone();
    drop(memory);
    assert_eq!(ledger.freed.load(super::Ordering::Relaxed), 4096, "the TLAS still holds it");
    drop(in_tlas);
    assert_eq!(ledger.freed.load(super::Ordering::Relaxed), 4096 + 512);
    assert_eq!(ledger.freed_evicted.load(super::Ordering::Relaxed), 4096, "not evicted");
}

#[test]
fn an_evicted_blas_named_again_is_built_again_from_the_titles_last_request() {
    let update = super::D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32;
    let mut lru = BlasLru::new(10);
    lru.asked(&blas(0xA, 0), 1);
    // A refit later: its geometries are the newest.
    let mut refit = blas(0xA, update | 4);
    refit.geometries = vec![OwnedGeometry::Aabbs { flags: 0, count: 2, start_address: 0x3000, stride: 24 }];
    lru.asked(&refit, 2);
    lru.evict(0xA);
    assert!(lru.take_wanted().is_empty(), "not named");
    // The card marks the slot of 0xA (the table lists it masked).
    let slots = [0, 0xA, 0xB, 0];
    let s = lru.submit(50);
    lru.complete(s, marked(&[0, s, s.wrapping_sub(1), s], s, &slots));
    let wanted = lru.take_wanted();
    assert_eq!(wanted.len(), 1);
    let (key, r) = &wanted[0];
    assert_eq!(*key, 0xA);
    assert_eq!(r.flags, 4, "a full build, not an update");
    assert_eq!(r.source_va, 0);
    assert!(r.postbuild.is_empty(), "the title reads no postbuild of ours");
    assert!(matches!(r.geometries[0], OwnedGeometry::Aabbs { count: 2, start_address: 0x3000, .. }));
    assert!(lru.rebuilding.contains(&0xA));
    // Its build goes through the frame's budget like any other.
    let mut backlog = Backlog::new();
    backlog.push(*key, r.clone(), BlasJob::Build, 48);
    let mut budget = Budget::new(SMALL);
    budget.roll(51);
    assert_eq!(backlog.take(&mut budget).len(), 1);
    // The title asking for it itself first replaces what was evicted.
    lru.evict(0xA);
    lru.asked(&blas(0xA, 0), 60);
    let s = lru.submit(61);
    lru.complete(s, [0xA]);
    assert!(lru.take_wanted().is_empty(), "the title's own build, nothing to build again");
    // Freed by the title: forgotten.
    lru.evict(0xA);
    lru.forget(|k| k == 0xA);
    let s = lru.submit(70);
    lru.complete(s, [0xA]);
    assert!(lru.take_wanted().is_empty());
}

#[test]
fn a_copy_is_built_again_from_its_sources_request() {
    let mut lru = BlasLru::new(10);
    lru.asked(&blas(0xA, 0), 1);
    lru.copied(0xC, 0xA, 2);
    lru.evict(0xC);
    let s = lru.submit(3);
    lru.complete(s, [0xC]);
    let wanted = lru.take_wanted();
    assert_eq!(wanted.len(), 1);
    assert_eq!(wanted[0].1.dest_va, 0xC);
}
