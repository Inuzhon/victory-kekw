use super::*;

impl<'a> Lower<'a> {
/// Writes to buffers made before are seen, by every group, before those made after.
pub(crate) fn memory_fence(&mut self) {
    let (mode, void) = (self.s.m.i32(2), self.s.t.void);
    self.s.op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
}

/// A thread-group barrier with a global UAV fence (`dx.op.barrier` mode `1 | 2`): orders
/// cross-half UAV writes before subsequent UAV loads when a console wave64 runs as 32-lane
/// host waves.
pub(crate) fn uav_sync(&mut self) {
    let mode = if super::super::group_sync() == 0 { 2 } else { 1 | 2 };
    if mode & 1 != 0 {
        #[cfg(test)]
        {
            self.group_barriers += 1;
        }
    }
    let (mode, void) = (self.s.m.i32(mode), self.s.t.void);
    self.s
        .op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
}

/// The two host waves of a console wave meet (a group barrier with a shared-memory
/// fence): LDS writes before are seen by reads after.
pub(crate) fn lds_meeting(&mut self) {
    if self.half_meet {
        self.cur = self.order_waves(self.cur, self.reached_by_group());
    } else {
        self.meet();
    }
}
}
