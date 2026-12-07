use super::*;

impl Host {
/// Runs closed lists and waits for them, and with [`late`] for
/// everything sent to the card before them, which is settled first.
pub(crate) fn execute(&self, runs: &[&HostList]) {
    // Behind what the title's queues were given before it.
    crate::queue::before_sync();
    let _ = self.submit(runs, &[], false, false);
}

/// Runs a closed internal upload-only host list synchronously without
/// draining title queues (`queue::before_sync`), so it is deadlock-safe
/// when invoked from `VICTORY_THIN=1` worker threads. Settles in-flight
/// GPU work and waits for the upload list's fence before returning.
pub(crate) fn execute_sync_internal(&self, list: &HostList) {
    let _ = self.submit(&[list], &[], false, false);
}

/// Probe only (`upscaler-check --combined`, `VICTORY_CHECK_SR_ASYNC=1`):
/// a closed list of raw barriers and SDK calls goes to the direct queue
/// behind everything sent before it and is not waited for; `fence` is
/// signalled with `value` once it has run. No host state tracking or
/// settling applies: the caller keeps the list's resources alive and
/// waits for `value` before resetting the list or releasing them. Later
/// work on the same queue (the compositor's present) runs after it.
pub(crate) fn execute_unwaited(&self, list: &HostList, fence: &ID3D12Fence, value: u64) -> windows::core::Result<()> {
    // One sender at a time, as for every other submission to this queue.
    let _order = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: a closed list on our queue; the caller keeps it and what it names alive until `value`.
    unsafe {
        self.queue.ExecuteCommandLists(&[Some(list.list.cast()?)]);
        // Execution has already been submitted. Returning an error here
        // would let the caller release resources without a completion
        // marker. Use the host's fatal GPU path; do not unwind teardown.
        if let Err(e) = self.queue.Signal(fence, value) {
            fail(format_args!("combined SR: queue Signal({value}) failed after submission: {e}"));
        }
        Ok(())
    }
}

/// A queue's submission with [`late`]: the host lists `lists`, taken
/// from the title's, go to the card in `order` and are not waited for.
/// They join the line of flights and are settled, with the others in
/// the air, at the next point where what they do can be observed
/// ([`late`] lists those points); their host lists are reset and kept
/// for reuse then, as a queue does for the lists it ran.
pub(crate) fn execute_late(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>) {
    self.execute_parts(lists, order, &[]);
}

/// [`Host::execute_late`] of parts of submissions in one: another begins
/// at each place of `order` in `parts` ([`joins`]).
pub(crate) fn execute_parts(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>, parts: &[usize]) {
    if order.is_empty() {
        crate::list::recycle(lists, &order);
        return;
    }
    let _zone = victory_trace::tracy_zone!("Prepare D3D12 submission");
    late_threads();
    if let Some(cut) = {
        let runs: Vec<&HostList> = order.iter().map(|&i| lists[i].host()).collect();
        card_steps::cut_for(&runs).or_else(|| free_cut(&runs)).or_else(|| cut_waiting(&runs, parts))
    } {
        match split(lists, order, cut) {
            Ok([(lists, order), (more, behind)]) => {
                let first: Vec<usize> = parts.iter().copied().filter(|&p| p < cut).collect();
                let second: Vec<usize> = parts.iter().filter(|&&p| p > cut).map(|p| p - cut).collect();
                self.execute_parts(lists, order, &first);
                self.execute_parts(more, behind, &second);
            }
            Err((lists, order)) => self.send_late(lists, order, parts),
        }
        return;
    }
    self.send_late(lists, order, parts);
}
}
