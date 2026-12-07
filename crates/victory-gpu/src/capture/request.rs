use super::*;

/// The folder frames go to, if capturing.
pub(crate) fn folder() -> Option<&'static PathBuf> {
    static FOLDER: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    FOLDER
        .get_or_init(|| std::env::var_os("VICTORY_CAPTURE").map(PathBuf::from))
        .as_ref()
}

/// A queued present may ask about an earlier frame after the next request arrives.
#[derive(Default)]
pub(crate) struct RequestedFrames {
    frames: Mutex<BTreeSet<u64>>,
    latest: AtomicU64,
}

impl RequestedFrames {
pub(crate) fn consume(&self, marker: &Path, presented: u64) -> io::Result<Option<u64>> {
        match std::fs::remove_file(marker) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        // Commands for presented + 1 may already be recording.
        let frame = presented + 2;
        self.frames.lock().unwrap_or_else(|e| e.into_inner()).insert(frame);
        self.latest.fetch_max(frame, Ordering::Release);
        Ok(Some(frame))
    }

pub(crate) fn contains(&self, frame: u64) -> bool {
        let latest = self.latest.load(Ordering::Acquire);
        if latest == 0 || frame > latest {
            return false;
        }
        frame == latest || self.frames.lock().unwrap_or_else(|e| e.into_inner()).contains(&frame)
    }
}

pub(crate) static REQUESTS: RequestedFrames = RequestedFrames {
    frames: Mutex::new(BTreeSet::new()),
    latest: AtomicU64::new(0),
};

pub(crate) fn poll_request(presented: u64) {
    dlss::poll_capture_window(presented);
    static MARKER: OnceLock<Option<PathBuf>> = OnceLock::new();
    let marker = MARKER.get_or_init(|| {
        if crate::switch::on("VICTORY_CAPTURE_ON_REQUEST") {
            folder().map(|dir| dir.join("next-frame.request"))
        } else {
            None
        }
    });
    let Some(marker) = marker else { return };
    static NEXT_POLL: Mutex<Option<Instant>> = Mutex::new(None);
    let mut next = NEXT_POLL.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if next.is_some_and(|due| now < due) {
        return;
    }
    *next = Some(now + Duration::from_millis(250));
    match REQUESTS.consume(marker, presented) {
        Ok(Some(frame)) => tracing::info!(frame, "capturing the requested frame"),
        Ok(None) => {}
        Err(error) => tracing::warn!(path = ?marker, %error, "capture request could not be consumed"),
    }
}

/// Frames listed in `VICTORY_CAPTURE_FRAMES` (comma-separated): saved
/// too, and their draws traced at debug level.
pub(crate) fn listed(n: u64) -> bool {
    if REQUESTS.contains(n) {
        return true;
    }
    static LIST: std::sync::OnceLock<Vec<u64>> = std::sync::OnceLock::new();
    let named = LIST
        .get_or_init(|| {
            let list = std::env::var("VICTORY_CAPTURE_FRAMES").unwrap_or_default();
            list.split(',')
                .filter_map(|f| f.trim().parse().ok())
                .collect()
        })
        .contains(&n);
    // `VICTORY_CAPTURE_WORLD`: also the 2nd and the 6th frame after the first
    // one that ran 500 draws or more (a title's first 3D frames: their
    // numbers depend on how long the menus were shown), and the 30th and
    // the 80th (the title opens with a cutscene made in the
    // engine: later shots of it, in case the first is dark by design).
    //
    // `VICTORY_CAPTURE_WORLD_ALSO` (comma-separated): more frames counted
    // from that first one (the title's blue patches show from
    // about the 118th frame on, when the window's model has arrived and
    // the reflections hold values: none of the four above has them).
    static ALSO: std::sync::OnceLock<Vec<u64>> = std::sync::OnceLock::new();
    let also = ALSO.get_or_init(|| {
        let list = std::env::var("VICTORY_CAPTURE_WORLD_ALSO").unwrap_or_default();
        list.split(',')
            .filter_map(|f| f.trim().parse().ok())
            .collect()
    });
    let first = WORLD.load(std::sync::atomic::Ordering::Relaxed);
    let after = n.wrapping_sub(first);
    named
        || n == F9_FRAME.load(std::sync::atomic::Ordering::Relaxed)
        || first != u64::MAX && ([2, 6, 30, 80].contains(&after) || also.contains(&after) || by_time(n))
}

/// The frame F9 asked for (with a capture folder): treated as listed.
pub(crate) static F9_FRAME: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);

/// At the present of `frame`, with a capture folder: F9 pressed (our window in front) asks for
/// frame + 2, the first one recorded wholly after the press.
pub(crate) fn poll_f9(frame: u64) {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F9};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    static DOWN: AtomicBool = AtomicBool::new(false);
    if folder().is_none() {
        return;
    }
    // SAFETY: a plain query.
    let down = unsafe { GetAsyncKeyState(i32::from(VK_F9)) } < 0;
    if DOWN.swap(down, Relaxed) || !down {
        return;
    }
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    if process == std::process::id() {
        F9_FRAME.store(frame + 2, Relaxed);
        tracing::info!(frame = frame + 2, "F9: this frame and its targets are captured");
    }
}

/// The formatter in [`op`] runs outside the recorder lock. A slow caller can
/// finish after calls for a newer Present. Keep each frame's line number and
/// reopen its file in append mode only if this run already started it.
#[cfg(feature = "diagnostics")]
#[derive(Default)]
pub(crate) struct OperationLogs {
    open: Option<(u64, std::fs::File)>,
    lines: std::collections::BTreeMap<u64, u64>,
}

#[cfg(feature = "diagnostics")]
impl OperationLogs {
pub(crate) fn append(&mut self, folder: &Path, frame: u64, list: usize, what: &str) -> io::Result<()> {
        use std::io::Write;

        let mut file = match self.open.take() {
            Some((current, file)) if current == frame => file,
            previous => {
                drop(previous);
                let path = folder.join(format!("frame-{frame}-ops.txt"));
                if self.lines.contains_key(&frame) {
                    std::fs::OpenOptions::new().append(true).open(path)?
                } else {
                    std::fs::File::create(path)?
                }
            }
        };
        let n = self.lines.entry(frame).or_default();
        *n += 1;
        let result = writeln!(file, "{n} list {list:#x} {what}");
        self.open = Some((frame, file));
        result
    }
}
