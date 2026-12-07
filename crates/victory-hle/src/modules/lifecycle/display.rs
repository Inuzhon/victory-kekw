use super::*;

/// Opts the process into Per-Monitor V2 DPI awareness (`VICTORY_DPI_AWARE=0`
/// leaves Windows virtualization on) so high-DPI 4K and ultrawide displays
/// report physical pixels instead of DWM-scaled coordinates.
pub(crate) fn ensure_dpi_aware() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("VICTORY_DPI_AWARE").is_some_and(|v| v == "0") {
            return;
        }
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
        // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = (DPI_AWARENESS_CONTEXT)-4
        const PER_MONITOR_AWARE_V2: isize = -4;
        // SAFETY: `user32.dll` is loaded in GUI processes; signature matches Win32 ABI.
        unsafe {
            let user32 = GetModuleHandleW(w!("user32.dll"));
            if !user32.is_null()
                && let Some(proc) = GetProcAddress(user32, c"SetProcessDpiAwarenessContext".as_ptr().cast())
            {
                let set_dpi: unsafe extern "system" fn(isize) -> i32 = std::mem::transmute(proc);
                let ok = set_dpi(PER_MONITOR_AWARE_V2);
                tracing::info!(ok = ok != 0, "per-monitor v2 DPI awareness requested");
            }
        }
    });
}

/// Computes the centred `(x, y, w, h)` box for `content_w` x `content_h`
/// inside `screen_w` x `screen_h`, preserving proportions unless `stretch`.
pub(crate) fn fullscreen_box(
    screen_w: i32,
    screen_h: i32,
    content_w: i32,
    content_h: i32,
    stretch: bool,
) -> (i32, i32, i32, i32) {
    if stretch || content_w <= 0 || content_h <= 0 || screen_w <= 0 || screen_h <= 0 {
        return (0, 0, screen_w, screen_h);
    }
    let scale = f64::min(
        f64::from(screen_w) / f64::from(content_w),
        f64::from(screen_h) / f64::from(content_h),
    );
    let w = ((f64::from(content_w) * scale).round() as i32).clamp(1, screen_w);
    let h = ((f64::from(content_h) * scale).round() as i32).clamp(1, screen_h);
    ((screen_w - w) / 2, (screen_h - h) / 2, w, h)
}

pub(crate) fn spawn_backdrop(hwnd: HWND, screen: RECT) {
    use windows_sys::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    static CLASS: std::sync::Once = std::sync::Once::new();
    const CLASS_NAME: PCWSTR = w!("VictoryBackdrop");
    // SAFETY: registers a minimal black-background class once and creates a disabled,
    // non-activating tool window placed directly behind `hwnd` in Z-order.
    unsafe {
        CLASS.call_once(|| {
            let wc = wm::WNDCLASSEXW {
                cbSize: size_of::<wm::WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(wm::DefWindowProcW),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: GetModuleHandleW(std::ptr::null()),
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: GetStockObject(BLACK_BRUSH),
                lpszMenuName: std::ptr::null(),
                lpszClassName: CLASS_NAME,
                hIconSm: std::ptr::null_mut(),
            };
            let _ = wm::RegisterClassExW(&wc);
        });
        let backdrop = wm::CreateWindowExW(
            wm::WS_EX_TOOLWINDOW | wm::WS_EX_NOACTIVATE,
            CLASS_NAME,
            w!(""),
            wm::WS_POPUP | wm::WS_DISABLED,
            screen.left,
            screen.top,
            screen.right - screen.left,
            screen.bottom - screen.top,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        );
        if !backdrop.is_null() {
            wm::SetPropW(hwnd, BACKDROP_PROP, backdrop);
            wm::SetWindowPos(
                backdrop,
                hwnd,
                screen.left,
                screen.top,
                screen.right - screen.left,
                screen.bottom - screen.top,
                wm::SWP_NOACTIVATE | wm::SWP_SHOWWINDOW,
            );
        }
    }
}

pub(crate) fn fullscreen(hwnd: HWND, orig_w: i32, orig_h: i32) {
    if !enabled("VICTORY_FULLSCREEN") {
        return;
    }
    ensure_dpi_aware();
    let stretch = std::env::var_os("VICTORY_FULLSCREEN").is_some_and(|v| v == "stretch");
    // SAFETY: this thread owns the newly created top-level window.
    unsafe {
        let (cw, ch) = if orig_w > 0 && orig_h > 0 {
            (orig_w, orig_h)
        } else {
            let mut client = RECT::default();
            if wm::GetClientRect(hwnd, &mut client) != 0 {
                (client.right - client.left, client.bottom - client.top)
            } else {
                (0, 0)
            }
        };
        let (sw, sh) = std::env::var("VICTORY_FULLSCREEN_RES")
            .ok()
            .as_deref()
            .and_then(parse_window_limit)
            .unwrap_or_else(|| (wm::GetSystemMetrics(wm::SM_CXSCREEN), wm::GetSystemMetrics(wm::SM_CYSCREEN)));
        let screen = RECT { left: 0, top: 0, right: sw, bottom: sh };
        let (x, y, width, height) = place_borderless(hwnd, screen, (cw, ch), stretch);
        tracing::info!(
            screen = ?(sw, sh),
            content = ?(cw, ch),
            placed = ?(x, y, width, height),
            stretch,
            "borderless fullscreen applied"
        );
    }
}

/// The style bits of a borderless full-screen window: no frame or title
/// bar, `WS_POPUP`, none of the edge styles. Pure, for testing.
pub(crate) fn borderless_style(style: u32, ex: u32) -> (u32, u32) {
    (
        (style & !wm::WS_OVERLAPPEDWINDOW) | wm::WS_POPUP,
        ex & !(wm::WS_EX_CLIENTEDGE | wm::WS_EX_WINDOWEDGE | wm::WS_EX_DLGMODALFRAME | wm::WS_EX_STATICEDGE),
    )
}

/// What a window was before it was made borderless: Alt+Enter goes back to it.
pub(crate) struct Windowed {
    pub(crate) window: usize,
    pub(crate) style: u32,
    pub(crate) ex: u32,
    pub(crate) rect: RECT,
    pub(crate) client: (i32, i32),
}
pub(crate) static WINDOWED: Mutex<Option<Windowed>> = Mutex::new(None);

/// Makes `hwnd` borderless over `area` (screen coordinates), keeping what
/// it was to go back to.
///
/// # Safety
/// `hwnd` is a window of this thread.
pub(crate) unsafe fn enter_borderless(hwnd: HWND, area: RECT, client: (i32, i32)) {
    // SAFETY: the caller's window; local out-parameters.
    unsafe {
        let original = {
            let mut windowed = WINDOWED.lock().unwrap_or_else(|e| e.into_inner());
            if windowed.as_ref().is_some_and(|w| w.window == hwnd as usize) {
                None
            } else {
                let style = wm::GetWindowLongW(hwnd, wm::GWL_STYLE) as u32;
                let ex = wm::GetWindowLongW(hwnd, wm::GWL_EXSTYLE) as u32;
                let mut rect = RECT::default();
                wm::GetWindowRect(hwnd, &mut rect);
                *windowed = Some(Windowed { window: hwnd as usize, style, ex, rect, client });
                Some((style, ex))
            }
        };
        if let Some((style, ex)) = original {
            let (style, ex) = borderless_style(style, ex);
            wm::SetWindowLongW(hwnd, wm::GWL_STYLE, style as i32);
            wm::SetWindowLongW(hwnd, wm::GWL_EXSTYLE, ex as i32);
        }
        wm::SetWindowPos(hwnd, std::ptr::null_mut(), area.left, area.top, area.right - area.left, area.bottom - area.top,
            wm::SWP_FRAMECHANGED | wm::SWP_NOZORDER | wm::SWP_NOACTIVATE);
    }
}

/// Change the window on its Win32 thread. The swap chain keeps the title's
/// render size. Returning to windowed mode also removes any backdrop.
pub(crate) fn set_display_mode(hwnd: HWND, mode: usize) {
    use windows_sys::Win32::Graphics::Gdi as gdi;
    // SAFETY: runs on the window's thread; local structures.
    unsafe {
        if mode == 1 {
            let saved = {
                let mut windowed = WINDOWED.lock().unwrap_or_else(|e| e.into_inner());
                if windowed.as_ref().is_some_and(|w| w.window == hwnd as usize) { windowed.take() } else { None }
            };
            if let Some(saved) = saved {
                remove_backdrop(hwnd);
                wm::SetWindowLongW(hwnd, wm::GWL_STYLE, saved.style as i32);
                wm::SetWindowLongW(hwnd, wm::GWL_EXSTYLE, saved.ex as i32);
                let r = saved.rect;
                wm::SetWindowPos(hwnd, std::ptr::null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top,
                    wm::SWP_FRAMECHANGED | wm::SWP_NOZORDER | wm::SWP_NOACTIVATE);
            }
            wm::SetPropW(hwnd, victory_gpu::SETTINGS_DISPLAY_MODE_PROP, 1_usize as HWND);
            return;
        }
        let mut info: gdi::MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<gdi::MONITORINFO>() as u32;
        let monitor = gdi::MonitorFromWindow(hwnd, gdi::MONITOR_DEFAULTTONEAREST);
        if monitor.is_null() || gdi::GetMonitorInfoW(monitor, &mut info) == 0 {
            return;
        }
        let saved = WINDOWED.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            .filter(|w| w.window == hwnd as usize).map(|w| w.client);
        let client = saved.unwrap_or_else(|| {
            let mut rect = RECT::default();
            wm::GetClientRect(hwnd, &mut rect);
            (rect.right - rect.left, rect.bottom - rect.top)
        });
        place_borderless(hwnd, info.rcMonitor, client, mode == 3);
    }
}

pub(crate) fn place_borderless(hwnd: HWND, screen: RECT, (cw, ch): (i32, i32), stretch: bool) -> (i32, i32, i32, i32) {
    let (sw, sh) = (screen.right - screen.left, screen.bottom - screen.top);
    let (x, y, width, height) = fullscreen_box(sw, sh, cw, ch, stretch);
    let (x, y) = (x + screen.left, y + screen.top);
    // SAFETY: this runs inside the creation hook or the procedure on the window's thread.
    unsafe {
        remove_backdrop(hwnd);
        enter_borderless(hwnd, RECT { left: x, top: y, right: x + width, bottom: y + height }, (cw, ch));
        let bars = std::env::var_os("VICTORY_FULLSCREEN_BARS").is_none_or(|v| v != "0");
        if bars && cw >= 320 && ch >= 200 && (width < sw || height < sh) {
            spawn_backdrop(hwnd, screen);
        }
        wm::SetPropW(hwnd, victory_gpu::SETTINGS_DISPLAY_MODE_PROP, (if stretch { 3_usize } else { 2_usize }) as HWND);
    }
    (x, y, width, height)
}

pub(crate) fn remove_backdrop(hwnd: HWND) {
    // SAFETY: this belongs to the title window and is destroyed on its owner thread.
    unsafe {
        let backdrop = wm::RemovePropW(hwnd, BACKDROP_PROP);
        if !backdrop.is_null() {
            wm::DestroyWindow(backdrop);
        }
    }
}

pub(crate) fn toggle_fullscreen(hwnd: HWND) {
    // SAFETY: query on the window receiving Alt+Enter.
    let mode = unsafe { wm::GetPropW(hwnd, victory_gpu::SETTINGS_DISPLAY_MODE_PROP) } as usize;
    set_display_mode(hwnd, if mode > 1 { 1 } else { 3 });
}

/// Alt+Enter as the window procedure sees it: the key's down, up or
/// character message with Alt held (bit 29 of `lparam`). Pure, for testing.
pub(crate) fn is_alt_enter(message: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;
    let alt = lparam & (1 << 29) != 0;
    match message {
        wm::WM_SYSKEYDOWN | wm::WM_SYSKEYUP => alt && wparam == VK_RETURN as usize,
        wm::WM_SYSCHAR => alt && wparam == 0x0d,
        _ => false,
    }
}

pub(crate) fn english_input() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse as kb;
    if !enabled("VICTORY_IME_ENGLISH") {
        return;
    }
    // SAFETY: enumerate loaded layouts; activate only on the window's thread.
    unsafe {
        static ENGLISH: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let layout = *ENGLISH.get_or_init(|| {
            let mut layouts = vec![std::ptr::null_mut(); kb::GetKeyboardLayoutList(0, std::ptr::null_mut()).max(0) as usize];
            let count = kb::GetKeyboardLayoutList(layouts.len() as i32, layouts.as_mut_ptr()).max(0) as usize;
            let found = layouts.iter().take(count).find(|&&h| h as usize & 0xffff_ffff == 0x0409_0409).copied();
            if found.is_none() { tracing::warn!("en-US keyboard layout unavailable; keeping current input language"); }
            found.unwrap_or(std::ptr::null_mut()) as usize
        });
        if layout != 0 { kb::ActivateKeyboardLayout(layout as kb::HKL, 0); }
    }
}
