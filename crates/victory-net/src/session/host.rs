use super::*;

impl HostState {
    pub(crate) fn run(mut self, inner: Arc<Inner>) {
        let mut buffer = [0u8; 2048];
        while !inner.stop.load(Ordering::Acquire) {
            let now = Instant::now();
            loop {
                match self.socket.recv_from(&mut buffer) {
                    Ok((length, addr)) => {
                        inner
                            .counters
                            .packets_received
                            .fetch_add(1, Ordering::Relaxed);
                        inner
                            .counters
                            .bytes_received
                            .fetch_add(length as u64, Ordering::Relaxed);
                        if !self.allowed(addr, now) {
                            continue;
                        }
                        match Frame::decode(&buffer[..length]) {
                            Ok(frame) => self.receive(&inner, frame, addr, now),
                            Err(error) => {
                                inner.counters.malformed.fetch_add(1, Ordering::Relaxed);
                                self.warn_throttled(
                                    &inner,
                                    format!("host ignored a packet: {error}"),
                                    now,
                                );
                            }
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    // A closed peer can surface as an ICMP reset on a UDP
                    // socket; it says nothing about the listening socket.
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                        ) => {}
                    Err(error) => {
                        inner.warn(format!("host socket stopped: {error}"));
                        break;
                    }
                }
            }
            if let Some(snapshot) = inner.take_outbound() {
                self.send_local(&inner, snapshot);
            }
            if let Some(vehicle) = inner.take_vehicle_out() {
                self.send_vehicle(&inner, vehicle);
            }
            self.service(&inner, now);
            inner.wait(Duration::from_millis(2));
        }
        self.close(&inner);
    }

    pub(crate) fn allowed(&mut self, addr: SocketAddr, now: Instant) -> bool {
        if now.saturating_duration_since(self.last_prune) > Duration::from_secs(5) {
            self.last_prune = now;
            self.rate
                .retain(|_, bucket| now.saturating_duration_since(bucket.last) < Duration::from_secs(10));
        }
        self.rate
            .entry(addr)
            .or_insert_with(|| Bucket {
                tokens: 120.0,
                last: now,
            })
            .allow(now)
    }

    pub(crate) fn warn_throttled(&mut self, inner: &Inner, text: String, now: Instant) {
        if self
            .last_warning
            .is_none_or(|at| now.saturating_duration_since(at) > Duration::from_secs(1))
        {
            self.last_warning = Some(now);
            inner.warn(text);
        }
    }

    pub(crate) fn receive(
        &mut self,
        inner: &Arc<Inner>,
        frame: Frame,
        addr: SocketAddr,
        now: Instant,
    ) {
        if matches!(frame.message, Message::Hello { .. }) {
            self.hello(inner, frame, addr, now);
            return;
        }
        if frame.generation != self.session {
            return; // a packet from an older host run
        }
        let Some(player_id) = self.by_addr.get(&addr).copied() else {
            return;
        };
        if !self
            .players
            .get(&player_id)
            .is_some_and(|peer| peer.connected)
        {
            return; // a late packet from a disconnected player
        }
        if frame.sender != player_id {
            return;
        }
        if let Some(peer) = self.players.get_mut(&player_id) {
            peer.last_seen = now;
        }
        match frame.message {
            Message::Snapshot {
                time_ms,
                flags,
                position,
                velocity,
                heading,
            } => {
                if frame.seq == 0 {
                    return;
                }
                let snapshot = MovementSnapshot {
                    player: player_id,
                    seq: frame.seq,
                    time_ms,
                    received_ms: inner.now_ms(),
                    flags,
                    position,
                    velocity,
                    heading,
                };
                let update = lock(&inner.store).insert(snapshot);
                if update == SnapshotUpdate::Newer {
                    inner
                        .counters
                        .snapshots_received
                        .fetch_add(1, Ordering::Relaxed);
                    self.relay(inner, player_id, &snapshot);
                }
            }
            Message::Ack { seq } => {
                if let Some(peer) = self.players.get_mut(&player_id) {
                    peer.outbox.acknowledge(seq);
                }
            }
            Message::Ping { nonce, time_ms } => {
                let pong = Frame {
                    generation: self.session,
                    sender: PlayerId::NONE,
                    seq: 0,
                    message: Message::Pong {
                        nonce,
                        host_ms: inner.now_ms() as u32,
                        client_ms: time_ms,
                    },
                };
                self.send(inner, addr, &pong);
            }
            Message::Bye { .. } => {
                self.disconnect(inner, player_id, leave::QUIT, now);
            }
            Message::Reject { .. }
            | Message::Welcome { .. }
            | Message::Join { .. }
            | Message::Leave { .. }
            | Message::Pong { .. }
            | Message::Vehicle { .. }
            | Message::Hello { .. } => {}
        }
    }

    pub(crate) fn hello(&mut self, inner: &Arc<Inner>, frame: Frame, addr: SocketAddr, now: Instant) {
        let Message::Hello { build, name, rejoin } = frame.message else {
            return;
        };
        if build != self.config.build {
            self.reject(
                inner,
                addr,
                reject::BUILD_MISMATCH,
                format!(
                    "game build {} does not match the host build {}",
                    build.short(),
                    self.config.build.short()
                ),
            );
            return;
        }
        let name = sanitize_name(&name, PlayerId(self.next_id));
        if let Some(existing) = self.by_addr.get(&addr).copied() {
            let Some(peer) = self.players.get(&existing) else {
                return;
            };
            if peer.connected {
                if rejoin.is_some_and(|token| token.secret == peer.secret) {
                    self.greet(inner, existing, addr, now);
                }
                return;
            }
            if rejoin.is_some_and(|token| {
                token.session == self.session
                    && token.player == existing
                    && token.secret == peer.secret
            }) {
                self.restore(inner, existing, addr, name, now);
            } else {
                self.reject(
                    inner,
                    addr,
                    reject::BAD_REQUEST,
                    "this address has a reserved slot; rejoin with its token".into(),
                );
            }
            return;
        }
        if let Some(token) = rejoin {
            if token.session != self.session {
                self.reject(
                    inner,
                    addr,
                    reject::SESSION_EXPIRED,
                    "the previous session has ended".into(),
                );
                return;
            }
            let Some(peer) = self.players.get(&token.player) else {
                self.reject(
                    inner,
                    addr,
                    reject::SESSION_EXPIRED,
                    "the reserved player slot has expired".into(),
                );
                return;
            };
            if peer.secret != token.secret {
                self.reject(
                    inner,
                    addr,
                    reject::BAD_REQUEST,
                    "the rejoin token does not match".into(),
                );
                return;
            }
            if peer.connected {
                self.reject(
                    inner,
                    addr,
                    reject::BAD_REQUEST,
                    "this player is already connected".into(),
                );
                return;
            }
            self.restore(inner, token.player, addr, name, now);
            return;
        }
        self.expire_slots(now);
        let connected = self.players.values().filter(|peer| peer.connected).count()
            + usize::from(self.local_player.is_some());
        if connected >= self.config.max_players {
            self.reject(
                inner,
                addr,
                reject::SESSION_FULL,
                "the session already has its two players".into(),
            );
            return;
        }
        let id = self.allocate_id();
        let secret = self.rng.next_u64();
        self.players.insert(
            id,
            Peer {
                id,
                name: name.clone(),
                secret,
                addr,
                connected: true,
                last_seen: now,
                disconnected_at: None,
                outbox: Outbox::new(),
            },
        );
        self.by_addr.insert(addr, id);
        inner.assign_vehicle_passenger(id);
        inner.emit(NetEvent::PeerJoined {
            player: id,
            name: name.clone(),
        });
        self.greet(inner, id, addr, now);
        let others: Vec<PlayerId> = self
            .players
            .values()
            .filter(|peer| peer.connected && peer.id != id)
            .map(|peer| peer.id)
            .collect();
        for other in others {
            self.queue_join(inner, other, id, &name);
        }
    }

    pub(crate) fn restore(&mut self, inner: &Arc<Inner>, id: PlayerId, addr: SocketAddr, name: String, now: Instant) {
        let old = self.players.get(&id).map(|peer| peer.addr);
        if let Some(old) = old {
            self.by_addr.remove(&old);
        }
        if let Some(peer) = self.players.get_mut(&id) {
            peer.addr = addr;
            peer.name = name.clone();
            peer.connected = true;
            peer.disconnected_at = None;
            peer.last_seen = now;
            peer.outbox.reset();
        }
        self.by_addr.insert(addr, id);
        inner.assign_vehicle_passenger(id);
        inner.emit(NetEvent::PeerJoined {
            player: id,
            name: name.clone(),
        });
        self.greet(inner, id, addr, now);
        let others: Vec<PlayerId> = self
            .players
            .values()
            .filter(|peer| peer.connected && peer.id != id)
            .map(|peer| peer.id)
            .collect();
        for other in others {
            self.queue_join(inner, other, id, &name);
        }
    }

    pub(crate) fn allocate_id(&mut self) -> PlayerId {
        loop {
            let id = PlayerId(self.next_id);
            self.next_id = self.next_id.wrapping_add(1).max(1);
            if id.is_none() {
                continue;
            }
            if self.players.contains_key(&id) || Some(id) == self.local_player {
                continue;
            }
            return id;
        }
    }

    pub(crate) fn greet(&mut self, inner: &Arc<Inner>, player: PlayerId, addr: SocketAddr, _now: Instant) {
        let Some(peer) = self.players.get(&player) else {
            return;
        };
        let mut peers = Vec::new();
        if let (Some(id), Some(name)) = (self.local_player, self.local_name.as_deref()) {
            peers.push(PlayerInfo {
                id,
                name: name.to_string(),
            });
        }
        for other in self.players.values() {
            if other.connected {
                peers.push(PlayerInfo {
                    id: other.id,
                    name: other.name.clone(),
                });
            }
        }
        let welcome = Frame {
            generation: self.session,
            sender: PlayerId::NONE,
            seq: 0,
            message: Message::Welcome {
                player,
                session: self.session,
                secret: peer.secret,
                peers,
            },
        };
        self.send(inner, addr, &welcome);
    }

    pub(crate) fn queue_join(&mut self, inner: &Arc<Inner>, to: PlayerId, about: PlayerId, name: &str) {
        let session = self.session;
        let Some(peer) = self.players.get_mut(&to) else {
            return;
        };
        let mut first = Vec::new();
        let encoded = |seq: u32| {
            let bytes = Frame {
                generation: session,
                sender: PlayerId::NONE,
                seq,
                message: Message::Join {
                    player: about,
                    name: name.to_string(),
                },
            }
            .encode()
            .unwrap_or_default();
            first = bytes.clone();
            bytes
        };
        match peer.outbox.push(Instant::now(), encoded) {
            Ok(_) => {
                inner.counters.reliable_sent.fetch_add(1, Ordering::Relaxed);
                let addr = peer.addr;
                self.send_raw(inner, addr, &first);
            }
            Err(PushError::WindowFull) => {
                inner.warn(format!(
                    "player {} is not acknowledging join events",
                    to.get()
                ));
            }
        }
    }

    pub(crate) fn queue_leave(&mut self, inner: &Arc<Inner>, to: PlayerId, about: PlayerId, reason: u8) {
        let session = self.session;
        let Some(peer) = self.players.get_mut(&to) else {
            return;
        };
        let mut first = Vec::new();
        let encoded = |seq: u32| {
            let bytes = Frame {
                generation: session,
                sender: PlayerId::NONE,
                seq,
                message: Message::Leave {
                    player: about,
                    reason,
                },
            }
            .encode()
            .unwrap_or_default();
            first = bytes.clone();
            bytes
        };
        if peer.outbox.push(Instant::now(), encoded).is_ok() {
            inner.counters.reliable_sent.fetch_add(1, Ordering::Relaxed);
            let addr = peer.addr;
            self.send_raw(inner, addr, &first);
        }
    }

    pub(crate) fn relay(&mut self, inner: &Arc<Inner>, from: PlayerId, snapshot: &MovementSnapshot) {
        let frame = Frame {
            generation: self.session,
            sender: from,
            seq: snapshot.seq,
            message: Message::Snapshot {
                time_ms: snapshot.time_ms,
                flags: snapshot.flags,
                position: snapshot.position,
                velocity: snapshot.velocity,
                heading: snapshot.heading,
            },
        };
        for (id, peer) in &self.players {
            if *id != from && peer.connected {
                self.send(inner, peer.addr, &frame);
            }
        }
    }

    pub(crate) fn send_vehicle(&mut self, inner: &Arc<Inner>, vehicle: VehicleSnapshot) {
        let frame = Frame {
            generation: self.session,
            sender: PlayerId::NONE,
            seq: 0,
            message: Message::Vehicle {
                vehicle: vehicle.id.0,
                model: vehicle.model,
                generation: vehicle.generation,
                driver: vehicle.driver,
                seats: vehicle.seats,
                origin: vehicle.origin,
                origin_heading: vehicle.origin_heading,
                position: vehicle.pose.position,
                velocity: vehicle.pose.velocity,
                heading: vehicle.pose.heading,
                time_ms: vehicle.pose.time_ms,
            },
        };
        for peer in self.players.values() {
            if peer.connected {
                self.send(inner, peer.addr, &frame);
            }
        }
    }

    pub(crate) fn send_local(
        &mut self,
        inner: &Arc<Inner>,
        snapshot: MovementSnapshot,
    ) {
        let Some(player) = self.local_player else {
            return;
        };
        self.snapshot_seq = self.snapshot_seq.wrapping_add(1).max(1);
        let seq = self.snapshot_seq;
        let frame = Frame {
            generation: self.session,
            sender: player,
            seq,
            message: Message::Snapshot {
                time_ms: snapshot.time_ms,
                flags: snapshot.flags,
                position: snapshot.position,
                velocity: snapshot.velocity,
                heading: snapshot.heading,
            },
        };
        lock(&inner.store).insert(MovementSnapshot {
            player,
            seq,
            received_ms: inner.now_ms(),
            ..snapshot
        });
        for peer in self.players.values() {
            if peer.connected {
                self.send(inner, peer.addr, &frame);
            }
        }
        inner.counters.snapshots_sent.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn service(&mut self, inner: &Arc<Inner>, now: Instant) {
        let mut outgoing = Vec::new();
        let mut unresponsive = Vec::new();
        for peer in self.players.values_mut() {
            if !peer.connected {
                continue;
            }
            let mut frames = Vec::new();
            let expired = peer.outbox.due(now, &mut frames);
            if !expired.is_empty() {
                unresponsive.push(peer.id);
            }
            for bytes in frames {
                outgoing.push((peer.addr, bytes));
            }
        }
        for (addr, bytes) in outgoing {
            inner.counters.reliable_resent.fetch_add(1, Ordering::Relaxed);
            self.send_raw(inner, addr, &bytes);
        }
        for id in unresponsive {
            inner.warn(format!("player {} stopped acknowledging events", id.get()));
            self.disconnect(inner, id, leave::TIMEOUT, now);
        }
        let timeout = self.config.peer_timeout;
        let gone: Vec<PlayerId> = self
            .players
            .values()
            .filter(|peer| peer.connected && now.saturating_duration_since(peer.last_seen) >= timeout)
            .map(|peer| peer.id)
            .collect();
        for id in gone {
            self.disconnect(inner, id, leave::TIMEOUT, now);
        }
        self.expire_slots(now);
    }

    pub(crate) fn expire_slots(&mut self, now: Instant) {
        let grace = self.config.rejoin_grace;
        let expired: Vec<PlayerId> = self
            .players
            .values()
            .filter(|peer| {
                !peer.connected
                    && peer
                        .disconnected_at
                        .is_some_and(|at| now.saturating_duration_since(at) >= grace)
            })
            .map(|peer| peer.id)
            .collect();
        for id in expired {
            self.players.remove(&id);
            self.by_addr.retain(|_, mapped| *mapped != id);
        }
    }

    pub(crate) fn disconnect(&mut self, inner: &Arc<Inner>, player: PlayerId, reason: u8, now: Instant) {
        let Some(peer) = self.players.get_mut(&player) else {
            return;
        };
        if !peer.connected {
            return;
        }
        peer.connected = false;
        peer.disconnected_at = Some(now);
        inner.remove_vehicle_player(player);
        lock(&inner.store).remove(player);
        let targets: Vec<PlayerId> = self
            .players
            .values()
            .filter(|other| other.connected && other.id != player)
            .map(|other| other.id)
            .collect();
        for target in targets {
            self.queue_leave(inner, target, player, reason);
        }
        inner.emit(NetEvent::PeerLeft {
            player,
            reason: LeaveReason::from_wire(reason),
        });
    }

    pub(crate) fn reject(&mut self, inner: &Arc<Inner>, addr: SocketAddr, code: u8, reason: String) {
        let frame = Frame {
            generation: self.session,
            sender: PlayerId::NONE,
            seq: 0,
            message: Message::Reject { code, reason },
        };
        self.send(inner, addr, &frame);
    }

    pub(crate) fn send(&self, inner: &Arc<Inner>, addr: SocketAddr, frame: &Frame) {
        if let Ok(bytes) = frame.encode() {
            self.send_raw(inner, addr, &bytes);
        }
    }

    pub(crate) fn send_raw(&self, inner: &Arc<Inner>, addr: SocketAddr, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        match self.socket.send_to(bytes, addr) {
            Ok(written) => {
                inner
                    .counters
                    .packets_sent
                    .fetch_add(1, Ordering::Relaxed);
                inner
                    .counters
                    .bytes_sent
                    .fetch_add(written as u64, Ordering::Relaxed);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => inner.warn(format!("host could not send to {addr}: {error}")),
        }
    }

    pub(crate) fn close(&mut self, inner: &Arc<Inner>) {
        let peers: Vec<SocketAddr> = self
            .players
            .values()
            .filter(|peer| peer.connected)
            .map(|peer| peer.addr)
            .collect();
        let bye = Frame {
            generation: self.session,
            sender: PlayerId::NONE,
            seq: 0,
            message: Message::Bye {
                reason: leave::HOST_CLOSED,
            },
        };
        for addr in peers {
            for _ in 0..3 {
                self.send(inner, addr, &bye);
            }
        }
        inner.set_disconnected();
        inner.emit(NetEvent::Closed);
    }
}
