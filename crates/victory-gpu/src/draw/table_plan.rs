use super::*;

impl TablePlan {
pub(crate) fn new(used: &[UsedResource], indexed: &[RootIndexedView]) -> Self {
    let mut slots: Vec<_> = used
        .iter()
        .filter(|u| u.root == RootType::Table)
        .map(|u| u.slot)
        .collect();
    slots.sort_unstable();
    slots.dedup();
    let mut groups: Vec<_> = slots
        .iter()
        .map(|&slot| TableGroup {
            slot,
            has_cbv: false,
            has_uav: false,
            max_dword: 0,
            entries: Vec::new(),
            by_descriptor: Vec::new(),
            indexed: indexed.iter().filter(|v| v.table_slot == slot).copied().collect(),
        })
        .collect();
    let mut direct = Vec::new();
    for &u in used.iter().filter(|u| u.root == RootType::Table) {
        let i = slots
            .binary_search(&u.slot)
            .expect("table slot collected from these declarations");
        let group = &mut groups[i];
        group.has_cbv |= u.kind == ResourceType::Cbv;
        group.has_uav |= u.kind == ResourceType::Uav;
        group.max_dword = group.max_dword.max(u.table_offset_dwords);
        direct.push((i, group.entries.len()));
        group
            .by_descriptor
            .push((u.table_offset_dwords / 8, group.entries.len()));
        group.entries.push(u);
    }
    for group in &mut groups {
        group.by_descriptor.sort_unstable();
        group.by_descriptor.dedup_by_key(|item| item.0);
    }
    Self { groups, direct }
}
}


impl TableGroup {
pub(super) fn entry(&self, descriptor: u32) -> Option<&UsedResource> {
    let i = self
        .by_descriptor
        .binary_search_by_key(&descriptor, |item| item.0)
        .ok()?;
    Some(&self.entries[self.by_descriptor[i].1])
}

pub(super) fn needs_snapshot(&self, heap: &crate::descriptor::Heap, host_count: u32, table: u64) -> bool {
    let index_at = |dword: u32| {
        table
            .checked_add(u64::from(dword) * 4)
            .and_then(|end| heap.index(end))
    };
    match index_at(self.max_dword) {
        Some(i) => i >= host_count,
        None => self
            .entries
            .iter()
            .any(|u| index_at(u.table_offset_dwords).is_some_and(|i| i >= host_count)),
    }
}
}


impl ReadyReader {
#[inline]
pub(super) fn same_reader(&self, other: &Self) -> bool {
    self.plan == other.plan
        && self.direct_len == other.direct_len
        && self.stores == other.stores
        && self.tested_depth == other.tested_depth
}
}


impl FreshTable {
pub(super) fn find_ready(&self, epoch: u64, reader: &ReadyReader) -> Option<bool> {
    (self.epoch == epoch)
        .then(|| self.ready.iter().find(|r| r.same_reader(reader)).map(|r| r.depth))
        .flatten()
}

pub(super) fn note_ready(&mut self, epoch: u64, mut reader: ReadyReader, depth: bool) {
    if self.epoch != epoch {
        self.epoch = epoch;
        self.ready.clear();
    }
    if self.ready.len() < 16 {
        reader.depth = depth;
        self.ready.push(reader);
    }
}
}
