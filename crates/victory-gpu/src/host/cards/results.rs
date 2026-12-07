use super::super::*;

impl Host {
/// With [`relay`]: whether the compare's result area is half taken by
/// plans in the air. It starts from the beginning only when no plan is
/// out, so the caller lets the flights land first.
pub(crate) fn card_results_low(&self) -> bool {
    let Some(shared) = CARD_SHARED.get() else {
        return false;
    };
    CARD_WORK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|work| u64::from(work.taken) * 8 > shared.differs.2)
}

/// The plan's submission has run and its results were read
/// ([`Host::card_back`]): its lists are free for the next plan. Called
/// when nothing of ours is on the card, so the compare's results start
/// from the beginning again.
pub(crate) fn card_done(&self, plan: CardPlan) {
    if let Some(slot) = plan.upload_slot {
        upq::give_back(slot);
    }
    if let Some(looks) = plan.looks {
        looks.read();
    }
    if let Some(memory) = plan.sends {
        send::give_back(memory);
    }
    let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(work) = work.as_mut() else {
        return;
    };
    for (check, list) in plan.lists {
        if check { work.check.push(list) } else { work.sync.push(list) }
    }
    // Its captured pieces are merged (or it never ran).
    if let Some((_, run)) = plan.capture {
        work.ring.give_back(run);
    }
    work.out = work.out.saturating_sub(1);
    // With the relay other plans may be on the card, their results
    // not read yet: the area starts again only when none is out.
    if !relay() || work.out == 0 {
        work.taken = 0;
        work.jobs_taken = 0;
    }
}
}
