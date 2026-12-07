use super::{
    COPY_TASK_BYTES, PARALLEL_COPY_MIN_BYTES, PARALLEL_COPY_MIN_RUNS, PARALLEL_COPY_SMALL_BYTES,
    pack_copy_tasks, parallel_copy_work,
};

#[test]
fn parallel_copy_threshold_requires_multiple_tasks() {
    assert!(!parallel_copy_work(
        false,
        PARALLEL_COPY_MIN_RUNS,
        COPY_TASK_BYTES as u64,
        false
    ));
    assert!(parallel_copy_work(
        false,
        PARALLEL_COPY_MIN_RUNS,
        PARALLEL_COPY_SMALL_BYTES,
        false
    ));
    assert!(!parallel_copy_work(
        false,
        PARALLEL_COPY_MIN_RUNS - 1,
        PARALLEL_COPY_SMALL_BYTES,
        false
    ));
    assert!(parallel_copy_work(false, 1, PARALLEL_COPY_MIN_BYTES, false));
    assert!(parallel_copy_work(false, 1, 0, true));
    assert!(!parallel_copy_work(true, PARALLEL_COPY_MIN_RUNS, u64::MAX, true));
}

#[test]
fn pack_copy_tasks_splits_large_and_groups_small() {
    let moves = vec![
        (0x1000, 0x2000, 4096),
        (0x3000, 0x4000, 8192),
        (0x10_0000, 0x20_0000, COPY_TASK_BYTES * 2 + 5000),
        (0x90_0000, 0xa0_0000, 1024),
    ];
    let (pieces, tasks) = pack_copy_tasks(&moves);
    assert!(tasks.len() >= 3);
    let mut covered = 0usize;
    let mut reconstructed = Vec::new();
    for &(lo, hi) in &tasks {
        assert!(lo < hi);
        assert_eq!(lo, covered);
        covered = hi;
        for &p in &pieces[lo..hi] {
            reconstructed.push(p);
        }
    }
    assert_eq!(covered, pieces.len());
    let expected_bytes: usize = moves.iter().map(|m| m.2).sum();
    let actual_bytes: usize = reconstructed.iter().map(|m| m.2).sum();
    assert_eq!(actual_bytes, expected_bytes);
    // Verify contiguous reconstruction of the large split move
    assert_eq!(reconstructed[2], (0x10_0000, 0x20_0000, COPY_TASK_BYTES));
    assert_eq!(reconstructed[3], (0x10_0000 + COPY_TASK_BYTES, 0x20_0000 + COPY_TASK_BYTES, COPY_TASK_BYTES));
    assert_eq!(reconstructed[4], (0x10_0000 + COPY_TASK_BYTES * 2, 0x20_0000 + COPY_TASK_BYTES * 2, 5000));
}

#[test]
fn pack_copy_tasks_handles_empty_exact_and_zero_length() {
    let (pieces, tasks) = pack_copy_tasks(&[]);
    assert!(pieces.is_empty());
    assert!(tasks.is_empty());

    let (pieces, tasks) = pack_copy_tasks(&[(0x1000, 0x2000, 0), (0x3000, 0x4000, 0)]);
    assert!(pieces.is_empty());
    assert!(tasks.is_empty());

    let (pieces, tasks) = pack_copy_tasks(&[
        (0x1000, 0x2000, 0),
        (0x10_0000, 0x20_0000, COPY_TASK_BYTES),
        (0x30_0000, 0x40_0000, 0),
    ]);
    assert_eq!(pieces, vec![(0x10_0000, 0x20_0000, COPY_TASK_BYTES)]);
    assert_eq!(tasks, vec![(0, 1)]);
}

use super::*;
use super::line::Line;
use std::collections::VecDeque;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
/// What [`kept`] allows on a large host.
const CAP: u64 = 768 * MIB;

/// A line that keeps `wanted` and the hot floor, with `need` and `room`.
fn line(wanted: [u32; CLASSES], need: u64, room: u64) -> Line {
    Line { wanted, need, floor: HOT_FLOOR, room }
}

/// The spares' sizes `line` leaves, as [`trim`] decides it.
fn trimmed(spare: Vec<u64>, line: &Line) -> Vec<u64> {
    let stay = staying(&spare, line);
    spare.into_iter().zip(stay).filter(|&(_, stays)| stays).map(|(size, _)| size).collect()
}

/// A sweep that needed `need` bytes at once, had `out` in use at the
/// sweep, and of the classes of `most` as many.
fn sweep(need: u64, out: u64, most: &[(u64, u32)]) -> Sweep {
    let mut sweep = Sweep { need, out, ..Sweep::default() };
    for &(size, n) in most {
        sweep.most[class(size)] = n;
    }
    sweep
}

/// Of the classes of `sizes`, one each.
fn one_of_each(sizes: &[u64]) -> [u32; CLASSES] {
    let mut wanted = [0; CLASSES];
    for &size in sizes {
        wanted[class(size)] = 1;
    }
    wanted
}

#[test]
fn send_memory_classes_are_doubles_from_8_mib() {
    assert_eq!(class(0), 0);
    assert_eq!(class(LEAST), 0);
    assert_eq!(class(16 * MIB - 1), 0);
    assert_eq!(class(16 * MIB), 1);
    assert_eq!(class(64 * MIB), 3);
    // One made in steps is of the double below it.
    assert_eq!(class(192 * MIB), class(128 * MIB));
    assert_eq!(class(2 * GIB), CLASSES - 2);
    assert_eq!(class(4 * GIB), CLASSES - 1);
    assert_eq!(class(u64::MAX), CLASSES - 1);
    // Which spare `memory` takes.
    assert_eq!(fit([64 * MIB, 16 * MIB, 32 * MIB].into_iter(), 12 * MIB), Some(1));
    assert_eq!(fit([8 * MIB].into_iter(), 12 * MIB), None);
}

#[test]
fn send_memory_is_made_by_doubles_then_in_steps_then_at_its_own_size() {
    assert_eq!(made_for(1), LEAST);
    assert_eq!(made_for(30 * MIB), 32 * MIB);
    assert_eq!(made_for(STEP), STEP);
    assert_eq!(made_for(STEP + 1), 2 * STEP);
    assert_eq!(made_for(100 * MIB), 128 * MIB);
    assert_eq!(made_for(BIG), BIG);
    // Past `BIG` (never kept): its own size, in 64 KiB steps; by doubles
    // these were 512 MiB and 4 GiB.
    assert_eq!(made_for(257 * MIB), 257 * MIB);
    assert_eq!(made_for(257 * MIB + 1), 257 * MIB + (64 << 10));
    assert_eq!(made_for(2112 * MIB), 2112 * MIB);
    assert!(made_for(2 * GIB + 1) < 4 * GIB);
    // Up to `BIG`, less than a step more than asked for from the step on.
    for size in [65 * MIB, 200 * MIB + 1, BIG - 1] {
        assert!(made_for(size) >= size && made_for(size) - size < STEP, "{size}");
    }
}

#[test]
fn in_use_counts_the_most_at_once_between_sweeps() {
    let used = InUse::new();
    used.lend(32 * MIB, 32 * MIB);
    used.lend(32 * MIB, 32 * MIB);
    // A small request in a big spare: of the spare's class, its own need.
    used.lend(128 * MIB, 8 * MIB);
    used.back(32 * MIB, 32 * MIB);
    used.back(32 * MIB, 32 * MIB);
    used.lend(32 * MIB, 32 * MIB);
    assert_eq!(used.roll(), sweep(72 * MIB, 40 * MIB, &[(32 * MIB, 2), (128 * MIB, 1)]));
    // Still in use at the sweep: counted in the next one too.
    assert_eq!(used.roll(), sweep(40 * MIB, 40 * MIB, &[(32 * MIB, 1), (128 * MIB, 1)]));
    used.back(32 * MIB, 32 * MIB);
    used.back(128 * MIB, 8 * MIB);
    // More given back than lent does not wrap.
    used.back(128 * MIB, 8 * MIB);
    assert_eq!(used.roll(), sweep(40 * MIB, 0, &[(32 * MIB, 1), (128 * MIB, 1)]));
    assert_eq!(used.roll(), Sweep::default());
}

#[test]
fn the_window_wants_the_most_of_each_class_in_its_sweeps() {
    let mut seen = VecDeque::new();
    let a = sweep(0, 0, &[(8 * MIB, 3), (32 * MIB, 1)]);
    let b = sweep(0, 0, &[(8 * MIB, 1), (64 * MIB, 2)]);
    remember(&mut seen, a, 2);
    remember(&mut seen, b, 2);
    let w = wanted(&seen);
    assert_eq!((w[0], w[2], w[3]), (3, 1, 2));
    // The oldest sweep falls out.
    remember(&mut seen, Sweep::default(), 2);
    let w = wanted(&seen);
    assert_eq!((w[0], w[2], w[3]), (1, 0, 2));
    // No window (`VICTORY_SEND_KEEP_SECONDS=0`): nothing is wanted.
    let mut none = VecDeque::new();
    remember(&mut none, a, 0);
    assert_eq!(wanted(&none), [0; CLASSES]);
    assert_eq!(wanted(&VecDeque::new()), [0; CLASSES]);
}

#[test]
fn the_trim_line_keeps_what_the_window_used_and_scales_only_the_rest_by_free_ram() {
    assert_eq!(room(CAP, 8 * GIB), CAP);
    assert_eq!(room(CAP, 32 * GIB), CAP);
    assert_eq!(room(CAP, 2 * GIB), 192 * MIB);
    assert_eq!(room(CAP, 0), 0);
    let walk = [(32 * MIB, 2), (16 * MIB, 2), (8 * MIB, 2)];
    let seen: VecDeque<_> =
        [sweep(112 * MIB, 56 * MIB, &walk), sweep(560 * MIB, 0, &[(128 * MIB, 1)]), sweep(112 * MIB, 56 * MIB, &walk)]
            .into_iter()
            .collect();
    let mut wanted = [0; CLASSES];
    for (size, n) in walk {
        wanted[class(size)] = n;
    }
    wanted[class(128 * MIB)] = 1;
    // The window's busiest moment less what is in use at the sweep, and of
    // each class the most at once: the same whatever RAM is free.
    assert_eq!(trim_line(false, &seen, 2 * GIB, CAP), line(wanted, 504 * MIB, 192 * MIB));
    assert_eq!(trim_line(false, &seen, 0, CAP), line(wanted, 504 * MIB, 0));
    assert_eq!(trim_line(false, &seen, 16 * GIB, 128 * MIB), line(wanted, 504 * MIB, 128 * MIB));
    // Nothing seen: the hot floor alone. Critical commit: nothing.
    assert_eq!(trim_line(false, &VecDeque::new(), 16 * GIB, CAP), line([0; CLASSES], 0, 0));
    assert_eq!(trim_line(true, &seen, 16 * GIB, CAP), Line { wanted: [0; CLASSES], need: 0, floor: 0, room: 0 });
}

#[test]
fn a_trim_keeps_what_was_in_use_lately_whatever_ram_is_free() {
    let mut wanted = [0; CLASSES];
    wanted[class(64 * MIB)] = 1;
    wanted[class(32 * MIB)] = 1;
    wanted[class(8 * MIB)] = 1;
    // One of each wanted (104 MiB, past the floor), with no room: nothing
    // more.
    let sizes = [32 * MIB, 64 * MIB, 8 * MIB, 32 * MIB, 16 * MIB, 8 * MIB];
    assert_eq!(staying(&sizes, &line(wanted, 0, 0)), [true, true, true, false, false, false]);
    // What was wanted is under the floor: the smallest others fill it.
    let small = one_of_each(&[8 * MIB]);
    assert_eq!(staying(&[16 * MIB, 8 * MIB, 8 * MIB], &line(small, 0, 0)), [false, true, true]);
    // More wanted than there are: all stay.
    let mut many = [0; CLASSES];
    many[class(32 * MIB)] = 5;
    assert_eq!(staying(&[32 * MIB, 32 * MIB], &line(many, 0, 0)), [true, true]);
    // Of one class the biggest stays first (one made in steps is of the
    // class below it).
    assert_eq!(staying(&[128 * MIB, 192 * MIB], &line(one_of_each(&[128 * MIB]), 0, 0)), [false, true]);
    // Short of what the window needed at once: the smallest others until
    // the spares are at least that.
    let sizes = [64 * MIB, 32 * MIB, 16 * MIB, 8 * MIB];
    assert_eq!(staying(&sizes, &line(small, 40 * MIB, 0)), [false, true, true, true]);
    // Beyond that, the smallest others within the room the free RAM gives.
    assert_eq!(staying(&sizes, &line(small, 0, 40 * MIB)), [false, false, true, true]);
    assert_eq!(staying(&sizes, &line(small, 0, CAP)), [true; 4]);
}

#[test]
fn with_nothing_in_use_lately_a_trim_is_the_hot_floor_of_158d3177() {
    // The rule before: the biggest go while more than the floor is kept.
    fn before(mut spare: Vec<u64>, floor: u64) -> Vec<u64> {
        spare.sort_by_key(|&s| std::cmp::Reverse(s));
        while spare.iter().sum::<u64>() > floor && !spare.is_empty() {
            spare.remove(0);
        }
        spare
    }
    let nothing = trim_line(false, &VecDeque::new(), 16 * GIB, CAP);
    for spare in [vec![64 * MIB, 32 * MIB, 16 * MIB, 8 * MIB], vec![8 * MIB; 5], vec![16 * MIB, 8 * MIB], vec![32 * MIB], vec![]] {
        let mut now = trimmed(spare.clone(), &nothing);
        now.sort_by_key(|&s| std::cmp::Reverse(s));
        assert_eq!(now, before(spare, HOT_FLOOR));
    }
}

#[test]
fn critical_commit_lets_every_spare_go_and_free_ram_governs_only_the_rest() {
    let seen: VecDeque<_> = [sweep(32 * MIB, 0, &[(32 * MIB, 1)])].into_iter().collect();
    assert!(trimmed(vec![32 * MIB, 8 * MIB], &trim_line(true, &seen, 16 * GIB, CAP)).is_empty());
    // Not critical: the one in use lately stays whatever RAM is free; the
    // other only with room for it.
    assert_eq!(trimmed(vec![32 * MIB, 8 * MIB], &trim_line(false, &seen, 0, CAP)), [32 * MIB]);
    assert_eq!(trimmed(vec![32 * MIB, 8 * MIB], &trim_line(false, &seen, 16 * GIB, CAP)), [32 * MIB, 8 * MIB]);
}

/// A walk's frames: 30, 12 and 4 MB, the same every frame.
const STEADY: &[&[u64]] = &[&[30 * MIB, 12 * MIB, 4 * MIB]];

/// A walk's frames as they come: what each submission sends moves across
/// the sizes made from frame to frame (a 34 MB send takes 64 MiB, a 9 MB
/// one 16), and one frame in five sends 66 MB more (128 MiB).
const JITTER: &[&[u64]] = &[
    &[34 * MIB, 12 * MIB, 4 * MIB],
    &[30 * MIB, 18 * MIB, 4 * MIB],
    &[30 * MIB, 12 * MIB, 6 * MIB, 66 * MIB],
    &[28 * MIB, 14 * MIB, 9 * MIB],
    &[33 * MIB, 12 * MIB, 4 * MIB],
];

/// Seven seconds of a walk under pressure that never clears, as
/// `memory`, `give_back` and the sweep's `tick` and `trim` do it, with
/// `free` bytes of RAM free: 20 frames a second sending `frames` in turn,
/// each frame's memory given back once `in_air` frames have taken theirs;
/// the first frame of second 1 also sends `burst`. For each second: the
/// send memories made, and the MiB of spares after its sweep.
fn walk(sweeps: usize, in_air: usize, free: u64, frames: &[&[u64]], burst: &[u64]) -> (Vec<usize>, Vec<u64>) {
    let used = InUse::new();
    let mut seen = VecDeque::new();
    let mut spare: Vec<u64> = Vec::new();
    let mut air: VecDeque<Vec<(u64, u64)>> = VecDeque::new();
    let (mut made, mut kept) = (Vec::new(), Vec::new());
    for second in 0..7 {
        remember(&mut seen, used.roll(), sweeps);
        spare = trimmed(spare, &trim_line(false, &seen, free, CAP));
        kept.push(spare.iter().sum::<u64>() / MIB);
        let mut n = 0;
        for frame in 0..20 {
            let mut sends = frames[frame % frames.len()].to_vec();
            if second == 1 && frame == 0 {
                sends.extend_from_slice(burst);
            }
            let mut taken = Vec::new();
            for size in sends {
                let need = made_for(size);
                let memory = match fit(spare.iter().copied(), size) {
                    Some(i) => spare.swap_remove(i),
                    None => {
                        n += 1;
                        need
                    }
                };
                if memory <= BIG {
                    used.lend(memory, need);
                }
                taken.push((memory, need));
            }
            air.push_back(taken);
            while air.len() >= in_air {
                for (memory, need) in air.pop_front().unwrap_or_default() {
                    if memory > BIG {
                        continue;
                    }
                    used.back(memory, need);
                    spare.push(memory);
                    spare.sort_by_key(|&s| std::cmp::Reverse(s));
                    while spare.iter().sum::<u64>() > CAP {
                        spare.remove(0);
                    }
                }
            }
        }
        made.push(n);
    }
    (made, kept)
}

#[test]
fn under_pressure_that_never_clears_a_steady_frame_makes_nothing_again() {
    assert_eq!(walk(10, 1, 16 * GIB, STEADY, &[]), (vec![3, 0, 0, 0, 0, 0, 0], vec![0, 56, 56, 56, 56, 56, 56]));
    // Two frames in the air: twice as many, then nothing, with RAM free
    // or none.
    for free in [16 * GIB, 0] {
        assert_eq!(walk(10, 2, free, STEADY, &[]), (vec![6, 0, 0, 0, 0, 0, 0], vec![0, 56, 56, 56, 56, 56, 56]));
    }
    // `VICTORY_SEND_KEEP_SECONDS=0`, the hot floor alone (158d3177): the
    // 32 and 16 MiB ones are made again every second.
    assert_eq!(walk(0, 1, 16 * GIB, STEADY, &[]).0, [3, 2, 2, 2, 2, 2, 2]);
    assert_eq!(walk(0, 2, 16 * GIB, STEADY, &[]).0, [6, 2, 2, 2, 2, 2, 2]);
}

/// The bench's case: 0.1-0.8 GB of RAM free in play, sends that move
/// across sizes, three frames in the air. A line of bytes scaled by the
/// free RAM made buffers again every second (524 in 300 s); what the
/// window used, kept whatever RAM is free, makes nothing after the first
/// second.
#[test]
fn with_no_ram_free_a_walk_whose_sends_move_makes_nothing_after_its_first_second() {
    for free in [0, 512 * MIB, 16 * GIB] {
        assert_eq!(walk(10, 3, free, JITTER, &[]), (vec![13, 0, 0, 0, 0, 0, 0], vec![0, 352, 352, 352, 352, 352, 352]));
    }
    // The hot floor alone: 4 made again every second.
    assert_eq!(walk(0, 3, 0, JITTER, &[]).0, [13, 4, 4, 4, 4, 4, 4]);
}

#[test]
fn a_bursts_buffers_go_with_the_window_or_at_once_past_256_mib() {
    // 300 and 100 MB more in one frame: the 300 MB one at its own size,
    // let go as soon as its submission has run; the 128 MiB one stays
    // while its class was in use in the window (3 sweeps here), then goes
    // with no RAM free, and stays with room for it.
    let burst = [300 * MIB, 100 * MIB];
    assert_eq!(walk(3, 2, 0, STEADY, &burst), (vec![6, 2, 0, 0, 0, 0, 0], vec![0, 56, 184, 184, 184, 56, 56]));
    assert_eq!(walk(3, 2, 16 * GIB, STEADY, &burst), (vec![6, 2, 0, 0, 0, 0, 0], vec![0, 56, 184, 184, 184, 184, 184]));
    // A world load's 2112 MiB: made once, never kept.
    assert_eq!(walk(3, 2, 0, STEADY, &[2112 * MIB]), (vec![6, 1, 0, 0, 0, 0, 0], vec![0, 56, 56, 56, 56, 56, 56]));
}

#[test]
fn what_a_scene_left_behind_goes_once_the_window_has_passed() {
    let used = InUse::new();
    let mut seen = VecDeque::new();
    used.lend(64 * MIB, 64 * MIB);
    used.lend(8 * MIB, 8 * MIB);
    used.back(64 * MIB, 64 * MIB);
    used.back(8 * MIB, 8 * MIB);
    let mut spare = vec![64 * MIB, 8 * MIB];
    let mut left = Vec::new();
    for _sweep in 0..4 {
        remember(&mut seen, used.roll(), 2);
        spare = trimmed(spare, &trim_line(false, &seen, 0, CAP));
        left.push(spare.len());
        // Only small sends from here.
        used.lend(8 * MIB, 8 * MIB);
        used.back(8 * MIB, 8 * MIB);
    }
    assert_eq!(left, [2, 2, 1, 1]);
}

type RefPlan = (Vec<(Vec<(usize, u64, usize)>, (u64, u32))>, Vec<(usize, usize, usize, u64)>, PlanSummary);

fn reference_plan_dirty_ranges(dirty: &[Vec<(usize, usize)>]) -> RefPlan {
    let mut at = 0u64;
    let mut copies = Vec::with_capacity(dirty.len());
    let mut chunk_plans = Vec::new();
    let mut total_run_bytes = 0u64;
    let mut total_pair_words = 0u64;
    for (dirty_idx, ranges) in dirty.iter().enumerate() {
        let mut runs = Vec::new();
        let mut words = 0usize;
        let mut chunk_start = 0usize;
        let mut chunk_words = 0usize;
        let mut chunk_rel_words = 0usize;
        for (idx, &(a, b)) in ranges.iter().enumerate() {
            let len = b - a;
            if short(a, len) {
                let w = len / 4;
                words += w;
                chunk_words += w;
            } else {
                runs.push((a, at, len));
                at += (len as u64).next_multiple_of(16);
                total_run_bytes += len as u64;
            }
            if idx + 1 - chunk_start == RUNS_AT_A_TIME || idx + 1 == ranges.len() {
                if chunk_words > 0 {
                    chunk_plans.push((dirty_idx, chunk_start, idx + 1, (chunk_rel_words * 8) as u64));
                    chunk_rel_words += chunk_words;
                    chunk_words = 0;
                }
                chunk_start = idx + 1;
            }
        }
        total_pair_words += words as u64;
        copies.push((runs, (at, words as u32)));
        at += (words as u64 * 8).next_multiple_of(16);
    }
    (copies, chunk_plans, PlanSummary { used: at, total_run_bytes, total_pair_words })
}

#[test]
fn plan_dirty_ranges_matches_reference_across_shapes() {
    let mut plan = PlanBuffers::default();
    let mut chunk_plans = Vec::new();

    let assert_matches = |plan: &mut PlanBuffers, chunk_plans: &mut Vec<(usize, usize, usize, u64)>, dirty: &[Vec<(usize, usize)>]| {
        let summary = plan_dirty_ranges(dirty.iter().map(Vec::as_slice), plan, chunk_plans);
        let (ref_copies, ref_chunks, ref_summary) = reference_plan_dirty_ranges(dirty);
        assert_eq!(summary, ref_summary);
        assert_eq!(chunk_plans.as_slice(), ref_chunks.as_slice());
        assert_eq!(plan.copies.len(), ref_copies.len());
        for (copy, (ref_runs, ref_pairs)) in plan.copies.iter().zip(&ref_copies) {
            assert_eq!(plan.copy_runs(copy), ref_runs.as_slice());
            assert_eq!(copy.pairs, *ref_pairs);
        }
    };

    // Empty
    assert_matches(&mut plan, &mut chunk_plans, &[]);

    // Short-only, long-only, unaligned-short, empty copy, and mixed copies
    let mixed = vec![
        vec![],
        vec![(0, 4), (16, 272), (512, 524)],
        vec![(0, 512), (1024, 2048)],
        vec![(1, 5), (8, 11), (12, 268), (272, 276)],
        vec![(0, 64), (4096, 8192), (8192, 8208), (16384, 32768)],
    ];
    assert_matches(&mut plan, &mut chunk_plans, &mixed);

    // Chunk boundary stress around RUNS_AT_A_TIME
    let many_short: Vec<(usize, usize)> = (0..(RUNS_AT_A_TIME * 2 + 17))
        .map(|i| {
            let off = i * 16;
            if i % 13 == 0 { (off, off + 320) } else { (off, off + 8) }
        })
        .collect();
    let exact_chunk: Vec<(usize, usize)> = (0..RUNS_AT_A_TIME).map(|i| (i * 8, i * 8 + 4)).collect();
    let minus_one: Vec<(usize, usize)> = (0..(RUNS_AT_A_TIME - 1)).map(|i| (i * 8, i * 8 + 4)).collect();
    assert_matches(&mut plan, &mut chunk_plans, &[minus_one, exact_chunk, many_short]);

    // PlanBuffers recycling preserves capacity for normal sizes and caps spikes.
    {
        let mut p = PlanBuffers::take();
        let _ = plan_dirty_ranges(mixed.iter().map(Vec::as_slice), &mut p, &mut chunk_plans);
        assert!(p.copies.capacity() >= mixed.len());
    }
    {
        let p = PlanBuffers::take();
        assert!(p.copies.is_empty() && p.runs.is_empty());
        assert!(p.copies.capacity() >= mixed.len());
        assert!(p.runs.capacity() > 0);
    }
    {
        let mut p = PlanBuffers::take();
        p.runs.reserve(MAX_SPARE_RUNS + 128);
        p.copies.reserve(MAX_SPARE_COPIES + 128);
    }
    // Oversized buffer must not be pinned in SPARE_PLANS.
    {
        let spare = SPARE_PLANS.lock().unwrap_or_else(|e| e.into_inner());
        for (c, r) in spare.iter() {
            assert!(c.capacity() <= MAX_SPARE_COPIES);
            assert!(r.capacity() <= MAX_SPARE_RUNS);
        }
    }
}

#[test]
fn pack_copy_tasks_into_reuses_buffers_and_matches_reference() {
    let mut pieces = Vec::new();
    let mut tasks = Vec::new();
    let moves_a = vec![
        (0x1000, 0x2000, 4096),
        (0x10_0000, 0x20_0000, COPY_TASK_BYTES * 2 + 5000),
        (0x90_0000, 0xa0_0000, 1024),
    ];
    pack_copy_tasks_into(&moves_a, &mut pieces, &mut tasks);
    let (ref_p, ref_t) = pack_copy_tasks(&moves_a);
    assert_eq!(pieces, ref_p);
    assert_eq!(tasks, ref_t);
    let cap_p = pieces.capacity();
    let cap_t = tasks.capacity();

    let moves_b = vec![(0x4000, 0x8000, 2048), (0x12000, 0x16000, 4096)];
    pack_copy_tasks_into(&moves_b, &mut pieces, &mut tasks);
    let (ref_p, ref_t) = pack_copy_tasks(&moves_b);
    assert_eq!(pieces, ref_p);
    assert_eq!(tasks, ref_t);
    assert_eq!(pieces.capacity(), cap_p);
    assert_eq!(tasks.capacity(), cap_t);
}

#[test]
#[ignore = "synthetic release microbenchmark"]
fn bench_send_plan_before_vs_after() {
    use std::hint::black_box;
    use std::time::Instant;

    // Synthetic workload: 30 submissions/frame x 100 frames = 3000 submissions.
    // 150 dirty copies/submission with a mix of short word-aligned updates and long runs.
    const SUBS_PER_FRAME: usize = 30;
    const FRAMES: usize = 100;
    const TOTAL_SUBS: usize = SUBS_PER_FRAME * FRAMES;

    let dirty: Vec<(usize, Vec<(usize, usize)>)> = (0..150)
        .map(|c| {
            let base = 0x1000_0000 + c * 0x10_0000;
            let ranges = match c % 5 {
                0 => vec![(0, 64), (128, 192), (512, 2048), (4096, 4160)],
                1 => vec![(0, 4096), (8192, 16384)],
                2 => vec![(0, 16), (32, 48), (64, 80), (96, 112), (256, 272), (512, 528)],
                3 => vec![(1024, 5120), (16384, 32768), (65536, 196608)],
                _ => vec![(0, 128), (256, 768)],
            };
            (base, ranges)
        })
        .collect();
    let mem_base = 0x4000_0000usize;

    // BEFORE: fresh per-copy `runs` Vec + fresh `copies`/`chunk_plans`/`moves`/`work`/`copy_pieces`/`copy_tasks`.
    let mut before_sum = 0u64;
    let t0 = Instant::now();
    for _ in 0..TOTAL_SUBS {
        let mut at = 0u64;
        let mut copies: Vec<(Vec<(usize, u64, usize)>, (u64, u32))> = Vec::with_capacity(dirty.len());
        let mut chunk_plans: Vec<(usize, usize, usize, u64)> = Vec::new();
        let mut total_moves = 0usize;
        for (dirty_idx, (_, ranges)) in dirty.iter().enumerate() {
            let mut runs = Vec::new();
            let mut words = 0usize;
            let mut chunk_start = 0usize;
            let mut chunk_words = 0usize;
            let mut chunk_rel_words = 0usize;
            for (idx, &(a, b)) in ranges.iter().enumerate() {
                let len = b - a;
                if short(a, len) {
                    let w = len / 4;
                    words += w;
                    chunk_words += w;
                } else {
                    runs.push((a, at, len));
                    at += (len as u64).next_multiple_of(16);
                }
                if idx + 1 - chunk_start == RUNS_AT_A_TIME || idx + 1 == ranges.len() {
                    if chunk_words > 0 {
                        chunk_plans.push((dirty_idx, chunk_start, idx + 1, (chunk_rel_words * 8) as u64));
                        chunk_rel_words += chunk_words;
                        chunk_words = 0;
                    }
                    chunk_start = idx + 1;
                }
            }
            total_moves += runs.len();
            copies.push((runs, (at, words as u32)));
            at += (words as u64 * 8).next_multiple_of(16);
        }
        let mut moves = Vec::with_capacity(total_moves);
        for ((from, _), (runs, _)) in dirty.iter().zip(&copies) {
            if !runs.is_empty() {
                moves.extend(runs.iter().map(|&(a, to, n)| (from + a, mem_base + to as usize, n)));
            }
        }
        let work: Vec<(usize, &[(usize, usize)], usize)> = chunk_plans
            .into_iter()
            .map(|(dirty_idx, start, end, rel_bytes)| {
                let (from, ranges) = &dirty[dirty_idx];
                let to = mem_base + copies[dirty_idx].1.0 as usize + rel_bytes as usize;
                (*from, &ranges[start..end], to)
            })
            .collect();
        let (copy_pieces, copy_tasks) = pack_copy_tasks(&moves);
        let acc = at
            ^ (moves.len() as u64)
            ^ (work.len() as u64)
            ^ (copy_pieces.len() as u64)
            ^ (copy_tasks.len() as u64);
        before_sum = before_sum.wrapping_add(black_box(acc));
    }
    let before_ns = t0.elapsed().as_nanos() as f64;

    // AFTER: flattened `PlanBuffers` + `TakeScratch` reuse, no intermediate `work` Vec.
    let mut after_sum = 0u64;
    let t1 = Instant::now();
    for _ in 0..TOTAL_SUBS {
        let mut scratch = TakeScratchGuard::take();
        let mut plan = PlanBuffers::take();
        let summary = plan_dirty_ranges(dirty.iter().map(|(_, r)| r.as_slice()), &mut plan, &mut scratch.0.chunk_plans);
        scratch.0.moves.reserve(plan.runs.len());
        for ((from, _), copy) in dirty.iter().zip(&plan.copies) {
            let copy_runs = plan.copy_runs(copy);
            if !copy_runs.is_empty() {
                scratch.0.moves.extend(copy_runs.iter().map(|&(a, to, n)| (from + a, mem_base + to as usize, n)));
            }
        }
        pack_copy_tasks_into(&scratch.0.moves, &mut scratch.0.copy_pieces, &mut scratch.0.copy_tasks);
        let acc = summary.used
            ^ (scratch.0.moves.len() as u64)
            ^ (scratch.0.chunk_plans.len() as u64)
            ^ (scratch.0.copy_pieces.len() as u64)
            ^ (scratch.0.copy_tasks.len() as u64);
        after_sum = after_sum.wrapping_add(black_box(acc));
    }
    let after_ns = t1.elapsed().as_nanos() as f64;

    assert_eq!(before_sum, after_sum);
    let before_sub_us = before_ns / TOTAL_SUBS as f64 / 1000.0;
    let after_sub_us = after_ns / TOTAL_SUBS as f64 / 1000.0;
    println!(
        "send::take planning (150 dirty copies, 30 subs/frame): \
         before={before_sub_us:.2} us/sub ({:.1} us/frame), after={after_sub_us:.2} us/sub ({:.1} us/frame), \
         speedup={:.2}x",
        before_sub_us * SUBS_PER_FRAME as f64,
        after_sub_us * SUBS_PER_FRAME as f64,
        before_ns / after_ns,
    );
}

/// A compiler that drops the embedded root signature must not silently
/// turn submission-owned short uploads into missing writes.
#[test]
#[ignore = "requires a D3D12 adapter and a working helper-shader compiler"]
fn scatter_updates_selected_words_and_keeps_the_rest() {
    let host = host().expect("a real D3D12 host is required");
    let pass = pass(host).expect("the submission-owned scatter shader must be available");
    let initial: [u32; 64] = std::array::from_fn(|i| 0x1234_0000 | i as u32);
    let updates = [(3usize, 0xdead_beefu32), (29, 0x0123_4567), (61, 0x89ab_cdef)];
    let mut expected = initial;
    for &(index, value) in &updates {
        expected[index] = value;
    }
    let (upload, data) = host.upload_buffer(296).expect("upload buffer");
    let output = host.uav_buffer(256).expect("scatter destination");
    let readback = host.read_back_buffer(256).expect("readback buffer");
    let commands = host.new_list().expect("command list");
    // SAFETY: all mappings and copies stay inside their owned buffers.
    // Every resource remains alive until the synchronous submission ends.
    let actual = unsafe {
        data.cast::<u32>().copy_from_nonoverlapping(initial.as_ptr(), initial.len());
        data.add(256).write_bytes(0, 40);
        for (i, &(index, value)) in updates.iter().enumerate() {
            let pair = data.add(272 + i * 8).cast::<u32>();
            pair.write((index * 4) as u32);
            pair.add(1).write(value);
        }
        commands.list.ResourceBarrier(&[transition(
            &output, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
        )]);
        commands.list.CopyBufferRegion(&output, 0, &upload, 0, 256);
        commands.list.ResourceBarrier(&[transition(
            &output, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )]);
        commands.list.SetComputeRootSignature(&pass.root);
        commands.list.SetPipelineState(&pass.pso);
        let constants = [16u32, updates.len() as u32];
        commands.list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
        commands.list.SetComputeRootShaderResourceView(1, upload.GetGPUVirtualAddress() + 256);
        commands.list.SetComputeRootUnorderedAccessView(2, output.GetGPUVirtualAddress());
        commands.list.Dispatch(1, 1, 1);
        commands.list.ResourceBarrier(&[transition(
            &output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
        commands.list.CopyBufferRegion(&readback, 0, &output, 0, 256);
        commands.list.Close().expect("close scatter list");
        host.execute_sync_internal(&commands);
        let mut mapped = std::ptr::null_mut();
        readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 256 }), Some(&mut mapped))
            .expect("map completed readback");
        let words = *mapped.cast::<[u32; 64]>();
        readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
        host.device.GetDeviceRemovedReason().expect("device remains healthy");
        words
    };
    assert_eq!(actual, expected, "changed words and untouched neighbors");
}
