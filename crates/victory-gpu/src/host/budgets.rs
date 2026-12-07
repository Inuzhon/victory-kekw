use super::*;

impl Budget {
pub(super) fn new() -> Option<Budget> {
    if !budget_pack() {
        let (b, d) = host()?.shared_buffer(BUDGET_SLOT)?;
        return Some(Budget::Own(b, d as usize));
    }
    let mut slabs = BUDGET_SLABS.lock().unwrap_or_else(|e| e.into_inner());
    if slabs.1.is_empty() {
        let (buffer, data) = host()?.shared_buffer(BUDGET_SLAB)?;
        name(&buffer, || "indirect budgets".into());
        let at = slabs.0.len();
        slabs.0.push((buffer, data as usize));
        // Taken from the end: the buffer's first slot first.
        slabs.1.extend((0..BUDGET_SLAB / BUDGET_SLOT).rev().map(|k| (at, k * BUDGET_SLOT)));
    }
    let (slab, offset) = slabs.1.pop()?;
    let (buffer, data) = &slabs.0[slab];
    let (buffer, data) = (buffer.clone(), data + offset as usize);
    drop(slabs);
    // A slot given back holds its last list's words: zeroed, as a new
    // buffer is.
    // SAFETY: the slot's 256 mapped bytes, ours alone now (its last
    // list's submissions have run).
    unsafe { std::ptr::write_bytes(data as *mut u8, 0, BUDGET_SLOT as usize) };
    Some(Budget::Packed(BudgetSlot { buffer, slab, offset, data }))
}

/// The mapped address of the budget's first word.
pub(super) fn data(&self) -> usize {
    match self {
        Budget::Own(_, data) => *data,
        Budget::Packed(slot) => slot.data,
    }
}

/// The buffer that holds the budget, and where in it.
pub(super) fn place(&self) -> (&ID3D12Resource, u64) {
    match self {
        Budget::Own(buffer, _) => (buffer, 0),
        Budget::Packed(slot) => (&slot.buffer, slot.offset),
    }
}
}


impl<T> Spare<T> {
pub(super) const fn new() -> Self {
    Spare { kept: Vec::new(), bytes: 0, low: 0 }
}

/// A kept thing of `size` bytes, the one given last.
pub(super) fn take(&mut self, size: u64) -> Option<T> {
    self.take_if(size, |_| true)
}

/// A kept thing of `size` bytes matching `pred`, the one given last.
pub(super) fn take_if(&mut self, size: u64, pred: impl Fn(&T) -> bool) -> Option<T> {
    let at = self.kept.iter().rposition(|(t, s)| *s == size && pred(t))?;
    self.bytes -= size;
    self.low = self.low.min(self.bytes);
    Some(self.kept.remove(at).0)
}

/// With [`allocator_trim`]: takes out the oldest things kept, up to the
/// fewest bytes kept since the last trim (none of those was asked for in
/// all that time), to be freed. The first trim knows no window yet and
/// takes nothing.
pub(super) fn trim(&mut self) -> Vec<(T, u64)> {
    self.trim_above(0)
}

/// As [`Spare::trim`], keeping at least `floor` bytes warm.
pub(super) fn trim_above(&mut self, floor: u64) -> Vec<(T, u64)> {
    let mut out = Vec::new();
    let mut left = self.low.saturating_sub(floor);
    while let Some(at) = self.kept.iter().position(|(_, s)| *s <= left) {
        let (thing, size) = self.kept.remove(at);
        left -= size;
        self.bytes -= size;
        out.push((thing, size));
    }
    self.low = self.bytes;
    out
}

/// Release the oldest prefix down to the pressure limit. Preserve the
/// most recently returned chunks and their order for exact-size reuse.
pub(super) fn trim_to(&mut self, most: u64) -> Vec<(T, u64)> {
    if self.bytes <= most { return Vec::new(); }
    if most == 0 {
        self.bytes = 0;
        self.low = 0;
        return std::mem::take(&mut self.kept);
    }
    let mut count = 0;
    for (_, size) in &self.kept {
        self.bytes -= size;
        count += 1;
        if self.bytes <= most { break; }
    }
    self.low = self.low.min(self.bytes);
    self.kept.drain(..count).collect()
}

/// Keeps `thing` (`size` bytes) unless that takes the kept bytes past
/// `most`: then it comes back.
pub(super) fn give(&mut self, thing: T, size: u64, most: u64) -> Option<T> {
    if self.bytes + size > most {
        return Some(thing);
    }
    self.bytes += size;
    self.kept.push((thing, size));
    None
}
}
