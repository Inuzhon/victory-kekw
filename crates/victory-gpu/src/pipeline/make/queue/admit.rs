use super::*;

/// The host pipeline if it is made (or is made within the frame's budget);
/// queues it on first use.
pub(crate) fn ready(p: &Arc<Pending>) -> Option<&HostPipeline> {
    let usage = p.usage.get_or_init(|| {
        super::super::super::route::first_use(&p.key, p.made.get().is_some_and(Option::is_some), p.left_out.is_some());
        // A still-pending pipeline was requested by the title too. Prewarm it
        // on the next launch, even if this run never got to use it.
        if p.left_out.is_none() {
            super::super::super::library::note_used(&p.key);
        }
        super::super::super::usage::register(&p.key, &p.shaders, p.left_out.is_some())
    });
    if let Some(record) = usage {
        record.request();
    }
    if p.left_out.is_some() {
        LEFT_OUT.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    if p.made.get().is_none() {
        let frame = crate::frame::current();
        p.asked_frame.store(frame, Ordering::Relaxed);
        start(p, REQUESTED);
        // (A compile put off for memory is not waited for: nothing makes it
        // until its pause is over.)
        if !p.retry_waits() {
            if p.graphics.is_none() && compute_waits() && compute_room(frame) {
                // Made here, or waited for while a worker makes it.
                let began = Instant::now();
                p.make();
                compute_spent(frame, began.elapsed());
            } else {
                let frame = crate::frame::current();
                wait(p, frame);
                if p.graphics.is_some() && p.made.get().is_none() {
                    p.dropped_draws.fetch_add(1, Ordering::Relaxed);
                }
                if p.made.get().is_none() {
                    dropped(p, frame);
                }
            }
        }
    }
    if p.screen && p.screen_dropped.load(Ordering::Relaxed) != u64::MAX {
        screen_drawn(p);
    }
    p.made.get()?.as_ref()
}

/// The host pipeline if it is made; otherwise queues it (on first use) and
/// returns `None` at once, for a draw that has another pipeline to fall back
/// on meanwhile.
pub(crate) fn made_or_start(p: &Arc<Pending>) -> Option<&HostPipeline> {
    let usage = p.usage.get_or_init(|| {
        super::super::super::route::first_use(&p.key, p.made.get().is_some_and(Option::is_some), p.left_out.is_some());
        if p.left_out.is_none() {
            super::super::super::library::note_used(&p.key);
        }
        super::super::super::usage::register(&p.key, &p.shaders, p.left_out.is_some())
    });
    if let Some(record) = usage {
        record.request();
    }
    if p.left_out.is_some() {
        return None;
    }
    match p.made.get() {
        Some(made) => made.as_ref(),
        None => {
            start(p, REQUESTED);
            None
        }
    }
}

pub(crate) fn dropped(p: &Arc<Pending>, frame: u64) {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_DROP_LOG").is_none_or(|v| v != "0")) {
        return;
    }
    static DROPPED: Mutex<Option<Dropped>> = Mutex::new(None);
    let mut d = DROPPED.lock().unwrap_or_else(|e| e.into_inner());
    let d = d.get_or_insert_with(Dropped::default);
    if d.frame != frame {
        if d.draws > 0 {
            let now = Instant::now();
            if d.logged_at.is_none_or(|at| now - at >= Duration::from_secs(1)) {
                d.logged_at = Some(now);
                d.lines = 0;
            }
            if d.lines < 4 {
                d.lines += 1;
                tracing::info!(
                    frame = d.frame,
                    draws = d.draws,
                    pipelines = d.pipelines.len(),
                    frames_not_logged = d.skipped,
                    keys = %d.keys.join(" "),
                    "draws dropped for pipelines not made yet"
                );
                d.skipped = 0;
            } else {
                d.skipped += 1;
            }
        }
        d.frame = frame;
        d.draws = 0;
        d.pipelines.clear();
        d.keys.clear();
    }
    d.draws += 1;
    if d.pipelines.insert(Arc::as_ptr(p) as usize) && d.keys.len() < 16 {
        d.keys.push(p.key.clone());
    }
}
