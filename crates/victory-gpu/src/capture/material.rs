//! On listed diagnostic frames or during a DLSS colour and depth burst,
//! compare a character material row in the title, the CPU mirror and the
//! resource bound to `PS_DeferredPedTexturedNC`.
//! The selector comes from the title CBV and must still agree at submission.
//! The probe neither substitutes descriptor contents nor synthesises a row.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::{D3D12_RANGE, ID3D12Resource};

use super::dlss::Submission;
use crate::host::HostList;
use crate::shadow::Shadow;

pub(crate) const PIXEL_SHADER: &str = "94d281151ca58b4f";
const ROW_BYTES: usize = 16;
const MAX_ROWS: usize = 8;

pub(crate) fn frame() -> Option<u64> {
    if !enabled() {
        return None;
    }
    let frame = crate::queue::presented().saturating_add(1);
    (super::dlss::paired_window(frame) || super::listed(frame)).then_some(frame)
}

fn enabled() -> bool {
    crate::asked_for!("VICTORY_MATERIAL_PROBE")
}

static PENDING: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn pending() -> bool {
    PENDING.load(Ordering::Acquire) != 0
}

pub(crate) fn present_boundary(frame: u64, last_submission: u64, queue: usize) {
    if enabled() && (super::listed(frame) || super::listed(frame.saturating_add(1))) {
        tracing::info!(frame, last_submission, queue = format_args!("{queue:#x}"), "material probe: host present boundary");
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Slot {
    pub(crate) heap: usize,
    pub(crate) heap_id: u64,
    pub(crate) index: u32,
}

impl Slot {
    fn shows(self, buffer: &ID3D12Resource) -> bool {
        crate::descriptor::with_heap(self.heap, |heap| {
            heap.host().is_some_and(|host| {
                host.id() == self.heap_id && host.shows(self.index, buffer) == Some(true)
            })
        }) == Some(true)
    }
}

pub(crate) struct Binding {
    pub(crate) shadow: Arc<Shadow>,
    pub(crate) base: u64,
    pub(crate) bytes: u64,
    pub(crate) srv: Slot,
    pub(crate) selector: u64,
    pub(crate) cbv: Slot,
    pub(crate) cbv_buffer: ID3D12Resource,
}

#[derive(Default)]
struct PresentRows {
    frame: u64,
    rows: Vec<(u64, u64)>,
}

impl PresentRows {
    fn take(&mut self, frame: u64, shadow: u64, address: u64) -> bool {
        if frame < self.frame {
            return false;
        }
        if frame > self.frame {
            self.frame = frame;
            self.rows.clear();
        }
        let row = (shadow, address);
        if self.rows.len() == MAX_ROWS || self.rows.contains(&row) {
            return false;
        }
        self.rows.push(row);
        true
    }
}

fn row_address(base: u64, bytes: u64, selector: u32) -> Option<u64> {
    // The material's raw buffer is read as dwords. Keep the unmasked
    // selector in the log so it can also be compared with the CBV.
    let row = u64::from(selector & !3);
    let width = ROW_BYTES as u64;
    if row.checked_add(width)? > bytes {
        return None;
    }
    let address = base.checked_add(row)?;
    address.checked_add(width)?;
    Some(address)
}

type Words = [u32; ROW_BYTES / 4];

fn words(bytes: [u8; ROW_BYTES]) -> Words {
    let (chunks, _) = bytes.as_chunks::<4>();
    std::array::from_fn(|i| u32::from_le_bytes(chunks[i]))
}

fn read_selector(address: u64) -> Option<u32> {
    let mut bytes = [0; 4];
    crate::host::read_into(address as *const u8, &mut bytes).then(|| u32::from_le_bytes(bytes))
}

fn read_words(address: *const u8) -> Option<Words> {
    let mut bytes = [0; ROW_BYTES];
    crate::host::read_into(address, &mut bytes).then(|| words(bytes))
}

pub(crate) fn skipped(reason: &'static str) {
    static REPORTED: Mutex<std::collections::BTreeSet<&'static str>> = Mutex::new(std::collections::BTreeSet::new());
    if REPORTED.lock().unwrap_or_else(|e| e.into_inner()).insert(reason) {
        tracing::info!(reason, "material probe: skipped a draw");
    }
}

#[derive(Clone, Copy)]
struct CpuRows {
    guest: Words,
    mirror: Words,
}

pub(crate) struct Probe {
    readback: ID3D12Resource,
    cpu: Arc<Mutex<Option<CpuRows>>>,
    submission: Option<Submission>,
    frame: u64,
    shadow: u64,
    slot: Slot,
    address: u64,
    row: u64,
    selector: u32,
    written: bool,
}

pub(crate) fn record(list: &HostList, frame: u64, binding: Binding) -> Result<Option<Probe>, &'static str> {
    static SAMPLES: Mutex<PresentRows> = Mutex::new(PresentRows { frame: 0, rows: Vec::new() });
    let Binding { shadow, base, bytes, srv, selector, cbv, cbv_buffer } = binding;
    let selected = read_selector(selector).ok_or("material selector is unreadable")?;
    let address = row_address(base, bytes, selected).ok_or("material row lies outside the SRV")?;
    if !shadow.carded() || shadow.left(address) < ROW_BYTES as u64 {
        return Err("material row has no complete card mirror");
    }
    let offset = shadow.offset_in(address).ok_or("material row lies outside the shadow")?;
    let shadow_id = shadow.id();
    if !SAMPLES.lock().unwrap_or_else(|e| e.into_inner()).take(frame, shadow_id, address) {
        return Ok(None);
    }
    let readback = crate::host::host_made()
        .and_then(|host| host.read_back_buffer(ROW_BYTES as u64))
        .ok_or("material readback buffer unavailable")?;
    list.keep(&readback);
    list.keep(&shadow.buffer);
    // SAFETY: this is a range of the shadow bound for shader reads in this
    // draw. Its prelude leaves it in COMMON, and the copy and subsequent
    // SRV can use implicit read promotion on this buffer.
    unsafe { list.list.CopyBufferRegion(&readback, 0, &shadow.buffer, offset, ROW_BYTES as u64) };

    let cpu = Arc::new(Mutex::new(None));
    let submitted = cpu.clone();
    let written = shadow.written();
    list.defer_host_read(address as usize, ROW_BYTES, move || {
        let sample = || {
            if !srv.shows(&shadow.buffer) || !cbv.shows(&cbv_buffer) {
                return Err("material SRV or selector CBV changed before submission");
            }
            if read_selector(selector) != Some(selected) {
                return Err("material selector changed before submission");
            }
            let guest = read_words(address as *const u8).ok_or("material row is unreadable in title memory")?;
            let mirror = read_words(shadow.card_data().wrapping_add(offset as usize))
                .ok_or("material row is unreadable in the CPU mirror")?;
            Ok(CpuRows { guest, mirror })
        };
        let sample = match sample() {
            Ok(sample) => Some(sample),
            Err(reason) => {
                skipped(reason);
                None
            }
        };
        *submitted.lock().unwrap_or_else(|e| e.into_inner()) = sample;
    });
    PENDING.fetch_add(1, Ordering::Release);
    Ok(Some(Probe {
        readback, cpu, frame, shadow: shadow_id, slot: srv, address,
        row: address - base, selector: selected, submission: None, written,
    }))
}

impl Probe {
    pub(crate) fn submitted(&mut self, submission: Submission) {
        self.submission = Some(submission);
    }

    pub(crate) fn finished(self) {
        let Some(order) = self.submission else { return };
        let Some(CpuRows { guest, mirror }) = *self.cpu.lock().unwrap_or_else(|e| e.into_inner()) else { return };
        let mut mapped = std::ptr::null_mut();
        let mut bytes = [0; ROW_BYTES];
        // SAFETY: the submission fence has completed and the entire copy is
        // in this readback buffer. The mapped range is kept only for the copy.
        unsafe {
            if self.readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: ROW_BYTES }), Some(&mut mapped)).is_err() {
                return;
            }
            if !mapped.is_null() {
                std::ptr::copy_nonoverlapping(mapped.cast::<u8>(), bytes.as_mut_ptr(), ROW_BYTES);
            }
            self.readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
        }
        if !mapped.is_null() {
            tracing::info!(
                frame_hint = self.frame, submission = order.number, submission_list = order.list,
                queue = format_args!("{:#x}", order.queue), shadow = self.shadow, heap = self.slot.heap_id,
                slot = self.slot.index, row = format_args!("{:#x}", self.row), address = format_args!("{:#x}", self.address),
                selector_guest = format_args!("{:#x}", self.selector), written = self.written,
                guest = format_args!("{guest:08x?}"), mirror = format_args!("{mirror:08x?}"),
                gpu = format_args!("{:08x?}", words(bytes)), "material probe: character row"
            );
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        PENDING.fetch_sub(1, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_material_row_must_fit_the_bound_view() {
        assert_eq!(row_address(0x1000, 0x40, 0x33), Some(0x1030));
        assert_eq!(row_address(0x1000, 0x40, 0x34), None);
        assert_eq!(row_address(u64::MAX - 4, 0x20, 0), None);
    }

    #[test]
    fn material_rows_account_for_different_shadows_and_reset_between_frames() {
        let mut rows = PresentRows::default();
        assert!(rows.take(10, 4, 0x1000));
        assert!(!rows.take(10, 4, 0x1000));
        assert!(rows.take(10, 5, 0x1000));
        for i in 1..MAX_ROWS - 1 {
            assert!(rows.take(10, 4, 0x1000 + (i * ROW_BYTES) as u64));
        }
        assert!(!rows.take(10, 4, 0x2000));
        assert!(rows.take(11, 4, 0x1000));
        assert!(!rows.take(10, 4, 0x2000));
    }
}
