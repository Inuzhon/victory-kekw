use super::*;

fn frame(seq: u32) -> Vec<u8> {
    seq.to_le_bytes().to_vec()
}

fn seq_of(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[test]
fn delivers_reordered_events_in_order_and_ignores_duplicates() {
    let mut inbox: Inbox<Vec<u8>> = Inbox::new();
    assert_eq!(inbox.accept(2, frame(2)), Vec::<Vec<u8>>::new());
    assert_eq!(inbox.accept(1, frame(1)), vec![frame(1), frame(2)]);
    assert_eq!(inbox.accept(2, frame(2)), Vec::<Vec<u8>>::new());
    assert_eq!(inbox.ack(), 2);
    assert_eq!(inbox.duplicates(), 1);
    assert_eq!(inbox.accept(3, frame(3)), vec![frame(3)]);
}

#[test]
fn refuses_a_gap_beyond_the_window() {
    let mut inbox: Inbox<Vec<u8>> = Inbox::with_window(4);
    assert_eq!(inbox.accept(5, frame(5)), Vec::<Vec<u8>>::new());
    assert_eq!(inbox.far_ahead(), 1);
    assert_eq!(inbox.ack(), 0);
}

#[test]
fn resends_until_acknowledged_then_stops() {
    let start = Instant::now();
    let mut outbox = Outbox::with_limits(4, Duration::from_millis(10), 5);
    let seq = outbox.push(start, frame).unwrap();
    assert_eq!(seq, 1);
    let mut sent = Vec::new();
    assert_eq!(outbox.due(start, &mut sent), Vec::<u32>::new());
    assert_eq!(sent, vec![frame(1)]);
    sent.clear();
    assert_eq!(
        outbox.due(start + Duration::from_millis(9), &mut sent),
        Vec::<u32>::new()
    );
    assert!(sent.is_empty());
    assert_eq!(
        outbox.due(start + Duration::from_millis(10), &mut sent),
        Vec::<u32>::new()
    );
    assert_eq!(sent, vec![frame(1)]);
    outbox.acknowledge(1);
    assert_eq!(outbox.pending(), 0);
    sent.clear();
    outbox.due(start + Duration::from_secs(1), &mut sent);
    assert!(sent.is_empty());
}

#[test]
fn expires_an_event_the_peer_never_acknowledges() {
    let start = Instant::now();
    let mut outbox = Outbox::with_limits(4, Duration::from_millis(1), 3);
    outbox.push(start, frame).unwrap();
    let mut sent = Vec::new();
    let mut expired = Vec::new();
    for step in 0..10 {
        expired = outbox.due(start + Duration::from_millis(step), &mut sent);
        if !expired.is_empty() {
            break;
        }
    }
    assert_eq!(expired, vec![1]);
    assert_eq!(outbox.pending(), 0);
}

#[test]
fn a_full_window_refuses_more_events() {
    let now = Instant::now();
    let mut outbox = Outbox::with_limits(2, RETRY, MAX_ATTEMPTS);
    assert!(outbox.push(now, frame).is_ok());
    assert!(outbox.push(now, frame).is_ok());
    assert_eq!(outbox.push(now, frame), Err(PushError::WindowFull));
}

#[test]
fn every_event_arrives_once_through_half_loss_and_reordering() {
    // A deterministic 50% loss link, exercised through the real outbox
    // and inbox, not a stub.
    let start = Instant::now();
    let mut outbox = Outbox::with_limits(32, Duration::from_millis(2), 100);
    let mut inbox: Inbox<Vec<u8>> = Inbox::with_window(32);
    let mut rng = 0x1234_5678u64;
    let mut random = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    for seq in 1..=20 {
        outbox
            .push(start, |numbered| {
                assert_eq!(numbered, seq);
                frame(numbered)
            })
            .unwrap();
    }
    let mut delivered = Vec::new();
    for step in 0..2_000u32 {
        let now = start + Duration::from_millis(u64::from(step));
        let mut wire = Vec::new();
        outbox.due(now, &mut wire);
        for bytes in wire {
            if random() % 2 == 0 {
                continue;
            }
            let seq = seq_of(&bytes);
            if random() % 4 == 0 {
                for ready in inbox.accept(seq, bytes.clone()) {
                    delivered.push(seq_of(&ready));
                }
            }
            for ready in inbox.accept(seq, bytes) {
                delivered.push(seq_of(&ready));
            }
        }
        // Acknowledgements are sent on a timer, not only when something
        // new arrives: a lost ack must be replaced by the next one.
        if step.is_multiple_of(5) && random() % 2 == 0 {
            outbox.acknowledge(inbox.ack());
        }
        if delivered.len() == 20 {
            break;
        }
    }
    assert_eq!(delivered, (1..=20).collect::<Vec<_>>());
    assert!(
        inbox.duplicates() >= 1 || outbox.resent() >= 1,
        "the loss model did not exercise a duplicate"
    );
}

#[test]
fn a_reset_starts_a_new_link_at_one() {
    let mut inbox: Inbox<Vec<u8>> = Inbox::new();
    inbox.accept(1, frame(1));
    inbox.accept(2, frame(2));
    inbox.reset();
    assert_eq!(inbox.ack(), 0);
    assert_eq!(inbox.accept(1, frame(1)), vec![frame(1)]);
}
