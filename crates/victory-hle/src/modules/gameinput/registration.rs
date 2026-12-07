use super::*;

pub(crate) fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Microseconds, the clock of every timestamp we hand out.
pub(crate) fn now() -> u64 {
    START.elapsed().as_micros() as u64
}

/// Monotonic microsecond clock shared with native input hooks.
pub fn monotonic_us() -> u64 {
    now()
}


impl Registration {
pub(super) fn matches(&self, devices: &[Device; DEVICES], index: usize) -> bool {
    kind(index) & self.kind != 0
        && (self.device == 0 || self.device == &devices[index] as *const Device as usize)
}

pub(super) fn event(&self, device: usize, timestamp: u64, current: u32, previous: u32) -> Event {
    Event {
        registration: *self,
        device,
        timestamp,
        current,
        previous,
    }
}
}
