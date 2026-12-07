use super::*;

#[test]
fn a_late_draw_cannot_reopen_the_next_frames_pipeline_wait_budget() {
    for budget in [Duration::from_millis(500), Duration::from_secs(10)] {
        for shared in [true, false] {
            let mut spent = (u64::MAX, Duration::ZERO);
            assert_eq!(reserve_wait(&mut spent, 11, budget, None, shared), budget);
            if !shared {
                // The first draw completed its wait. Shared waits charge on entry.
                spent.1 += budget;
            }
            assert_eq!(reserve_wait(&mut spent, 10, budget, None, shared), Duration::ZERO);
            assert_eq!(spent, (11, budget));
            assert_eq!(reserve_wait(&mut spent, 11, budget, None, shared), Duration::ZERO);
            // Only a newer frame opens a fresh budget; its held-frame limit still applies.
            let room = Duration::from_millis(2);
            assert_eq!(reserve_wait(&mut spent, 12, budget, Some(room), shared), room);
        }
    }
}

/// The slow limit is lifted once a warm library serves the run, unless
/// forced on (`VICTORY_PIPELINE_SLOW=1`).
#[test]
fn the_slow_limit_is_lifted_with_a_warm_library() {
    assert_eq!(slow_limit_for(None, false, 3), 3, "cold: a quarter of the workers");
    assert_eq!(slow_limit_for(None, true, 3), usize::MAX, "warm: no limit");
    assert_eq!(slow_limit_for(Some(true), true, 3), 3, "VICTORY_PIPELINE_SLOW=1: as before");
    assert_eq!(slow_limit_for(Some(false), false, 3), usize::MAX, "VICTORY_PIPELINE_SLOW=0: none");
    let new = || Arc::new(Pending::new(Vec::new(), None));
    let (a, b) = (new(), new());
    let mut queue = Queue::new();
    assert_eq!(queue.push_as(&a, EARLY, true), Some(true));
    assert_eq!(queue.push_as(&b, EARLY, true), Some(true));
    assert!(Arc::ptr_eq(&queue.pop(false, usize::MAX).unwrap(), &a));
    assert!(Arc::ptr_eq(&queue.pop(false, usize::MAX).unwrap(), &b));
}

/// A draw waiting for a pipeline raises the worker making it to normal
/// priority, and the end of the wait lowers it again.
#[test]
fn a_waiting_draw_raises_the_worker_making_its_pipeline() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetCurrentThreadId, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY_LOWEST,
        THREAD_PRIORITY_NORMAL,
    };
    if !boosting() {
        return;
    }
    let p = Arc::new(Pending::new(Vec::new(), None));
    let (to_test, from_worker) = std::sync::mpsc::channel::<i32>();
    let (to_worker, from_test) = std::sync::mpsc::channel::<()>();
    let worker = std::thread::spawn(move || {
        // SAFETY: plain calls on this thread.
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
            to_test.send(GetCurrentThreadId() as i32).unwrap();
            for () in from_test {
                to_test.send(GetThreadPriority(GetCurrentThread())).unwrap();
            }
        }
    });
    let id = from_worker.recv().unwrap() as u32;
    let ask = || {
        to_worker.send(()).unwrap();
        from_worker.recv().unwrap()
    };
    boost(&p, true);
    assert_eq!(ask(), THREAD_PRIORITY_LOWEST);
    p.maker.store(u64::from(id), Ordering::SeqCst);
    boost(&p, true);
    assert_eq!(ask(), THREAD_PRIORITY_NORMAL, "raised while a draw waits");
    boost(&p, false);
    assert_eq!(ask(), base_priority(false), "its own again after the wait");
    drop(to_worker);
    worker.join().unwrap();
}

/// The title's description of an early-list pipeline made ready before it
/// gets the same pending pipeline; one not on the list gets its own.
#[test]
fn a_pipeline_made_ready_is_the_one_the_title_gets() {
    // Other tests can record the key of an empty pipeline as used.
    let pending = || {
        let mut p = Pending::new(Vec::new(), None);
        p.key = "adopt-prefetched-pipeline-test".to_owned();
        p
    };
    let first = adopt(pending());
    let again = adopt(pending());
    assert!(!Arc::ptr_eq(&first, &again), "not on the early list: each its own");
    super::super::library::note_used(&first.key);
    let ready = adopt(pending());
    let title = adopt(pending());
    assert!(Arc::ptr_eq(&ready, &title), "on the early list: one for its key");
}

#[test]
fn save_timer_is_off_unless_asked() {
    assert_eq!(save_timer_from(None), None);
    assert_eq!(save_timer_from(Some("0")), None);
    assert_eq!(save_timer_from(Some("x")), None);
    assert_eq!(save_timer_from(Some("20")), Some(Duration::from_secs(20)));
    assert_eq!(save_timer_from(Some("1")), Some(Duration::from_secs(5)));
}

#[test]
fn compute_budget_ignores_older_frames() {
    let mut spent = (u64::MAX, Duration::ZERO);
    assert_eq!(time_for_frame(&mut spent, 41).copied(), Some(Duration::ZERO));
    let exhausted = Duration::from_secs(3);
    *time_for_frame(&mut spent, 42).unwrap() = exhausted;
    assert!(time_for_frame(&mut spent, 41).is_none());
    assert_eq!(time_for_frame(&mut spent, 42).copied(), Some(exhausted));
    assert_eq!(time_for_frame(&mut spent, 43).copied(), Some(Duration::ZERO));
}

#[test]
fn worker_count_follows_the_processors_and_the_switch() {
    assert_eq!(worker_count(None, 1), 2);
    assert_eq!(worker_count(None, 24), 18);
    assert_eq!(worker_count(None, 32), 24);
    assert_eq!(worker_count(None, 64), 24);
    assert_eq!(worker_count(Some(0), 24), 1);
    assert_eq!(worker_count(Some(20), 24), 20);
    assert_eq!(worker_count_for(None, 8, true), 6);
    assert_eq!(worker_count_for(None, 16, true), 8);
    assert_eq!(worker_count_for(None, 24, true), 8);
    assert_eq!(worker_count_for(Some(12), 8, true), 12);
}

/// A compile the memory guard put off is not recorded as refused: the
/// pipeline is made again once the pause is over and the memory is back.
#[test]
fn a_compile_put_off_for_memory_is_tried_again_not_recorded() {
    let slot: OnceLock<Option<u32>> = OnceLock::new();
    // Put off for memory: nothing recorded, so a later build still can be.
    assert!(!settle(&slot, None, true));
    assert!(slot.get().is_none());
    // The memory is back: made, and recorded once.
    assert!(settle(&slot, Some(7), false));
    assert_eq!(slot.get(), Some(&Some(7)));
    assert!(!settle(&slot, Some(8), false), "recorded once");
    // A build that gave something is recorded even if a compile of
    // another pipeline was put off on the thread meanwhile.
    let other: OnceLock<Option<u32>> = OnceLock::new();
    assert!(settle(&other, Some(1), true));
    // The host's own refusal is recorded for the run, as before.
    let own: OnceLock<Option<u32>> = OnceLock::new();
    assert!(settle(&own, None, false));
    assert_eq!(own.get(), Some(&None));
}

#[test]
fn a_deferred_compile_exits_the_wait_without_a_timeout() {
    let p = Pending::new(Vec::new(), None);
    assert!(wait_for_pipeline(&p, Instant::now(), Duration::ZERO));
    std::thread::scope(|threads| {
        let (starting, started) = std::sync::mpsc::channel();
        let (result, finished) = std::sync::mpsc::channel();
        let pipeline = &p;
        threads.spawn(move || {
            starting.send(()).unwrap();
            let timed_out = wait_for_pipeline(pipeline, Instant::now(), Duration::from_secs(5));
            result.send(timed_out).unwrap();
        });
        started.recv().unwrap();
        let (lock, done) = &DONE;
        let _held = lock.lock().unwrap_or_else(|error| error.into_inner());
        p.retry_at.store(u64::MAX, Ordering::Relaxed);
        done.notify_all();
        drop(_held);
        assert!(!finished.recv_timeout(Duration::from_secs(2)).expect("waiter left on deferral"));
        assert!(p.made.get().is_none());
    });
}

/// The same through [`Pending::make_with`]: the first build is put off for
/// memory and leaves the pipeline unmade and unqueued, paused; after the
/// pause the next build is made and recorded.
#[test]
fn a_pipeline_whose_compile_was_put_off_for_memory_is_made_later() {
    let p = Arc::new(Pending::new(Vec::new(), None));
    p.queue_state.store(MAKING, Ordering::Relaxed);
    p.make_with(|_| {
        // What the gate does on this thread when it will not start a compile.
        let low = Some(crate::memguard::Figures { physical: 1 << 35, free_physical: 1 << 36, free_commit: 1 << 30 });
        crate::memguard::refuse_compile("a test", crate::memguard::Verdict::Commit, low);
        None
    });
    assert!(p.made.get().is_none(), "not recorded as refused");
    assert_eq!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED, "the next ask queues it again");
    assert!(p.retry_waits(), "but not at once");
    assert!(!crate::memguard::deferred(), "the thread's flag is taken");
    // Not queued during the pause, and a draw does not wait for it.
    start(&p, REQUESTED);
    assert_eq!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
    let began = Instant::now();
    assert!(ready(&p).is_none());
    assert!(began.elapsed() < Duration::from_millis(400), "no budget spent waiting for a paused pipeline");
    // The pause is over and the memory is back: the build runs again.
    p.retry_at.store(0, Ordering::Relaxed);
    assert!(!p.retry_waits());
    let mut ran = false;
    p.make_with(|_| {
        ran = true;
        None
    });
    assert!(ran);
    assert!(matches!(p.made.get(), Some(None)), "now recorded (here: the host had no pipeline for no shaders)");
}

#[test]
fn actual_driver_allocation_error_leaves_the_pipeline_retryable() {
    use windows::core::Error;
    use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY};
    // The driver retry rate is shared between workers. Isolate this test.
    const CHILD: &str = "VICTORY_TEST_DRIVER_PSO_OOM";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "pipeline::make::tests::actual_driver_allocation_error_leaves_the_pipeline_retryable", "--nocapture"])
            .env(CHILD, "1").output().unwrap();
        assert!(result.status.success(), "{}{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
        return;
    }
    if crate::host::host().is_none() {
        return; // No D3D12 device on this test host.
    }
    let oom = Error::from_hresult(E_OUTOFMEMORY);
    assert!(!super::super::refused::failed("compute", &[], &oom, &[], None),
            "a caller without a pending retry must see the failure");
    let p = Pending::new(Vec::new(), None);
    p.make_with(|driver_oom| {
        super::super::refused::failed("compute", &[], &Error::from_hresult(E_OUTOFMEMORY), &[], Some(driver_oom));
        None
    });
    assert!(p.made.get().is_none(), "driver OOM permanently poisoned this pipeline");
    assert!(p.retry_waits());
    p.make_with(|_| panic!("immediate worker/draw duplicate reached compilation"));
    assert!(p.made.get().is_none());
    let deadline = Instant::now() + Duration::from_secs(2);
    while p.retry_waits() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut retried = false;
    p.make_with(|_| { retried = true; None });
    assert!(retried, "a later demand should be allowed to enter the compiler");
    let bad = Pending::new(Vec::new(), None);
    bad.make_with(|driver_oom| {
        super::super::refused::failed("mesh", &[], &Error::from_hresult(E_INVALIDARG), &[], Some(driver_oom));
        None
    });
    assert!(matches!(bad.made.get(), Some(None)));
}

#[test]
fn driver_retry_slot_is_shared_across_contending_workers() {
    let next = AtomicU64::new(0);
    let until = super::DRIVER_RETRY_INTERVAL_MS;
    let granted = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..16 {
            scope.spawn(|| { if super::reserve_driver_retry(&next, 1000) { granted.fetch_add(1, Ordering::Relaxed); } });
        }
    });
    assert_eq!(granted.load(Ordering::Relaxed), 1);
    assert!(!super::reserve_driver_retry(&next, 1000 + until - 1));
    assert!(super::reserve_driver_retry(&next, 1000 + until));
}

#[test]
fn an_already_admitted_builder_rechecks_after_the_first_builder_defers() {
    let p = Pending::new(Vec::new(), None);
    let first_holds_build_lock = std::sync::Barrier::new(2);
    let second_saw_no_cooldown = std::sync::Barrier::new(2);
    std::thread::scope(|threads| {
        let first = threads.spawn(|| p.make_with(|_| {
            first_holds_build_lock.wait();
            second_saw_no_cooldown.wait();
            crate::memguard::refuse_compile("test", crate::memguard::Verdict::Commit, None);
            None
        }));
        first_holds_build_lock.wait();
        assert!(!p.retry_waits());
        second_saw_no_cooldown.wait();
        let mut ran = false;
        p.make_with(|_| { ran = true; None });
        first.join().unwrap();
        assert!(!ran, "the second caller repeated the deferred build");
        assert!(p.made.get().is_none());
    });
}

#[test]
fn a_queued_worker_honours_a_deferral_by_the_asking_thread() {
    let p = Arc::new(Pending::new(Vec::new(), None));
    let mut queue = Queue::new();
    assert_eq!(queue.push_as(&p, REQUESTED, false), Some(true));
    // A compute dispatch queued the job, then tried it on the asking thread.
    p.make_with(|_| {
        crate::memguard::refuse_compile("test", crate::memguard::Verdict::Commit, None);
        None
    });
    assert!(p.retry_waits());
    // Keep that pause in force independent of the test runner's scheduling.
    p.retry_at.store(u64::MAX, Ordering::Relaxed);
    let worker = queue.pop(false, 1).expect("the original queue entry");
    let mut attempts = 0;
    worker.make_with(|_| { attempts += 1; None });
    assert_eq!(attempts, 0, "a second builder ran during the cooldown");
    assert!(p.made.get().is_none(), "the result must stay retryable");

    // The stale worker claim must also be released, or future requests skip it.
    p.retry_at.store(0, Ordering::Relaxed);
    assert_eq!(queue.push_as(&p, REQUESTED, false), Some(true));
    queue.pop(false, 1).unwrap().make_with(|_| { attempts += 1; None });
    assert_eq!(attempts, 1);
    assert!(matches!(p.made.get(), Some(None)));
}

#[test]
fn a_waiter_wakes_when_the_driver_defers_a_live_pipeline() {
    let p = Pending::new(Vec::new(), None);
    p.queue_state.store(MAKING, Ordering::Relaxed);
    std::thread::scope(|threads| {
        let (starting, started) = std::sync::mpsc::channel();
        let pending = &p;
        let waiter = threads.spawn(move || {
            starting.send(()).unwrap();
            super::wait_for_pipeline(pending, Instant::now(), Duration::from_secs(2))
        });
        started.recv().unwrap();
        p.make_with(|driver_oom| {
            *driver_oom = true;
            None
        });
        assert!(!waiter.join().unwrap(), "driver deferral should finish the wait before timeout");
    });
}

#[test]
fn an_expired_global_driver_retry_with_no_worker_is_not_waited_for() {
    // Isolate the process-wide retry limiter from other pipeline tests.
    const CHILD: &str = "VICTORY_TEST_IDLE_DRIVER_RETRY";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "pipeline::make::tests::an_expired_global_driver_retry_with_no_worker_is_not_waited_for"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stdout));
        return;
    }
    let p = Pending::new(Vec::new(), None);
    p.driver_oom.store(true, Ordering::Relaxed);
    p.retry_at.store(1, Ordering::Relaxed);
    while crate::host::now_ms() <= 1 {
        std::thread::yield_now();
    }
    p.queue_state.store(MAKING, Ordering::Relaxed);
    super::NEXT_DRIVER_RETRY.store(u64::MAX, Ordering::Relaxed);
    p.make_with(|_| panic!("a worker entered during another key's retry slot"));
    assert!(p.made.get().is_none());
    assert_eq!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
    // The caller resumes after the slot expired. No new request has queued a job.
    super::NEXT_DRIVER_RETRY.store(0, Ordering::Relaxed);
    assert!(!p.retry_waits());
    assert!(!super::wait_for_pipeline(&p, Instant::now(), Duration::ZERO),
            "an idle deferred key has no worker to wait for");
}


/// A panic after a compile was put off on the thread is a failure of its
/// own, recorded, not a pause.
#[test]
fn a_panicking_build_is_recorded_even_after_a_put_off_compile() {
    let p = Arc::new(Pending::new(Vec::new(), None));
    p.make_with(|_| {
        crate::memguard::refuse_compile("a test", crate::memguard::Verdict::Commit, None);
        panic!("synthetic build panic after a compile was put off")
    });
    assert!(matches!(p.made.get(), Some(None)));
    assert!(!p.retry_waits());
}

/// A first use queues the pipeline and, within the budget, gets the
/// worker's answer (here: no host pipeline for no shaders).
#[test]
fn first_use_is_made_by_a_worker() {
    let p = Arc::new(Pending::new(Vec::new(), None));
    assert!(ready(&p).is_none());
    assert_ne!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
    let started = Instant::now();
    while p.made.get().is_none() && started.elapsed() < Duration::from_secs(10) {
        std::thread::yield_now();
    }
    assert!(matches!(p.made.get(), Some(None)));
}

/// A panic inside a build must not take the worker thread with it, nor
/// leave the queue entry open for ever.
#[test]
fn a_panicking_pipeline_is_refused_and_the_worker_continues() {
    let bad = Arc::new(Pending::new(Vec::new(), None));
    let good = Arc::new(Pending::new(Vec::new(), None));
    let failed = bad.clone();
    let next = good.clone();
    let worker = std::thread::spawn(move || {
        failed.make_with(|_| panic!("synthetic pipeline build panic"));
        next.make_with(|_| None);
    });

    worker.join().expect("the pipeline worker should survive");
    assert!(matches!(bad.made.get(), Some(None)));
    assert!(matches!(good.made.get(), Some(None)));

    bad.make_with(|_| panic!("the refused pipeline should stay complete"));
    assert!(matches!(bad.made.get(), Some(None)));
}

/// A pipeline left out on purpose (a ray-tracing resolve without the structure builder)
/// is never queued, so never made: it is counted as left out, and named so, not as
/// "being made" (some 630 indirect dispatches a frame were, in every gameplay frame).
#[test]
fn pipelines_left_out_are_counted_and_never_queued() {
    let mut p = Pending::new(Vec::new(), None);
    p.left_out = Some("shades ray-tracing hits without BVH, left out");
    let p = Arc::new(p);
    let before = LEFT_OUT.load(Ordering::Relaxed);
    assert!(ready(&p).is_none());
    assert!(ready(&p).is_none());
    assert!(!now(&p));
    assert_eq!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
    assert!(p.made.get().is_none());
    assert!(LEFT_OUT.load(Ordering::Relaxed) >= before + 2);
    #[cfg(feature = "diagnostics")]
    assert_eq!(
        missing(&p).as_deref(),
        Some("left out on purpose: shades ray-tracing hits without BVH, left out")
    );
}

/// The heads' blend-shape map is a first-scene producer: started when the
/// title creates its pipeline, first in the workers' queue, and its dispatch
/// waits with the passes over the screen's budget, not the ordinary one.
#[test]
fn the_most_dropped_is_taken_first() {
    let one = |(key, draws): (&str, u64)| {
        let mut p = Pending::new(Vec::new(), None);
        p.key = key.to_owned();
        p.dropped_draws.store(draws, Ordering::Relaxed);
        Arc::new(p)
    };
    let mut list: VecDeque<_> =
        [("a", 3), ("b", 0), ("c", 4013), ("d", 3), ("e", 40)].map(one).into();
    let taken: Vec<String> =
        std::iter::from_fn(|| most_dropped(&mut list)).map(|p| p.key.clone()).collect();
    assert_eq!(taken, ["c", "e", "a", "d", "b"]);
}

#[test]
fn the_head_blend_shape_map_is_made_at_creation() {
    let shader = |hash: &str| {
        Arc::new(Shader {
            stage: "compute",
            hash: hash.to_owned(),
            container: Vec::new(),
            #[cfg(windows)]
            ambient: None,
            #[cfg(windows)]
            mirror: None,
            #[cfg(windows)]
            translated: OnceLock::new(),
            #[cfg(windows)]
            masked: false,
            #[cfg(windows)]
            masked_twin: OnceLock::new(),
        })
    };
    let head = Pending::new(vec![shader(HEAD_BLEND_SHAPE_MAP)], None);
    assert!(head.scene_input && head.screen, "made at creation, with the screen passes' budget");
    let other = Pending::new(vec![shader("0123456789abcdef")], None);
    assert!(!other.scene_input && !other.screen);
}

#[test]
fn pending_pipeline_is_recorded_for_the_next_launch() {
    let mut p = Pending::new(Vec::new(), None);
    p.key = "pending-pipeline-test".to_owned();
    // Simulate a worker that has taken the job but cannot finish it yet.
    p.queue_state.store(MAKING, Ordering::Relaxed);
    let p = Arc::new(p);

    assert!(!super::super::library::wanted_early(&p.key));
    let r = ready(&p);
    if compute_waits() {
        // A compute pipeline is made on the asking thread (#243,
        // `VICTORY_PIPELINE_COMPUTE_WAIT`, on by default): nothing waits
        // for the next launch.
        assert!(p.made.get().is_some());
        return;
    }
    assert!(r.is_none());
    assert!(p.made.get().is_none());
    assert!(super::super::library::wanted_early(&p.key));
}

/// Kept workers go to compute ones a dispatch asked for, or to graphics.
#[test]
fn kept_workers_are_not_for_early_compute_ones() {
    let compute = || Arc::new(Pending::new(Vec::new(), None));
    let (early_a, early_b, long_c, asked) = (compute(), compute(), compute(), compute());
    let mut queue = Queue::new();
    queue.early_compute_cap = 1;
    queue.push_as(&early_a, EARLY, false);
    queue.push_as(&early_b, EARLY, false);
    queue.push_as(&long_c, EARLY, true);
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &early_a));
    assert!(queue.pop(false, 1).is_none(), "the kept worker is not for early or slow ones");
    queue.push_as(&asked, REQUESTED, false);
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &asked));
    assert_eq!(queue.early_compute_now, 1, "an asked-for one is not counted");
    queue.early_compute_now -= 1;
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &early_b));
}

#[test]
fn a_quicker_compute_one_goes_first() {
    let one = |key: &str| {
        let mut p = Pending::new(Vec::new(), None);
        p.key = key.to_owned();
        Arc::new(p)
    };
    let ms = |key: &str| match key {
        "long" => 20_000,
        "slow" => 3_000,
        _ => 0,
    };
    let (long, slow, quick, also_quick) = (one("long"), one("slow"), one("quick"), one("also quick"));
    let mut list: VecDeque<_> = [slow.clone(), quick.clone(), also_quick.clone()].into();
    assert!(Arc::ptr_eq(&quicker(&mut list, long.clone(), ms), &quick));
    assert!(Arc::ptr_eq(&list[0], &long), "the long one is next in line again");
    assert!(Arc::ptr_eq(&quicker(&mut list, quick.clone(), ms), &quick), "none is quicker");
    assert_eq!(list.len(), 3);
}

#[test]
fn compute_ahead_takes_the_quickest_and_never_a_long_one() {
    let one = |key: &str, long: bool| {
        let mut p = Pending::new(Vec::new(), None);
        p.key = key.to_owned();
        p.long = long;
        Arc::new(p)
    };
    let ms = |key: &str| if key == "slow" { 3_000 } else { 0 };
    let (slow, resolve, quick, also_quick) =
        (one("slow", false), one("resolve", true), one("quick", false), one("also quick", false));
    let mut list: VecDeque<_> = [slow.clone(), resolve.clone(), quick.clone(), also_quick.clone()].into();
    assert!(Arc::ptr_eq(&compute_ahead(&mut list, ms).unwrap(), &quick));
    assert!(Arc::ptr_eq(&compute_ahead(&mut list, ms).unwrap(), &also_quick));
    assert!(Arc::ptr_eq(&compute_ahead(&mut list, ms).unwrap(), &slow));
    assert!(compute_ahead(&mut list, ms).is_none(), "the long one waits its turn");
    assert_eq!(list.len(), 1);
}

#[test]
fn draws_promote_early_pipelines_without_claiming_them_twice() {
    let earlier = Arc::new(Pending::new(Vec::new(), None));
    let promoted = Arc::new(Pending::new(Vec::new(), None));
    let requested = Arc::new(Pending::new(Vec::new(), None));
    let mut queue = Queue::new();

    assert_eq!(queue.push(&earlier, EARLY), Some(true));
    assert_eq!(queue.push(&promoted, EARLY), Some(true));
    assert_eq!(queue.push(&requested, REQUESTED), Some(true));
    assert_eq!(queue.push(&promoted, REQUESTED), Some(false));
    assert_eq!(queue.push(&promoted, REQUESTED), None);

    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &requested));
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &promoted));
    assert_eq!(queue.push(&promoted, REQUESTED), None);
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &earlier));
    assert!(queue.pop(false, 1).is_none());
}

/// A worker of what draws wait on takes screen and asked ones, and
/// leaves the early and slow lists to the others.
#[test]
fn asked_workers_leave_the_slow_list() {
    let of = |screen| {
        let mut p = Pending::new(Vec::new(), None);
        p.screen = screen;
        Arc::new(p)
    };
    let (slow, early, asked, screen) = (of(false), of(false), of(false), of(true));
    let mut queue = Queue::new();
    assert_eq!(queue.push_as(&slow, EARLY, true), Some(true));
    assert_eq!(queue.push_as(&early, EARLY, false), Some(true));
    assert_eq!(queue.push_as(&asked, REQUESTED, false), Some(true));
    assert_eq!(queue.push_as(&screen, REQUESTED, false), Some(true));
    assert!(Arc::ptr_eq(&queue.pop_in(false, true, 1).unwrap(), &screen));
    assert!(Arc::ptr_eq(&queue.pop_in(false, true, 1).unwrap(), &asked));
    assert!(queue.pop_in(false, true, 1).is_none());
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &early));
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &slow));
}

#[test]
fn promoted_work_releases_its_early_references_while_requests_continue() {
    let mut queue = Queue::new();
    let new = || Arc::new(Pending::new(Vec::new(), None));
    let (regular, slow) = (new(), new());
    queue.push_as(&regular, EARLY, false);
    queue.push_as(&slow, EARLY, true);
    let mut completed = Vec::new();
    for i in 0..128 {
        let p = new();
        completed.push(Arc::downgrade(&p));
        assert_eq!(queue.push_as(&p, EARLY, i % 2 == 0), Some(true));
        assert_eq!(queue.push_as(&p, REQUESTED, false), Some(false));
        assert!(Arc::ptr_eq(&p, &queue.pop(false, 1).unwrap()));
    }
    let held = completed.iter().filter(|p| p.strong_count() != 0).count();
    assert!(held <= 2, "{held} completed jobs still held by early queues");
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &regular));
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &slow));
    assert!(queue.pop(false, 1).is_none());
}

#[test]
fn pipelines_known_to_take_long_leave_workers_for_the_others() {
    let new = || Arc::new(Pending::new(Vec::new(), None));
    let (long, longer, asked, quick) = (new(), new(), new(), new());
    let mut queue = Queue::new();
    for p in [&long, &longer, &asked] {
        assert_eq!(queue.push_as(p, EARLY, true), Some(true));
    }
    assert_eq!(queue.push_as(&quick, EARLY, false), Some(true));
    // The quick one first, then one long one at a time; one a draw asks
    // for waits for nobody.
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &quick));
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &long));
    assert!(queue.pop(false, 1).is_none());
    assert_eq!(queue.push_as(&asked, REQUESTED, true), Some(false));
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &asked));
    assert!(!asked.was_slow.load(Ordering::Relaxed));
    assert!(queue.pop(false, 1).is_none());
    queue.slow_now -= 1;
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &longer));
    assert!(queue.pop(false, 1).is_none());
}

#[test]
fn slow_pipelines_get_the_quiet_limit_while_nothing_else_is_queued() {
    let mut queue = Queue::new();
    assert_eq!(queue.slow_cap(), quiet_slow_limit());
    let long = Arc::new(Pending::new(Vec::new(), None));
    assert_eq!(queue.push_as(&long, EARLY, true), Some(true));
    assert_eq!(queue.slow_cap(), quiet_slow_limit());
    let quick = Arc::new(Pending::new(Vec::new(), None));
    assert_eq!(queue.push_as(&quick, EARLY, false), Some(true));
    assert_eq!(queue.slow_cap(), slow_limit());
    queue.others_at = Instant::now().checked_sub(QUIET);
    assert_eq!(queue.slow_cap(), quiet_slow_limit());
}

#[test]
fn the_quiet_slow_limit_follows_its_switch() {
    assert_eq!(quiet_limit(None, 24, 6), 6);
    assert_eq!(quiet_limit(Some("0"), 24, 6), 6);
    assert_eq!(quiet_limit(Some("3/4"), 24, 6), 18);
    assert_eq!(quiet_limit(Some("3/4"), 4, 2), 3);
    assert_eq!(quiet_limit(Some("all"), 24, 6), 24);
    assert_eq!(quiet_limit(Some("all"), 1, 1), 1);
}

#[test]
fn the_longest_unclaimed_is_taken_first() {
    let one = |key: &str| {
        let mut p = Pending::new(Vec::new(), None);
        p.key = key.to_owned();
        p.queue_state.store(EARLY, Ordering::Relaxed);
        Arc::new(p)
    };
    let ms = |key: &str| match key {
        "a" => 5_000,
        "b" | "c" | "d" => 130_000,
        _ => 0,
    };
    let mut list: VecDeque<_> = ["a", "b", "c", "d", "e"].map(one).into();
    list[1].queue_state.store(MAKING, Ordering::Relaxed);
    let taken: Vec<String> = std::iter::from_fn(|| longest(&mut list, ms)).map(|p| p.key.clone()).collect();
    assert_eq!(taken, ["c", "d", "a", "e"]);
}

#[test]
fn the_shortest_unclaimed_is_taken_first() {
    let one = |key: &str| {
        let mut p = Pending::new(Vec::new(), None);
        p.key = key.to_owned();
        p.queue_state.store(EARLY, Ordering::Relaxed);
        Arc::new(p)
    };
    let ms = |key: &str| match key {
        "a" => 5_000,
        "b" | "c" => 1_200,
        "d" => 130_000,
        _ => 0,
    };
    let mut list: VecDeque<_> = ["a", "b", "c", "d", "e"].map(one).into();
    list[1].queue_state.store(MAKING, Ordering::Relaxed);
    let taken: Vec<String> = std::iter::from_fn(|| shortest(&mut list, ms)).map(|p| p.key.clone()).collect();
    assert_eq!(taken, ["e", "c", "a", "d"]);
}

/// Passes over the screen go before all others, and workers of their own
/// take nothing else.
#[test]
fn passes_over_the_screen_go_first() {
    let of = |screen| {
        let mut p = Pending::new(Vec::new(), None);
        p.screen = screen;
        Arc::new(p)
    };
    let (world, screen) = (of(false), of(true));
    let mut queue = Queue::new();
    assert_eq!(queue.push(&world, REQUESTED), Some(true));
    assert_eq!(queue.push(&screen, REQUESTED), Some(true));
    assert!(Arc::ptr_eq(&queue.pop(true, 1).unwrap(), &screen));
    assert!(queue.pop(true, 1).is_none());
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &world));
}

#[test]
fn dead_rt_container_matcher_skips_only_rt_passes_and_never_non_rt_skinning() {
    assert_eq!(
        dead_rt_kind(b"..\0CSComputeSkinningRigidVelocity_1c34db0a_Wrapped\0.."),
        Some(DeadRtKind::Skin)
    );
    assert_eq!(
        dead_rt_kind(b"..\0CSComputeSkinningTreeAnimVelocity_a1b2c3d4_Wrapped\0.."),
        Some(DeadRtKind::Skin)
    );
    assert_eq!(
        dead_rt_kind(b"..\0CSComputeSkinningPedSecMotionVelocity_deadbeef_Wrapped\0.."),
        Some(DeadRtKind::Skin)
    );
    assert_eq!(
        dead_rt_kind(b"..\0CSGenerateHairVB_c88a8f19_Wrapped\0.."),
        Some(DeadRtKind::Hair)
    );

    // Non-RT raster/cloth skinning passes must NEVER match.
    assert_eq!(
        dead_rt_kind(b"..\0CS_PedStandardSkinning_3_00aa11bb_Wrapped\0.."),
        None
    );
    assert_eq!(
        dead_rt_kind(b"..\0CS_PosOnlyLodSkinning_01234567_Wrapped\0.."),
        None
    );
    assert_eq!(dead_rt_kind(b"..\0computeclothSkinning\0.."), None);
    assert_eq!(dead_rt_kind(b"..\0PS_PedSkin_0001\0.."), None);

    // BVH trace passes match, while Voxels / Fallback / TemporalResolve NEVER match.
    assert_eq!(
        dead_rt_kind(b"..\0CS_ScreenProbes_TraceRays_RayBinning_BVH_Mixed\0.."),
        Some(DeadRtKind::ProbeTraceBvh)
    );
    assert_eq!(
        dead_rt_kind(b"..\0CS_ScreenProbes_TraceRays_Voxels\0.."),
        None
    );
    assert_eq!(
        dead_rt_kind(b"..\0CS_ScreenProbes_TraceRays_Fallback\0.."),
        None
    );
    assert_eq!(
        dead_rt_kind(b"..\0CS_ScreenProbes_TemporalResolve_a911b49c_Wrapped\0.."),
        None
    );
    assert_eq!(
        dead_rt_kind(b"..\0CS_RaytraceVBuffer_ShaderBinning_WithFar\0.."),
        Some(DeadRtKind::RaytraceVBuffer)
    );
    assert_eq!(
        dead_rt_kind(b"..\0CS_RaytraceVBuffer_Voxels_RayBinning\0.."),
        None
    );
    assert_eq!(
        dead_rt_kind(b"..\0CS_RaytraceVBuffer_Fallback\0.."),
        None
    );

    // Primary gather-copy is classified separately (opt-in only).
    assert_eq!(
        dead_rt_kind(b"..\0CS_Primary_GatherCopy_00112233_Wrapped\0.."),
        Some(DeadRtKind::PrimaryGatherCopy)
    );
}

#[test]
fn dead_rt_policy_is_opt_in_independent_and_blocked_when_builder_is_on() {
    use std::ffi::OsStr;
    let s = OsStr::new;

    assert_eq!(
        DeadRtPolicy::from_env(None, None, None),
        DeadRtPolicy {
            skip_dead: false,
            skip_gather_copy: false,
        }
    );
    assert_eq!(
        DeadRtPolicy::from_env(Some(s("0")), Some(s("0")), Some(s("0"))),
        DeadRtPolicy {
            skip_dead: false,
            skip_gather_copy: false,
        }
    );
    assert_eq!(
        DeadRtPolicy::from_env(None, Some(s("1")), None),
        DeadRtPolicy {
            skip_dead: true,
            skip_gather_copy: false,
        }
    );
    assert_eq!(
        DeadRtPolicy::from_env(None, None, Some(s("1"))),
        DeadRtPolicy {
            skip_dead: false,
            skip_gather_copy: true,
        }
    );
    assert_eq!(
        DeadRtPolicy::from_env(Some(s("0")), Some(s("1")), Some(s("1"))),
        DeadRtPolicy {
            skip_dead: true,
            skip_gather_copy: true,
        }
    );
    assert_eq!(
        DeadRtPolicy::from_env(Some(s("1")), Some(s("1")), Some(s("1"))),
        DeadRtPolicy {
            skip_dead: false,
            skip_gather_copy: false,
        }
    );
}

#[test]
fn dead_rt_policy_gates_pending_pipelines_by_stage_and_opt_in() {
    let shader = |stage: &'static str, name: &[u8]| {
        Arc::new(Shader {
            stage,
            hash: "1122334455667788".to_owned(),
            container: name.to_vec(),
            ambient: None,
            mirror: None,
            translated: OnceLock::from(None),
            masked: false,
            masked_twin: OnceLock::new(),
        })
    };
    let skip_dead_only = DeadRtPolicy {
        skip_dead: true,
        skip_gather_copy: false,
    };
    let gather_only = DeadRtPolicy {
        skip_dead: false,
        skip_gather_copy: true,
    };
    let default_off = DeadRtPolicy {
        skip_dead: false,
        skip_gather_copy: false,
    };

    let rt_skin = Pending::new_with(
        vec![shader("compute", b"CSComputeSkinningRigidVelocity_1")],
        None,
        skip_dead_only,
    );
    assert!(rt_skin.left_out.is_some());

    let non_compute = Pending::new_with(
        vec![shader("vertex", b"CSComputeSkinningRigidVelocity_1")],
        None,
        skip_dead_only,
    );
    assert_eq!(non_compute.left_out, None);

    let ped_skin = Pending::new_with(
        vec![shader("compute", b"CS_PedStandardSkinning_3")],
        None,
        skip_dead_only,
    );
    assert_eq!(ped_skin.left_out, None);

    let gather_without_opt_in = Pending::new_with(
        vec![shader("compute", b"CS_Primary_GatherCopy_1")],
        None,
        skip_dead_only,
    );
    assert_eq!(gather_without_opt_in.left_out, None);

    let gather_independent = Pending::new_with(
        vec![shader("compute", b"CS_Primary_GatherCopy_1")],
        None,
        gather_only,
    );
    assert!(gather_independent.left_out.is_some());

    let rt_skin_under_gather_only = Pending::new_with(
        vec![shader("compute", b"CSComputeSkinningRigidVelocity_1")],
        None,
        gather_only,
    );
    assert_eq!(rt_skin_under_gather_only.left_out, None);

    let rt_skin_default = Pending::new_with(
        vec![shader("compute", b"CSComputeSkinningRigidVelocity_1")],
        None,
        default_off,
    );
    assert_eq!(rt_skin_default.left_out, None);
}
