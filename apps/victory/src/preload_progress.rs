//! Notification in the preload process, which exists before the game has a window.
//! The compiler reports its actual work; diagnostics on stdout keep their format.

use std::sync::Mutex;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    Scanning,
    Shaders { file: usize, files: usize },
    Pipelines,
    Library,
    Saving,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Reading {
    stage: Stage,
    done: usize,
    total: usize,
}

pub(crate) struct Notice {
    reading: std::sync::Arc<Mutex<Option<Reading>>>,
    #[cfg(windows)]
    window: Option<win::Window>,
}

impl Notice {
    #[cfg(windows)]
    pub(crate) fn new() -> Self {
        let reading = std::sync::Arc::new(Mutex::new(None));
        let window = win::Window::start(reading.clone());
        Self { reading, window }
    }

    pub(crate) fn update(notice: Option<&Self>, stage: Stage, done: usize, total: usize) {
        let Some(notice) = notice else { return };
        let mut current = notice.reading.lock().unwrap_or_else(|e| e.into_inner());
        // Reports from workers can arrive out of order within the same stage.
        if current.is_some_and(|r| r.stage == stage && r.total == total && r.done > done) {
            return;
        }
        *current = Some(Reading { stage, done: done.min(total), total });
    }
}

#[cfg(windows)]
impl Drop for Notice {
    fn drop(&mut self) {
        // Close before the parent starts the title, even after an error.
        drop(self.window.take());
    }
}

#[cfg(windows)]
mod win {
    use super::{Reading, Stage};
    use std::{ptr, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}}, thread, time::{Duration, Instant}};
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    };

    type Status = Mutex<Option<Reading>>;
    const CLASS: *const u16 = windows_sys::w!("VictoryShaderNotice");
    const DELAY: Duration = Duration::from_millis(650);
    const UPDATE: Duration = Duration::from_millis(100);

    pub(super) struct Window {
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl Window {
        pub(super) fn start(reading: Arc<Status>) -> Option<Self> {
            let stop = Arc::new(AtomicBool::new(false));
            let cancelled = stop.clone();
            let thread = thread::Builder::new().name("shader notice".into())
                .spawn(move || run(&reading, &cancelled)).ok()?;
            Some(Self { stop, thread: Some(thread) })
        }
    }

    impl Drop for Window {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                thread.thread().unpark();
                let _ = thread.join();
            }
        }
    }

    fn run(status: &Arc<Status>, stop: &AtomicBool) {
        let began = Instant::now();
        let mut hwnd: HWND = ptr::null_mut();
        let mut previous = None;
        while !stop.load(Ordering::Acquire) {
            let reading = *status.lock().unwrap_or_else(|e| e.into_inner());
            if began.elapsed() >= DELAY && reading.is_some() {
                // SAFETY: this thread creates, paints and destroys the window. The status pointer
                // is borrowed from the Arc held by the thread and stays live until DestroyWindow.
                unsafe {
                    if hwnd.is_null() {
                        hwnd = create(Arc::as_ptr(status));
                        if hwnd.is_null() { return; }
                    }
                    if reading != previous {
                        InvalidateRect(hwnd, ptr::null(), 0);
                        previous = reading;
                    }
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
            thread::park_timeout(UPDATE);
        }
        // SAFETY: if creation succeeded, this is the creating thread and the window is still live.
        if !hwnd.is_null() { unsafe { DestroyWindow(hwnd) }; }
    }

    unsafe fn create(status: *const Status) -> HWND {
        // SAFETY: local window class and work-area structures; status is valid for this window's lifetime.
        unsafe {
            let _ = SetProcessDPIAware();
            let instance = GetModuleHandleW(ptr::null());
            let class = WNDCLASSW { lpfnWndProc: Some(procedure), hInstance: instance, lpszClassName: CLASS, ..Default::default() };
            if RegisterClassW(&class) == 0 { return ptr::null_mut(); }
            let mut work = RECT::default();
            if SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0) == 0 {
                return ptr::null_mut();
            }
            let width = ((work.right - work.left) / 4).clamp(356, 486);
            let height = 108;
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TRANSPARENT,
                CLASS, windows_sys::w!("VIctory shader preparation"), WS_POPUP | WS_VISIBLE,
                work.right - width - 18, work.top + 18, width, height,
                ptr::null_mut(), ptr::null_mut(), instance, status.cast(),
            )
        }
    }

    unsafe extern "system" fn procedure(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        // SAFETY: Win32 supplies a CREATESTRUCTW during WM_NCCREATE. Only this window's
        // status pointer is read back, and it lives until the creating thread destroys the window.
        unsafe {
            match message {
                WM_NCCREATE => {
                    let create = &*(lparam as *const CREATESTRUCTW);
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
                }
                WM_NCHITTEST => return HTTRANSPARENT as LRESULT,
                WM_MOUSEACTIVATE => return MA_NOACTIVATE as LRESULT,
                WM_CLOSE => return 0,
                WM_PAINT => {
                    let mut ps = PAINTSTRUCT::default();
                    let dc = BeginPaint(hwnd, &mut ps);
                    let status = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Status;
                    let reading = status.as_ref()
                        .and_then(|status| *status.lock().unwrap_or_else(|e| e.into_inner()));
                    if let Some(reading) = reading {
                        let mut rect = RECT::default();
                        GetClientRect(hwnd, &mut rect);
                        paint(dc, rect.right, reading);
                    }
                    EndPaint(hwnd, &ps);
                    return 0;
                }
                _ => {}
            }
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
    }

    fn paint(dc: HDC, width: i32, reading: Reading) {
        const BASE: u32 = 0x181818;
        const BORDER: u32 = 0x424242;
        const TEXT: u32 = 0xe8eef1;
        const MUTED: u32 = 0xa8abac;
        const ACCENT: u32 = 0x76c2f4;
        let fill = |left, top, right, bottom, colour| {
            let rect = RECT { left, top, right, bottom };
            // SAFETY: DC belongs to BeginPaint, the temporary brush and rectangle live through FillRect.
            unsafe {
                let brush = CreateSolidBrush(colour);
                if !brush.is_null() {
                    FillRect(dc, &rect, brush);
                    DeleteObject(brush);
                }
            }
        };
        let text = |s: &str, left, top, right, bottom, size: i32, weight, colour, align| {
            let span: Vec<u16> = s.encode_utf16().chain([0]).collect();
            let mut rect = RECT { left, top, right, bottom };
            // SAFETY: the UTF-16 span and paint DC are live; fonts are deselected before deletion.
            unsafe {
                let font = CreateFontW(-size, 0, 0, 0, weight, 0, 0, 0,
                    u32::from(DEFAULT_CHARSET), 0, 0, u32::from(ANTIALIASED_QUALITY), 0, windows_sys::w!("Segoe UI"));
                let old = if font.is_null() { ptr::null_mut() } else { SelectObject(dc, font) };
                SetBkMode(dc, TRANSPARENT as i32);
                SetTextColor(dc, colour);
                DrawTextW(dc, span.as_ptr(), (span.len() - 1) as i32, &mut rect, align | DT_NOPREFIX | DT_SINGLELINE | DT_VCENTER);
                if !old.is_null() { SelectObject(dc, old); }
                if !font.is_null() { DeleteObject(font); }
            }
        };
        let detail = match reading.stage {
            Stage::Scanning => "Scanning files".into(),
            Stage::Shaders { file, files } => format!("Shader records · file {file} of {files}"),
            Stage::Pipelines => "Building pipelines".into(),
            Stage::Library => "Preparing pipeline library".into(),
            Stage::Saving => "Saving cache".into(),
        };
        fill(0, 0, width, 108, BORDER);
        fill(1, 1, width - 1, 107, BASE);
        text("Preparing shaders", 16, 11, width - 86, 44, 20, 600, TEXT, DT_LEFT);
        text(&detail, 16, 69, width - 146, 92, 14, 400, MUTED, DT_LEFT);
        fill(16, 55, width - 16, 59, BORDER);
        if reading.total > 0 {
            let fraction = reading.done as f64 / reading.total as f64;
            let done = ((width - 32) as f64 * fraction).round() as i32;
            fill(16, 55, 16 + done, 59, ACCENT);
            text(&format!("{}%", (fraction * 100.0).floor() as u32),
                width - 84, 11, width - 16, 44, 20, 600, ACCENT, DT_RIGHT);
            text(&format!("{} / {}", reading.done, reading.total),
                width - 135, 69, width - 16, 92, 14, 400, MUTED, DT_RIGHT);
        }
    }
}
