use super::*;

impl<S> MappedBarrier<S> {
pub(super) const fn new(state: S) -> Self {
    Self {
        needed: std::sync::atomic::AtomicU64::new(0),
        done: std::sync::atomic::AtomicU64::new(0),
        state: Mutex::new(state),
    }
}

pub(super) fn wait<E>(&self, flush: impl FnOnce(&mut S) -> Result<(), E>) -> Result<bool, E> {
    let ticket = self.needed.fetch_add(1, Ordering::AcqRel) + 1;
    if self.done.load(Ordering::Acquire) >= ticket {
        return Ok(false);
    }
    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
    if self.done.load(Ordering::Acquire) >= ticket {
        return Ok(false);
    }
    let covered = self.needed.load(Ordering::Acquire);
    flush(&mut state)?;
    self.done.store(covered, Ordering::Release);
    Ok(true)
}
}
