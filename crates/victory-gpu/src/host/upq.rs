//! Opt-in buffer uploads: COPY queue -> private VRAM -> DIRECT queue at
//! the original position. Only DIRECT writes the title's card buffers.
//! Buffers promote from COMMON and decay after ExecuteCommandLists; the
//! copy fence orders the handoff. Slots return only after the drawing fence.
use super::*;
use std::sync::atomic::AtomicU64;

/// The switch is a size gate, in MiB. Unset or `0` keeps every upload on the
/// original path; `1` sends every non-empty upload through the copy queue (the
/// behaviour of the first version); `N` above one only sends uploads of at least
/// `N` MiB, so small handoffs keep their original position and the queue is only
/// used where there is enough work to hide.
fn threshold() -> Option<u64> {
    static THRESHOLD: OnceLock<Option<u64>> = OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        let asked = std::env::var("VICTORY_UPLOAD_QUEUE").ok()?;
        match asked.trim().parse::<u64>().ok()? {
            0 => None,
            1 => Some(0),
            // A MiB count too large to represent is a mistake in the setting, not a threshold: it
            // takes the same path as an unreadable one rather than wrapping into a small gate.
            mebibytes => mebibytes.checked_mul(1 << 20),
        }
    })
}

pub(super) fn on() -> bool {
    threshold().is_some()
}

/// Whether an upload of `total` bytes belongs on the copy queue at this gate.
pub(super) fn wants(total: u64) -> bool {
    gate(threshold(), total)
}

fn gate(threshold: Option<u64>, total: u64) -> bool {
    match threshold {
        Some(threshold) => total != 0 && total <= 512 << 20 && total >= threshold,
        None => false,
    }
}

const RETAINED_BYTES: u64 = 256 << 20;

fn bounce_size(total: u64) -> u64 {
    // Only leave slack when the slot can enter the free pool after DIRECT.
    if total > RETAINED_BYTES { total } else { total.next_power_of_two().max(4 << 20) }
}

pub(super) struct Slot {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    bounce: Option<(ID3D12Resource, u64)>,
}

impl Slot {
    pub(super) fn bounce(&self) -> Option<&ID3D12Resource> {
        self.bounce.as_ref().map(|b| &b.0)
    }
}

struct Queue {
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    sent: u64,
    free: Vec<Slot>,
}

// SAFETY: free-threaded D3D12 objects; each slot has one owning submission.
unsafe impl Send for Slot {}
// SAFETY: queue access and the free slots are serialized by QUEUE.
unsafe impl Send for Queue {}
static QUEUE: Mutex<Option<Option<Queue>>> = Mutex::new(None);
static STATS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn make_queue(device: &ID3D12Device) -> Option<Queue> {
    // SAFETY: plain object creation.
    let made = unsafe {
        (|| -> windows::core::Result<Queue> {
            let queue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COPY,
                ..Default::default()
            })?;
            let fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            Ok(Queue {
                queue,
                fence,
                sent: 0,
                free: Vec::new(),
            })
        })()
    };
    match made {
        Ok(q) => {
            tracing::info!("VICTORY_UPLOAD_QUEUE=1: independent buffer copy queue ready");
            Some(q)
        }
        Err(e) => {
            tracing::warn!(error = %e, "upload copy queue unavailable; using original uploads");
            None
        }
    }
}

/// None means nothing was submitted; the caller must record its original uploads.
/// # Safety
/// The source's first `total` bytes are initialized and immutable until drawing finishes.
/// The caller holds drawing submission order and retains the returned slot too.
pub(super) unsafe fn send(
    host: &Host,
    drawing: &ID3D12CommandQueue,
    source: &ID3D12Resource,
    total: u64,
) -> Option<Slot> {
    if total == 0 || total > 512 << 20 {
        return None;
    }
    let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let q = guard.get_or_insert_with(|| make_queue(&host.device)).as_mut()?;
    // SAFETY: free slots have completed their drawing fence; caller retains sources.
    let made = unsafe {
        (|| -> windows::core::Result<Slot> {
            let mut slot = match q.free.pop() {
                Some(slot) => slot,
                None => {
                    let allocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
                    let list: ID3D12GraphicsCommandList =
                        host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
                    list.Close()?;
                    Slot {
                        allocator,
                        list,
                        bounce: None,
                    }
                }
            };
            if slot.bounce.as_ref().is_none_or(|b| b.1 < total) {
                slot.bounce = None;
                let size = bounce_size(total);
                let buffer = host.uav_buffer(size).ok_or_else(windows::core::Error::empty)?;
                slot.bounce = Some((buffer, size));
            }
            let bounce = slot.bounce().unwrap();
            slot.allocator.Reset()?;
            slot.list.Reset(&slot.allocator, None)?;
            slot.list.CopyBufferRegion(bounce, 0, source, 0, total);
            slot.list.Close()?;
            let list = slot.list.cast()?;
            q.queue.ExecuteCommandLists(&[Some(list)]);
            q.sent += 1;
            // After Execute, failure must never return a live slot to the pool.
            if let Err(e) = q.queue.Signal(&q.fence, q.sent) {
                fail(format_args!("upload copy queue signal failed ({e})"));
            }
            if let Err(e) = drawing.Wait(&q.fence, q.sent) {
                tracing::warn!(error = %e, "upload queue GPU wait failed; waiting on CPU");
                if let Err(e) = q.fence.SetEventOnCompletion(q.sent, HANDLE::default()) {
                    fail(format_args!("upload copy queue CPU wait failed ({e})"));
                }
            }
            STATS[0].fetch_add(1, Ordering::Relaxed);
            STATS[1].fetch_add(total, Ordering::Relaxed);
            Ok(slot)
        })()
    };
    match made {
        Ok(slot) => Some(slot),
        Err(e) => {
            tracing::warn!(error = %e, "upload queue preparation failed; using original uploads");
            None
        }
    }
}

/// Called only after the plan's DIRECT fence, which follows the COPY fence.
pub(super) fn give_back(slot: Slot) {
    if slot.bounce.as_ref().is_some_and(|b| b.1 > RETAINED_BYTES) {
        return; // Never pooled; release without holding the shared queue lock.
    }
    let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(Some(q)) = guard.as_mut() {
        q.free.push(slot);
        while q.free.iter().map(|s| s.bounce.as_ref().map_or(0, |b| b.1)).sum::<u64>() > RETAINED_BYTES {
            q.free.pop();
        }
    }
}

pub(super) fn fallback() {
    STATS[2].fetch_add(1, Ordering::Relaxed);
}

pub(super) fn line(frames: f64) {
    if let Some(threshold) = threshold() {
        let [sent, bytes, fallback] = [0, 1, 2].map(|i| STATS[i].swap(0, Ordering::Relaxed) as f64 / frames);
        if threshold == 0 {
            tracing::info!(
                "VICTORY_UPLOAD_QUEUE: {sent:.1} uploads/frame, {:.1} MB/frame, {fallback:.1} fallbacks/frame",
                bytes / 1048576.0
            );
        } else {
            tracing::info!(
                "VICTORY_UPLOAD_QUEUE at {} MiB: {sent:.1} uploads/frame, {:.1} MB/frame, {fallback:.1} fallbacks/frame",
                threshold >> 20,
                bytes / 1048576.0
            );
        }
    }
}

#[cfg(test)]
mod tests;
