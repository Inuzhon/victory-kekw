use super::*;

#[derive(Default)]
pub(super) struct Trace {
    /// Frame, where the size goes, the structure, what title memory had.
    asked: Vec<(u64, u64, u64, u64)>,
    /// By structure, what its size was when last seen to change.
    sizes: HashMap<u64, (u64, u64)>,
    said: u32,
    /// By structure, where its compacted size was last asked to go.
    slots: HashMap<u64, u64>,
    /// The copies of the last frames to a place of a size seen: frame,
    /// where, how big (to find copies that land on each other).
    recent: std::collections::VecDeque<(u64, u64, u64)>,
    /// Since the last summary ([`Tally`]).
    tally: Tally,
}

/// What the copies to a place of the compacted size came to, summed
/// over [`SUMMARY`] frames: the line "bvh trace summary" (not bounded by
/// the per-event lines' count, so the whole run is seen).
#[derive(Default)]
struct Tally {
    since: u64,
    copies: u64,
    /// Copies of a structure whose size never came to title memory.
    unseen: u64,
    /// Copies made while the size's place held another value than the
    /// one that came: what the title read there was not the size.
    stale: u64,
    /// Copies that land on another copy of the same frame, or of the
    /// [`NEAR`] frames before, and the bytes written over.
    same: u64,
    near: u64,
    over: u64,
}

const SUMMARY: u64 = 600;
const NEAR: u64 = 10;

fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_TRACE").is_some_and(|v| v == "1"))
}

fn value(at: u64) -> u64 {
    let mut b = [0u8; 8];
    crate::host::copy_mapped(b.as_mut_ptr(), at as *const u8, 8, false);
    u64::from_le_bytes(b)
}

impl Trace {
    fn say(&mut self, text: String) {
        self.said += 1;
        if self.said < 6000 {
            tracing::info!("bvh trace: {text}");
        }
    }

    pub(super) fn look(&mut self, frame: u64) {
        if !on() {
            return;
        }
        let mut gone = Vec::new();
        for i in 0..self.asked.len() {
            let (then, at, structure, was) = self.asked[i];
            let now = value(at);
            if now != was {
                self.sizes.insert(structure, (now, frame));
                gone.push(i);
                self.say(format!("frame {frame}: size of {structure:#x} at {at:#x} asked in {then}: {was:#x} -> {now:#x}"));
            } else if frame > then + 60 {
                gone.push(i);
                self.say(format!("frame {frame}: size of {structure:#x} at {at:#x} asked in {then}: still {was:#x}"));
            }
        }
        for i in gone.into_iter().rev() {
            self.asked.swap_remove(i);
        }
        while self.recent.front().is_some_and(|r| r.0 + NEAR < frame) {
            self.recent.pop_front();
        }
        let t = &mut self.tally;
        if t.since == 0 {
            t.since = frame;
        } else if frame >= t.since + SUMMARY {
            tracing::info!(
                "bvh trace summary: frames {}-{frame}: {} copies to a place of the compacted size, {} of a structure whose size never came, \
                 {} made while the size's place held another value (read stale), {} landing on a copy of the same frame and {} on one of the {NEAR} before \
                 ({} KB written over)",
                t.since,
                t.copies,
                t.unseen,
                t.stale,
                t.same,
                t.near,
                t.over >> 10
            );
            self.tally = Tally { since: frame, ..Tally::default() };
        }
    }

    pub(super) fn dispatch(
        &mut self,
        frame: u64,
        list: &HostList,
        addresses: &[u64],
        written: &[u64],
        constants: &[u32],
        threads: Option<[u32; 3]>,
    ) {
        if !on() {
            return;
        }
        let _ = addresses;
        let list = std::ptr::from_ref(list) as usize & 0xFFFF_FFFF;
        if threads == Some([1, 1, 1])
            && let [lo, hi, mode, ..] = *constants
            && (1..=3).contains(&mode)
            && hi < 0x20
            && let Some(&at) = written.first()
            && crate::shadow::in_buffer(at, 1).is_some_and(|b| b.1 <= BACK)
        {
            let structure = u64::from(lo) | u64::from(hi) << 32;
            let was = value(at);
            self.say(format!("frame {frame} list {list:x}: asks mode {mode} of {structure:#x} to {at:#x}, there {was:#x}"));
            if mode == 1 {
                self.asked.push((frame, at, structure, was));
                self.slots.insert(structure, at);
            }
        } else if threads == Some([32, 1, 1])
            && let [from, to] = *written
            && [from, to].iter().all(|&a| a >= 1 << 32 && crate::shadow::in_buffer(a, 1).is_none())
        {
            let known = self.sizes.get(&from).copied();
            // The copies to a place of the compacted size (the third
            // constant 0xc in every run looked at).
            if constants.get(2) == Some(&0xc) {
                let t = &mut self.tally;
                t.copies += 1;
                match known {
                    None => t.unseen += 1,
                    Some((size, _)) => {
                        if self.slots.get(&from).is_some_and(|&at| value(at) != size) {
                            t.stale += 1;
                        }
                        for &(then, there, len) in &self.recent {
                            // (The same place again is a structure made
                            // anew where it was: not one on another.)
                            let over = (to + size).min(there + len).saturating_sub(to.max(there));
                            if over > 0 && there != to {
                                if then == frame {
                                    t.same += 1;
                                } else {
                                    t.near += 1;
                                }
                                t.over += over;
                            }
                        }
                        self.recent.push_back((frame, to, size));
                    }
                }
            }
            self.say(format!("frame {frame} list {list:x}: copies {from:#x} to {to:#x} constants {:x?}, its size was {known:x?}", &constants[..constants.len().min(4)]));
        }
    }
}
