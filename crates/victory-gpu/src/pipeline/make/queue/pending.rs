use super::*;

impl Pending {
pub(crate) fn new(shaders: Vec<Arc<Shader>>, graphics: Option<Box<GraphicsState>>) -> Pending {
    Self::new_with(shaders, graphics, DeadRtPolicy::current())
}

pub(crate) fn new_with(
    shaders: Vec<Arc<Shader>>,
    graphics: Option<Box<GraphicsState>>,
    dead_rt: DeadRtPolicy,
) -> Pending {
    let mut key = blake3::Hasher::new();
    for s in &shaders {
        key.update(s.stage.as_bytes());
        key.update(s.hash.as_bytes());
    }
    key.update(graphics.as_ref().map(|g| g.describe()).unwrap_or_default().as_bytes());
    let scene_input = scene_input(&shaders);
    let screen = (graphics.as_ref().is_some_and(|g| g.screen_pass())
        && shaders.iter().all(|s| s.stage != "mesh"))
        || scene_input;
    let character = character_wait() && graphics.as_ref().is_some_and(|g| g.skinned());
    if character {
        let n = CHARACTERS.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::info!(n, "skinned pipelines, waited for as passes over the screen (VICTORY_CHARACTER_WAIT)");
        }
    }
    let left_out = left_out(&shaders, dead_rt);
    let long = long_compute(&shaders);
    Pending {
        screen,
        character,
        scene_input,
        left_out,
        long,
        shaders,
        graphics,
        queue_state: AtomicU8::new(NOT_QUEUED),
        was_slow: AtomicBool::new(false),
        was_unasked: AtomicBool::new(false),
        was_early_compute: AtomicBool::new(false),
        asked_frame: AtomicU64::new(0),
        screen_dropped: AtomicU64::new(u64::MAX),
        dropped_draws: AtomicU64::new(0),
        ran_out: AtomicBool::new(false),
        made: OnceLock::new(),
        key: key.finalize().to_hex()[..32].to_owned(),
        usage: OnceLock::new(),
        maker: AtomicU64::new(0),
        waiters: AtomicU32::new(0),
        building: Mutex::new(()),
        retry_at: AtomicU64::new(0),
        driver_oom: AtomicBool::new(false),
    }
}

pub(crate) fn key(&self) -> &str {
    &self.key
}

/// Whether it goes to the screen list and waits up to the screen's
/// budget.
pub(crate) fn waits_as_screen(&self) -> bool {
    (self.screen || self.character || (self.graphics.is_some() && wait_all())) && screens_first()
}

pub(crate) fn make(&self) {
    self.make_with(|driver_oom| {
        let _zone = victory_trace::tracy_zone!("Build D3D12 pipeline");
        let began = Instant::now();
        let made = HostPipeline::build(&self.shaders, self.graphics.as_deref(), Some(driver_oom));
        super::super::super::library::note_time(&self.key, began.elapsed().as_millis() as u64);
        made
    });
}

pub(crate) fn make_with(&self, build: impl FnOnce(&mut bool) -> Option<HostPipeline>) {
    {
        let _one = self.building.lock().unwrap_or_else(|e| e.into_inner());
        if self.made.get().is_none() && self.retry_blocked() {
            // A queued worker or synchronous caller may arrive after another
            // has deferred this same object. Release the queue entry as well.
            let _ = self.queue_state.compare_exchange(MAKING, NOT_QUEUED, Ordering::Relaxed, Ordering::Relaxed);
        } else if self.made.get().is_none() {
            let mut driver_oom = false;
            crate::memguard::take_deferred();
            // A failed translation must complete this queue entry and wake its waiters:
            // a panic left `made` empty for ever and the worker thread gone with it.
            let (built, deferred) = match catch_unwind(AssertUnwindSafe(|| build(&mut driver_oom))) {
                Ok(pipeline) => {
                    let guarded = crate::memguard::take_deferred();
                    if driver_oom && pipeline.is_none() {
                        self.driver_oom.store(true, Ordering::Relaxed);
                    }
                    (pipeline, guarded || driver_oom)
                }
                Err(_) => {
                    tracing::warn!(shaders = ?self.shaders, "host pipeline build panicked");
                    crate::memguard::take_deferred();
                    (None, false)
                }
            };
            let ready = built.is_some();
            if settle(&self.made, built, deferred) {
                super::super::super::route::finished(&self.key, ready);
            } else if self.made.get().is_none() {
                self.defer(driver_oom);
            }
        }
    }
    let (lock, done) = &DONE;
    let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
    done.notify_all();
}

/// Whether a compile the memory guard put off waits for its time to be
/// tried again.
pub(crate) fn retry_waits(&self) -> bool {
    let at = self.retry_at.load(Ordering::Relaxed);
    if at == 0 {
        return false;
    }
    let now = crate::host::now_ms();
    now < at || (self.driver_oom.load(Ordering::Relaxed) && now < NEXT_DRIVER_RETRY.load(Ordering::Relaxed))
}

/// Called under this pipeline's build lock, so duplicate worker/draw asks
/// cannot bypass its pause or spend a second global retry token.
pub(crate) fn retry_blocked(&self) -> bool {
    let at = self.retry_at.load(Ordering::Relaxed);
    if at == 0 {
        return false;
    }
    let now = crate::host::now_ms();
    now < at || (self.driver_oom.load(Ordering::Relaxed) && !reserve_driver_retry(&NEXT_DRIVER_RETRY, now))
}

/// The build was put off for the PC's low memory: queued again by the next
/// ask after [`RETRY_AFTER_MS`], not recorded as refused.
pub(crate) fn defer(&self, driver_oom: bool) {
    static GUARD: AtomicU64 = AtomicU64::new(0);
    static DRIVER: AtomicU64 = AtomicU64::new(0);
    let (counter, reason) = if driver_oom {
        (&DRIVER, "D3D12 returned E_OUTOFMEMORY")
    } else {
        (&GUARD, "memory guard")
    };
    let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n.is_power_of_two() {
        tracing::warn!(
            shaders = ?self.shaders,
            so_far = n, reason,
            "host pipeline not made: {reason}; it is tried again {RETRY_AFTER_MS} ms later, its draws are dropped until then"
        );
    }
    self.retry_at.store(crate::host::now_ms() + RETRY_AFTER_MS, Ordering::Relaxed);
    self.queue_state.store(NOT_QUEUED, Ordering::Relaxed);
}
}
