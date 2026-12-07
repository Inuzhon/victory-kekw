use super::*;
use crate::snapshot::FLAG_RUNNING;
use std::net::Ipv4Addr;

const BUILD: [u8; 32] = [9; 32];

fn build() -> BuildId {
    BuildId::from_bytes(BUILD)
}

fn loopback() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

fn wait_for(
    handle: &SessionHandle,
    seen: &mut Vec<NetEvent>,
    mut predicate: impl FnMut(&NetEvent) -> bool,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        let mut events = Vec::new();
        handle.drain_events(&mut events);
        seen.extend(events);
        if seen.iter().any(&mut predicate) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "event did not arrive within {timeout:?}; saw {seen:?}"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn two_clients_meet_through_one_host() {
    let host = start_host(HostConfig {
        bind: loopback(),
        ..HostConfig::new(build())
    })
    .unwrap();
    let addr = host.local_addr().unwrap();
    let one = start_client(ClientConfig::new(addr, build(), "one")).unwrap();
    let two = start_client(ClientConfig::new(addr, build(), "two")).unwrap();
    let mut one_events = Vec::new();
    wait_for(
        &one,
        &mut one_events,
        |event| matches!(event, NetEvent::Connected { .. }),
        Duration::from_secs(2),
    );
    wait_for(
        &one,
        &mut one_events,
        |event| matches!(event, NetEvent::PeerJoined { name, .. } if name == "two"),
        Duration::from_secs(2),
    );
    assert!(
        one_events
            .iter()
            .any(|event| matches!(event, NetEvent::PeerJoined { name, .. } if name == "two"))
    );
    let mut two_events = Vec::new();
    wait_for(
        &two,
        &mut two_events,
        |event| matches!(event, NetEvent::Connected { .. }),
        Duration::from_secs(2),
    );
    assert!(two_events.iter().any(|event| matches!(
        event,
        NetEvent::Connected { peers, .. } if peers.iter().any(|peer| peer.name == "one")
    )));
    assert_eq!(one.player().get(), 1);
    assert_eq!(two.player().get(), 2);
    assert_eq!(one.session(), two.session());
}

#[test]
fn the_host_can_play_without_a_second_socket() {
    let host = start_host(
        HostConfig::new(build())
            .local_player("host")
            .with_bind(loopback()),
    )
    .unwrap();
    assert_eq!(host.player().get(), 1);
    let client = start_client(ClientConfig::new(
        host.local_addr().unwrap(),
        build(),
        "guest",
    ))
    .unwrap();
    let mut client_events = Vec::new();
    wait_for(
        &client,
        &mut client_events,
        |event| matches!(event, NetEvent::Connected { .. }),
        Duration::from_secs(2),
    );
    let mut host_events = Vec::new();
    wait_for(
        &host,
        &mut host_events,
        |event| matches!(event, NetEvent::PeerJoined { .. }),
        Duration::from_secs(2),
    );
    assert!(host_events.iter().any(|event| matches!(
        event,
        NetEvent::PeerJoined { name, .. } if name == "guest"
    )));
    assert!(host.publish(MovementSnapshot {
        player: PlayerId::NONE,
        seq: 0,
        time_ms: 1,
        received_ms: 0,
        flags: FLAG_RUNNING,
        position: [1.0, 2.0, 3.0],
        velocity: [0.0; 3],
        heading: 10.0,
    }).is_ok());
}

#[test]
fn relays_only_the_newest_snapshot() {
    let host = start_host(
        HostConfig::new(build())
            .local_player("host")
            .with_bind(loopback()),
    )
    .unwrap();
    let addr = host.local_addr().unwrap();
    let client = start_client(ClientConfig::new(addr, build(), "guest")).unwrap();
    let mut client_events = Vec::new();
    wait_for(
        &client,
        &mut client_events,
        |event| matches!(event, NetEvent::Connected { .. }),
        Duration::from_secs(2),
    );
    let sample = |x: f32| MovementSnapshot {
        player: PlayerId::NONE,
        seq: 0,
        time_ms: 100,
        received_ms: 0,
        flags: FLAG_RUNNING,
        position: [x, 0.0, 0.0],
        velocity: [1.0, 0.0, 0.0],
        heading: 90.0,
    };
    host.publish(sample(10.0)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some(seen) = client.latest(PlayerId(1)) {
            assert_eq!(seen.position[0], 10.0);
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("the host sample did not reach the client");
}

#[test]
fn refuses_a_different_build_with_a_readable_reason() {
    let host = start_host(HostConfig {
        bind: loopback(),
        ..HostConfig::new(build())
    })
    .unwrap();
    let mut other = [9u8; 32];
    other[0] = 8;
    let client = start_client(ClientConfig::new(
        host.local_addr().unwrap(),
        BuildId::from_bytes(other),
        "guest",
    ))
    .unwrap();
    let mut client_events = Vec::new();
    wait_for(
        &client,
        &mut client_events,
        |event| matches!(event, NetEvent::Rejected { .. }),
        Duration::from_secs(2),
    );
    assert!(client_events.iter().any(|event| matches!(
        event,
        NetEvent::Rejected { code, reason }
            if *code == reject::BUILD_MISMATCH && reason.contains("build")
    )));
}

#[test]
fn a_disconnected_client_returns_to_the_same_slot() {
    let host = start_host(HostConfig {
        bind: loopback(),
        peer_timeout: Duration::from_millis(150),
        ..HostConfig::new(build())
    })
    .unwrap();
    let addr = host.local_addr().unwrap();
    let first = start_client(ClientConfig::new(addr, build(), "one")).unwrap();
    let mut first_events = Vec::new();
    wait_for(
        &first,
        &mut first_events,
        |event| matches!(event, NetEvent::Connected { .. }),
        Duration::from_secs(2),
    );
    let token = first.rejoin().unwrap();
    let second = start_client(ClientConfig::new(addr, build(), "two")).unwrap();
    let mut second_events = Vec::new();
    wait_for(
        &second,
        &mut second_events,
        |event| matches!(event, NetEvent::Connected { .. }),
        Duration::from_secs(2),
    );
    first.shutdown();
    wait_for(
        &second,
        &mut second_events,
        |event| matches!(event, NetEvent::PeerLeft { .. }),
        Duration::from_secs(2),
    );
    let returning = start_client(ClientConfig {
        rejoin: Some(token),
        ..ClientConfig::new(addr, build(), "one")
    })
    .unwrap();
    let mut returning_events = Vec::new();
    wait_for(
        &returning,
        &mut returning_events,
        |event| {
            matches!(
                event,
                NetEvent::Reconnected { player, .. } | NetEvent::Connected { player, .. }
                    if player.get() == 1
            )
        },
        Duration::from_secs(2),
    );
    assert!(returning_events.iter().any(|event| matches!(
        event,
        NetEvent::Reconnected { player, .. } | NetEvent::Connected { player, .. }
            if player.get() == 1
    )));
    assert_eq!(returning.rejoin().unwrap(), token);
}

#[test]
fn ignores_truncated_and_unknown_packets_and_keeps_serving() {
    let host = start_host(HostConfig {
        bind: loopback(),
        ..HostConfig::new(build())
    })
    .unwrap();
    let addr = host.local_addr().unwrap();
    let raw = UdpSocket::bind(loopback()).unwrap();
    raw.send_to(b"garbage", addr).unwrap();
    raw.send_to(&[0x56, 0x4e, 0x45, 0x54], addr).unwrap();
    thread::sleep(Duration::from_millis(50));
    let client = start_client(ClientConfig::new(addr, build(), "guest")).unwrap();
    let mut client_events = Vec::new();
    wait_for(
        &client,
        &mut client_events,
        |event| matches!(event, NetEvent::Connected { .. }),
        Duration::from_secs(2),
    );
    assert!(host.stats().malformed >= 2);
    assert!(client.stats().connected);
}

#[test]
fn refuses_a_nan_sample_before_it_reaches_the_wire() {
    let host = start_host(
        HostConfig::new(build())
            .local_player("host")
            .with_bind(loopback()),
    )
    .unwrap();
    let bad = MovementSnapshot {
        player: PlayerId::NONE,
        seq: 0,
        time_ms: 1,
        received_ms: 0,
        flags: 0,
        position: [f32::NAN, 0.0, 0.0],
        velocity: [0.0; 3],
        heading: 0.0,
    };
    assert_eq!(host.publish(bad), Err(SnapshotError::Position(0)));
}

#[test]
fn a_host_vehicle_reaches_the_client_with_its_seat() {
    let host = start_host(
        HostConfig::new(build())
            .local_player("host")
            .with_bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))),
    )
    .unwrap();
    let vehicle = host
        .bind_vehicle(3098136493, [10.0, 20.0, 3.0], 45.0)
        .expect("the host did not bind a vehicle");
    assert_eq!(vehicle.0, 1);
    let client = start_client(ClientConfig::new(
        host.local_addr().unwrap(),
        build(),
        "guest",
    ))
    .unwrap();
    let mut events = Vec::new();
    wait_for(
        &client,
        &mut events,
        |event| matches!(event, NetEvent::Connected { .. }),
        Duration::from_secs(2),
    );
    let seat = host.latest_vehicle().expect("vehicle disappeared");
    assert_eq!(seat.driver, PlayerId(1));
    assert_eq!(seat.seats[0], Some(PlayerId(2)));
    host.publish_vehicle(VehiclePose {
        position: [11.0, 20.0, 3.0],
        velocity: [1.0, 0.0, 0.0],
        heading: 45.0,
        time_ms: 500,
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some(received) = client.latest_vehicle() {
            assert_eq!(received.model, 3098136493);
            assert_eq!(received.driver, PlayerId(1));
            assert_eq!(received.seats[0], Some(PlayerId(2)));
            assert!((received.pose.position[0] - 11.0).abs() < 0.01);
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("the vehicle never reached the client");
}

#[test]
fn a_client_cannot_create_the_host_vehicle() {
    let client = start_client(ClientConfig::new(
        "127.0.0.1:1".parse().unwrap(),
        build(),
        "guest",
    ))
    .unwrap();
    assert!(client.bind_vehicle(1, [0.0; 3], 0.0).is_none());
}

#[test]
fn a_third_client_is_refused() {
    let host = start_host(HostConfig {
        bind: loopback(),
        ..HostConfig::new(build())
    })
    .unwrap();
    let addr = host.local_addr().unwrap();
    let one = start_client(ClientConfig::new(addr, build(), "one")).unwrap();
    let two = start_client(ClientConfig::new(addr, build(), "two")).unwrap();
    let mut one_events = Vec::new();
    let mut two_events = Vec::new();
    wait_for(
        &one,
        &mut one_events,
        |event| matches!(event, NetEvent::Connected { .. }),
        Duration::from_secs(2),
    );
    wait_for(
        &two,
        &mut two_events,
        |event| matches!(event, NetEvent::Connected { .. }),
        Duration::from_secs(2),
    );
    let three = start_client(ClientConfig::new(addr, build(), "three")).unwrap();
    let mut three_events = Vec::new();
    wait_for(
        &three,
        &mut three_events,
        |event| matches!(event, NetEvent::Rejected { .. }),
        Duration::from_secs(2),
    );
    assert!(three_events.iter().any(|event| matches!(
        event,
        NetEvent::Rejected { code, .. } if *code == reject::SESSION_FULL
    )));
}
