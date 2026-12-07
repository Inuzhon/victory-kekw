use super::super::*;
use super::*;

impl Seen {
pub(crate) fn why(&self) -> &'static str {
    if self.host { READ_ON_CPU } else { REFRESHED }
}

/// The same with both spans, once for each.
#[cfg(feature = "diagnostics")]
pub(crate) fn named(&self) -> &'static str {
    static NAMED: Mutex<Option<std::collections::HashMap<Seen, &'static str>>> = Mutex::new(None);
    let mut named = NAMED.lock().unwrap_or_else(|e| e.into_inner());
    let named = named.get_or_insert_with(Default::default);
    if let Some(why) = named.get(self) {
        return why;
    }
    if named.len() >= 256 {
        return self.why();
    }
    let (start, len) = self.copy;
    let why = if self.host {
        format!("{READ_ON_CPU}; the copy into {start:#x}+{len:#x}")
    } else {
        let (other, other_len) = self.other;
        format!("{REFRESHED}; the copy into {start:#x}+{len:#x}, the one refreshed {other:#x}+{other_len:#x}")
    };
    let why: &'static str = Box::leak(why.into_boxed_str());
    named.insert(*self, why);
    why
}
}


impl Slots {
/// By the sender ([`crate::host::off_line`], from Biskwit/VIctory-reloaded
/// 821867c), on the threads of the heaps' records, which it has just
/// waited for, not on those the line's thread puts title bytes under
/// flights' writes with: those were 1.4 ms a frame longer beside the
/// sender's slots (split-now-off-1..3). (11,000 slots a frame in a
/// street, two descriptors each: on several threads, a slot always on
/// the same one, in the steps' order.)
pub(crate) fn write(self) {
    let Slots { ops, between, parts } = self;
    // SAFETY: a live buffer.
    let buffer_gpu = unsafe { between.GetGPUVirtualAddress() };
    crate::land::each_view(true, parts, &|part| {
        crate::descriptor::constant_slots_batch(
            &between,
            buffer_gpu,
            ops.iter()
                .copied()
                .filter(|&(_, index, _, _)| index as usize / 4 % parts == part),
        );
    });
}
}


impl Taken {
pub(crate) fn list(&self) -> &HostList {
    &self.own.list
}

/// The slots left for later, to write before the submission's lists go
/// to the queue.
pub(crate) fn slots(&mut self) -> Option<Slots> {
    self.slots.take()
}

/// Whether step `i` of `list` is done by this.
pub(crate) fn takes(&self, list: &HostList, i: usize) -> bool {
    self.steps.contains(&(std::ptr::from_ref(list) as usize, i))
}

/// The fills done when the card gets to the submission ([`put_off`]).
pub(crate) fn put_off(&self) -> Vec<(usize, usize, usize)> {
    self.put_off.clone()
}

pub(crate) fn copied(&self) -> impl Iterator<Item = Writer> {
    self.copied.iter().map(|(shadow, from, to)| Writer {
        shadow: Some(shadow.clone()),
        from: *from,
        to: *to,
        copy: true,
    })
}

/// The submission has run and landed: the list and its buffer are free.
pub(crate) fn landed(self) {
    if super::late::on() {
        if let Some(back) = &self.own.back {
            super::late::landed(&self.sent, back);
        }
        super::late::landed_cpu(&self.cpu);
    }
    // The host copies its steps held go; its commands stay until the
    // next use resets it.
    self.own.list.deferred().clear();
    POOL.lock().unwrap_or_else(|e| e.into_inner()).push(self.own);
}
}
