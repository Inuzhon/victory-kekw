use super::*;

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "lifecycle",
        dlls: &[
            "api-ms-win-core-psm-appnotify-*",
            "ext-ms-win-rtcore-ntuser-window-*",
        ],
        exports: vec![
            hle_export!(RegisterAppStateChangeNotification),
            hle_export!(UnregisterAppStateChangeNotification),
            hle_export!(RegisterAppConstrainedChangeNotification),
            hle_export!(UnregisterAppConstrainedChangeNotification),
            hle_export!(CreateWindowExW),
            hle_export!(CreateWindowExA),
        ],
    }
}

/// Whether `message` is a key, character, raw-input or mouse message (`WM_INPUT`, `WM_KEYFIRST`
/// to `WM_KEYLAST`, `WM_MOUSEFIRST` to `WM_MOUSELAST`).
#[cfg(windows)]
pub(crate) fn keys_or_mouse(message: u32) -> bool {
    message == 0x00FF || (0x0100..=0x0109).contains(&message) || (0x0200..=0x020E).contains(&message)
}

#[cfg(windows)]
pub(crate) fn mod_mouse_wparam(mut flags: usize, captured: impl Fn(u8) -> bool) -> usize {
    // MK flags are distinct from VK values. Preserve wheel delta / X-button ID in the high word.
    for (bit, vk) in [(1, 1), (2, 2), (4, 0x10), (8, 0x11), (16, 4), (32, 5), (64, 6)] {
        if flags & bit != 0 && captured(vk) {
            flags &= !bit;
        }
    }
    flags
}

#[cfg(windows)]
pub(crate) fn mod_owns_message(
    hwnd: HWND, message: u32, wparam: usize, lparam: isize,
    f1_open: bool, is_captured: impl Fn(u8) -> bool,
) -> bool {
    use std::{cell::RefCell, collections::BTreeSet};
    thread_local! {
        // The game must get the release of a press it saw before a mod opened.
        // Conversely, never deliver an orphan release when a mod closes on press.
        static HIDDEN: RefCell<BTreeSet<(usize, u8)>> = const { RefCell::new(BTreeSet::new()) };
    }
    if matches!(message, wm::WM_KILLFOCUS | wm::WM_NCDESTROY) {
        HIDDEN.with_borrow_mut(|held| held.retain(|(window, _)| *window != hwnd as usize));
        return false;
    }
    let Some(vk) = mod_message_key(message, wparam, lparam) else { return false; };
    let captured = !f1_open && is_captured(vk);
    HIDDEN.with_borrow_mut(|held| {
        let key = (hwnd as usize, vk);
        match message {
            wm::WM_KEYUP | wm::WM_SYSKEYUP | wm::WM_LBUTTONUP | wm::WM_RBUTTONUP
            | wm::WM_MBUTTONUP | wm::WM_XBUTTONUP => held.remove(&key),
            wm::WM_CHAR | wm::WM_DEADCHAR | wm::WM_SYSCHAR | wm::WM_SYSDEADCHAR => {
                captured || held.contains(&key)
            }
            wm::WM_KEYDOWN | wm::WM_SYSKEYDOWN if lparam & (1 << 30) != 0 => {
                captured || held.contains(&key)
            }
            _ => {
                if captured { held.insert(key); } else { held.remove(&key); }
                captured
            }
        }
    })
}

/// Character messages carry a character in wParam, but retain the originating
/// scan code in lParam. Keep capture correct for translated text and modifiers.
#[cfg(windows)]
pub(crate) fn mod_message_key(message: u32, wparam: usize, lparam: isize) -> Option<u8> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VSC_TO_VK_EX, MapVirtualKeyW};
    let physical = || {
        let scan = ((lparam >> 16) & 0xff) as u32;
        if scan == 0 { return None; }
        let extended = if lparam & (1 << 24) == 0 { 0 } else { 0xe000 };
        // SAFETY: this is a keyboard-layout query; zero means no mapping.
        u8::try_from(unsafe { MapVirtualKeyW(scan | extended, MAPVK_VSC_TO_VK_EX) })
            .ok().filter(|&vk| vk != 0)
    };
    match message {
        wm::WM_KEYDOWN | wm::WM_KEYUP | wm::WM_SYSKEYDOWN | wm::WM_SYSKEYUP => {
            let vk = u8::try_from(wparam).ok()?;
            if (0x10..=0x12).contains(&vk) { physical().or(Some(vk)) } else { Some(vk) }
        }
        wm::WM_CHAR | wm::WM_DEADCHAR | wm::WM_SYSCHAR | wm::WM_SYSDEADCHAR => physical(),
        wm::WM_LBUTTONDOWN | wm::WM_LBUTTONUP | wm::WM_LBUTTONDBLCLK => Some(1),
        wm::WM_RBUTTONDOWN | wm::WM_RBUTTONUP | wm::WM_RBUTTONDBLCLK => Some(2),
        wm::WM_MBUTTONDOWN | wm::WM_MBUTTONUP | wm::WM_MBUTTONDBLCLK => Some(4),
        wm::WM_XBUTTONDOWN | wm::WM_XBUTTONUP | wm::WM_XBUTTONDBLCLK => match wparam >> 16 {
            1 => Some(5),
            2 => Some(6),
            _ => None,
        },
        _ => None,
    }
}
