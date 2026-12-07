use super::*;

impl SharedTables {
pub(super) fn this_frame(&mut self, frame: u64) {
    if self.frame != frame {
        self.frame = frame;
        self.made.clear();
        self.same.clear();
        self.unparked(None);
    }
}

/// Moves the parked runs of one title heap and host heap (of all for
/// `None`) to `gone`; whether there were any.
pub(super) fn unparked(&mut self, heap: Option<(usize, u64)>) -> bool {
    if self.parked == 0 {
        return false;
    }
    let before = self.gone.len();
    let (made, same, gone) = (&mut self.made, &mut self.same, &mut self.gone);
    self.held.retain(|&(at, id, first), &mut (n, users, key)| {
        if users > 0 || heap.is_some_and(|h| h != (at, id)) {
            return true;
        }
        if made.get(&((at, key), id)) == Some(&first) {
            made.remove(&((at, key), id));
        }
        if same.get(&(at, id, key.1, key.2)) == Some(&first) {
            same.remove(&(at, id, key.1, key.2));
        }
        gone.push((at, id, first, n));
        false
    });
    let taken = self.gone.len() - before;
    self.parked -= taken as u32;
    taken > 0
}

/// The first slot of the table made this frame for `key`, now used by
/// one list more.
pub(super) fn found(&mut self, frame: u64, key: FreshKey, id: u64) -> Option<u32> {
    self.this_frame(frame);
    let first = *self.made.get(&(key, id))?;
    self.used(key.0, id, first)
}

/// The first slot of a run made this frame from the records `contents`
/// of `n` slots in title heap `heap` and host heap `id`, at any table,
/// now used by one list more.
pub(super) fn found_same(&mut self, frame: u64, heap: usize, id: u64, n: u32, contents: u64) -> Option<u32> {
    self.this_frame(frame);
    let first = *self.same.get(&(heap, id, n, contents))?;
    self.used(heap, id, first)
}

pub(super) fn used(&mut self, heap: usize, id: u64, first: u32) -> Option<u32> {
    let users = &mut self.held.get_mut(&(heap, id, first))?.1;
    if *users == 0 {
        self.parked -= 1;
    }
    *users += 1;
    Some(first)
}

pub(super) fn added(&mut self, frame: u64, key: FreshKey, id: u64, first: u32, n: u32) {
    self.this_frame(frame);
    self.made.insert((key, id), first);
    self.same.insert((key.0, id, key.1.1, key.1.2), first);
    self.held.insert((key.0, id, first), (n, 1, key.1));
}

/// One list less uses the run at `first`: its slot count once none does
/// and it is not parked.
pub(super) fn dropped(&mut self, heap: usize, id: u64, first: u32, park: bool) -> Option<u32> {
    let held = self.held.get_mut(&(heap, id, first))?;
    held.1 -= 1;
    if held.1 > 0 {
        return None;
    }
    // Still the run a list asking for this table would find.
    if park && self.made.get(&((heap, held.2), id)) == Some(&first) {
        self.parked += 1;
        return None;
    }
    let (n, _, key) = self.held.remove(&(heap, id, first))?;
    if self.made.get(&((heap, key), id)) == Some(&first) {
        self.made.remove(&((heap, key), id));
    }
    if self.same.get(&(heap, id, key.1, key.2)) == Some(&first) {
        self.same.remove(&(heap, id, key.1, key.2));
    }
    Some(n)
}

pub(super) fn find(key: FreshKey, id: u64) -> Option<u32> {
    let mut guard = SHARED_TABLES.lock().unwrap_or_else(|e| e.into_inner());
    let shared = guard.get_or_insert_with(Default::default);
    let found = shared.found(crate::frame::current(), key, id);
    let gone = std::mem::take(&mut shared.gone);
    drop(guard);
    Self::give_back(gone);
    found
}

pub(super) fn find_same(heap: usize, id: u64, n: u32, contents: u64) -> Option<u32> {
    let mut guard = SHARED_TABLES.lock().unwrap_or_else(|e| e.into_inner());
    let shared = guard.get_or_insert_with(Default::default);
    let found = shared.found_same(crate::frame::current(), heap, id, n, contents);
    let gone = std::mem::take(&mut shared.gone);
    drop(guard);
    Self::give_back(gone);
    found
}

pub(super) fn add(key: FreshKey, id: u64, first: u32, n: u32) {
    let mut guard = SHARED_TABLES.lock().unwrap_or_else(|e| e.into_inner());
    let shared = guard.get_or_insert_with(Default::default);
    shared.added(crate::frame::current(), key, id, first, n);
    let gone = std::mem::take(&mut shared.gone);
    drop(guard);
    Self::give_back(gone);
}

/// Runs parked in past frames go back.
pub(super) fn give_back(gone: Vec<(usize, u64, u32, u32)>) {
    for (heap, id, first, n) in gone {
        crate::descriptor::release_dynamic(heap, id, first, n, true);
    }
}

/// The runs parked in the title heap at `heap` go back to `host`, its
/// host heap; whether there were any.
pub(super) fn unpark(heap: usize, host: &crate::descriptor::host::HostHeap) -> bool {
    let mut guard = SHARED_TABLES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(shared) = guard.as_mut() else {
        return false;
    };
    let before = shared.gone.len();
    if !shared.unparked(Some((heap, host.id()))) {
        return false;
    }
    let ours = shared.gone.split_off(before);
    drop(guard);
    for (_, id, first, n) in ours {
        host.release(id, first, n, true);
    }
    true
}

pub(super) fn let_go(heap: usize, id: u64, first: u32, retire_resources: bool) {
    let n = SHARED_TABLES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|shared| shared.dropped(heap, id, first, park_tables()));
    if let Some(n) = n {
        crate::descriptor::release_dynamic(heap, id, first, n, retire_resources);
    }
}
}
