use super::*;

/// What a trim keeps ([`staying`]).
#[derive(Debug, PartialEq)]
pub(crate) struct Line {
    /// Of each class, this many, whatever RAM is free.
    pub(crate) wanted: [u32; CLASSES],
    /// Then the smallest others until the spares are at least these bytes,
    pub(crate) need: u64,
    /// or within these.
    pub(crate) floor: u64,
    /// Then the smallest others while those are within these bytes.
    pub(crate) room: u64,
}

/// [`trim`]'s line from the last sweeps `seen`, with `free` bytes of RAM
/// free and [`kept`]'s `cap`; nothing at all when commit is `critical`, the
/// hot floor alone with no window (`VICTORY_SEND_KEEP_SECONDS=0`).
///
/// Whatever RAM is free, of each class as many spares stay as were in use at
/// once in the window, so a class shrinks only when it went unused for all
/// of it; and the spares are at least what the window's busiest moment needed
/// at once (each request at the size made for it, not a bigger spare it
/// happened to take), less what is in use at the sweep. Only spares beyond
/// that are held to [`room`]. Holding all spares to a line scaled by the free
/// RAM, which is 0.1-0.8 GB in play on a 32 GB PC, brought the churn back:
/// 524 buffers made and 522 let go in 300 s of a walk (19.5 GiB each way),
/// against 7 and 6 with what the window used kept.
pub(crate) fn trim_line(critical: bool, seen: &std::collections::VecDeque<Sweep>, free: u64, cap: u64) -> Line {
    if critical {
        return Line { wanted: [0; CLASSES], need: 0, floor: 0, room: 0 };
    }
    let Some(last) = seen.back() else {
        return Line { wanted: [0; CLASSES], need: 0, floor: HOT_FLOOR, room: 0 };
    };
    let busiest = seen.iter().map(|sweep| sweep.need).max().unwrap_or(0);
    Line { wanted: wanted(seen), need: busiest.saturating_sub(last.out), floor: HOT_FLOOR, room: room(cap, free) }
}

/// [`trim`]'s rule over the spares' `sizes`: which stay. Of each class the
/// `wanted` many, the biggest of a class first; then the smallest of the
/// others while the spares are under `need` bytes or within `floor`; then
/// the smallest of the rest while those are within `room`.
pub(crate) fn staying(sizes: &[u64], line: &Line) -> Vec<bool> {
    let mut stay = vec![false; sizes.len()];
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    order.sort_by_key(|&i| (class(sizes[i]), std::cmp::Reverse(sizes[i])));
    let mut left = line.wanted;
    let mut kept = 0u64;
    for &i in &order {
        let class = class(sizes[i]);
        if left[class] > 0 {
            left[class] -= 1;
            stay[i] = true;
            kept += sizes[i];
        }
    }
    order.sort_by_key(|&i| sizes[i]);
    for &i in &order {
        if !stay[i] && (kept < line.need || kept + sizes[i] <= line.floor) {
            stay[i] = true;
            kept += sizes[i];
        }
    }
    let mut beyond = 0u64;
    for &i in &order {
        if !stay[i] && beyond + sizes[i] <= line.room {
            stay[i] = true;
            beyond += sizes[i];
        }
    }
    stay
}

/// Lets spares go on a thread of their own, so that the submitting thread
/// (the sweep's, and the one giving memory back) does not wait while the
/// driver unmaps and frees each buffer; here if that thread cannot be had.
pub(crate) fn let_go(going: Vec<Memory>) {
    if going.is_empty() {
        return;
    }
    CHURN[2].fetch_add(going.len() as u64, Ordering::Relaxed);
    CHURN[3].fetch_add(going.iter().map(|m| m.size).sum(), Ordering::Relaxed);
    static FREE: OnceLock<Option<std::sync::mpsc::Sender<Vec<Memory>>>> = OnceLock::new();
    let free = FREE.get_or_init(|| {
        let (send, gone) = std::sync::mpsc::channel::<Vec<Memory>>();
        std::thread::Builder::new()
            .name("victory-send-free".into())
            .spawn(move || {
                for going in gone {
                    drop(going);
                }
            })
            .ok()
            .map(|_| send)
    });
    match free {
        Some(send) => {
            if let Err(back) = send.send(going) {
                drop(back.0);
            }
        }
        None => drop(going),
    }
}
