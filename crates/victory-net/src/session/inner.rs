use super::*;

impl Inner {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(VecDeque::new()),
            outbound: Mutex::new(None),
            store: Mutex::new(SnapshotStore::new()),
            session: AtomicU64::new(0),
            local_addr: Mutex::new(None),
            rejoin: Mutex::new(None),
            stop: AtomicBool::new(false),
            settled: Mutex::new(()),
            wake: Condvar::new(),
            counters: Counters::default(),
            start: Instant::now(),
            host: AtomicBool::new(false),
            vehicle: Mutex::new(None),
            vehicle_out: Mutex::new(None),
        })
    }

    pub(crate) fn emit(&self, event: NetEvent) {
        let mut events = lock(&self.events);
        if events.len() >= EVENT_QUEUE_LIMIT {
            events.pop_front();
        }
        events.push_back(event);
    }

    pub(crate) fn warn(&self, text: impl Into<String>) {
        self.emit(NetEvent::Warning(text.into()));
    }

    pub(crate) fn set_connected(&self, player: PlayerId, session: SessionId, rejoin: Option<Rejoin>) {
        self.session.store(session.0, Ordering::Release);
        self.counters.player.store(player.0, Ordering::Release);
        self.counters.connected.store(true, Ordering::Release);
        *lock(&self.rejoin) = rejoin;
    }

    pub(crate) fn set_disconnected(&self) {
        self.counters.connected.store(false, Ordering::Release);
    }

    pub(crate) fn take_outbound(&self) -> Option<MovementSnapshot> {
        lock(&self.outbound).take()
    }

    pub(crate) fn take_vehicle_out(&self) -> Option<VehicleSnapshot> {
        lock(&self.vehicle_out).take()
    }

    pub(crate) fn assign_vehicle_passenger(&self, player: PlayerId) {
        let mut vehicles = lock(&self.vehicle);
        let Some(vehicle) = vehicles.as_mut() else {
            return;
        };
        if vehicle.driver == player {
            return;
        }
        if let Some(seat) = vehicle.seats.iter_mut().find(|seat| seat.is_none()) {
            *seat = Some(player);
        }
    }

    pub(crate) fn remove_vehicle_player(&self, player: PlayerId) {
        let mut vehicles = lock(&self.vehicle);
        let Some(vehicle) = vehicles.as_mut() else {
            return;
        };
        for seat in &mut vehicle.seats {
            if *seat == Some(player) {
                *seat = None;
            }
        }
    }

    pub(crate) fn publish(&self, mut snapshot: MovementSnapshot) -> Result<(), SnapshotError> {
        snapshot.validate()?;
        let player = PlayerId(self.counters.player.load(Ordering::Acquire));
        if snapshot.player.is_none() {
            if player.is_none() {
                return Err(SnapshotError::NotInSession);
            }
            snapshot.player = player;
        }
        *lock(&self.outbound) = Some(snapshot);
        self.wake.notify_one();
        Ok(())
    }

    pub(crate) fn wait(&self, timeout: Duration) {
        let guard = lock(&self.settled);
        let _ = self.wake.wait_timeout(guard, timeout);
    }

    /// Milliseconds on the transport's monotonic clock. This is the same
    /// clock `MovementSnapshot::received_ms` uses, so a `MotionBuffer` can be
    /// asked for a pose at `now_ms()`.
    pub(crate) fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
}

impl Bucket {
    pub(crate) fn allow(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f32();
        self.tokens = (self.tokens + elapsed * 120.0).min(240.0);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}
