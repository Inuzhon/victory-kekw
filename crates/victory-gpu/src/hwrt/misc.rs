use super::*;

impl<T> LeasePool<T> {
pub(super) const fn new() -> Self {
    Self { free: Vec::new(), free_bytes: 0 }
}

/// The size of the piece that holds `bytes`.
pub fn bucket(bytes: u64) -> u64 {
    bytes.max(LEASE_MIN).next_power_of_two()
}

/// A free piece of size `bucket`, if one was given back.
pub fn take(&mut self, bucket: u64) -> Option<T> {
    let i = self.free.iter().rposition(|(b, _)| *b == bucket)?;
    let (b, piece) = self.free.swap_remove(i);
    self.free_bytes -= b;
    Some(piece)
}

/// `piece` (of size `bucket`) given back; returned when the spare
/// pieces are at their most, to be let go.
pub fn give(&mut self, bucket: u64, piece: T) -> Option<T> {
    if self.free_bytes + bucket > LEASE_SPARE {
        return Some(piece);
    }
    self.free_bytes += bucket;
    self.free.push((bucket, piece));
    None
}
}


impl BlasMemory {
pub fn new(bytes: u64, ledger: &'static Ledger) -> Self {
    ledger.alive.fetch_add(bytes, Ordering::Relaxed);
    BlasMemory { bytes, evicted: std::sync::atomic::AtomicBool::new(false), ledger }
}
}


impl BlasLru {
pub fn new(keep: u64) -> Self {
    BlasLru {
        keep,
        last: HashMap::new(),
        recipes: HashMap::new(),
        evicted: HashMap::new(),
        in_flight: std::collections::BTreeMap::new(),
        stamp: 0,
        wanted: Vec::new(),
        rebuilding: std::collections::HashSet::new(),
    }
}

/// The title asked for `b` at `frame`: in use, and its request is what
/// it is built again from (a full build: no update, no postbuild).
pub fn asked(&mut self, b: &OwnedBuild, frame: u64) {
    let key = b.dest_va;
    self.last.insert(key, frame);
    self.evicted.remove(&key);
    let mut recipe = b.clone();
    recipe.flags &= !(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32);
    recipe.source_va = 0;
    recipe.postbuild = Vec::new();
    self.recipes.insert(key, recipe);
}

/// `dest` is a copy of `src` at `frame`.
pub fn copied(&mut self, dest: u64, src: u64, frame: u64) {
    let recipe = self.recipes.get(&src).or_else(|| self.evicted.get(&src)).cloned();
    self.evicted.remove(&dest);
    match recipe {
        Some(mut r) => {
            r.dest_va = dest;
            self.recipes.insert(dest, r);
        }
        None => {
            self.recipes.remove(&dest);
        }
    }
    self.last.insert(dest, frame);
}

/// Forgets the BLASes `gone` names (the title freed their memory).
pub fn forget(&mut self, gone: impl Fn(u64) -> bool) {
    self.last.retain(|&k, _| !gone(k));
    self.recipes.retain(|&k, _| !gone(k));
    self.evicted.retain(|&k, _| !gone(k));
    self.rebuilding.retain(|&k| !gone(k));
    self.wanted.retain(|&k| !gone(k));
}

/// A TLAS built at `frame` whose marks will come back: its stamp
/// (never 0, never one in flight).
pub fn submit(&mut self, frame: u64) -> u32 {
    loop {
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp != 0 && !self.in_flight.contains_key(&self.stamp) {
            break;
        }
    }
    self.in_flight.insert(self.stamp, frame);
    self.stamp
}

/// The marks of TLAS `stamp` came back: the instances named `used`.
pub fn complete(&mut self, stamp: u32, used: impl IntoIterator<Item = u64>) {
    let Some(frame) = self.in_flight.remove(&stamp) else { return };
    for key in used {
        if key == 0 {
            continue;
        }
        let last = self.last.entry(key).or_insert(frame);
        *last = (*last).max(frame);
        if self.evicted.contains_key(&key) && !self.rebuilding.contains(&key) && !self.wanted.contains(&key) {
            self.wanted.push(key);
        }
    }
}

/// The newest frame up to which every TLAS's marks are known: nothing
/// is judged on a frame whose TLASes are still in flight.
pub fn horizon(&mut self, now: u64) -> u64 {
    self.in_flight.retain(|_, &mut f| f.saturating_add(FEEDBACK_LOST_FRAMES) > now);
    self.in_flight.values().copied().min().map_or(now, |f| f.min(now))
}

/// The BLASes of `live` to evict to free `excess` bytes, least recently
/// used first: only those with a recipe, not `skip`ped, and named by no
/// TLAS for [`Self::keep`] frames before the horizon.
pub fn victims(&mut self, now: u64, live: &[LiveBlas], excess: u64, most: usize, skip: impl Fn(u64) -> bool) -> Vec<usize> {
    let horizon = self.horizon(now);
    let mut old: Vec<(u64, usize)> = live
        .iter()
        .enumerate()
        .filter(|(_, b)| !b.keys.is_empty())
        .filter(|(_, b)| b.keys.iter().all(|k| self.recipes.contains_key(k) && !skip(*k)))
        .filter_map(|(i, b)| {
            let last = b.keys.iter().map(|k| self.last.get(k).copied().unwrap_or(0)).max().unwrap_or(0);
            (last.saturating_add(self.keep) <= horizon).then_some((last, i))
        })
        .collect();
    old.sort_unstable();
    let mut out = Vec::new();
    let mut freed = 0u64;
    for (_, i) in old {
        if freed >= excess || out.len() >= most {
            break;
        }
        freed = freed.saturating_add(live[i].bytes);
        out.push(i);
    }
    out
}

/// `key` was evicted: kept to be built again when named.
pub fn evict(&mut self, key: u64) {
    if let Some(recipe) = self.recipes.remove(&key) {
        self.evicted.insert(key, recipe);
    }
}

/// The evicted BLASes named since, with what to build them from.
pub fn take_wanted(&mut self) -> Vec<(u64, OwnedBuild)> {
    let wanted = std::mem::take(&mut self.wanted);
    let mut out = Vec::with_capacity(wanted.len());
    for key in wanted {
        if let Some(recipe) = self.evicted.remove(&key) {
            self.rebuilding.insert(key);
            self.recipes.insert(key, recipe.clone());
            out.push((key, recipe));
        }
    }
    out
}
}


impl Budget {
pub fn new(caps: Caps) -> Self {
    Budget { caps, frame: u64::MAX, builds: 0, bytes: 0, refits: 0, deferred: 0 }
}

/// At `frame`: a new one starts afresh. The builds and deferrals of the
/// frame that ended.
pub fn roll(&mut self, frame: u64) -> Option<(u32, u32)> {
    if frame == self.frame {
        return None;
    }
    let ended = (self.frame != u64::MAX).then_some((self.builds, self.deferred));
    *self = Budget { frame, ..Budget::new(self.caps) };
    ended
}

/// Whether `job` of `bytes` of inputs fits, counted if so.
pub fn admit(&mut self, job: BlasJob, bytes: u64) -> bool {
    let fits = match job {
        BlasJob::Refit => self.refits < self.caps.refits,
        _ => {
            self.builds == 0
                || (self.builds < self.caps.builds && self.bytes.saturating_add(bytes) <= self.caps.bytes)
        }
    };
    if fits {
        self.force(job, bytes);
    }
    fits
}

/// Counted whether it fits or not.
pub fn force(&mut self, job: BlasJob, bytes: u64) {
    if job == BlasJob::Refit {
        self.refits += 1;
    } else {
        self.builds += 1;
        self.bytes = self.bytes.saturating_add(bytes);
    }
}
}


impl<T> Backlog<T> {
#[allow(clippy::new_without_default)]
pub fn new() -> Self {
    Backlog { order: std::collections::VecDeque::new(), items: HashMap::new() }
}

pub fn len(&self) -> usize {
    self.items.len()
}

pub fn is_empty(&self) -> bool {
    self.items.is_empty()
}

pub fn contains(&self, key: u64) -> bool {
    self.items.contains_key(&key)
}

pub fn keys(&self) -> impl Iterator<Item = u64> + '_ {
    self.order.iter().copied()
}

/// `item` waits; a newer request for the same destination replaces what
/// waits there, at its first place. Whether it is new.
pub fn push(&mut self, key: u64, item: T, job: BlasJob, bytes: u64) -> bool {
    if let Some(w) = self.items.get_mut(&key) {
        *w = Waiting { item, job, bytes };
        return false;
    }
    self.order.push_back(key);
    self.items.insert(key, Waiting { item, job, bytes });
    true
}

pub fn remove(&mut self, key: u64) -> Option<(T, BlasJob, u64)> {
    let w = self.items.remove(&key)?;
    self.order.retain(|&k| k != key);
    Some((w.item, w.job, w.bytes))
}

/// Those that `budget` admits, oldest first. Builds (with rehydrates) and
/// refits each stop at their first refused: none passes one older.
pub fn take(&mut self, budget: &mut Budget) -> Vec<(u64, T, BlasJob)> {
    let mut out = Vec::new();
    let (mut builds_stopped, mut refits_stopped) = (false, false);
    let mut kept = std::collections::VecDeque::with_capacity(self.order.len());
    while let Some(key) = self.order.pop_front() {
        if builds_stopped && refits_stopped {
            kept.push_back(key);
            continue;
        }
        let (job, bytes) = match self.items.get(&key) {
            Some(w) => (w.job, w.bytes),
            None => continue,
        };
        let stopped = if job == BlasJob::Refit { &mut refits_stopped } else { &mut builds_stopped };
        if !*stopped && budget.admit(job, bytes) {
            if let Some(w) = self.items.remove(&key) {
                out.push((key, w.item, job));
            }
        } else {
            *stopped = true;
            kept.push_back(key);
        }
    }
    self.order = kept;
    out
}

/// Keeps those whose destination `keep` says; how many went.
pub fn retain(&mut self, keep: impl Fn(u64) -> bool) -> usize {
    let before = self.items.len();
    self.items.retain(|&k, _| keep(k));
    let items = &self.items;
    self.order.retain(|k| items.contains_key(k));
    before - self.items.len()
}
}
