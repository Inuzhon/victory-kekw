//! A bounded CPU journal of relevant texture descriptors. Regional captures
//! can correlate heap and index with a GPU probe. Standalone captures also
//! watch the 256x256 BC7 placed views used by the face decoration bake.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::{Acquire, Relaxed, Release}};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_TEXTURE2D;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_BC7_TYPELESS, DXGI_FORMAT_BC7_UNORM, DXGI_FORMAT_BC7_UNORM_SRGB};

const SETTING: &str = "VICTORY_DLSS_CAPTURE_THIRD_SLOT_HISTORY";
const ALL_SETTING: &str = "VICTORY_DLSS_CAPTURE_THIRD_SLOT_HISTORY_ALL";
const EVENT_LIMIT: u64 = 16_384;
const QUEUE_LIMIT: usize = 1024;
const MIP_COMPARE_BYTES_LIMIT: usize = 32 << 20;
const FLUSH: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Default)]
pub(crate) struct GuestView {
    pub(crate) object: u64,
    pub(crate) address: u64,
    pub(crate) dimension: i32,
    pub(crate) format: i32,
    pub(crate) mip: u32,
    pub(crate) levels: u32,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct HostView {
    pub(crate) resource: u64,
    pub(crate) dimension: i32,
    pub(crate) width: u64,
    pub(crate) height: u32,
    pub(crate) format: i32,
    pub(crate) layers: u16,
    pub(crate) levels: u16,
}

#[derive(Clone, Copy)]
pub(crate) struct Binding {
    pub(crate) key: u64,
    pub(crate) kind: &'static str,
    pub(crate) guest: GuestView,
    pub(crate) host: HostView,
}

impl Binding {
    pub(crate) fn matches(self) -> bool {
        let host = self.host;
        if host.dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D.0 {
            return false;
        }
        let matches = |width, height| matches!((width, height), (128, 256) | (256, 512));
        matches(host.width, host.height)
            || matches(host.width.checked_shr(self.guest.mip).unwrap_or(0).max(1),
                host.height.checked_shr(self.guest.mip).unwrap_or(0).max(1))
    }

    pub(crate) fn matches_journal(self) -> bool {
        self.matches() || (only() && self.matches_face_bake()) || (all() && self.matches_texture())
    }

    /// Any two-dimensional texture with a level, whatever its size: what
    /// [`all`] records in place of the known shapes. A null descriptor and
    /// a buffer have no level and stay out.
    fn matches_texture(self) -> bool {
        let host = self.host;
        host.dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D.0 && host.levels >= 1
    }

    fn matches_face_bake(self) -> bool {
        let host = self.host;
        host.dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D.0
            && (host.width, host.height) == (256, 256)
            && matches!(DXGI_FORMAT(host.format), DXGI_FORMAT_BC7_TYPELESS | DXGI_FORMAT_BC7_UNORM | DXGI_FORMAT_BC7_UNORM_SRGB)
    }

    fn write(self, out: &mut impl Write) -> io::Result<()> {
        let h = self.host;
        write!(out, "{{\"key\":{},\"kind\":\"{}\",\"resource\":{},\"resource_dimension\":{},\"width\":{},\"height\":{},\"format\":{},\"layers\":{},\"levels\":{},\"view\":",
            self.key, self.kind, h.resource, h.dimension, h.width, h.height, h.format, h.layers, h.levels)?;
        write_guest(out, self.guest)?;
        write!(out, "}}")
    }
}

fn write_guest(out: &mut impl Write, view: GuestView) -> io::Result<()> {
    write!(out, "{{\"object\":{},\"address\":{},\"dimension\":{},\"format\":{},\"mip\":{},\"levels\":{}}}",
        view.object, view.address, view.dimension, view.format, view.mip, view.levels)
}

/// An exact comparison of the readable guest snapshots, with the old host
/// copy's upload hash recorded separately as an unverified hint.
pub(crate) struct MipComparison {
    pub(crate) first_mip: u32,
    pub(crate) levels: u32,
    pub(crate) layout_from: u32,
    pub(crate) prefix_bytes: usize,
    pub(crate) visible_bytes: usize,
    pub(crate) old_read_bytes: Option<usize>,
    pub(crate) new_read_bytes: Option<usize>,
    pub(crate) prefix_equal: Option<bool>,
    pub(crate) visible_equal: Option<bool>,
    pub(crate) old_kept_matches: Option<bool>,
    pub(crate) old_host_serial: Option<u64>,
    pub(crate) old_host_base: Option<u32>,
    pub(crate) held_from: Option<u32>,
    pub(crate) held_prefix_bytes: Option<u64>,
    pub(crate) held_hash_status: &'static str,
    pub(crate) held_hash_matches_new: Option<bool>,
}

impl MipComparison {
    fn write(&self, out: &mut impl Write) -> io::Result<()> {
        fn json(value: Option<impl std::fmt::Display>) -> String {
            value.map_or_else(|| "null".into(), |value| value.to_string())
        }
        write!(out, concat!(
            "{{\"first_mip\":{},\"levels\":{},\"layout_from\":{},\"prefix_bytes\":{},\"visible_bytes\":{},",
            "\"old_read_bytes\":{},\"new_read_bytes\":{},\"old_full_read\":{},\"new_full_read\":{},",
            "\"prefix_equal\":{},\"visible_equal\":{},\"old_kept_matches\":{},\"old_host_serial\":{},\"old_host_base\":{},",
            "\"held_from\":{},\"held_prefix_bytes\":{},\"held_hash_status\":\"{}\",\"held_hash_matches_new\":{}}}"
        ),
            self.first_mip, self.levels, self.layout_from, self.prefix_bytes, self.visible_bytes,
            json(self.old_read_bytes), json(self.new_read_bytes),
            self.old_read_bytes == Some(self.prefix_bytes), self.new_read_bytes == Some(self.prefix_bytes),
            json(self.prefix_equal), json(self.visible_equal), json(self.old_kept_matches),
            json(self.old_host_serial), json(self.old_host_base), json(self.held_from), json(self.held_prefix_bytes),
            self.held_hash_status, json(self.held_hash_matches_new))
    }
}

pub(crate) struct Event {
    pub(crate) heap_id: u64,
    pub(crate) slot: u32,
    pub(crate) handle: u64,
    pub(crate) near_present: u64,
    pub(crate) ms: u64,
    pub(crate) started: u64,
    pub(crate) finished: u64,
    pub(crate) after: u64,
    pub(crate) reason: &'static str,
    pub(crate) guest_key: u64,
    pub(crate) guest: GuestView,
    pub(crate) old: Binding,
    pub(crate) new: Binding,
    pub(crate) mip_compare: Option<MipComparison>,
    pub(crate) new_upload: Option<NewUpload>,
}

impl Event {
    fn write(&self, out: &mut impl Write, seq: u64) -> io::Result<()> {
        write!(out,
            "{{\"type\":\"event\",\"seq\":{seq},\"heap_id\":{},\"slot\":{},\"handle\":{},\"near_present\":{},\"ms\":{},\"started\":{},\"finished\":{},\"after\":{},\"reason\":\"{}\",\"guest_key\":{},\"guest\":",
            self.heap_id, self.slot, self.handle, self.near_present, self.ms,
            self.started, self.finished, self.after, self.reason, self.guest_key)?;
        write_guest(out, self.guest)?;
        write!(out, ",\"old\":")?;
        self.old.write(out)?;
        write!(out, ",\"new\":")?;
        self.new.write(out)?;
        if let Some(compare) = &self.mip_compare {
            write!(out, ",\"mip_compare\":")?;
            compare.write(out)?;
        }
        if let Some(upload) = &self.new_upload {
            write!(out, ",\"new_upload\":")?;
            upload.write(out)?;
        }
        writeln!(out, "}}")
    }
}

#[derive(Default)]
struct Losses {
    full: AtomicU64,
    budget: AtomicU64,
    mip_compare_budget: AtomicU64,
    mip_compare_bytes: AtomicU64,
}

struct Recorder {
    first: u64,
    end: u64,
    tried: u64,
    accepted: u64,
    mip_compare_bytes: usize,
    send: mpsc::SyncSender<(u64, Event)>,
    losses: Arc<Losses>,
}

static RECORDING: Mutex<Option<Recorder>> = Mutex::new(None);
static END: AtomicU64 = AtomicU64::new(0);

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| crate::switch::on(SETTING))
}

pub(crate) fn only() -> bool {
    static ONLY: OnceLock<bool> = OnceLock::new();
    *ONLY.get_or_init(|| std::env::var_os(SETTING).is_some_and(|value| value == "only"))
}

/// Whether the journal also records publications of bindings that are none
/// of the known skin or face-bake shapes
/// (`VICTORY_DLSS_CAPTURE_THIRD_SLOT_HISTORY_ALL=1`). The shape filter
/// exists to keep a regional capture inside its event budget; a frame that
/// turns white can be a slot that was handed something else entirely (a
/// 1x1 title texture, another shape), which that filter would not record.
/// The budget is the same, so keep the window short and read the loss
/// counters before concluding that an absent event means no substitution.
pub(crate) fn all() -> bool {
    static ALL: OnceLock<bool> = OnceLock::new();
    *ALL.get_or_init(|| std::env::var_os(ALL_SETTING).is_some_and(|value| value == "1"))
}

/// Whether what a host copy was filled with last covers the levels a view
/// samples: the copy's level 0 is title level `base`, its last submitted
/// upload began at title level `held_from`, and the view's most detailed
/// level is `first_mip`.
pub(crate) fn covers_visible(base: u32, held_from: u32, first_mip: u32) -> bool {
    base <= first_mip && held_from <= first_mip
}

/// What the host copy behind a new binding held when its slot was
/// published: which copy it was and from which title level it starts,
/// which level its last submitted upload began at, whether that covers the
/// levels the view samples, and whether the submission a flip waited for
/// had finished. `holds` records staging bytes and can be set before the
/// GPU copy completes (see `descriptor::host`), so this says what was
/// submitted, never what had landed.
#[derive(Clone, Copy, Default)]
pub(crate) struct NewUpload {
    pub(crate) copy_serial: u64,
    pub(crate) copy_base: u32,
    pub(crate) held_from: Option<u32>,
    pub(crate) visible_covered: Option<bool>,
    pub(crate) ready: bool,
}

impl NewUpload {
    fn write(&self, out: &mut impl Write) -> io::Result<()> {
        fn json(value: Option<impl std::fmt::Display>) -> String {
            value.map_or_else(|| "null".into(), |value| value.to_string())
        }
        write!(
            out,
            "{{\"copy_serial\":{},\"copy_base\":{},\"held_from\":{},\"visible_covered\":{},\"ready\":{}}}",
            self.copy_serial, self.copy_base, json(self.held_from), json(self.visible_covered), self.ready
        )
    }
}

pub(super) fn begin(folder: &Path, burst: usize, first: u64, last: u64) {
    if !enabled() {
        return;
    }
    let path = folder.join(format!("gbuffer-third-slot-history-{burst}.jsonl"));
    let file = match File::create_new(&path) {
        Ok(file) => file,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "G-buffer slot history: cannot create journal");
            return;
        }
    };
    let (send, receive) = mpsc::sync_channel(QUEUE_LIMIT);
    let losses = Arc::new(Losses::default());
    let writer_losses = Arc::clone(&losses);
    // Include a restoration published immediately after the final draw.
    let end = last.saturating_add(1);
    if let Err(error) = std::thread::Builder::new().name("victory-slot-history".into()).spawn(move || {
        if let Err(error) = write_journal(file, burst, first, last, end, receive, &writer_losses) {
            tracing::warn!(%error, burst, "G-buffer slot history: write failed");
        }
    }) {
        tracing::warn!(%error, burst, "G-buffer slot history: writer unavailable");
        return;
    }
    let mut slot = RECORDING.lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(Recorder { first, end, tried: 0, accepted: 0, mip_compare_bytes: 0, send, losses });
    END.store(end, Release);
}

pub(super) fn close_after(presented: u64) {
    let end = END.load(Acquire);
    if end == 0 || presented < end {
        return;
    }
    let mut slot = RECORDING.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_some_and(|record| presented >= record.end) {
        END.store(0, Release);
        *slot = None;
    }
}

/// A cheap gate on every descriptor write. No descriptor lock is held by
/// the writer thread, and the renderer never waits on the filesystem.
pub(crate) fn active() -> Option<u64> {
    let end = END.load(Acquire);
    if end == 0 {
        return None;
    }
    let present = crate::queue::presented().saturating_add(1);
    (present <= end).then_some(present)
}

/// Whether present `present` lies in the window a journal burst covers (its
/// first present through the one after its last). `VICTORY_CAPTURE` saves
/// the picture of every such present when asked to
/// (`VICTORY_CAPTURE_SLOT_HISTORY_FRAMES=1`), so that the frame a journal
/// event belongs to can be looked at with its two neighbours.
pub(crate) fn covers(present: u64) -> bool {
    if END.load(Acquire) == 0 {
        return false;
    }
    let Ok(slot) = RECORDING.try_lock() else { return false };
    slot.as_ref().is_some_and(|record| (record.first..=record.end).contains(&present))
}

/// Whether [`covers`] decides which pictures are saved
/// (`VICTORY_CAPTURE_SLOT_HISTORY_FRAMES=1`). Off: only the frames
/// [`crate::capture::wanted`] lists, as before.
pub(crate) fn frames() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CAPTURE_SLOT_HISTORY_FRAMES").is_some_and(|value| value == "1"))
}

pub(crate) fn reserve_mip_comparison(present: u64, prefix_bytes: usize) -> bool {
    let Ok(mut slot) = RECORDING.try_lock() else { return false };
    let Some(record) = slot.as_mut() else { return false };
    if !(record.first..=record.end).contains(&present) {
        return false;
    }
    let Some(bytes) = prefix_bytes.checked_mul(2) else { return false };
    let next = record.mip_compare_bytes.saturating_add(bytes);
    if next > MIP_COMPARE_BYTES_LIMIT {
        record.losses.mip_compare_budget.fetch_add(1, Relaxed);
        return false;
    }
    record.mip_compare_bytes = next;
    record.losses.mip_compare_bytes.store(next as u64, Relaxed);
    true
}

pub(crate) fn record(event: Event) {
    let mut slot = RECORDING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(record) = slot.as_mut() else { return };
    if !(record.first..=record.end).contains(&event.near_present) {
        return;
    }
    record.tried += 1;
    if record.accepted >= EVENT_LIMIT {
        record.losses.budget.fetch_add(1, Relaxed);
        return;
    }
    match record.send.try_send((record.tried, event)) {
        Ok(()) => record.accepted += 1,
        Err(mpsc::TrySendError::Full(_)) => { record.losses.full.fetch_add(1, Relaxed); }
        Err(mpsc::TrySendError::Disconnected(_)) => {
            END.store(0, Release);
            *slot = None;
        }
    }
}

fn write_journal(
    file: File,
    burst: usize,
    first: u64,
    last: u64,
    end: u64,
    receive: mpsc::Receiver<(u64, Event)>,
    losses: &Losses,
) -> io::Result<()> {
    let mut out = BufWriter::new(file);
    writeln!(out, "{{\"type\":\"window\",\"phase\":\"start\",\"burst\":{burst},\"first_present\":{first},\"last_present\":{last},\"event_last_present\":{end},\"event_limit\":{EVENT_LIMIT},\"queue_limit\":{QUEUE_LIMIT},\"mip_compare_bytes_limit\":{MIP_COMPARE_BYTES_LIMIT}}}")?;
    out.flush()?;
    let mut published = 0;
    let mut reported = (0, 0);
    let mut flush_at = Instant::now() + FLUSH;
    loop {
        let closed = match receive.recv_timeout(flush_at.saturating_duration_since(Instant::now())) {
            Ok((seq, event)) => {
                event.write(&mut out, seq)?;
                published += 1;
                false
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => true,
            Err(mpsc::RecvTimeoutError::Timeout) => false,
        };
        if closed || Instant::now() >= flush_at {
            let (full, budget) = (losses.full.load(Relaxed), losses.budget.load(Relaxed));
            if reported != (full, budget) {
                writeln!(out, "{{\"type\":\"overflow\",\"queue_full\":{full},\"budget\":{budget}}}")?;
                reported = (full, budget);
            }
            if closed {
                let mip_bytes = losses.mip_compare_bytes.load(Relaxed);
                let mip_budget = losses.mip_compare_budget.load(Relaxed);
                writeln!(out, "{{\"type\":\"window\",\"phase\":\"end\",\"burst\":{burst},\"published\":{published},\"queue_full\":{full},\"budget\":{budget},\"mip_compare_bytes\":{mip_bytes},\"mip_compare_budget\":{mip_budget}}}")?;
            }
            out.flush()?;
            if closed {
                return Ok(());
            }
            flush_at = Instant::now() + FLUSH;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_real_resource_or_its_visible_mip() {
        let mut binding = Binding {
            key: 1,
            kind: "real",
            guest: GuestView::default(),
            host: HostView { dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D.0, width: 128, height: 256, ..HostView::default() },
        };
        assert!(binding.matches());
        binding.host.width = 512;
        binding.host.height = 1024;
        assert!(!binding.matches());
        binding.guest.mip = 2;
        assert!(binding.matches());
        binding.host.width = 1;
        binding.host.height = 1;
        assert!(!binding.matches());
    }

    #[test]
    fn matches_the_face_bake_shape_and_bc7_format() {
        let mut binding = Binding {
            key: 1,
            kind: "real",
            guest: GuestView::default(),
            host: HostView {
                dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D.0, width: 256, height: 256,
                format: DXGI_FORMAT_BC7_UNORM_SRGB.0, ..HostView::default()
            },
        };
        assert!(binding.matches_face_bake());
        assert!(!binding.matches());
        binding.host.format = 0;
        assert!(!binding.matches_face_bake());
        binding.host.format = DXGI_FORMAT_BC7_UNORM.0;
        binding.host.width = 128;
        assert!(!binding.matches_face_bake());
    }

    #[test]
    fn matches_any_two_dimensional_texture_with_a_level() {
        let mut binding = Binding {
            key: 1,
            kind: "real",
            guest: GuestView::default(),
            host: HostView {
                dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D.0, width: 1, height: 1, levels: 1,
                ..HostView::default()
            },
        };
        assert!(binding.matches_texture(), "a 1x1 title texture is what a white frame may show");
        binding.host.levels = 0;
        assert!(!binding.matches_texture(), "a null descriptor has no level");
        binding.host.levels = 8;
        binding.host.dimension = windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_BUFFER.0;
        assert!(!binding.matches_texture(), "a buffer is not a texture");
    }

    #[test]
    fn covers_visible_needs_the_copy_base_and_the_last_upload() {
        // The copy starts at level 2 and the view samples from level 2 on.
        assert!(covers_visible(2, 2, 2));
        // The copy holds from level 0 on: everything the view samples is in it.
        assert!(covers_visible(0, 0, 2));
        // The last upload began above the sampled range: the visible levels
        // were not part of what was submitted.
        assert!(!covers_visible(0, 3, 2));
        // The copy itself starts above the sampled range.
        assert!(!covers_visible(3, 3, 2));
    }

    #[test]
    fn an_event_writes_the_new_upload_facts() {
        let binding = Binding {
            key: 7,
            kind: "real",
            guest: GuestView { mip: 2, levels: 6, ..GuestView::default() },
            host: HostView {
                dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D.0, width: 512, height: 1024, levels: 8,
                ..HostView::default()
            },
        };
        let event = Event {
            heap_id: 1, slot: 0x8300, handle: 11, near_present: 28305, ms: 42, started: 100, finished: 98,
            after: 99, reason: "late_flip", guest_key: 7, guest: binding.guest, old: binding, new: binding,
            mip_compare: None,
            new_upload: Some(NewUpload {
                copy_serial: 12, copy_base: 2, held_from: Some(3), visible_covered: Some(false), ready: true,
            }),
        };
        let mut out = Vec::new();
        event.write(&mut out, 1).expect("a journal line");
        let line = String::from_utf8(out).expect("utf-8");
        assert!(
            line.contains("\"new_upload\":{\"copy_serial\":12,\"copy_base\":2,\"held_from\":3,\"visible_covered\":false,\"ready\":true}"),
            "{line}"
        );
    }
}
