use super::*;

fn hello(name: &str) -> Frame {
    Frame {
        generation: SessionId(0),
        sender: PlayerId::NONE,
        seq: 0,
        message: Message::Hello {
            build: BuildId::from_bytes([7; 32]),
            name: name.to_string(),
            rejoin: None,
        },
    }
}

#[test]
fn round_trips_every_message() {
    let frames = [
        hello("test"),
        Frame {
            generation: SessionId(42),
            sender: PlayerId(1),
            seq: 1,
            message: Message::Welcome {
                player: PlayerId(1),
                session: SessionId(42),
                secret: 99,
                peers: vec![PlayerInfo { id: PlayerId(1), name: "one".into() }],
            },
        },
        Frame {
            generation: SessionId(42),
            sender: PlayerId(0),
            seq: 2,
            message: Message::Reject {
                code: reject::BUILD_MISMATCH,
                reason: "build differs".into(),
            },
        },
        Frame {
            generation: SessionId(42),
            sender: PlayerId(1),
            seq: 3,
            message: Message::Join {
                player: PlayerId(2),
                name: "two".into(),
            },
        },
        Frame {
            generation: SessionId(42),
            sender: PlayerId(1),
            seq: 4,
            message: Message::Leave {
                player: PlayerId(2),
                reason: leave::TIMEOUT,
            },
        },
        Frame {
            generation: SessionId(42),
            sender: PlayerId(2),
            seq: 5,
            message: Message::Snapshot {
                time_ms: 1234,
                flags: 1,
                position: [-1293.2, 399.8, 1.9],
                velocity: [0.5, -0.25, 0.0],
                heading: 271.5,
            },
        },
        Frame {
            generation: SessionId(42),
            sender: PlayerId(2),
            seq: 0,
            message: Message::Ack { seq: 4 },
        },
        Frame {
            generation: SessionId(42),
            sender: PlayerId(1),
            seq: 0,
            message: Message::Ping {
                nonce: 7,
                time_ms: 10,
            },
        },
        Frame {
            generation: SessionId(42),
            sender: PlayerId(2),
            seq: 0,
            message: Message::Pong {
                nonce: 7,
                host_ms: 11,
                client_ms: 10,
            },
        },
        Frame {
            generation: SessionId(42),
            sender: PlayerId(2),
            seq: 0,
            message: Message::Bye {
                reason: leave::QUIT,
            },
        },
        Frame {
            generation: SessionId(42),
            sender: PlayerId::NONE,
            seq: 0,
            message: Message::Vehicle {
                vehicle: 1,
                model: 3098136493,
                generation: 2,
                driver: PlayerId(1),
                seats: [Some(PlayerId(2)), None, None, None],
                origin: [10.0, 20.0, 3.0],
                origin_heading: 45.0,
                position: [11.0, 20.0, 3.0],
                velocity: [1.0, 0.0, 0.0],
                heading: 45.0,
                time_ms: 500,
            },
        },
    ];
    for frame in frames {
        let bytes = frame.encode().unwrap();
        assert!(bytes.len() <= MAX_DATAGRAM);
        assert_eq!(Frame::decode(&bytes).unwrap(), frame);
    }
}

#[test]
fn refuses_a_bad_magic_and_a_foreign_version() {
    let mut bytes = hello("test").encode().unwrap();
    bytes[0] = b'X';
    assert_eq!(Frame::decode(&bytes), Err(FrameError::BadMagic));
    let mut bytes = hello("test").encode().unwrap();
    bytes[4..6].copy_from_slice(&7u16.to_le_bytes());
    assert_eq!(Frame::decode(&bytes), Err(FrameError::Version(7)));
}

#[test]
fn refuses_a_declared_length_that_does_not_match() {
    let bytes = hello("test").encode().unwrap();
    let mut longer = bytes.clone();
    longer.push(0);
    assert!(matches!(
        Frame::decode(&longer),
        Err(FrameError::LengthMismatch { .. })
    ));
    let mut shorter = bytes;
    shorter.pop();
    assert!(matches!(
        Frame::decode(&shorter),
        Err(FrameError::LengthMismatch { .. })
    ));
}

#[test]
fn bounds_names_and_reasons() {
    assert_eq!(
        hello(&"a".repeat(MAX_NAME + 1)).encode(),
        Err(FrameError::FieldTooLong {
            field: "name",
            limit: MAX_NAME
        })
    );
    assert!(hello(&"я".repeat(12)).encode().is_ok());
    assert!(hello(&"я".repeat(13)).encode().is_err());
}

#[test]
fn refuses_non_finite_and_far_snapshots() {
    let mut frame = Frame {
        generation: SessionId(1),
        sender: PlayerId(1),
        seq: 1,
        message: Message::Snapshot {
            time_ms: 1,
            flags: 0,
            position: [0.0, 0.0, 0.0],
            velocity: [0.0, 0.0, 0.0],
            heading: 0.0,
        },
    };
    if let Message::Snapshot { position, .. } = &mut frame.message {
        position[0] = f32::NAN;
    }
    let bytes = frame.encode().unwrap();
    // Encoding writes the bits; the decoder is what rejects them.
    assert!(matches!(
        Frame::decode(&bytes),
        Err(FrameError::InvalidValue(_))
    ));
    if let Message::Snapshot { position, .. } = &mut frame.message {
        position[0] = 1.0e9;
    }
    let bytes = frame.encode().unwrap();
    assert!(matches!(
        Frame::decode(&bytes),
        Err(FrameError::InvalidValue(_))
    ));
}

#[test]
fn truncation_and_random_bytes_never_panic() {
    let full = hello("test").encode().unwrap();
    for length in 0..full.len() {
        let _ = Frame::decode(&full[..length]);
    }
    let mut rng = Rng::new(0x5EED);
    let mut bytes = [0u8; 256];
    for _ in 0..5_000 {
        let len = usize::try_from(rng.next_u32() % 256).unwrap();
        for byte in &mut bytes[..len] {
            *byte = rng.next_u32() as u8;
        }
        let _ = Frame::decode(&bytes[..len]);
    }
}

#[test]
fn sanitizes_a_name_to_the_wire_limit() {
    assert_eq!(sanitize_name("  ", PlayerId(2)), "player2");
    assert_eq!(sanitize_name("a\nb", PlayerId(2)), "a b");
    let long = "я".repeat(20);
    let short = sanitize_name(&long, PlayerId(2));
    assert!(short.len() <= MAX_NAME);
}
