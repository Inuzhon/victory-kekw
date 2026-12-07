use super::*;

impl SessionHandle {
    /// The session generation, once the handshake completed.
    pub fn session(&self) -> SessionId {
        SessionId(self.inner.session.load(Ordering::Acquire))
    }

    /// The player id allocated to this endpoint.
    pub fn player(&self) -> PlayerId {
        PlayerId(self.inner.counters.player.load(Ordering::Acquire))
    }

    /// The local socket address.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        *lock(&self.inner.local_addr)
    }

    /// The token that lets this client return to its slot.
    pub fn rejoin(&self) -> Option<Rejoin> {
        *lock(&self.inner.rejoin)
    }

    /// Drain the queued events into `out`; returns how many moved.
    pub fn drain_events(&self, out: &mut Vec<NetEvent>) -> usize {
        let mut events = lock(&self.inner.events);
        let count = events.len();
        out.extend(events.drain(..));
        count
    }

    /// The newest sample for a player, including the local one on a host.
    pub fn latest(&self, player: PlayerId) -> Option<MovementSnapshot> {
        lock(&self.inner.store).latest(player)
    }

    /// Offer a sample. The transport assigns the sequence number when it
    /// sends; only the newest offer is kept.
    pub fn publish(&self, snapshot: MovementSnapshot) -> Result<(), SnapshotError> {
        self.inner.publish(snapshot)
    }

    /// The transport's monotonic milliseconds, matching `received_ms`.
    pub fn now_ms(&self) -> u64 {
        self.inner.now_ms()
    }

    /// Host only: create the one shared vehicle from the saved car's model and
    /// origin. The first free passenger seat is assigned when a peer joins.
    pub fn bind_vehicle(
        &self,
        model: u32,
        origin: [f32; 3],
        heading: f32,
    ) -> Option<VehicleId> {
        if !self.inner.host.load(Ordering::Acquire) || model == 0 {
            return None;
        }
        let player = PlayerId(self.inner.counters.player.load(Ordering::Acquire));
        if player.is_none() {
            return None;
        }
        let mut vehicle = lock(&self.inner.vehicle);
        if let Some(current) = *vehicle {
            return Some(current.id);
        }
        let id = VehicleId(1);
        *vehicle = Some(VehicleSnapshot {
            id,
            model,
            generation: 1,
            driver: player,
            seats: [None; 4],
            origin,
            origin_heading: heading,
            pose: VehiclePose {
                position: origin,
                velocity: [0.0; 3],
                heading,
                time_ms: 0,
            },
        });
        Some(id)
    }

    /// Host only: publish the driver's current vehicle pose.
    pub fn publish_vehicle(&self, pose: VehiclePose) {
        if !self.inner.host.load(Ordering::Acquire) {
            return;
        }
        let mut vehicle = lock(&self.inner.vehicle);
        let Some(current) = vehicle.as_mut() else {
            return;
        };
        current.pose = pose;
        current.pose.time_ms = pose.time_ms;
        *lock(&self.inner.vehicle_out) = Some(*current);
        self.inner.wake.notify_one();
    }

    /// The newest vehicle the host published or the client received.
    pub fn latest_vehicle(&self) -> Option<VehicleSnapshot> {
        *lock(&self.inner.vehicle)
    }

    pub fn stats(&self) -> NetStats {
        let counters = &self.inner.counters;
        NetStats {
            packets_received: counters.packets_received.load(Ordering::Relaxed),
            packets_sent: counters.packets_sent.load(Ordering::Relaxed),
            bytes_received: counters.bytes_received.load(Ordering::Relaxed),
            bytes_sent: counters.bytes_sent.load(Ordering::Relaxed),
            malformed: counters.malformed.load(Ordering::Relaxed),
            snapshots_received: counters.snapshots_received.load(Ordering::Relaxed),
            snapshots_sent: counters.snapshots_sent.load(Ordering::Relaxed),
            reliable_sent: counters.reliable_sent.load(Ordering::Relaxed),
            reliable_resent: counters.reliable_resent.load(Ordering::Relaxed),
            rtt_ms: counters.rtt_ms.load(Ordering::Relaxed) as u32,
            connected: counters.connected.load(Ordering::Acquire),
            player: PlayerId(counters.player.load(Ordering::Acquire)),
        }
    }

    /// Ask the transport to stop and wait for it. Safe to call twice.
    pub fn shutdown(&self) {
        self.inner.stop.store(true, Ordering::Release);
        self.inner.wake.notify_all();
        let handle = lock(&self.thread).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionHandle")
            .field("session", &self.session())
            .field("player", &self.player())
            .field("local_addr", &self.local_addr())
            .finish()
    }
}
