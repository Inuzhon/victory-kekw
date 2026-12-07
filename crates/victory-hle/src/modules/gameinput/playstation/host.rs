use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FreePreparsedData,
    HidD_GetAttributes, HidD_GetFeature, HidD_GetHidGuid, HidD_GetPreparsedData,
    HidD_GetSerialNumberString, HidP_GetCaps,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
};
use windows_sys::Win32::System::Threading::CreateEventW;

use super::{
    DONGLE, Feedback, PadState, SONY, Sony, Triggers, dongle_empty, lightbar_colour, mac,
    output_report, parse, serial_mac,
};
use super::triggers::{Lightbar, TitleEffects};

/// How often to look for newly connected pads.
const SCAN: Duration = Duration::from_secs(2);

/// A pad in full-report mode sends reports all the time (hundreds a
/// second); this long without one and we ask it whether it is still
/// there. Over Bluetooth Windows can keep the device after the pad is
/// switched off or out of range, and a read then waits for ever.
const QUIET_MS: u32 = 500;

/// The longest a reader waits for a rumble report to go out before it
/// gives up on it and reads on.
const WRITE_MS: u32 = 100;

struct Pad {
    /// This connection's: a pad that reconnects gets a new one.
    id: u64,
    kind: Sony,
    path: Vec<u16>,
    /// The pad's Bluetooth address, the same over USB and Bluetooth:
    /// one pad seen through both is opened once.
    mac: Option<[u8; 6]>,
    /// `None` until the first report, and while the pad is silent.
    state: Option<PadState>,
    feedback: Feedback,
    triggers_routed: bool,
    title_effects: Triggers,
}

/// The open pads, in the order they were found.
static PADS: Mutex<Vec<Pad>> = Mutex::new(Vec::new());
static STOPPING: AtomicBool = AtomicBool::new(false);
const NO_PAD: u64 = u64::MAX;
static TITLE_PAD: AtomicU64 = AtomicU64::new(NO_PAD);

fn lock() -> std::sync::MutexGuard<'static, Vec<Pad>> {
    PADS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Paths found to be a pad already open over its other transport, with
/// its address: not opened again on every scan (two feature reports
/// and a log line each time) while that pad stays open.
static TWINS: Mutex<Vec<(Vec<u16>, [u8; 6])>> = Mutex::new(Vec::new());

/// The open pads' latest states with their connection ids, oldest
/// connection first, without the pads that are silent or yet to report;
/// the first call starts looking for them.
pub(in super::super) fn pads() -> Vec<(u64, PadState)> {
    static STARTED: LazyLock<()> = LazyLock::new(|| {
        std::thread::spawn(|| {
            loop {
                scan();
                std::thread::sleep(SCAN);
            }
        });
    });
    LazyLock::force(&STARTED);
    lock()
        .iter()
        .filter_map(|pad| Some((pad.id, pad.state?)))
        .collect()
}

/// The prompt movie is loaded at startup, before the first gameplay poll.
/// Give an actual Sony device a moment for its first HID report.
pub(in super::super) fn ready_at_start() -> bool {
    if !hid_paths().iter().any(|path| String::from_utf16_lossy(path).to_ascii_lowercase().contains("054c")) {
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(300);
    while pads().is_empty() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// Asks pad `id` (a connection id from [`pads`]) to run its motors at
/// these speeds; its reader sends them with the next report. A pad that
/// went away is ignored.
pub(in super::super) fn rumble(id: u64, [low, high, left, right]: [u16; 4]) {
    let mut pads = lock();
    if !STOPPING.load(Ordering::Relaxed) && let Some(pad) = pads.iter_mut().find(|pad| pad.id == id) {
        pad.feedback.motors = [low, high];
        if pad.triggers_routed {
            pad.feedback.triggers = Triggers::rumble(left, right);
        }
    }
}

pub(in super::super) fn has_trigger_motors(slots: &[Option<u64>]) -> bool {
    lock().iter().any(|pad| pad.kind == Sony::DualSense && pad.state.is_some()
        && slots.contains(&Some(pad.id)))
}

/// Only native DualSense pads assigned to gameplay can receive effects.
/// The title's apply method supplies effects for the primary slot.
pub(in super::super) fn route_triggers(slots: &[Option<u64>], allowed: bool) {
    let mut pads = lock();
    let allowed = allowed && !STOPPING.load(Ordering::Relaxed);
    let primary = slots.first().copied().flatten();
    let mut title_pad = NO_PAD;
    for pad in pads.iter_mut().filter(|pad| pad.kind == Sony::DualSense) {
        pad.triggers_routed = allowed && pad.state.is_some() && slots.contains(&Some(pad.id));
        if !pad.triggers_routed {
            pad.feedback.triggers = Triggers::default();
        }
        if pad.triggers_routed && primary == Some(pad.id) {
            title_pad = pad.id;
        } else {
            pad.title_effects = Triggers::default();
            pad.feedback.lightbar = None;
        }
    }
    TITLE_PAD.store(title_pad, Ordering::Relaxed);
}

pub(super) fn title_pad() -> Option<u64> {
    let id = TITLE_PAD.load(Ordering::Relaxed);
    (id != NO_PAD).then_some(id)
}

pub(super) fn set_title_effects(id: u64, effects: TitleEffects) {
    let mut pads = lock();
    if title_pad() == Some(id)
        && let Some(pad) = pads.iter_mut().find(|pad| pad.id == id && pad.state.is_some())
    {
        pad.title_effects = pad.title_effects.updated(effects.triggers);
        match effects.lightbar {
            Some(Lightbar::Colour(rgb)) => pad.feedback.lightbar = Some(rgb),
            Some(Lightbar::Restore) => pad.feedback.lightbar = None,
            None => {}
        }
    }
}

/// Asks every open pad to stop its motors (the game is ending: a pad
/// left rumbling would run on until it is switched off). Their readers
/// send it with their next report, within a few milliseconds.
pub(in super::super) fn stop_rumble() -> bool {
    let mut pads = lock();
    STOPPING.store(true, Ordering::Relaxed);
    TITLE_PAD.store(NO_PAD, Ordering::Relaxed);
    let any = pads.iter().any(|pad| pad.feedback != Feedback::default()
        || pad.title_effects != Triggers::default()
        || (pad.kind == Sony::DualSense && lightbar_colour().is_some()));
    for pad in pads.iter_mut() {
        pad.feedback = Feedback::default();
        pad.title_effects = Triggers::default();
        pad.triggers_routed = false;
    }
    any
}

/// Windows sizes each report buffer for its top-level HID collection.
/// The calibration and pairing reports use the same feature buffer; an
/// output report is written as long as `output`, 0 when the pad
/// declares none (then it does not rumble).
struct Reports {
    input: Vec<u8>,
    feature: Vec<u8>,
    output: usize,
}

impl Reports {
    fn for_device(handle: HANDLE) -> Option<Self> {
        let mut data = 0;
        // SAFETY: the device is open and the output is writable.
        if !unsafe { HidD_GetPreparsedData(handle, &mut data) } {
            return None;
        }
        let mut caps = HIDP_CAPS::default();
        // SAFETY: `data` was obtained above and is released after its last use.
        let status = unsafe { HidP_GetCaps(data, &mut caps) };
        unsafe { HidD_FreePreparsedData(data) };
        if status != HIDP_STATUS_SUCCESS
            || caps.InputReportByteLength == 0
            || caps.FeatureReportByteLength == 0
        {
            return None;
        }
        Some(Self {
            input: vec![0; usize::from(caps.InputReportByteLength)],
            feature: vec![0; usize::from(caps.FeatureReportByteLength)],
            output: usize::from(caps.OutputReportByteLength),
        })
    }
}

/// Feature report `id` into `buffer` (its first byte), `false` when the
/// pad did not answer. A round trip to the pad, so over Bluetooth it also
/// tells whether the pad is still there.
fn feature(handle: HANDLE, id: u8, buffer: &mut [u8]) -> bool {
    buffer.fill(0);
    buffer[0] = id;
    // SAFETY: the buffer is as long as we say.
    unsafe { HidD_GetFeature(handle, buffer.as_mut_ptr().cast(), buffer.len() as u32) }
}

/// Asks for the calibration report: it switches a pad on Bluetooth to
/// full reports (DualSense 0x31, DualShock 4 0x11), again after it
/// reconnected; over USB it changes nothing. `false` when the pad did
/// not answer.
fn full_reports(handle: HANDLE, pad: Sony, buffer: &mut [u8]) -> bool {
    feature(handle, pad.full_reports_feature(), buffer)
}

/// The pad's Bluetooth address, `None` when it does not tell: from its
/// pairing report, or for a DualShock 4 on Bluetooth (no pairing report
/// there) from the serial number Windows gives the device.
fn address(handle: HANDLE, pad: Sony, bluetooth: bool, buffer: &mut [u8]) -> Option<[u8; 6]> {
    if pad == Sony::DualShock4 && bluetooth {
        let mut serial = [0u16; 128];
        // SAFETY: the buffer is as long as we say, in bytes.
        let ok = unsafe {
            HidD_GetSerialNumberString(
                handle,
                serial.as_mut_ptr().cast(),
                size_of_val(&serial) as u32,
            )
        };
        let end = serial.iter().position(|&c| c == 0).unwrap_or(serial.len());
        return ok
            .then(|| serial_mac(&String::from_utf16_lossy(&serial[..end])))
            .flatten();
    }
    feature(handle, pad.pairing_feature(), buffer)
        .then(|| mac(buffer))
        .flatten()
}

/// Writes one output report, waiting at most [`WRITE_MS`] for it;
/// `false` when it did not go out (the reader then notices a pad that
/// went away on its own).
fn write(handle: HANDLE, event: HANDLE, report: &[u8]) -> bool {
    // SAFETY: plain data; only the event is set.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.hEvent = event;
    let mut put = 0;
    // SAFETY: the report and `overlapped` outlive the write: every way
    // out below waits for it to end first.
    let started = unsafe {
        WriteFile(
            handle,
            report.as_ptr(),
            report.len() as u32,
            std::ptr::null_mut(),
            &mut overlapped,
        )
    };
    // SAFETY: plain query.
    if started == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
        return false;
    }
    // SAFETY: the write started above.
    if unsafe { GetOverlappedResultEx(handle, &overlapped, &mut put, WRITE_MS, 0) } != 0 {
        return true;
    }
    // SAFETY: cancel the write and wait for it to end, so nothing reads
    // the report once we return.
    unsafe {
        CancelIoEx(handle, &overlapped);
        GetOverlappedResult(handle, &overlapped, &mut put, 1);
    }
    false
}

/// Opens the pads not open yet, each with a reader thread.
fn scan() {
    let paths = hid_paths();
    {
        let pads = lock();
        // A twin whose pad went away is opened again: over USB, say,
        // after the Bluetooth link dropped with the cable still in.
        TWINS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(path, mac)| {
                paths.contains(path) && pads.iter().any(|pad| pad.mac == Some(*mac))
            });
    }
    for path in paths {
        // Cheap filter before opening anything: Sony's vendor id is in
        // the path, as `vid_054c` (USB) or `vid&0002054c` (Bluetooth).
        let lower = String::from_utf16_lossy(&path).to_ascii_lowercase();
        if !lower.contains("054c") {
            continue;
        }
        if lock().iter().any(|pad| pad.path == path)
            || TWINS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|(twin, _)| *twin == path)
        {
            continue;
        }
        let Some((handle, mut reports, pad, dongle)) = open(&path) else {
            continue;
        };
        // The Bluetooth HID service in the path; reports longer than USB's
        // 64 bytes are Bluetooth's too.
        let bluetooth = lower.contains("{00001124-") || reports.input.len() > 64;
        let link = Link {
            pad,
            dongle,
            bluetooth,
        };
        let name = pad.name();
        // A paired pad that is switched off can still be listed over
        // Bluetooth, and the DualShock 4 adapter without a pad: it does
        // not answer.
        if !full_reports(handle, pad, &mut reports.feature) {
            tracing::debug!(path = %lower, pad = name, "PlayStation pad listed but not answering");
            // SAFETY: just opened, nothing else has it.
            unsafe { CloseHandle(handle) };
            continue;
        }
        let mac = address(handle, pad, bluetooth, &mut reports.feature);
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = {
            let mut pads = lock();
            let twin = mac.is_some() && pads.iter().any(|pad| pad.mac == mac);
            (!twin).then(|| {
                let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                pads.push(Pad {
                    id,
                    kind: pad,
                    path: path.clone(),
                    mac,
                    state: None,
                    feedback: Feedback::default(),
                    title_effects: Triggers::default(),
                    triggers_routed: false,
                });
                id
            })
        };
        let Some(id) = id else {
            tracing::info!(path = %lower, pad = name, bluetooth, "PlayStation pad already open over the other transport");
            if let Some(mac) = mac {
                TWINS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((path, mac));
            }
            // SAFETY: just opened, nothing else has it.
            unsafe { CloseHandle(handle) };
            continue;
        };
        tracing::info!(path = %lower, pad = name, bluetooth, "PlayStation pad connected");
        let raw = handle as usize;
        if let Err(error) = std::thread::Builder::new()
            .name("PlayStation pad reader".into())
            .spawn(move || read(raw as HANDLE, id, link, reports))
        {
            lock().retain(|pad| pad.id != id);
            // SAFETY: just opened, and no reader has it.
            unsafe { CloseHandle(handle) };
            tracing::warn!(%error, "could not start a PlayStation pad reader");
        }
    }
}

/// What a reader needs to know about its pad.
#[derive(Clone, Copy)]
struct Link {
    pad: Sony,
    /// The DualShock 4 adapter, which reports while no pad is paired.
    dongle: bool,
    bluetooth: bool,
}

/// Reads reports until the pad goes away, then forgets it. Between
/// reports it sends the pad the motor speeds the title asked for, when
/// they changed: here rather than on the title's thread, which a write
/// to a pad that went quiet would hold up.
fn read(handle: HANDLE, id: u64, link: Link, mut reports: Reports) {
    let Link {
        pad: kind,
        dongle,
        bluetooth,
    } = link;
    // Set the input snapshot and read this connection's desired output.
    let set = |state: Option<PadState>| {
        lock().iter_mut().find(|pad| pad.id == id).map(|pad| {
            pad.state = state;
            if state.is_none() {
                pad.feedback = Feedback::default();
                pad.title_effects = Triggers::default();
                pad.triggers_routed = false;
            }
            Feedback { triggers: pad.title_effects.or(pad.feedback.triggers), ..pad.feedback }
        })
    };
    // SAFETY: unnamed manual-reset events; no security attributes.
    let (event, wrote) = unsafe {
        (
            CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()),
            CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()),
        )
    };
    // The speeds the pad was sent last (a new connection's motors are
    // still) and the ones the title wants.
    let (mut sent, mut wanted) = (Feedback::default(), Feedback::default());
    let lightbar = (kind == Sony::DualSense).then(lightbar_colour).flatten();
    let output = reports.output;
    let mut retry_at = Instant::now();
    let mut write_failed = false;
    let mut sent_triggers = false;
    let mut send = |mut wanted: Feedback, connected: bool| {
        if connected {
            wanted.lightbar = lightbar.or(wanted.lightbar);
        }
        if wanted == sent || output == 0 || wrote.is_null()
            || Instant::now() < retry_at
        {
            return;
        }
        let changed = Feedback { triggers: sent.triggers.transition(wanted.triggers), ..wanted };
        let release_lightbar = sent.lightbar.is_some() && wanted.lightbar.is_none();
        let report = output_report(kind, bluetooth, output, changed, release_lightbar);
        if write(handle, wrote, &report) {
            sent = wanted;
            let [left, right] = [wanted.triggers.left[0], wanted.triggers.right[0]];
            if !sent_triggers && (left != 0 || right != 0) {
                sent_triggers = true;
                tracing::info!(bluetooth, left, right, "PlayStation adaptive trigger report sent");
            }
        } else {
            retry_at = Instant::now() + Duration::from_millis(u64::from(WRITE_MS));
            if !write_failed {
                write_failed = true;
                tracing::info!(pad = kind.name(), bluetooth, "a PlayStation pad output report did not go out");
            }
        }
    };
    let why = 'pad: loop {
        if event.is_null() {
            break 'pad "no event";
        }
        if STOPPING.load(Ordering::Relaxed) {
            send(Feedback::default(), false);
        } else {
            send(wanted, true);
        }
        // SAFETY: plain data; only the event is set.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event;
        let mut got = 0;
        // SAFETY: the buffer and `overlapped` outlive the read: every way
        // out below waits for it to end first.
        let started = unsafe {
            ReadFile(
                handle,
                reports.input.as_mut_ptr(),
                reports.input.len() as u32,
                std::ptr::null_mut(),
                &mut overlapped,
            )
        };
        // SAFETY: plain query.
        if started == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
            break 'pad "read failed";
        }
        loop {
            // SAFETY: the read started above.
            let done =
                unsafe { GetOverlappedResultEx(handle, &overlapped, &mut got, QUIET_MS, 0) };
            if done != 0 {
                if got == 0 {
                    break 'pad "read nothing";
                }
                break;
            }
            // SAFETY: plain query.
            if unsafe { GetLastError() } != WAIT_TIMEOUT {
                break 'pad "read failed";
            }
            // Silent: whatever was held is not held any more, and the
            // pad may be gone without the read failing.
            wanted = set(None).unwrap_or_default();
            send(wanted, false);
            if !full_reports(handle, kind, &mut reports.feature) {
                // SAFETY: cancel the read and wait for it to end, so
                // nothing writes into the input buffer once we return.
                unsafe {
                    CancelIoEx(handle, &overlapped);
                    GetOverlappedResult(handle, &overlapped, &mut got, 1);
                }
                break 'pad "not answering";
            }
        }
        let report = &reports.input[..got as usize];
        // The adapter without a pad: nothing held, and no pad listed.
        let state = if dongle && dongle_empty(report) {
            Some(None)
        } else {
            parse(kind, report, bluetooth).map(Some)
        };
        if let Some(state) = state
            && let Some(asked) = set(state)
        {
            wanted = asked;
        }
    };
    send(Feedback::default(), false);
    tracing::info!(
        why,
        pad = kind.name(),
        bluetooth,
        "PlayStation pad disconnected"
    );
    lock().retain(|pad| pad.id != id);
    // SAFETY: ours, and nothing uses them any more.
    unsafe {
        for event in [event, wrote] {
            if !event.is_null() {
                CloseHandle(event);
            }
        }
        CloseHandle(handle);
    }
}

/// The pad at `path` opened for reading and writing, which pad it is and
/// whether it is the DualShock 4 adapter; `None` when it is something
/// else or cannot be opened.
fn open(path: &[u16]) -> Option<(HANDLE, Reports, Sony, bool)> {
    let mut name = path.to_vec();
    name.push(0);
    // SAFETY: a terminated path; no security attributes or template.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut attributes = HIDD_ATTRIBUTES {
        Size: size_of::<HIDD_ATTRIBUTES>() as u32,
        ..Default::default()
    };
    // SAFETY: an open device and room for its attributes.
    let ours = unsafe { HidD_GetAttributes(handle, &mut attributes) }
        .then(|| Sony::of(attributes.VendorID, attributes.ProductID))
        .flatten();
    if let Some(pad) = ours
        && let Some(reports) = Reports::for_device(handle)
    {
        let dongle = attributes.VendorID == SONY && attributes.ProductID == DONGLE;
        return Some((handle, reports, pad, dongle));
    }
    // SAFETY: just opened.
    unsafe { CloseHandle(handle) };
    None
}

/// The device paths of the HID devices present, without terminators
/// (also [`super::super::generic`]'s scan).
pub(in super::super) fn hid_paths() -> Vec<Vec<u16>> {
    let mut paths = Vec::new();
    // SAFETY: plain queries into buffers we own; the list is destroyed
    // before returning.
    unsafe {
        let mut guid = std::mem::zeroed();
        HidD_GetHidGuid(&mut guid);
        let set = SetupDiGetClassDevsW(
            &guid,
            std::ptr::null(),
            std::ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        );
        if set == INVALID_HANDLE_VALUE as isize {
            return paths;
        }
        for index in 0.. {
            let mut interface = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..std::mem::zeroed()
            };
            if SetupDiEnumDeviceInterfaces(set, std::ptr::null(), &guid, index, &mut interface)
                == 0
            {
                break;
            }
            let mut size = 0;
            SetupDiGetDeviceInterfaceDetailW(
                set,
                &interface,
                std::ptr::null_mut(),
                0,
                &mut size,
                std::ptr::null_mut(),
            );
            if size == 0 {
                continue;
            }
            // u64s keep the detail's alignment.
            let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
            let detail = buffer
                .as_mut_ptr()
                .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(
                set,
                &interface,
                detail,
                size,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ) == 0
            {
                continue;
            }
            let start = std::ptr::addr_of!((*detail).DevicePath).cast::<u16>();
            let room = (size as usize
                - std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath))
                / 2;
            let wide = std::slice::from_raw_parts(start, room);
            let end = wide.iter().position(|&c| c == 0).unwrap_or(room);
            paths.push(wide[..end].to_vec());
        }
        SetupDiDestroyDeviceInfoList(set);
    }
    paths
}
