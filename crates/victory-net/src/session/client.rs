use super::*;

impl ClientState {
    pub(crate) fn run(mut self, inner: Arc<Inner>) {
        let mut buffer = [0u8; 2048];
        let mut next_sample = Instant::now();
        while !inner.stop.load(Ordering::Acquire) {
            let now = Instant::now();
            loop {
                match self.socket.recv_from(&mut buffer) {
                    Ok((length, from)) => {
                        if from != self.config.host {
                            continue;
                        }
                        inner
                            .counters
                            .packets_received
                            .fetch_add(1, Ordering::Relaxed);
                        inner
                            .counters
                            .bytes_received
                            .fetch_add(length as u64, Ordering::Relaxed);
                        match Frame::decode(&buffer[..length]) {
                            Ok(frame) => self.receive(&inner, frame, now),
                            Err(error) => {
                                inner.counters.malformed.fetch_add(1, Ordering::Relaxed);
                                inner.warn(format!("client ignored a packet: {error}"));
                            }
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                        ) => {}
                    Err(error) => {
                        inner.warn(format!("client socket stopped: {error}"));
                        break;
                    }
                }
            }
            self.step(&inner, now);
            if matches!(self.phase, Phase::Done) {
                break;
            }
            if now >= next_sample {
                next_sample = now + SNAPSHOT_INTERVAL;
                if matches!(self.phase, Phase::Connected)
                    && let Some(snapshot) = inner.take_outbound()
                {
                    self.send_snapshot(&inner, snapshot);
                }
            }
            inner.wait(Duration::from_millis(2));
        }
        if matches!(self.phase, Phase::Connected) {
            let bye = Frame {
                generation: self.session,
                sender: self.player,
                seq: 0,
                message: Message::Bye {
                    reason: leave::QUIT,
                },
            };
            for _ in 0..3 {
                self.send(&inner, &bye);
            }
        }
        inner.set_disconnected();
        inner.emit(NetEvent::Closed);
    }

    pub(crate) fn step(&mut self, inner: &Arc<Inner>, now: Instant) {
        match self.phase {
            Phase::Connecting {
                attempt,
                next_hello,
            } => {
                if now >= next_hello {
                    self.hello(inner);
                    let attempt = attempt + 1;
                    if now.saturating_duration_since(self.last_rx) >= self.config.connect_timeout {
                        inner.emit(NetEvent::Rejected {
                            code: reject::SESSION_EXPIRED,
                            reason: format!(
                                "no answer from {} after {attempt} tries",
                                self.config.host
                            ),
                        });
                        self.phase = Phase::Done;
                        return;
                    }
                    self.phase = Phase::Connecting {
                        attempt,
                        next_hello: now + HELLO_INTERVAL,
                    };
                }
            }
            Phase::Connected => {
                if now >= self.next_ping {
                    let nonce = self.rng.next_u32();
                    self.ping_sent = Some((nonce, now));
                    self.next_ping = now + PING_INTERVAL;
                    let ping = Frame {
                        generation: self.session,
                        sender: self.player,
                        seq: 0,
                        message: Message::Ping {
                            nonce,
                            time_ms: inner.now_ms() as u32,
                        },
                    };
                    self.send(inner, &ping);
                }
                if now >= self.next_ack {
                    let ack = Frame {
                        generation: self.session,
                        sender: self.player,
                        seq: 0,
                        message: Message::Ack {
                            seq: self.inbox.ack(),
                        },
                    };
                    self.send(inner, &ack);
                    self.next_ack = now + ACK_INTERVAL;
                }
                if now.saturating_duration_since(self.last_rx) >= self.config.peer_timeout {
                    inner.emit(NetEvent::ConnectionLost);
                    inner.set_disconnected();
                    lock(&inner.store).clear();
                    self.known.clear();
                    self.inbox.reset();
                    self.phase = Phase::Lost {
                        attempt: 0,
                        next_hello: now,
                    };
                }
            }
            Phase::Lost {
                attempt,
                next_hello,
            } => {
                if now >= next_hello {
                    self.hello(inner);
                    let attempt = attempt + 1;
                    if attempt == 1 || attempt.is_multiple_of(10) {
                        inner.emit(NetEvent::Reconnecting { attempt });
                    }
                    self.phase = Phase::Lost {
                        attempt,
                        next_hello: now + reconnect_delay(attempt),
                    };
                }
            }
            Phase::Done => {}
        }
    }

    pub(crate) fn hello(&mut self, inner: &Arc<Inner>) {
        let hello = Frame {
            generation: self.session,
            sender: self.player,
            seq: 0,
            message: Message::Hello {
                build: self.config.build,
                name: self.config.name.clone(),
                rejoin: self.token,
            },
        };
        self.send(inner, &hello);
    }

    pub(crate) fn receive(&mut self, inner: &Arc<Inner>, frame: Frame, now: Instant) {
        match &frame.message {
            Message::Welcome {
                player,
                session,
                secret,
                peers,
            } => {
                let session = *session;
                let player = *player;
                let secret = *secret;
                if frame.generation != session || player.is_none() {
                    return;
                }
                if matches!(self.phase, Phase::Connected)
                    && self.session == session
                    && self.player == player
                {
                    self.last_rx = now;
                    return; // a duplicate Welcome from a retried Hello
                }
                let peers = peers.clone();
                self.last_rx = now;
                let reset = self.session != session || self.player != player;
                self.session = session;
                self.player = player;
                self.token = Some(Rejoin {
                    session,
                    player,
                    secret,
                });
                inner.set_connected(player, session, self.token);
                if reset {
                    lock(&inner.store).clear();
                    self.inbox.reset();
                }
                self.known.clear();
                let mut listed = Vec::new();
                for peer in peers {
                    if peer.id != player {
                        self.known.insert(peer.id, peer.name.clone());
                        listed.push(peer);
                    }
                }
                let event = if self.ever_connected {
                    NetEvent::Reconnected {
                        player,
                        session,
                        peers: listed,
                    }
                } else {
                    NetEvent::Connected {
                        player,
                        session,
                        peers: listed,
                    }
                };
                self.ever_connected = true;
                self.phase = Phase::Connected;
                self.next_ping = now;
                self.next_ack = now;
                inner.emit(event);
            }
            Message::Reject { code, reason } => {
                let lost = matches!(self.phase, Phase::Lost { .. });
                if lost && *code == reject::SESSION_FULL {
                    return; // the host has not freed the slot yet
                }
                if lost && *code == reject::SESSION_EXPIRED {
                    // Our reserved slot is gone; try as a new player.
                    self.token = None;
                    return;
                }
                inner.emit(NetEvent::Rejected {
                    code: *code,
                    reason: reason.clone(),
                });
                inner.set_disconnected();
                self.phase = Phase::Done;
            }
            Message::Join { .. } | Message::Leave { .. } => {
                if frame.generation != self.session {
                    return;
                }
                self.last_rx = now;
                let event = match &frame.message {
                    Message::Join { player, name } => ReliableEvent::Join {
                        player: *player,
                        name: name.clone(),
                    },
                    Message::Leave { player, reason } => ReliableEvent::Leave {
                        player: *player,
                        reason: *reason,
                    },
                    _ => return,
                };
                let ready = self.inbox.accept(frame.seq, event);
                for event in ready {
                    match event {
                        ReliableEvent::Join { player, name } => {
                            self.apply_join(inner, player, &name);
                        }
                        ReliableEvent::Leave { player, reason } => {
                            if player == self.player {
                                inner.emit(NetEvent::ConnectionLost);
                                inner.set_disconnected();
                                lock(&inner.store).clear();
                                self.phase = Phase::Lost {
                                    attempt: 0,
                                    next_hello: now,
                                };
                            } else {
                                self.known.remove(&player);
                                lock(&inner.store).remove(player);
                                inner.emit(NetEvent::PeerLeft {
                                    player,
                                    reason: LeaveReason::from_wire(reason),
                                });
                            }
                        }
                    }
                }
            }
            Message::Snapshot {
                time_ms,
                flags,
                position,
                velocity,
                heading,
            } => {
                if frame.generation != self.session || frame.sender == self.player || frame.seq == 0 {
                    return;
                }
                self.last_rx = now;
                let snapshot = MovementSnapshot {
                    player: frame.sender,
                    seq: frame.seq,
                    time_ms: *time_ms,
                    received_ms: inner.now_ms(),
                    flags: *flags,
                    position: *position,
                    velocity: *velocity,
                    heading: *heading,
                };
                if lock(&inner.store).insert(snapshot) == SnapshotUpdate::Newer {
                    inner
                        .counters
                        .snapshots_received
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            Message::Ping { nonce, time_ms } => {
                if frame.generation != self.session {
                    return;
                }
                self.last_rx = now;
                let pong = Frame {
                    generation: self.session,
                    sender: self.player,
                    seq: 0,
                    message: Message::Pong {
                        nonce: *nonce,
                        host_ms: *time_ms,
                        client_ms: inner.now_ms() as u32,
                    },
                };
                self.send(inner, &pong);
            }
            Message::Pong { nonce, .. } => {
                if let Some((sent, at)) = self.ping_sent
                    && sent == *nonce
                {
                    let rtt = now.saturating_duration_since(at).as_millis() as u64;
                    inner.counters.rtt_ms.store(rtt, Ordering::Relaxed);
                    self.ping_sent = None;
                }
            }
            Message::Bye { reason } => {
                if *reason == leave::HOST_CLOSED {
                    inner.emit(NetEvent::Closed);
                    self.phase = Phase::Done;
                } else {
                    inner.emit(NetEvent::ConnectionLost);
                    inner.set_disconnected();
                    lock(&inner.store).clear();
                    self.phase = Phase::Lost {
                        attempt: 0,
                        next_hello: now,
                    };
                }
            }
            Message::Vehicle {
                vehicle,
                model,
                generation,
                driver,
                seats,
                origin,
                origin_heading,
                position,
                velocity,
                heading,
                time_ms,
            } => {
                if frame.generation != self.session || !frame.sender.is_none() {
                    return;
                }
                *lock(&inner.vehicle) = Some(VehicleSnapshot {
                    id: VehicleId(*vehicle),
                    model: *model,
                    generation: *generation,
                    driver: *driver,
                    seats: *seats,
                    origin: *origin,
                    origin_heading: *origin_heading,
                    pose: VehiclePose {
                        position: *position,
                        velocity: *velocity,
                        heading: *heading,
                        time_ms: *time_ms,
                    },
                });
            }
            Message::Hello { .. } | Message::Ack { .. } => {}
        }
    }

    pub(crate) fn apply_join(&mut self, inner: &Arc<Inner>, player: PlayerId, name: &str) {
        if player == self.player {
            return;
        }
        let is_new = !self.known.contains_key(&player);
        self.known.insert(player, name.to_string());
        if is_new {
            inner.emit(NetEvent::PeerJoined {
                player,
                name: name.to_string(),
            });
        }
    }

    pub(crate) fn send_snapshot(&mut self, inner: &Arc<Inner>, mut snapshot: MovementSnapshot) {
        self.snapshot_seq = self.snapshot_seq.wrapping_add(1).max(1);
        snapshot.player = self.player;
        snapshot.seq = self.snapshot_seq;
        let frame = Frame {
            generation: self.session,
            sender: self.player,
            seq: self.snapshot_seq,
            message: Message::Snapshot {
                time_ms: snapshot.time_ms,
                flags: snapshot.flags,
                position: snapshot.position,
                velocity: snapshot.velocity,
                heading: snapshot.heading,
            },
        };
        self.send(inner, &frame);
        inner.counters.snapshots_sent.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn send(&self, inner: &Arc<Inner>, frame: &Frame) {
        if let Ok(bytes) = frame.encode() {
            match self.socket.send_to(&bytes, self.config.host) {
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
                Err(error) => inner.warn(format!("client could not send: {error}")),
            }
        }
    }
}
