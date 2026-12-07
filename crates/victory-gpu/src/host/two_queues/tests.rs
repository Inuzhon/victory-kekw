use super::*;

fn ask(number: u64, title: Option<u32>) -> Ask<'static> {
    Ask {
        number,
        title,
        holds: 0,
        card: false,
        steps: false,
        tiles: false,
        textures: &[],
        after: 0,
    }
}

const DIRECT: Option<u32> = Some(0);
const COMPUTE_QUEUE: Option<u32> = Some(COMPUTE);

/// The title's direct and copy queues stay on the direct queue, its
/// compute queues go to the compute queue; each queue counts its own
/// values, and nothing waits where nothing is shared.
#[test]
fn queues_are_kept_apart_and_count_their_own_values() {
    let mut plan = Plan::default();
    let a = plan.place(&ask(1, DIRECT), 0);
    let b = plan.place(&ask(2, COMPUTE_QUEUE), 0);
    let c = plan.place(&ask(3, Some(3)), 0);
    let d = plan.place(&ask(4, COMPUTE_QUEUE), 0);
    assert_eq!((a.engine, a.value, a.wait), (Engine::Direct, 1, None));
    assert_eq!((b.engine, b.value, b.wait), (Engine::Compute, 1, None));
    assert_eq!((c.engine, c.value), (Engine::Direct, 2));
    assert_eq!((d.engine, d.value, d.wait), (Engine::Compute, 2, None));
}

/// A texture named on both queues: the second comes behind the first,
/// on the other queue; on the same queue the order is the queue's.
#[test]
fn a_texture_shared_between_the_queues_is_waited_for() {
    let mut plan = Plan::default();
    let t = [0x1000usize];
    plan.place(&Ask { textures: &t, ..ask(1, DIRECT) }, 0);
    plan.place(&Ask { textures: &t, ..ask(2, DIRECT) }, 0);
    let c = plan.place(&Ask { textures: &t, ..ask(3, COMPUTE_QUEUE) }, 0);
    assert_eq!(c.wait, Some((2, Why::Texture)));
    let d = plan.place(&Ask { textures: &t, ..ask(4, DIRECT) }, 0);
    assert_eq!((d.engine, d.wait), (Engine::Direct, Some((1, Why::Texture))));
    let e = plan.place(&Ask { textures: &t, ..ask(5, DIRECT) }, 0);
    assert_eq!(e.wait, None, "named last on the same queue");
}

/// A wait for a value the queue waits behind already is left out, and so
/// is one for a submission that has finished.
#[test]
fn waits_are_only_put_where_they_are_new() {
    let mut plan = Plan::default();
    let (t, u) = ([1usize], [2usize]);
    plan.place(&Ask { textures: &t, ..ask(1, DIRECT) }, 0);
    plan.place(&Ask { textures: &u, ..ask(2, DIRECT) }, 0);
    let c = plan.place(&Ask { textures: &u, ..ask(3, COMPUTE_QUEUE) }, 0);
    assert_eq!(c.wait, Some((2, Why::Texture)));
    // Texture 1 was last named by the direct queue's 1: behind it already.
    let d = plan.place(&Ask { textures: &t, ..ask(4, COMPUTE_QUEUE) }, 0);
    assert_eq!(d.wait, None);
    plan.place(&Ask { textures: &t, ..ask(5, DIRECT) }, 0);
    // Submission 5 has finished: nothing to wait for.
    let f = plan.place(&Ask { textures: &t, ..ask(6, COMPUTE_QUEUE) }, 5);
    assert_eq!(f.wait, None);
}

/// Copies in the card's memory chain the queues: a submission with them
/// comes behind the other queue's last one with them, not behind the rest.
#[test]
fn copies_in_the_cards_memory_are_sent_in_one_order() {
    let mut plan = Plan::default();
    plan.place(&Ask { card: true, ..ask(1, DIRECT) }, 0);
    plan.place(&ask(2, DIRECT), 0);
    let c = plan.place(&Ask { card: true, ..ask(3, COMPUTE_QUEUE) }, 0);
    assert_eq!(c.wait, Some((1, Why::Card)));
    let d = plan.place(&ask(4, COMPUTE_QUEUE), 0);
    assert_eq!(d.wait, None);
    let e = plan.place(&Ask { card: true, ..ask(5, DIRECT) }, 0);
    assert_eq!(e.wait, Some((1, Why::Card)), "behind the compute queue's first, its only one with copies");
}

/// Steps on the card, tile mappings and submissions of ours come behind
/// everything the other queue was given.
#[test]
fn steps_tiles_and_ours_wait_for_everything_before() {
    let mut plan = Plan::default();
    plan.place(&ask(1, COMPUTE_QUEUE), 0);
    plan.place(&ask(2, COMPUTE_QUEUE), 0);
    let s = plan.place(&Ask { steps: true, ..ask(3, DIRECT) }, 0);
    assert_eq!(s.wait, Some((2, Why::Steps)));
    plan.place(&ask(4, COMPUTE_QUEUE), 0);
    let o = plan.place(&ask(5, None), 0);
    assert_eq!((o.engine, o.wait), (Engine::Direct, Some((3, Why::Ours))));
    plan.place(&ask(6, DIRECT), 0);
    let t = plan.place(&Ask { tiles: true, ..ask(7, COMPUTE_QUEUE) }, 0);
    assert_eq!(t.wait, Some((3, Why::Tiles)));
}

/// A wait for a memory value passed because a flight will write it: behind
/// that flight if it is on the other queue, nothing if it is on the same
/// one or has finished.
#[test]
fn a_value_a_flight_writes_is_waited_for_on_the_other_queue() {
    let mut plan = Plan::default();
    plan.place(&ask(1, DIRECT), 0);
    plan.place(&ask(2, COMPUTE_QUEUE), 0);
    plan.place(&ask(3, DIRECT), 0);
    let a = plan.place(&Ask { after: 1, ..ask(4, COMPUTE_QUEUE) }, 0);
    assert_eq!(a.wait, Some((1, Why::Value)));
    let b = plan.place(&Ask { after: 2, ..ask(5, COMPUTE_QUEUE) }, 0);
    assert_eq!(b.wait, None, "the same queue");
    let c = plan.place(&Ask { after: 4, ..ask(6, DIRECT) }, 4);
    assert_eq!(c.wait, None, "finished");
    let d = plan.place(&Ask { after: 5, ..ask(7, DIRECT) }, 4);
    assert_eq!(d.wait, Some((3, Why::Value)));
}

/// A compute submission whose lists hold what a compute list cannot stays
/// on the direct queue; one that names a texture in a drawing state has
/// that state moved on the direct queue first, behind everything there.
#[test]
fn what_a_compute_list_cannot_hold_keeps_it_on_the_direct_queue() {
    let mut plan = Plan::default();
    plan.place(&ask(1, DIRECT), 0);
    for holds in [STATE, TWINS, STATE | READ] {
        let p = plan.place(&Ask { holds, ..ask(2, COMPUTE_QUEUE) }, 0);
        assert_eq!(p.engine, Engine::Direct);
    }
    let r = plan.place(&Ask { holds: READ, ..ask(3, COMPUTE_QUEUE) }, 0);
    assert_eq!((r.engine, r.wait), (Engine::Compute, None));
    let n = plan.place(&Ask { holds: NOW, ..ask(4, COMPUTE_QUEUE) }, 0);
    // Direct: 1, then the three kept, then the handoff's own signal.
    assert_eq!((n.engine, n.wait), (Engine::Compute, Some((5, Why::Handoff))));
    let after = plan.place(&ask(5, DIRECT), 0);
    assert_eq!(after.value, 6);
}

/// The states a list begins and ends a texture with: the compute ones
/// pass, the pixel shader's read alone is a read, anything else drawing.
#[test]
fn states_are_sorted_into_what_a_compute_list_may_name() {
    assert_eq!(holds_of(0x8, 0x40), 0);
    assert_eq!(holds_of(0x40 | 0x80, 0x8), READ);
    assert_eq!(holds_of(0x4, 0x40), STATE);
    assert_eq!(holds_of(0x20 | 0x40 | 0x80, 0x40), STATE);
    assert_eq!(holds_of(0x0, 0x800), 0);
}
