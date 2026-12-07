use super::*;
use victory_net::{BuildId, FLAG_RUNNING};

fn build() -> BuildId {
    BuildId::from_hex(DEFAULT_BUILD).unwrap()
}

fn event_session(peers: Vec<PlayerInfo>) -> NetEvent {
    NetEvent::Connected {
        player: PlayerId(1),
        session: SessionId(9),
        peers,
    }
}

#[test]
fn compass_sectors_follow_the_game_heading() {
    assert_eq!(direction_label(0.0), "ahead");
    assert_eq!(direction_label(10.0), "ahead");
    assert_eq!(direction_label(30.0), "ahead-left");
    assert_eq!(direction_label(-10.0), "ahead");
    assert_eq!(direction_label(-30.0), "ahead-right");
    assert_eq!(direction_label(90.0), "left");
    assert_eq!(direction_label(-90.0), "right");
    assert_eq!(direction_label(180.0), "behind");
}

#[test]
fn bearing_and_relative_use_north_and_the_local_heading() {
    assert!((bearing([0.0, 0.0, 0.0], [0.0, 10.0, 0.0]) - 0.0).abs() < 0.01);
    assert!((bearing([0.0, 0.0, 0.0], [-10.0, 0.0, 0.0]) - 90.0).abs() < 0.01);
    assert!((relative(10.0, 30.0) + 20.0).abs() < 0.01);
    assert!((relative(350.0, 10.0) + 20.0).abs() < 0.01);
}

#[test]
fn a_peer_joins_and_a_pose_becomes_active() {
    let mut state = MarkerState::new(MotionConfig::default());
    state.update(&event_session(Vec::new()));
    assert_eq!(state.status(), &MarkerStatus::Waiting);
    state.update(&NetEvent::PeerJoined {
        player: PlayerId(2),
        name: "two".into(),
    });
    assert_eq!(state.peer().unwrap().name, "two");
    let snapshot = MovementSnapshot {
        player: PlayerId(2),
        seq: 1,
        time_ms: 1_000,
        received_ms: 1_040,
        flags: FLAG_RUNNING,
        position: [5.0, 0.0, 0.0],
        velocity: [0.0; 3],
        heading: 90.0,
    };
    // The transport clock in this test is 1_040 + 100 ms of delay.
    let frame = state.frame(1_240, [0.0, 0.0, 0.0], 0.0, Some(snapshot)).unwrap();
    assert_eq!(state.status(), &MarkerStatus::Active);
    assert!((frame.distance_m - 5.0).abs() < 0.01);
    assert!((frame.relative_deg + 90.0).abs() < 0.1);
    assert_eq!(direction_label(frame.relative_deg), "right");
}

#[test]
fn leaving_hides_the_peer_and_names_the_reason() {
    let mut state = MarkerState::new(MotionConfig::default());
    state.update(&event_session(vec![PlayerInfo {
        id: PlayerId(2),
        name: "two".into(),
    }]));
    state.update(&NetEvent::PeerLeft {
        player: PlayerId(2),
        reason: LeaveReason::Timeout,
    });
    assert!(state.peer().is_none());
    assert_eq!(state.status(), &MarkerStatus::Lost);
    assert!(state.frame(1_000, [0.0; 3], 0.0, None).is_none());
}

#[test]
fn presence_spawns_once_and_despawns_on_leave() {
    let mut presence = PeerPresence::default();
    assert_eq!(
        presence.apply(&event_session(vec![PlayerInfo {
            id: PlayerId(2),
            name: "two".into(),
        }])),
        PresenceChange::Spawn(PlayerInfo {
            id: PlayerId(2),
            name: "two".into(),
        })
    );
    assert_eq!(
        presence.apply(&NetEvent::PeerLeft {
            player: PlayerId(2),
            reason: LeaveReason::Quit,
        }),
        PresenceChange::Despawn
    );
    assert!(presence.wanted.is_none());
    assert_eq!(
        presence.apply(&NetEvent::ConnectionLost),
        PresenceChange::Despawn
    );
}

#[test]
fn presence_replaces_a_peer_after_reconnect() {
    let mut presence = PeerPresence::default();
    presence.apply(&event_session(vec![PlayerInfo {
        id: PlayerId(2),
        name: "two".into(),
    }]));
    assert!(matches!(
        presence.apply(&NetEvent::Reconnected {
            player: PlayerId(2),
            session: SessionId(10),
            peers: vec![PlayerInfo {
                id: PlayerId(2),
                name: "two".into(),
            }],
        }),
        PresenceChange::Spawn(_)
    ));
    assert_eq!(presence.session, SessionId(10));
}

#[test]
fn parses_hex_and_decimal_avatar_hashes() {
    assert_eq!(parse_hash("0x90F35B2F"), Some(0x90F3_5B2F));
    assert_eq!(parse_hash("1234"), Some(1234));
    assert_eq!(parse_hash("nope"), None);
}

#[test]
fn a_rejected_session_is_visible_in_the_panel() {
    let mut state = MarkerState::new(MotionConfig::default());
    state.update(&NetEvent::Rejected {
        code: 2,
        reason: "game build differs".into(),
    });
    assert_eq!(
        state.status(),
        &MarkerStatus::Rejected("game build differs".into())
    );
}

#[test]
fn the_default_build_matches_the_confirmed_title() {
    assert_eq!(build().short(), "b99f876b");
}

#[test]
fn a_live_loopback_session_feeds_the_marker() {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::thread;
    use std::time::{Duration, Instant};

    let host = start_host(
        HostConfig::new(build())
            .local_player("host")
            .with_bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))),
    )
    .unwrap();
    let client = start_client(ClientConfig::new(
        host.local_addr().unwrap(),
        build(),
        "guest",
    ))
    .unwrap();
    let mut state = MarkerState::new(MotionConfig::default());
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut events = Vec::new();
    while Instant::now() < deadline && state.session().0 == 0 {
        let mut batch = Vec::new();
        client.drain_events(&mut batch);
        for event in &batch {
            state.update(event);
        }
        events.extend(batch);
        thread::sleep(Duration::from_millis(2));
    }
    assert!(state.session().0 != 0, "the client did not connect: {events:?}");
    assert!(state.peer().is_some());

    let sample = |x: f32, time: u32| MovementSnapshot {
        player: PlayerId::NONE,
        seq: 0,
        time_ms: time,
        received_ms: 0,
        flags: FLAG_RUNNING,
        position: [x, 0.0, 0.0],
        velocity: [0.0; 3],
        heading: 270.0,
    };
    let first_time = host.now_ms() as u32;
    host.publish(sample(10.0, first_time)).unwrap();
    let mut first = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && first.is_none() {
        let mut batch = Vec::new();
        client.drain_events(&mut batch);
        for event in &batch {
            state.update(event);
        }
        let now = client.now_ms();
        first = state.frame(now, [0.0; 3], 0.0, client.latest(PlayerId(1)));
        thread::sleep(Duration::from_millis(5));
    }
    let first = first.expect("the first host pose never reached the marker");
    assert!((first.distance_m - 10.0).abs() < 0.5, "{}", first.distance_m);

    let second_time = host.now_ms() as u32;
    host.publish(sample(4.0, second_time)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut newest = None;
    while Instant::now() < deadline {
        newest = client.latest(PlayerId(1));
        if newest.is_some_and(|sample| sample.seq == 2) {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let newest = newest.expect("the second host pose never reached the client");
    assert_eq!(newest.seq, 2);
    let second = state
        .frame(client.now_ms() + 500, [0.0; 3], 0.0, Some(newest))
        .expect("the marker did not produce a second pose");
    assert!(second.pose.position[0] < 9.0, "{}", second.pose.position[0]);
}
