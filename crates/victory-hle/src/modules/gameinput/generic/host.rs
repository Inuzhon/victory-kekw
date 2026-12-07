use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS, HIDP_VALUE_CAPS, HidD_FreePreparsedData,
    HidD_GetAttributes, HidD_GetPreparsedData, HidD_GetProductString, HidP_GetCaps,
    HidP_GetUsageValue, HidP_GetUsages, HidP_GetValueCaps, HidP_Input, HidP_MaxUsageListLength,
    PHIDP_PREPARSED_DATA,
};
use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile,
};

use super::super::playstation::{Sony, hid_paths};
use super::{
    AXES, AXIS_NAMES, BUTTON_PAGE, GENERIC_DESKTOP, ID, Layout, PAD_USAGES, PadState, Range,
    Raw, Shape, USAGE_HAT, USAGE_X, layout, line, off_centre, state,
};

/// How often to look for newly connected pads.
const SCAN: Duration = Duration::from_secs(2);

struct Pad {
    /// This connection's: a pad that reconnects gets a new one.
    id: u64,
    path: Vec<u16>,
    name: String,
    shape: Shape,
    /// How many buttons its reports have.
    buttons: usize,
    layout: Layout,
    raw: Raw,
    /// `None` until the first report.
    state: Option<PadState>,
}

/// The open pads, in the order they were found.
static PADS: Mutex<Vec<Pad>> = Mutex::new(Vec::new());

fn lock() -> std::sync::MutexGuard<'static, Vec<Pad>> {
    PADS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Paths found to be no pad of ours (keyboards, mice, Sony's pads,
/// XInput's), not looked at again while they are present.
static OTHERS: Mutex<Vec<Vec<u16>>> = Mutex::new(Vec::new());

fn others() -> std::sync::MutexGuard<'static, Vec<Vec<u16>>> {
    OTHERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The open pads' latest states with their connection ids, oldest
/// connection first, without the pads yet to report; the first call
/// starts looking for them.
pub(in super::super) fn pads() -> Vec<(u64, PadState)> {
    static STARTED: LazyLock<()> = LazyLock::new(|| {
        let started = std::thread::Builder::new()
            .name("generic pad scan".into())
            .spawn(|| {
                loop {
                    scan();
                    std::thread::sleep(SCAN);
                }
            });
        if let Err(error) = started {
            tracing::warn!(%error, "no generic pads: the thread looking for them could not start");
        }
    });
    LazyLock::force(&STARTED);
    lock()
        .iter()
        .filter_map(|pad| Some((pad.id, pad.state?)))
        .collect()
}

/// A device handle, closed when dropped.
struct Handle(HANDLE);

// SAFETY: a file handle any thread may use.
unsafe impl Send for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: ours, closed once.
        unsafe { CloseHandle(self.0) };
    }
}

impl Handle {
    /// The device at `path` (no terminator), with `access` (0 to ask it
    /// about itself only).
    fn open(path: &[u16], access: u32) -> Option<Handle> {
        let mut name = path.to_vec();
        name.push(0);
        // SAFETY: a terminated path; no security attributes or template.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        (handle != INVALID_HANDLE_VALUE).then_some(Handle(handle))
    }
}

/// A device's parser data, freed when dropped.
struct Parser(PHIDP_PREPARSED_DATA);

// SAFETY: read-only data the HID parser reads from any thread.
unsafe impl Send for Parser {}

impl Drop for Parser {
    fn drop(&mut self) {
        // SAFETY: ours, freed once.
        unsafe { HidD_FreePreparsedData(self.0) };
    }
}

impl Parser {
    fn of(handle: &Handle) -> Option<Parser> {
        let mut data = 0;
        // SAFETY: an open device; the output is writable.
        unsafe { HidD_GetPreparsedData(handle.0, &mut data) }.then_some(Parser(data))
    }

    /// The value of a Generic Desktop usage in this report, `None` when
    /// the report does not hold it (it is in another report).
    fn value(&self, usage: u16, report: &[u8]) -> Option<u32> {
        let mut value = 0;
        // SAFETY: this device's parser data and one of its reports.
        let status = unsafe {
            HidP_GetUsageValue(
                HidP_Input,
                GENERIC_DESKTOP,
                0,
                usage,
                &mut value,
                self.0,
                report.as_ptr(),
                report.len() as u32,
            )
        };
        (status == HIDP_STATUS_SUCCESS).then_some(value)
    }

    /// The buttons of `page` held in this report (`list` as long as
    /// the most there can be), `None` when the report has none of them.
    fn usages(&self, page: u16, report: &mut [u8], list: &mut [u16]) -> Option<Vec<u16>> {
        if list.is_empty() {
            return None;
        }
        let mut count = list.len() as u32;
        // SAFETY: room for `count` usages; this device's parser data and
        // one of its reports.
        let status = unsafe {
            HidP_GetUsages(
                HidP_Input,
                page,
                0,
                list.as_mut_ptr(),
                &mut count,
                self.0,
                report.as_mut_ptr(),
                report.len() as u32,
            )
        };
        (status == HIDP_STATUS_SUCCESS).then(|| {
            let mut held = list[..count as usize].to_vec();
            held.sort_unstable();
            held
        })
    }

    /// The most buttons of `page` a report can hold.
    fn buttons(&self, page: u16) -> usize {
        // SAFETY: this device's parser data.
        unsafe { HidP_MaxUsageListLength(HidP_Input, page, self.0) as usize }
    }

    /// The ranges of the axes and the hat the pad's input reports have.
    fn shape(&self, caps: &HIDP_CAPS) -> Shape {
        let mut count = caps.NumberInputValueCaps;
        let mut values = vec![HIDP_VALUE_CAPS::default(); usize::from(count)];
        // SAFETY: room for `count` capabilities; this device's parser data.
        let status =
            unsafe { HidP_GetValueCaps(HidP_Input, values.as_mut_ptr(), &mut count, self.0) };
        let mut shape = Shape::default();
        if status != HIDP_STATUS_SUCCESS {
            return shape;
        }
        values.truncate(usize::from(count));
        for cap in values.iter().filter(|cap| cap.UsagePage == GENERIC_DESKTOP) {
            // SAFETY: `IsRange` says which of the two the union holds.
            let (first, last) = unsafe {
                if cap.IsRange {
                    (cap.Anonymous.Range.UsageMin, cap.Anonymous.Range.UsageMax)
                } else {
                    (cap.Anonymous.NotRange.Usage, cap.Anonymous.NotRange.Usage)
                }
            };
            let Some(range) = Range::new(cap.LogicalMin, cap.LogicalMax, cap.BitSize) else {
                continue;
            };
            for usage in first..=last {
                let slot = match usage {
                    USAGE_HAT => &mut shape.hat,
                    _ if (USAGE_X..USAGE_X + AXES as u16).contains(&usage) => {
                        &mut shape.axes[usize::from(usage - USAGE_X)]
                    }
                    _ => continue,
                };
                // The first one given, where a pad gives one twice.
                slot.get_or_insert(range);
            }
        }
        shape
    }
}

/// What the device at `path` is (one at a time, never kept: its size
/// does not matter).
#[allow(clippy::large_enum_variant)]
enum Found {
    /// Not a generic pad: not looked at again while it is present.
    Other,
    /// Could not be asked (yet): asked again at the next scan.
    Unknown,
    Pad {
        handle: Handle,
        parser: Parser,
        name: String,
        vendor: u16,
        product: u16,
        input: usize,
        shape: Shape,
    },
}

fn look(path: &[u16]) -> Found {
    // Asked about itself first, without read access, which keyboards and
    // mice (that Windows keeps to itself) refuse.
    let Some(query) = Handle::open(path, 0) else {
        return Found::Unknown;
    };
    let mut attributes = HIDD_ATTRIBUTES {
        Size: size_of::<HIDD_ATTRIBUTES>() as u32,
        ..Default::default()
    };
    // SAFETY: an open device and room for its attributes.
    if !unsafe { HidD_GetAttributes(query.0, &mut attributes) } {
        return Found::Unknown;
    }
    let (vendor, product) = (attributes.VendorID, attributes.ProductID);
    // Sony's pads are the PlayStation reader's.
    if Sony::of(vendor, product).is_some() {
        return Found::Other;
    }
    let Some(parser) = Parser::of(&query) else {
        return Found::Unknown;
    };
    let mut caps = HIDP_CAPS::default();
    // SAFETY: this device's parser data.
    if unsafe { HidP_GetCaps(parser.0, &mut caps) } != HIDP_STATUS_SUCCESS {
        return Found::Unknown;
    }
    if caps.UsagePage != GENERIC_DESKTOP
        || !PAD_USAGES.contains(&caps.Usage)
        || caps.InputReportByteLength == 0
    {
        return Found::Other;
    }
    let mut name = [0u16; 128];
    // SAFETY: the buffer is as long as we say, in bytes.
    let named = unsafe {
        HidD_GetProductString(query.0, name.as_mut_ptr().cast(), size_of_val(&name) as u32)
    };
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    let name = if named {
        String::from_utf16_lossy(&name[..end])
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        String::new()
    };
    let shape = parser.shape(&caps);
    let Some(handle) = Handle::open(path, GENERIC_READ) else {
        return Found::Unknown;
    };
    Found::Pad {
        handle,
        parser,
        name,
        vendor,
        product,
        input: usize::from(caps.InputReportByteLength),
        shape,
    }
}

/// Opens the pads not open yet, each with a reader thread.
fn scan() {
    let paths = hid_paths();
    others().retain(|path| paths.contains(path));
    // A pad whose device is gone is forgotten, so it holds nothing down:
    // a Bluetooth pad switched off can leave its read waiting for ever.
    // Its reader ends at its next report, if one ever comes. (An empty
    // list is a failed look, not every device gone: the keyboard is one.)
    if paths.is_empty() {
        return;
    }
    lock().retain(|pad| {
        let present = paths.contains(&pad.path);
        if !present {
            tracing::info!(name = %pad.name, "generic pad gone");
        }
        present
    });
    for path in paths {
        // XInput's own devices (`IG_` in the path) are XInput's.
        let lower = String::from_utf16_lossy(&path).to_ascii_lowercase();
        if lower.contains("ig_")
            || lock().iter().any(|pad| pad.path == path)
            || others().contains(&path)
        {
            continue;
        }
        let (handle, parser, name, vendor, product, input, shape) = match look(&path) {
            Found::Other => {
                others().push(path);
                continue;
            }
            Found::Unknown => continue,
            Found::Pad {
                handle,
                parser,
                name,
                vendor,
                product,
                input,
                shape,
            } => (handle, parser, name, vendor, product, input, shape),
        };
        let layout = layout(vendor);
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = ID | NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let buttons = parser.buttons(BUTTON_PAGE);
        tracing::info!(
            path = %lower,
            name = %name,
            id = %format!("{vendor:04X}:{product:04X}"),
            values = %shape.describe(),
            buttons,
            layout = %layout.text(),
            "generic pad connected (VICTORY_PAD_BUTTONS sets another layout; `victory pads` shows its buttons)"
        );
        lock().push(Pad {
            id,
            path: path.clone(),
            name: format!("{name} ({vendor:04X}:{product:04X})"),
            shape,
            buttons,
            layout,
            raw: Raw::default(),
            state: None,
        });
        let reader = Reader {
            id,
            handle,
            parser,
            input,
            shape,
            layout,
        };
        if let Err(error) = std::thread::Builder::new()
            .name("generic pad reader".into())
            .spawn(move || reader.run())
        {
            lock().retain(|pad| pad.id != id);
            tracing::warn!(%error, "could not start a generic pad reader");
        }
    }
}

/// What a reader needs to know about its pad.
struct Reader {
    id: u64,
    handle: Handle,
    parser: Parser,
    input: usize,
    shape: Shape,
    layout: Layout,
}

impl Reader {
    /// Reads reports until the pad goes away, then forgets it. These
    /// pads may send a report only when something changes, so a quiet
    /// pad keeps its state.
    fn run(self) {
        let mut report = vec![0u8; self.input];
        let mut buttons = vec![0u16; self.parser.buttons(BUTTON_PAGE)];
        let mut desktop = vec![0u16; self.parser.buttons(GENERIC_DESKTOP)];
        let mut raw = Raw::default();
        // The axes seen in a report yet, and those not read ([`off_centre`]).
        let (mut seen, mut off) = ([false; AXES], [false; AXES]);
        let why = loop {
            let mut got = 0;
            // SAFETY: a buffer as long as we say, read into while we wait.
            let read = unsafe {
                ReadFile(
                    self.handle.0,
                    report.as_mut_ptr(),
                    report.len() as u32,
                    &mut got,
                    std::ptr::null_mut(),
                )
            };
            if read == 0 {
                break "read failed";
            }
            if got == 0 {
                break "read nothing";
            }
            // HID's parser takes a report as long as the device's longest
            // one; a shorter one (of another report id) is padded with zeros.
            let got = (got as usize).min(report.len());
            report[got..].fill(0);
            let report = report.as_mut_slice();
            for (i, range) in self.shape.axes.iter().enumerate() {
                if let Some(range) = range
                    && let Some(value) = self.parser.value(USAGE_X + i as u16, report)
                {
                    let value = range.value(value);
                    raw.axes[i] = Some(value);
                    if !seen[i] {
                        seen[i] = true;
                        off[i] = off_centre(&self.shape, i, value);
                        if off[i] {
                            tracing::warn!(
                                axis = AXIS_NAMES[i],
                                "generic pad: an axis that should rest at its centre does not \
                                 (a throttle or a pedal?); it is not read until the pad reconnects"
                            );
                        }
                    }
                }
            }
            if let Some(range) = self.shape.hat
                && let Some(value) = self.parser.value(USAGE_HAT, report)
            {
                raw.hat = Some(range.value(value));
            }
            if let Some(held) = self.parser.usages(BUTTON_PAGE, report, &mut buttons) {
                raw.buttons = held;
            }
            if let Some(held) = self.parser.usages(GENERIC_DESKTOP, report, &mut desktop) {
                raw.desktop = held;
            }
            let mut read = raw.clone();
            for (value, off) in read.axes.iter_mut().zip(off) {
                if off {
                    *value = None;
                }
            }
            let state = state(&self.shape, &read, &self.layout);
            let mut pads = lock();
            let Some(pad) = pads.iter_mut().find(|pad| pad.id == self.id) else {
                break "forgotten";
            };
            pad.state = Some(state);
            if pad.raw != raw {
                pad.raw = raw.clone();
            }
        };
        let name = lock()
            .iter()
            .find(|pad| pad.id == self.id)
            .map(|pad| pad.name.clone())
            .unwrap_or_default();
        tracing::info!(why, name = %name, "generic pad disconnected");
        lock().retain(|pad| pad.id != self.id);
    }
}

/// `victory pads`: lists the generic pads found and, for `seconds`,
/// prints what each one sends whenever it changes.
pub(in super::super) fn monitor(seconds: u64) {
    let found = Instant::now();
    pads();
    while lock().is_empty() && found.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(100));
    }
    {
        let pads = lock();
        if pads.is_empty() {
            println!("Generic HID pads: none found.");
            return;
        }
        println!("Generic HID pads:");
        for (n, pad) in pads.iter().enumerate() {
            println!(
                "  pad {}: {}, {}, {} buttons, VICTORY_PAD_BUTTONS={}",
                n + 1,
                pad.name,
                pad.shape.describe(),
                pad.buttons,
                pad.layout.text()
            );
        }
    }
    println!(
        "\nPress each button and move each stick ({seconds} s; Ctrl+C ends).\n\
         VICTORY_PAD_BUTTONS lists the button numbers for A,B,X,Y,LB,RB,LT,RT,View,Menu,LS,RS\n\
         (Xbox names, by position: A south, B east, X west, Y north).\n"
    );
    let end = Instant::now() + Duration::from_secs(seconds);
    let mut last: Vec<(u64, String)> = Vec::new();
    while Instant::now() < end {
        let now: Vec<(u64, String)> = lock()
            .iter()
            .enumerate()
            .filter_map(|(n, pad)| {
                let state = pad.state?;
                Some((
                    pad.id,
                    format!("pad {}: {}", n + 1, line(&pad.shape, &pad.raw, &state)),
                ))
            })
            .collect();
        for entry in &now {
            if !last.contains(entry) {
                println!("{}", entry.1);
            }
        }
        last = now;
        std::thread::sleep(Duration::from_millis(30));
    }
}
