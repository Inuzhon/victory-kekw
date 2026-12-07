use super::*;

pub(crate) struct Entry<W> {
    pub(crate) number: u64,
    pub(crate) queue: usize,
    pub(crate) what: W,
    /// [`Work::mark_now`] when it was put in the line.
    pub(crate) mark: u64,
}

pub(crate) struct State<W> {
    /// In the order of the title's calls, whatever queue they were made on.
    pub(crate) items: VecDeque<Entry<W>>,
    /// The number the next entry gets.
    pub(crate) next: u64,
    /// The queue whose entry is being done now (it is no longer in `items`;
    /// what that queue is given stays behind it all the same).
    pub(crate) running: Option<usize>,
    /// Times a look at the line was asked for, and the last of them that a
    /// whole look has followed.
    pub(crate) asked: u64,
    pub(crate) served: u64,
    /// Presents and submissions in the line or being done.
    pub(crate) presents: usize,
    pub(crate) runs: usize,
    /// Per queue, the highest [`Work::mark_later`] of the waits it went past:
    /// what is behind a wait may have been written only before the wait was
    /// met, not before it was put in the line.
    pub(crate) floors: Vec<(usize, u64)>,
    /// Since when a present has stood behind work whose parts are not known
    /// yet, with nothing going.
    pub(crate) stuck: Option<Instant>,
}

impl<W> State<W> {
    pub(crate) fn floor(&self, queue: usize) -> u64 {
        self.floors.iter().find(|f| f.0 == queue).map_or(0, |f| f.1)
    }

    pub(crate) fn raise(&mut self, queue: usize, mark: u64) {
        match self.floors.iter_mut().find(|f| f.0 == queue) {
            Some(f) => f.1 = f.1.max(mark),
            None => self.floors.push((queue, mark)),
        }
    }
}

/// See the module's text.
pub(crate) struct Lane<W: Work> {
    pub(crate) state: Mutex<State<W>>,
    /// Something to look at.
    pub(crate) work: Condvar,
    /// Something was done, or a look at the line ended.
    pub(crate) moved: Condvar,
    /// [`fold_force`] for this line.
    pub(crate) fold_force: OnceLock<Option<Duration>>,
}

/// `VICTORY_FOLD_FORCE_MS=n`: a present that has stood n ms behind work
/// whose parts are not known yet goes on without it, as one goes past a
/// wait nobody meets. Off by default. A list thread held long (a driver
/// creating pipelines on a cold library takes 20 to 49 s) holds every
/// present behind it, and the title's watchdog writes to 0 once no frame
/// was shown for 30 s. A present that goes this way shows the image as the
/// card has it: the frame without the draws of what it went past.
pub(crate) fn fold_force() -> Option<Duration> {
    let ms: u64 = std::env::var("VICTORY_FOLD_FORCE_MS").ok()?.trim().parse().ok()?;
    (ms > 0).then(|| Duration::from_millis(ms))
}
