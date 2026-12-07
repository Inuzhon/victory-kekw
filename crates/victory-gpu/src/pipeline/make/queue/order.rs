use super::*;

impl Queue {
pub(crate) const fn new() -> Self {
    Self {
        screen: VecDeque::new(),
        early: VecDeque::new(),
        slow: VecDeque::new(),
        slow_now: 0,
        promotions_since_sweep: 0,
        requested: VecDeque::new(),
        unasked_now: 0,
        others_at: None,
        early_compute_now: 0,
        early_compute_cap: usize::MAX,
        compute_now: 0,
    }
}

/// How many slow pipelines may be made at once now.
pub(crate) fn slow_cap(&self) -> usize {
    if self.others_at.is_none_or(|at| at.elapsed() >= QUIET) { quiet_slow_limit() } else { slow_limit() }
}

/// Queues an unrequested pipeline or promotes one queued at creation.
/// Returns whether it is new to the queue, or `None` if nothing changed.
pub(crate) fn push(&mut self, p: &Arc<Pending>, priority: u8) -> Option<bool> {
    let slow = slow_limit() != usize::MAX
        && super::super::super::library::slow(&p.key)
        && !(p.screen && screen_early());
    self.push_as(p, priority, slow)
}

pub(crate) fn push_as(&mut self, p: &Arc<Pending>, priority: u8, slow: bool) -> Option<bool> {
    let prev = p.queue_state.load(Ordering::Relaxed);
    if prev >= priority {
        return None;
    }
    p.queue_state.store(priority, Ordering::Relaxed);
    if priority == REQUESTED || !slow {
        self.others_at = Some(Instant::now());
    }
    if p.screen && screens_first() && screen_early() {
        // In the screen list since its creation.
        if prev == NOT_QUEUED {
            self.screen.push_back(p.clone());
        }
    } else if priority == REQUESTED && p.waits_as_screen() {
        self.screen.push_back(p.clone());
    } else if priority == REQUESTED {
        self.requested.push_back(p.clone());
    } else if slow {
        self.slow.push_back(p.clone());
    } else {
        self.early.push_back(p.clone());
    }
    if prev == EARLY {
        self.promotions_since_sweep += 1;
    }
    Some(prev == NOT_QUEUED)
}

#[allow(dead_code)]
pub(crate) fn pop(&mut self, screens_only: bool, slow_limit: usize) -> Option<Arc<Pending>> {
    self.pop_in(screens_only, false, slow_limit)
}

/// As [`Queue::pop`]; `asked_only`: of what draws are waiting on alone
/// ([`asked_workers`]), never the early or slow lists.
pub(crate) fn pop_in(&mut self, screens_only: bool, asked_only: bool, slow_limit: usize) -> Option<Arc<Pending>> {
    // Requested work can keep stale early entries behind an unclaimed one.
    // Sweep on a worker, only after enough promotions to pay for this scan.
    let early_slots = self.early.len() + self.slow.len();
    if self.promotions_since_sweep != 0 && self.promotions_since_sweep >= early_slots.div_ceil(2) {
        let early = |p: &Arc<Pending>| p.queue_state.load(Ordering::Relaxed) == EARLY;
        self.early.retain(early);
        self.slow.retain(early);
        self.promotions_since_sweep = 0;
    }
    // An early entry can have been promoted and claimed already.
    // While early compute ones hold all they may, a graphics one only.
    let compute_free = self.early_compute_now < self.early_compute_cap;
    let unclaimed = |list: &mut VecDeque<Arc<Pending>>| {
        if compute_free {
            return std::iter::from_fn(|| list.pop_front()).find(|p| p.queue_state.load(Ordering::Relaxed) == EARLY);
        }
        let at = list.iter().position(|p| p.graphics.is_some() && p.queue_state.load(Ordering::Relaxed) == EARLY)?;
        list.remove(at)
    };
    let mut p = self.screen.pop_front();
    let mut unasked = false;
    if p.is_none() && !screens_only {
        if compute_first() && compute_ahead_places().is_none_or(|n| self.compute_now < n) {
            p = compute_ahead(&mut self.requested, super::super::super::library::slow_ms);
        }
        if p.is_none() {
            p = if most_dropped_first() { most_dropped(&mut self.requested) } else { newest(&mut self.requested) }
                .map(|p| quickest(&mut self.requested, p));
        }
        let free = keep_free() == 0 || self.unasked_now + keep_free() < GENERAL_WORKERS.load(Ordering::Relaxed);
        let mut early = p.is_none() && free && !asked_only;
        if early {
            p = unclaimed(&mut self.early);
            unasked = p.is_some();
        }
        if p.is_none() && free && !asked_only && self.slow_now < slow_limit {
            p = if hits_first() {
                shortest(&mut self.slow, super::super::super::library::slow_ms)
            } else if longest_first() {
                longest(&mut self.slow, super::super::super::library::slow_ms)
            } else {
                unclaimed(&mut self.slow)
            };
            if let Some(p) = &p {
                p.was_slow.store(true, Ordering::Relaxed);
                self.slow_now += 1;
                unasked = true;
            }
        }
        early &= p.is_some();
        if let Some(p) = p.as_ref().filter(|p| early && p.graphics.is_none() && self.early_compute_cap != usize::MAX) {
            p.was_early_compute.store(true, Ordering::Relaxed);
            self.early_compute_now += 1;
        }
    }
    let p = p?;
    if unasked && keep_free() > 0 {
        p.was_unasked.store(true, Ordering::Relaxed);
        self.unasked_now += 1;
    }
    p.queue_state.store(MAKING, Ordering::Relaxed);
    if p.graphics.is_none() && compute_ahead_places().is_some() {
        self.compute_now += 1;
    }
    Some(p)
}
}
