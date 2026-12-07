use super::*;
use std::collections::HashSet;

pub(super) fn limit() -> u64 {
    static MS: OnceLock<u64> = OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_STUCK_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
    })
}

pub(super) fn on() -> bool {
    limit() > 0
}

/// A running read, as the watch names it.
pub(super) struct Started {
    since: std::time::Instant,
    /// The file's name, without its folders.
    file: String,
    offset: u64,
    source: u32,
    destination: u32,
    options: u64,
}

impl Started {
    pub(super) fn new(request: &Request) -> Started {
        let file = if request.options & MEMORY_SOURCE != 0 {
            "memory".to_owned()
        } else {
            let files = WALLS_FILES.lock().unwrap_or_else(|e| e.into_inner());
            let source = request.source as usize;
            files.iter().find(|f| f.0 == source).map_or_else(
                || "?".to_owned(),
                |f| f.1.rsplit(['\\', '/']).next().unwrap_or(&f.1).to_owned(),
            )
        };
        Started {
            since: std::time::Instant::now(),
            file,
            offset: request.offset,
            source: request.source_size,
            destination: request.destination_size,
            options: request.options,
        }
    }
}

fn ms(t: Option<std::time::Instant>) -> u64 {
    t.map_or(0, |t| t.elapsed().as_millis() as u64)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Stage {
    Unsubmitted,
    Unstarted,
    Running,
    Unwritten,
}

pub(super) fn watch(scheduler: &'static Scheduler) {
    if !on() {
        return;
    }
    let limit = limit();
    tracing::info!(ms = limit, "dstorage: stuck watch (VICTORY_DSTORAGE_STUCK_MS)");
    let _ = std::thread::Builder::new().name("dstorage stuck".into()).spawn(move || {
        // Queue, sequence number (0 for the unsubmitted list), stage:
        // when it got there.
        let mut named: HashMap<(u64, u64, Stage), std::time::Instant> = HashMap::new();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let mut seen = HashSet::new();
            let lanes = scheduler.lock();
            let mut name = |key: (u64, u64, Stage), age: u64, say: &dyn Fn(u64)| {
                seen.insert(key);
                if age >= limit && !named.contains_key(&key) {
                    let now = std::time::Instant::now();
                    named.insert(key, now.checked_sub(std::time::Duration::from_millis(age)).unwrap_or(now));
                    say(age);
                }
            };
            for (&id, lane) in &lanes.lanes {
                if let Some(first) = lane.unsubmitted.first() {
                    let age = match first {
                        Command::Read(read) => ms(read.note.enqueued),
                        Command::Status(status) => stream_log::now().saturating_sub(status.enqueued),
                        // (No time is kept for these.)
                        Command::Signal(_) | Command::Event(_) => 0,
                    };
                    let statuses = lane.unsubmitted.iter().filter(|c| matches!(c, Command::Status(_))).count();
                    name((id, 0, Stage::Unsubmitted), age, &|age| {
                        tracing::warn!(
                            queue = id,
                            ms = age,
                            commands = lane.unsubmitted.len(),
                            statuses,
                            capacity = lane.capacity,
                            "dstorage stuck: commands enqueued and not submitted"
                        )
                    });
                }
                if let Some((seq, read)) = lane.reads.front() {
                    let seq = *seq;
                    name((id, seq, Stage::Unstarted), ms(read.note.submitted), &|age| {
                        tracing::warn!(
                            queue = id,
                            seq,
                            ms = age,
                            waiting = lane.reads.len(),
                            class = lane.class,
                            staged = lanes.staged,
                            staging = lanes.staging,
                            need = staging_bytes(&read.request),
                            running = lanes.running_since.len(),
                            "dstorage stuck: a read submitted and not started"
                        )
                    });
                }
                if let Some(&(seq, ref notice)) = lane.statuses.front() {
                    let (enqueued, index) = match notice {
                        Mark::Status(status) => (status.enqueued, Some(status.index)),
                        Mark::Signal(_) | Mark::Event(_) => (stream_log::now(), None),
                    };
                    let before = lane.reads.front().map(|r| r.0).into_iter().chain(lane.running.first().copied()).min();
                    name((id, seq, Stage::Unwritten), stream_log::now().saturating_sub(enqueued), &|age| {
                        tracing::warn!(
                            queue = id,
                            seq,
                            ms = age,
                            index = ?index,
                            held_by = before,
                            unstarted = lane.reads.len(),
                            running = lane.running.len(),
                            "dstorage stuck: a status entry not written, earlier reads not done"
                        )
                    });
                }
            }
            for (&(id, seq), read) in &lanes.running_since {
                name((id, seq, Stage::Running), ms(Some(read.since)), &|age| {
                    tracing::warn!(
                        queue = id,
                        seq,
                        ms = age,
                        file = read.file.as_str(),
                        offset = read.offset,
                        source = read.source,
                        destination = read.destination,
                        options = format_args!("{:x}", read.options),
                        "dstorage stuck: a read running"
                    )
                });
            }
            drop(lanes);
            named.retain(|key, since| {
                let still = seen.contains(key);
                if !still {
                    let stage = match key.2 {
                        Stage::Unsubmitted => "not submitted",
                        Stage::Unstarted => "not started",
                        Stage::Running => "running",
                        Stage::Unwritten => "status not written",
                    };
                    tracing::warn!(queue = key.0, seq = key.1, ms = since.elapsed().as_millis() as u64, stage, "dstorage stuck: moved on");
                }
                still
            });
        }
    });
}
