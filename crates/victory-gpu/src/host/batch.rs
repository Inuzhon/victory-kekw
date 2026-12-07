use super::Batch;
use std::sync::Arc;

#[test]
fn a_texture_is_checked_once_per_submission() {
    let mut batch = Batch::default();
    let (a, b) = (Arc::new([0u8; 16]), Arc::new([0u8; 16]));
    // The first list sampling each texture checks it ...
    assert!(batch.texture_due(&a));
    assert!(batch.texture_due(&b));
    // ... later lists of the same submission do not.
    assert!(!batch.texture_due(&a));
    assert!(!batch.texture_due(&a.clone()));
    assert!(!batch.texture_due(&b));
}

#[test]
fn title_writes_make_textures_due_again() {
    let mut batch = Batch::default();
    let a = Arc::new(1u32);
    assert!(batch.texture_due(&a));
    assert!(!batch.texture_due(&a));
    // A copy into title memory or work that may write it may have
    // changed the texture's memory.
    batch.title_written();
    assert!(batch.texture_due(&a));
    assert!(!batch.texture_due(&a));
    // A fresh submission starts over.
    let mut next = Batch::default();
    assert!(next.texture_due(&a));
}

/// The hashing a submission does for textures in physical-page memory,
/// with every list checking the textures it samples (before) and with
/// each checked once (after). Run with
/// `cargo test --release -p victory-gpu -- --ignored --nocapture texture_checks`.
#[test]
#[ignore = "benchmark"]
fn texture_checks_per_submission() {
    const TEXTURES: usize = 48;
    const SIZE: usize = 4 << 20;
    const LISTS: usize = 12;
    let textures: Vec<Arc<Vec<u8>>> = (0..TEXTURES)
        .map(|t| Arc::new((0..SIZE).map(|i| (i * 31 + t) as u8).collect()))
        .collect();
    let submit = |dedupe: bool| {
        let mut batch = Batch::default();
        let mut hashed = 0usize;
        let started = std::time::Instant::now();
        for _ in 0..LISTS {
            for t in &textures {
                if !dedupe || batch.texture_due(t) {
                    std::hint::black_box(blake3::hash(t));
                    hashed += 1;
                }
            }
        }
        (started.elapsed(), hashed)
    };
    submit(false); // warm up
    let (before, n_before) = submit(false);
    let (after, n_after) = submit(true);
    assert_eq!((n_before, n_after), (TEXTURES * LISTS, TEXTURES));
    println!(
        "{LISTS} lists sampling {TEXTURES} textures of {} MiB: \
         before {n_before} hashes in {before:?}, after {n_after} in {after:?} ({:.1}x)",
        SIZE >> 20,
        before.as_secs_f64() / after.as_secs_f64()
    );
}

#[test]
fn vram_idle_ms_scales_with_pressure() {
    let vram_idle_ms = |memory| super::vram_idle_for(memory, false);
    let keeps = |memory| super::vram_idle_for(memory, true);
    let gib = 1024 * 1024 * 1024;
    assert_eq!(keeps(Some([100, 67, 0, 0])), 600_000);
    assert_eq!(keeps(Some([100, 68, 0, 0])), 30_000);
    assert_eq!(keeps(Some([100, 75, 0, 0])), 2_500);
    assert_eq!(keeps(Some([100, 85, 0, 0])), 1_000);
    assert_eq!(keeps(None), 5_000);
    // Normal (< 75%)
    assert_eq!(vram_idle_ms(Some([10 * gib, 0, 0, 0])), 5_000);
    assert_eq!(vram_idle_ms(Some([10 * gib, 7 * gib, 0, 0])), 5_000);
    assert_eq!(vram_idle_ms(Some([100, 74, 0, 0])), 5_000);
    // Moderate (75%..85%)
    assert_eq!(vram_idle_ms(Some([100, 75, 0, 0])), 2_500);
    assert_eq!(vram_idle_ms(Some([100, 84, 0, 0])), 2_500);
    // High (>= 85%, including over-budget)
    assert_eq!(vram_idle_ms(Some([100, 85, 0, 0])), 1_000);
    assert_eq!(vram_idle_ms(Some([10 * gib, 12 * gib, 0, 0])), 1_000);
    // Missing or zero budget falls back to normal
    assert_eq!(vram_idle_ms(None), 5_000);
    assert_eq!(vram_idle_ms(Some([0, 100, 0, 0])), 5_000);
}

#[test]
fn textures_are_kept_while_the_card_has_room() {
    use super::vram_keep;
    let gib = 1 << 30;
    assert_eq!(vram_keep(100 * gib, 87 * gib).0, 600_000);
    // Past it: the longest idle ones, enough to come down to 85 %.
    let (ms, bytes) = vram_keep(100 * gib, 90 * gib);
    assert_eq!((ms, bytes), (5_000, 5 * gib));
    assert_eq!(vram_keep(100 * gib, 120 * gib), (1_500, 35 * gib));
    assert_eq!(vram_keep(0, 7).0, 5_000);
    // Around a line of 93 % instead: kept under 91 %, down to 88 %.
    use super::vram_keep_below;
    assert_eq!(vram_keep_below(100 * gib, 90 * gib, 93 * gib).0, 600_000);
    assert_eq!(vram_keep_below(100 * gib, 92 * gib, 93 * gib), (5_000, 4 * gib));
    assert_eq!(vram_keep_below(100 * gib, 99 * gib, 93 * gib), (1_500, 11 * gib));
}

#[test]
fn ram_idle_ms_scales_with_pressure() {
    let ram_idle_ms = |avail| super::ram_idle_for(avail, false);
    assert_eq!(super::ram_idle_for(Some(12 << 30), true), 300_000);
    assert_eq!(super::ram_idle_for(Some((12 << 30) - 1), true), 10_000);
    assert_eq!(super::ram_idle_for(None, true), 10_000);
    let gib = 1024 * 1024 * 1024;
    // Normal (>= 4 GiB)
    assert_eq!(ram_idle_ms(Some(8 * gib)), 10_000);
    assert_eq!(ram_idle_ms(Some(4 * gib)), 10_000);
    // Moderate (2 GiB..4 GiB)
    assert_eq!(ram_idle_ms(Some(4 * gib - 1)), 5_000);
    assert_eq!(ram_idle_ms(Some(2 * gib)), 5_000);
    // High (< 2 GiB)
    assert_eq!(ram_idle_ms(Some(2 * gib - 1)), 2_000);
    assert_eq!(ram_idle_ms(Some(0)), 2_000);
    // Missing falls back to normal
    assert_eq!(ram_idle_ms(None), 10_000);
}

/// Part `N` writing a texture readback (`deferred.texture_backs`) over
/// `[a, b)` cannot be joined with part `N+1` reading `[a, b)` on the CPU
/// (`Step::Fill`), while non-overlapping ranges still join.
#[test]
fn joinable_waits_for_texture_backs_and_joins_disjoint_parts() {
    let Some(host) = super::host() else {
        return;
    };
    let ahead = host.new_list().unwrap();
    let (a, b) = (0x20_0000usize, 0x28_0000usize);
    ahead.deferred().texture_backs.push(crate::texback::Back::test_range(a, b));

    // Overlapping `Step::Fill` (> 64 KiB so `fill_is_titles` never masks it) is blocked.
    let next_overlap = host.new_list().unwrap();
    next_overlap.defer_fill(0x1000 as *mut u8, (a + 0x1_0000) as *const u8, 0x2_0000);
    assert!(!super::joinable(std::iter::once(&ahead), &[&next_overlap]));

    // Single-byte overlap at the start boundary `[a - 0x2_0000 + 1, a + 1)` is also blocked.
    let next_edge = host.new_list().unwrap();
    next_edge.defer_fill(0x1000 as *mut u8, (a - 0x2_0000 + 1) as *const u8, 0x2_0000);
    assert!(!super::joinable(std::iter::once(&ahead), &[&next_edge]));

    // Adjacent `[a - 0x2_0000, a)` and disjoint `[b, b + 0x2_0000)` ranges still join.
    let next_before = host.new_list().unwrap();
    next_before.defer_fill(0x1000 as *mut u8, (a - 0x2_0000) as *const u8, 0x2_0000);
    assert!(super::joinable(std::iter::once(&ahead), &[&next_before]));

    let next_after = host.new_list().unwrap();
    next_after.defer_fill(0x1000 as *mut u8, b as *const u8, 0x2_0000);
    assert!(super::joinable(std::iter::once(&ahead), &[&next_after]));

    for list in [&ahead, &next_overlap, &next_edge, &next_before, &next_after] {
        list.close();
        list.reset();
    }
}

#[test]
fn spares_are_trimmed_to_a_hot_floor_while_memory_is_short() {
    use crate::host::{SPARE_FLOOR, SPARE_MOST, spare_trim_to};
    // Plenty free: the usual line.
    assert_eq!(spare_trim_to(true, false), SPARE_MOST);
    // Memory short, commit fine: the hot floor stays, so each second's
    // first copies reuse a chunk instead of allocating anew (on a 16 GB
    // PC the memory pressure never clears; wiping whole at 1 Hz, #1520).
    assert_eq!(spare_trim_to(false, false), SPARE_FLOOR);
    // Memory short and commit critical: everything goes, as before.
    assert_eq!(spare_trim_to(false, true), 0);
    // Commit critical wins over plenty free: it is the harder state.
    assert_eq!(spare_trim_to(true, true), SPARE_MOST);
}

#[test]
fn scoped_uav_barriers_dedup_and_sync_card_compare() {
    use super::{CARD_COMPARE, card_pass, compile, scoped_uav_barriers};
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::Interface;

    let Some(host) = super::host() else {
        return;
    };
    let (shadow_buf, shadow_ptr) = host.shared_buffer(128 * 1024).unwrap();
    let (before_buf, before_ptr) = host.shared_buffer(4096).unwrap();
    let (differs_buf, differs_ptr) = host.shared_buffer(4096).unwrap();

    // 1. Empty input emits no barriers; duplicates collapse in first-seen order
    //    and every barrier carries its exact non-null COM resource pointer.
    assert!(scoped_uav_barriers(std::iter::empty()).is_empty());
    let barriers = scoped_uav_barriers([&shadow_buf, &before_buf, &shadow_buf, &differs_buf, &before_buf]);
    assert_eq!(barriers.len(), 3);
    let want_raws = [shadow_buf.as_raw(), before_buf.as_raw(), differs_buf.as_raw()];
    for (b, want) in barriers.iter().zip(want_raws) {
        assert_eq!(b.Type, D3D12_RESOURCE_BARRIER_TYPE_UAV);
        // SAFETY: `Type == UAV` selects the `UAV` union variant.
        let res = unsafe { &b.Anonymous.UAV.pResource };
        let ptr = res.as_ref().expect("scoped UAV barrier must carry non-null resource").as_raw();
        assert_eq!(ptr, want);
    }

    // 2. End-to-end GPU check: `CARD_COMPARE` hashes two 64 KiB pieces, a
    //    compute shader mutates piece 1 via UAV, scoped UAV barriers synchronize
    //    `shadow_buf`/`before_buf`/`differs_buf`, and `CARD_COMPARE` mode 1
    //    flags piece 1 (`1`) while leaving piece 0 untouched (`0`).
    const MUTATE_PIECE1: &str = r#"
#define RS "UAV(u0)"
RWByteAddressBuffer buf : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
uint acc = tid.x + 1u;
[loop]
for (uint i = 0u; i < 4000u; ++i) {
    acc = acc * 1664525u + 1013904223u;
}
if (tid.x == 0u && (acc | 1u) != 0u) {
    buf.Store(65536 + 16, 0xCAFEBABEu);
}
}
"#;
    let cmp_code = compile(CARD_COMPARE, windows::core::s!("main"), windows::core::s!("cs_5_1")).unwrap();
    let mut_code = compile(MUTATE_PIECE1, windows::core::s!("main"), windows::core::s!("cs_5_1")).unwrap();
    // SAFETY: valid compiled compute shaders with embedded root signatures.
    let (cmp_root, cmp_pso, mut_root, mut_pso) = unsafe {
        let cmp_root: ID3D12RootSignature = host.device.CreateRootSignature(0, &cmp_code).unwrap();
        let cmp_pso: ID3D12PipelineState = host
            .device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&cmp_root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: cmp_code.as_ptr().cast(), BytecodeLength: cmp_code.len() },
                ..Default::default()
            })
            .unwrap();
        let mut_root: ID3D12RootSignature = host.device.CreateRootSignature(0, &mut_code).unwrap();
        let mut_pso: ID3D12PipelineState = host
            .device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&mut_root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: mut_code.as_ptr().cast(), BytecodeLength: mut_code.len() },
                ..Default::default()
            })
            .unwrap();
        (cmp_root, cmp_pso, mut_root, mut_pso)
    };
    // SAFETY: mappings cover their full buffer sizes.
    unsafe {
        std::ptr::write_bytes(shadow_ptr, 0x33, 128 * 1024);
        std::ptr::write_bytes(before_ptr, 0, 4096);
        std::ptr::write_bytes(differs_ptr, 0xFF, 4096);
    }
    let span = crate::shadow::CardSpan { first: 0, pieces: 2, skew: 0, from: 0, to: 128 * 1024 };

    // List 1: seed baseline hashes (`mode = 0`).
    let seed = host.new_list().unwrap();
    // SAFETY: open list, live PSO/root signature/buffers.
    unsafe {
        seed.list.SetComputeRootSignature(&cmp_root);
        seed.list.SetPipelineState(&cmp_pso);
        seed.list.SetComputeRootShaderResourceView(1, shadow_buf.GetGPUVirtualAddress());
        seed.list.SetComputeRootUnorderedAccessView(2, before_buf.GetGPUVirtualAddress());
        seed.list.SetComputeRootUnorderedAccessView(3, differs_buf.GetGPUVirtualAddress());
        card_pass(&seed.list, &span, 128 * 1024, 0, 0, [0; 3]);
    }
    seed.close();

    // List 2: title compute shader mutates piece 1 via UAV.
    let writer = host.new_list().unwrap();
    // SAFETY: open list, live PSO/root signature/buffer.
    unsafe {
        writer.list.SetComputeRootSignature(&mut_root);
        writer.list.SetPipelineState(&mut_pso);
        writer.list.SetComputeRootUnorderedAccessView(0, shadow_buf.GetGPUVirtualAddress());
        writer.list.Dispatch(256, 1, 1);
    }
    writer.close();

    // List 3: compare prelude with resource-scoped UAV barriers (`mode = 1`).
    let check = host.new_list().unwrap();
    // SAFETY: open list, live PSO/root signature/buffers.
    unsafe {
        let uav = scoped_uav_barriers([&shadow_buf, &before_buf, &differs_buf]);
        crate::barstat::rb(&check.list, &uav);
        check.list.SetComputeRootSignature(&cmp_root);
        check.list.SetPipelineState(&cmp_pso);
        check.list.SetComputeRootShaderResourceView(1, shadow_buf.GetGPUVirtualAddress());
        check.list.SetComputeRootUnorderedAccessView(2, before_buf.GetGPUVirtualAddress());
        check.list.SetComputeRootUnorderedAccessView(3, differs_buf.GetGPUVirtualAddress());
        card_pass(&check.list, &span, 128 * 1024, 0, 1, [0; 3]);
    }
    check.close();

    host.execute(&[&seed, &writer, &check]);
    assert_eq!(host.log_messages(), None);

    // SAFETY: GPU execution finished (`host.execute` waited).
    let got = unsafe { std::slice::from_raw_parts(differs_ptr.cast::<u32>(), 2) };
    assert_eq!(got[0] & 1, 0, "piece 0 must remain unchanged");
    assert_eq!(got[1] & 1, 1, "piece 1 must be flagged after heavy UAV write");
    assert_ne!(got[0] >> 1, got[1] >> 1, "piece hashes must differ after mutation");
}

fn reference_normalize_ranges(ranges: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut sorted = ranges.to_vec();
    sorted.sort_unstable();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for (from, to) in sorted {
        match spans.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => spans.push((from, to)),
        }
    }
    spans
}

#[test]
fn normalized_ranges_matches_reference_across_shapes() {
    use super::normalized_ranges;
    let mut scratch = Vec::new();

    // Empty and 1-range fast paths borrow input directly with zero scratch writes.
    let empty: [(usize, usize); 0] = [];
    let out = normalized_ranges(&empty, &mut scratch);
    assert!(out.is_empty());
    assert_eq!(scratch.capacity(), 0);

    let single = [(0x1000, 0x2000)];
    let out = normalized_ranges(&single, &mut scratch);
    assert_eq!(out, &single[..]);
    assert_eq!(out.as_ptr(), single.as_ptr());
    assert_eq!(scratch.capacity(), 0);

    // Already-sorted strictly disjoint ranges borrow input directly.
    let disjoint = [(0x100, 0x200), (0x201, 0x300), (0x1000, 0x1800)];
    let out = normalized_ranges(&disjoint, &mut scratch);
    assert_eq!(out, &disjoint[..]);
    assert_eq!(out.as_ptr(), disjoint.as_ptr());
    assert_eq!(scratch.capacity(), 0);

    // Adjacent, overlapping, contained, unsorted, duplicate, and degenerate cases.
    let cases: &[&[(usize, usize)]] = &[
        &[(0x100, 0x200), (0x200, 0x300)],
        &[(0x100, 0x300), (0x200, 0x400)],
        &[(0x100, 0x500), (0x200, 0x300)],
        &[(0x500, 0x600), (0x100, 0x250), (0x200, 0x300), (0x300, 0x350), (0x550, 0x580)],
        &[(0x100, 0x100), (0x100, 0x100)],
        &[(10, 5), (8, 12)],
        &[(10, 5), (10, 4)],
        &[(10, 5), (10, 12)],
    ];
    for &case in cases {
        assert_eq!(normalized_ranges(case, &mut scratch), reference_normalize_ranges(case).as_slice());
    }

    // Fast path after slow path must still borrow cleanly without leaking stale scratch.
    let out = normalized_ranges(&disjoint, &mut scratch);
    assert_eq!(out, &disjoint[..]);
    assert_eq!(out.as_ptr(), disjoint.as_ptr());

    // Deterministic fuzz across 500 synthetic cases.
    let mut seed = 0x5eed_cafe_1234_5678u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 32) as usize
    };
    let mut input = Vec::new();
    for _ in 0..500 {
        input.clear();
        let n = next() % 16;
        for _ in 0..n {
            let a = (next() % 64) * 64;
            let len = (next() % 12) * 64;
            input.push((a, a + len));
        }
        let expected = reference_normalize_ranges(&input);
        let actual = normalized_ranges(&input, &mut scratch);
        assert_eq!(actual, expected.as_slice());
    }
}

#[test]
fn card_batcher_matches_reference_grouping_and_order() {
    use super::{CARD_BATCH_LINEAR_LIMIT, CARD_RECORD_SCRATCH_CAP, CardBatchKey, CardBatcher};

    let reference = |items: &[(CardBatchKey, usize, u64)]| -> Vec<(CardBatchKey, u64, Vec<usize>)> {
        let mut groups: Vec<(CardBatchKey, u64, Vec<usize>)> = Vec::new();
        for &(key, idx, pieces) in items {
            if let Some((_, p, indices)) = groups.iter_mut().find(|(k, _, _)| *k == key) {
                *p += pieces;
                indices.push(idx);
            } else {
                groups.push((key, pieces, vec![idx]));
            }
        }
        groups
    };

    let make_key = |id: u64, mode: u32| CardBatchKey {
        buf_gpu: 0x1000_0000 + id * 0x10_0000,
        before_gpu: 0x8000_0000 + id * 0x4_0000,
        skew: (id % 4) as u32 * 4096,
        size: (64 << 10) + ((id % 3) as u32) * (64 << 10),
        mode,
    };

    let mut batcher = CardBatcher::default();
    let assert_eq_ref = |batcher: &mut CardBatcher, items: &[(CardBatchKey, usize, u64)]| {
        batcher.clear();
        for &(key, idx, pieces) in items {
            batcher.push(key, idx, pieces);
        }
        let actual: Vec<(CardBatchKey, u64, Vec<usize>)> = batcher
            .groups()
            .iter()
            .map(|g| {
                let indices: Vec<usize> = batcher.iter_group(g).collect();
                assert_eq!(indices.len(), g.count);
                (g.key, g.pieces, indices)
            })
            .collect();
        assert_eq!(actual, reference(items));
    };

    // Empty & single
    assert_eq_ref(&mut batcher, &[]);
    assert_eq_ref(&mut batcher, &[(make_key(1, 1), 0, 4)]);

    // Consecutive identical keys
    let same: Vec<_> = (0..25).map(|i| (make_key(7, 2), i * 2, (i % 5 + 1) as u64)).collect();
    assert_eq_ref(&mut batcher, &same);

    // Exact boundary around linear -> HashMap transition (1..=12 distinct keys)
    for distinct in [CARD_BATCH_LINEAR_LIMIT - 1, CARD_BATCH_LINEAR_LIMIT, CARD_BATCH_LINEAR_LIMIT + 1, 12] {
        let mut items = Vec::new();
        for round in 0..3 {
            for k in 0..distinct {
                items.push((make_key(k as u64, (k % 2 + 1) as u32), round * distinct + k, (k % 7 + 1) as u64));
            }
        }
        assert_eq_ref(&mut batcher, &items);
    }

    // Large interleaved workload & all-unique keys reused across cycles
    let mut seed = 0x1234_5678_9abc_def0u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 32) as usize
    };
    for cycle in 0..20 {
        let mut items = Vec::with_capacity(200);
        for idx in 0..200 {
            let k = if cycle % 4 == 0 { idx } else { next() % 64 };
            let mode = (next() % 2 + 1) as u32;
            items.push((make_key(k as u64, mode), idx, (next() % 16 + 1) as u64));
        }
        assert_eq_ref(&mut batcher, &items);
    }

    // Outlier capacity spike is released by shrink_if_oversized.
    batcher.clear();
    for i in 0..(CARD_RECORD_SCRATCH_CAP + 64) {
        batcher.push(make_key(i as u64, 1), i, 1);
    }
    batcher.clear();
    batcher.shrink_if_oversized();
    assert_eq!(batcher.groups.capacity(), 0);
    assert_eq!(batcher.nodes.capacity(), 0);
    assert_eq!(batcher.index.capacity(), 0);
}

#[test]
#[ignore = "synthetic release microbenchmark"]
fn bench_card_record_bookkeeping_before_vs_after() {
    use super::{CardBatchKey, CardBatcher, normalized_ranges};
    use std::hint::black_box;
    use std::time::Instant;

    // Synthetic workload: 30 submissions/frame x 100 frames = 3000 submissions.
    // Per submission: 150 declared copies (80% 1-range, 15% 2-4 sorted-disjoint,
    // 5% unsorted/overlapping) + 200 compare items across 64 distinct keys.
    const SUBS_PER_FRAME: usize = 30;
    const FRAMES: usize = 100;
    const TOTAL_SUBS: usize = SUBS_PER_FRAME * FRAMES;

    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 32) as usize
    };

    let declared_ranges: Vec<Vec<(usize, usize)>> = (0..150)
        .map(|i| match i % 20 {
            0 => vec![(0x4000, 0x5000), (0x1000, 0x2800), (0x2000, 0x3000), (0x4800, 0x5800)],
            1..=3 => vec![(0x1000, 0x2000), (0x4000, 0x5000), (0x8000, 0x9000)],
            _ => vec![(0x10000 + i * 0x1000, 0x10800 + i * 0x1000)],
        })
        .collect();

    let batch_items: Vec<(CardBatchKey, usize, u64)> = (0..200)
        .map(|idx| {
            let id = if idx % 3 == 0 { (idx / 3) % 64 } else { next() % 64 } as u64;
            let key = CardBatchKey {
                buf_gpu: 0x1000_0000 + id * 0x10_0000,
                before_gpu: 0x8000_0000 + id * 0x4_0000,
                skew: (id % 4) as u32 * 4096,
                size: 64 << 10,
                mode: (id % 2 + 1) as u32,
            };
            (key, idx, (idx % 8 + 1) as u64)
        })
        .collect();

    // Warmup + BEFORE (reference allocation-heavy + O(N^2) linear group search)
    let mut before_sum = 0u64;
    let t0 = Instant::now();
    for _ in 0..TOTAL_SUBS {
        let mut range_acc = 0u64;
        for ranges in &declared_ranges {
            let mut sorted = ranges.clone();
            sorted.sort_unstable();
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for (from, to) in sorted {
                match spans.last_mut() {
                    Some(last) if from <= last.1 => last.1 = last.1.max(to),
                    _ => spans.push((from, to)),
                }
            }
            for (from, to) in spans {
                range_acc = range_acc.wrapping_add((from ^ to) as u64);
            }
        }
        let mut groups: Vec<(CardBatchKey, u64, Vec<usize>)> = Vec::new();
        for &(key, idx, pieces) in &batch_items {
            if let Some((_, p, indices)) = groups.iter_mut().find(|(k, _, _)| *k == key) {
                *p += pieces;
                indices.push(idx);
            } else {
                groups.push((key, pieces, vec![idx]));
            }
        }
        let mut batch_acc = 0u64;
        for (g_idx, (key, pieces, indices)) in groups.into_iter().enumerate() {
            batch_acc = batch_acc.wrapping_add(pieces ^ key.buf_gpu ^ (g_idx as u64));
            for idx in indices {
                batch_acc = batch_acc.wrapping_add(idx as u64);
            }
        }
        before_sum = before_sum.wrapping_add(black_box(range_acc ^ batch_acc));
    }
    let before_ns = t0.elapsed().as_nanos() as f64;

    // AFTER (zero-alloc fast path + in-place scratch + O(N) flat CardBatcher)
    let mut range_scratch = Vec::new();
    let mut batcher = CardBatcher::default();
    let mut after_sum = 0u64;
    let t1 = Instant::now();
    for _ in 0..TOTAL_SUBS {
        let mut range_acc = 0u64;
        for ranges in &declared_ranges {
            for &(from, to) in normalized_ranges(ranges, &mut range_scratch) {
                range_acc = range_acc.wrapping_add((from ^ to) as u64);
            }
        }
        batcher.clear();
        for &(key, idx, pieces) in &batch_items {
            batcher.push(key, idx, pieces);
        }
        let mut batch_acc = 0u64;
        for (g_idx, group) in batcher.groups().iter().enumerate() {
            batch_acc = batch_acc.wrapping_add(group.pieces ^ group.key.buf_gpu ^ (g_idx as u64));
            for idx in batcher.iter_group(group) {
                batch_acc = batch_acc.wrapping_add(idx as u64);
            }
        }
        after_sum = after_sum.wrapping_add(black_box(range_acc ^ batch_acc));
    }
    let after_ns = t1.elapsed().as_nanos() as f64;

    assert_eq!(before_sum, after_sum);
    let before_sub_us = before_ns / TOTAL_SUBS as f64 / 1000.0;
    let after_sub_us = after_ns / TOTAL_SUBS as f64 / 1000.0;
    println!(
        "card_record bookkeeping (150 declared + 200 compare items, 30 subs/frame): \
         before={before_sub_us:.2} us/sub ({:.1} us/frame), after={after_sub_us:.2} us/sub ({:.1} us/frame), \
         speedup={:.2}x",
        before_sub_us * SUBS_PER_FRAME as f64,
        after_sub_us * SUBS_PER_FRAME as f64,
        before_ns / after_ns,
    );
}
