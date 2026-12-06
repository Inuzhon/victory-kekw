//! The retail pager labels a physical span complete at placement, before any
//! draw uses it. Track that lifetime at its GPU alias, where the buffer shadows
//! read it. Release, remapping and layer writes discard the observation. Each
//! shadow copy must fill the requested bytes for itself, once per generation.
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use victory_trace::tracy::streaming::{self, Count};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Windows {
    pub cpu: usize,
    pub gpu: usize,
    pub len: usize,
}

impl Windows {
    fn span(self, at: usize, len: usize) -> Option<Range<usize>> {
        let offset = at.checked_sub(self.cpu)?;
        if len == 0 || offset.checked_add(len)? > self.len {
            return None;
        }
        let start = self.gpu.checked_add(offset)?;
        Some(start..start.checked_add(len)?)
    }

    fn touched(self, at: usize, len: usize, window: usize) -> Option<Range<usize>> {
        let begin = at.max(window);
        let end = at.saturating_add(len).min(window.saturating_add(self.len));
        if begin >= end { return None; }
        Some(self.gpu + (begin - window)..self.gpu + (end - window))
    }
}

struct Placement {
    end: usize,
    generation: u64,
    copied: Vec<(u64, Range<usize>)>,
}

#[derive(Clone, Copy)]
pub(crate) enum Read {
    Copied,
    Fill { at: usize, generation: u64 },
}

struct Registry {
    windows: Option<Windows>,
    ranges: BTreeMap<usize, Placement>,
    serial: u64,
}

impl Registry {
    const fn new() -> Self {
        Self { windows: None, ranges: BTreeMap::new(), serial: 0 }
    }

    fn clear(&mut self, range: Range<usize>) {
        if let Some((&at, held)) = self.ranges.range(..range.start).next_back()
            && held.end > range.start
        {
            self.ranges.remove(&at);
        }
        while let Some((&at, _)) = self.ranges.range(range.clone()).next() {
            self.ranges.remove(&at);
        }
    }

    fn place(&mut self, windows: Windows, range: Range<usize>) {
        if self.windows != Some(windows) || self.ranges.len() >= 32_768 {
            self.ranges.clear();
            self.windows = Some(windows);
        }
        self.clear(range.clone());
        self.serial += 1;
        self.ranges.insert(range.start, Placement { end: range.end, generation: self.serial, copied: Vec::new() });
    }

    fn invalidate(&mut self, at: usize, len: usize) -> usize {
        let Some(windows) = self.windows else { return 0 };
        let before = self.ranges.len();
        for base in [windows.cpu, windows.gpu] {
            if let Some(range) = windows.touched(at, len, base) {
                self.clear(range);
            }
        }
        before - self.ranges.len()
    }

    fn read(&self, copy: u64, from: usize, to: usize) -> Option<Read> {
        let (&at, range) = self.ranges.range(..=from).next_back()?;
        if from >= to || to > range.end { return None; }
        if range.copied.iter().any(|(id, taken)| *id == copy && taken.start <= from && to <= taken.end) {
            Some(Read::Copied)
        } else {
            Some(Read::Fill { at, generation: range.generation })
        }
    }

    fn filled(&mut self, start: usize, generation: u64, copy: u64, taken: Range<usize>) -> bool {
        let Some(range) = self.ranges.get_mut(&start).filter(|r| r.generation == generation) else { return false };
        if let Some((_, prior)) = range.copied.iter_mut().find(|(id, r)| *id == copy && r.start <= taken.end && taken.start <= r.end) {
            *prior = prior.start.min(taken.start)..prior.end.max(taken.end);
        } else {
            if range.copied.len() == 8 {
                range.copied.remove(0);
            }
            range.copied.push((copy, taken));
        }
        true
    }
}

static REGISTRY: RwLock<Registry> = RwLock::new(Registry::new());
static CPU_START: AtomicUsize = AtomicUsize::new(0);
static GPU_START: AtomicUsize = AtomicUsize::new(0);
static LENGTH: AtomicUsize = AtomicUsize::new(0);
static FILLED: AtomicU64 = AtomicU64::new(0);
static REUSED: AtomicU64 = AtomicU64::new(0);

/// Title memory has finished loading the physical span in its CPU window.
pub fn ready(windows: Windows, at: usize, len: usize) {
    if windows.cpu == 0 || windows.gpu == 0
        || windows.cpu.checked_add(windows.len).is_none() || windows.gpu.checked_add(windows.len).is_none()
    {
        return;
    }
    let Some(range) = windows.span(at, len) else { return };
    // Discard any older version first, and tell the regular tracked paths
    // as well. Textures, in-place views and mutable shadows still use them.
    crate::watch::stream_written(at, len, true);
    if at != range.start {
        crate::watch::stream_written(range.start, len, true);
    }
    let mut registry = REGISTRY.write().unwrap_or_else(|e| e.into_inner());
    registry.place(windows, range);
    CPU_START.store(windows.cpu, Ordering::Relaxed);
    GPU_START.store(windows.gpu, Ordering::Relaxed);
    LENGTH.store(windows.len, Ordering::Release);
    streaming::add(Count::GeometryReadyBytes, len as u64);
}

/// A title release or any layer operation that can replace the bytes.
pub fn invalidate(at: usize, len: usize) {
    let length = LENGTH.load(Ordering::Acquire);
    if length == 0 || len == 0 { return; }
    let touches = |base: usize| at < base.saturating_add(length) && at.saturating_add(len) > base;
    if touches(CPU_START.load(Ordering::Relaxed)) || touches(GPU_START.load(Ordering::Relaxed)) {
        let discarded = REGISTRY.write().unwrap_or_else(|e| e.into_inner()).invalidate(at, len);
        streaming::add(Count::GeometryInvalidated, discarded as u64);
    }
}

pub(crate) fn read(copy: u64, from: usize, to: usize) -> Option<Read> {
    let len = LENGTH.load(Ordering::Acquire);
    let gpu = GPU_START.load(Ordering::Relaxed);
    if len == 0 || from < gpu || to > gpu.saturating_add(len) {
        return None;
    }
    let result = REGISTRY.try_read().ok()?.read(copy, from, to);
    if matches!(result, Some(Read::Copied)) {
        REUSED.fetch_add(1, Ordering::Relaxed);
        streaming::add(Count::GeometryReusedBytes, (to - from) as u64);
    }
    result
}

/// Publish a copy only while its generation is current, with no release
/// or layer invalidation between the destination write and the memo.
pub(crate) fn fill(at: usize, generation: u64, copy: u64, taken: Range<usize>, write: impl FnOnce()) -> bool {
    let bytes = (taken.end - taken.start) as u64;
    let mut registry = REGISTRY.write().unwrap_or_else(|e| e.into_inner());
    if !registry.filled(at, generation, copy, taken) {
        return false;
    }
    write();
    drop(registry);
    streaming::add(Count::GeometryCopiedBytes, bytes);
    let filled = FILLED.fetch_add(1, Ordering::Relaxed) + 1;
    if filled.is_power_of_two() {
        tracing::debug!(filled, reused = REUSED.load(Ordering::Relaxed), "streamed buffers: placement reads and reuse");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_released_or_rewritten_span_cannot_reuse_an_old_copy() {
        let windows = Windows { cpu: 1000, gpu: 2000, len: 300 };
        let mut registry = Registry::new();
        let range = windows.span(1024, 64).unwrap();
        registry.place(windows, range.clone());
        let Some(Read::Fill { at, generation }) = registry.read(1, 2024, 2072) else { panic!("missing range") };
        assert!(registry.filled(at, generation, 1, 2024..2072));
        assert!(matches!(registry.read(1, 2028, 2056), Some(Read::Copied)));
        assert!(matches!(registry.read(2, 2028, 2056), Some(Read::Fill { .. })));
        assert!(registry.read(1, 2016, 2072).is_none());
        registry.invalidate(1030, 1);
        assert!(registry.read(1, 2028, 2056).is_none());
        registry.place(windows, range);
        assert!(!registry.filled(at, generation, 1, 2024..2072));
        assert!(matches!(registry.read(1, 2028, 2056), Some(Read::Fill { .. })));
    }
}
