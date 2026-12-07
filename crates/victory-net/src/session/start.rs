use super::*;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) fn new_session_id() -> SessionId {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let mut rng = Rng::new(nanos ^ (u64::from(std::process::id()) << 32));
    SessionId(rng.next_u64().max(1))
}

pub(crate) fn reconnect_delay(attempt: u32) -> Duration {
    let millis = 250u64.saturating_mul(1 << attempt.min(4));
    Duration::from_millis(millis.min(4_000))
}
