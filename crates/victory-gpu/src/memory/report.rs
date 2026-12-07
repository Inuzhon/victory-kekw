use super::*;

impl Memory {
/// The structures named in a list's upload memory around `address`
/// (instances of a top-level build: a structure's address is their last
/// 8 bytes): the first page of each.
pub(crate) fn named_in_upload(&mut self, address: u64) {
    let Some((from, len)) = crate::upload::block(address as usize) else {
        return;
    };
    // SAFETY: the block is handed out and stays mapped; the title wrote
    // it before it recorded the dispatch.
    let words = unsafe { std::slice::from_raw_parts(from as *const u64, len / 8) };
    let mut seen = std::collections::HashSet::new();
    for &word in words {
        if word & 0xFF == 0 && (1 << 32..1 << 37).contains(&word) && seen.insert(word / PAGE) && self.map(word / PAGE) {
            let page = word / PAGE;
            self.bring(page, page + 1);
        }
    }
}

/// A small title buffer whose results come back, if its pages are
/// windows of title memory itself (or a copy of the buffer's own).
pub(crate) fn small(&mut self, list: &HostList, start: u64, len: u64) {
    let mut at = start;
    while at < start + len {
        let page = at / PAGE;
        let n = ((page + 1) * PAGE).min(start + len) - at;
        self.map(page);
        if let Some(k) = self.copy_of(page)
            && !self.pages.contains_key(&page)
        {
            self.copies[k].refresh(list, at, n);
            self.copies[k].shader_writes(list, at, n, 1);
            self.stats.back += 1;
        }
        at += n;
    }
}

/// Every copy is brought up to date when `list` is submitted, after what
/// it deferred so far (once until a copy of the title's intervenes).
pub(crate) fn bring_up(&self, list: &HostList) {
    let _timed = timing::Timed::new(&timing::BRING_UP);
    let (start, len) = self.directory.1.span();
    self.directory.1.refresh(list, start, len);
    for shadow in &self.copies {
        let (start, len) = shadow.span();
        shadow.refresh(list, start, len);
    }
}

/// Every ten seconds or so, what was used.
pub(crate) fn report(&mut self) {
    let now = std::time::Instant::now();
    let (since, frame) = *self.stats.from.get_or_insert((now, self.frame));
    if now.duration_since(since).as_secs_f64() < 10.0 {
        return;
    }
    let frames = self.frame.wrapping_sub(frame).max(1) as f64;
    let s = std::mem::take(&mut self.stats);
    let (on_card, spilled, most) = crate::shadow::arena_bytes();
    let ms = |(_, nanos): (u64, u64)| nanos as f64 / 1e6 / frames;
    let calls = |(calls, _): (u64, u64)| calls as f64 / frames;
    let (ready, wait, another, land, bring_up) = (
        timing::take(&timing::READY),
        timing::take(&timing::WAIT),
        timing::take(&timing::ANOTHER),
        timing::take(&timing::LAND),
        timing::take(&timing::BRING_UP),
    );
    tracing::info!(
        "title memory by address: {} pages ({} MB) in {} arenas ({} MB on the card of at most {}, {} MB in shared memory), {} copies in all; per frame {:.0} dispatches that read, {:.0} that build, \
         {:.1} pages that had no copy, {:.1} pages turned down, {:.1} results brought back; {:.0} pages looked at, {:.1} KB changed, \
         {:.1} packed structures ({} there), {:.2} ms ({:.2} ms asking the write watch), {:.1} looks put off; the mutex held {:.2} ms and waited for {:.2} ms over all threads; {} windows; since the last line {} KB of packed structures came and {} of them went, \
         and pages for constants {}, views written {}, others {}, upload memory {}, faults in all {}; \
         timings per frame: {:.3} ms in ready over {:.0} calls, of it {:.3} ms waiting for the lock ({:.1} waits), \
         {:.3} ms making arenas ({:.2} tried), {:.3} ms in bring-ups ({:.1}), {:.3} ms landing at submissions ({:.0})",
        self.pages.len(),
        (self.pages.len() as u64 * PAGE) >> 20,
        self.arenas.len(),
        on_card >> 20,
        most >> 20,
        spilled >> 20,
        self.copies.len(),
        s.uses[0] as f64 / frames,
        s.uses[1] as f64 / frames,
        s.faults as f64 / frames,
        s.unknown as f64 / frames,
        s.back as f64 / frames,
        s.looked as f64 / frames,
        s.changed as f64 / 1024.0 / frames,
        s.packed as f64 / frames,
        self.packed.len(),
        s.micros as f64 / 1000.0 / frames,
        s.asked as f64 / 1000.0 / frames,
        s.put_off as f64 / frames,
        HELD.swap(0, Relaxed) as f64 / 1e6 / frames,
        WAITED.swap(0, Relaxed) as f64 / 1e6 / frames,
        self.windows,
        s.packed_bytes >> 10,
        s.gone,
        s.came[0],
        s.came[1],
        s.came[2],
        s.came[3],
        self.fault_held.len(),
        ms(ready),
        calls(ready),
        ms(wait),
        calls(wait),
        ms(another),
        calls(another),
        ms(bring_up),
        calls(bring_up),
        ms(land),
        calls(land)
    );
    self.stats.from = Some((now, self.frame));
}
}
