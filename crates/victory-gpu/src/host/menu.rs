//! The F1 settings menu. F1 shows and hides it while our window has the
//! focus; Q/E pick a section, Up/Down pick a setting, Left/Right change it, Enter runs the line
//! picked (save, save and restart, preload shaders, clear the shader cache,
//! reset, close), Esc closes. Preloading saves, ends this run and has the
//! launcher make every shader before the title starts again
//! (`VICTORY_PRELOAD=1`, `victory preload`); clearing does the same but has it
//! delete the shaders and pipelines made so far instead
//! (`VICTORY_CLEAR_SHADERS=1`, `victory clear-shaders`). Both ask for a second
//! Enter first. While it is
//! shown the title sees no keyboard (`crate::SETTINGS_MENU_OPEN`, read by the
//! input module). By default a pad still works. With `VICTORY_MENU_PAD=1`,
//! press both stick buttons on the physical pad in slot 0 to toggle F1. Use the D-pad to
//! navigate, A to select, and B to go back.
//!
//! A change is saved at once to the file
//! `VICTORY_MENU_FILE` names (`scripts\play-nvidia.ps1` sets it to
//! `victory-settings.txt` in the repository's folder and applies it at every
//! start). Settings marked Live also take effect in the running game. "SAVE AND RESTART" starts the
//! launcher again (`VICTORY_MENU_PLAY`, with `VICTORY_MENU_ARGS`) and ends
//! this run. The `VICTORY_MENU_...` settings are the launcher's own choices
//! (DLSS mode, frame generation, frame rate, console, picture size), which it
//! turns into the layer's switches; the others are the switches themselves.
//!
//! The presenter copies the rendered menu to the centre of its back buffer.

use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F3, VK_HOME, VK_LBUTTON,
    VK_LEFT, VK_MENU, VK_RBUTTON, VK_RETURN, VK_RIGHT, VK_UP,
};

use super::font::colours;
use super::{Host, HostList, transition};
mod layout;
mod global;
mod types;
mod nav;
mod save;
mod input;
mod frame;

pub use global::*;
pub(crate) use types::*;
mod mods;
mod environment;

use layout::{Canvas, Category, Control, Geometry, Hit, Page, ROWS, Row};

impl Item {
    /// Its values: [`ADAPTER`]'s are the PC's cards, found at the first look.
    fn values(&self) -> &'static [(&'static str, &'static str)] {
        if self.var == ADAPTER { adapters() } else { self.values }
    }
}

impl Then {
    /// The PowerShell that sets the start's variable, before the launcher's command.
    fn switch(self) -> &'static str {
        match self {
            Then::Play => "",
            Then::Preload => "$env:VICTORY_PRELOAD='1'; ",
            Then::ClearShaders => "$env:VICTORY_CLEAR_SHADERS='1'; ",
        }
    }
}



impl Buffers {
    fn new(host: &Host, format: DXGI_FORMAT, size: (u32, u32)) -> Option<Self> {
        let pitch = (size.0 * colours(format)?[0].len() as u32).next_multiple_of(256);
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: u64::from(pitch) * u64::from(size.1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let mut card: Option<ID3D12Resource> = None;
        // SAFETY: local descriptors and output pointer; the default-heap buffer is promoted on first copy.
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut card)
                .ok()?;
        }
        Some(Self { format, size, pitch, card: card?, used: false })
    }

    fn upload(&mut self, host: &Host, list: &HostList, paint: &Canvas) -> bool {
        let bytes = u64::from(self.pitch) * u64::from(self.size.1);
        let Some((upload, pointer)) = host.upload_buffer(bytes) else { return false };
        // SAFETY: this new mapped buffer is the size passed to the allocator and has no GPU readers yet.
        let output = unsafe { std::slice::from_raw_parts_mut(pointer, bytes as usize) };
        paint.write(self.format, self.pitch as usize, output);
        // Keep this upload until its own copy is settled, even if a key repeats before Present completes.
        list.keep(&upload);
        // SAFETY: an open list and sized buffers. The first copy promotes a COMMON buffer to COPY_DEST.
        unsafe {
            if self.used {
                crate::barstat::rb(&list.list, &[transition(&self.card, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
            }
            list.list.CopyResource(&self.card, &upload);
            crate::barstat::rb(&list.list, &[transition(&self.card, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        }
        self.used = true;
        true
    }

    fn copy(&self, list: &HostList, back: &ID3D12Resource, (x, y): (u32, u32)) {
        if !self.used { return; }
        // Every submitted list retains its source, including across resizes.
        list.keep(&self.card);
        // SAFETY: the source is COPY_SOURCE, the back buffer is COPY_DEST and the geometry fits both.
        unsafe {
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&self.card),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: self.format, Width: self.size.0, Height: self.size.1, Depth: 1, RowPitch: self.pitch,
                        },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(back),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.list.CopyTextureRegion(&to, x, y, 0, &from, None);
        }
    }
}

impl Overlay {
    fn draw(&mut self, target: &Target<'_>, geometry: Geometry, dirty: bool, paint: impl FnOnce() -> Option<Canvas>) -> bool {
        let key = (target.format, geometry.size);
        if self.failed_at == Some(key) {
            return false;
        }
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.size) != key) {
            self.buffers = Buffers::new(target.host, target.format, geometry.size);
            self.failed_at = self.buffers.is_none().then_some(key);
        }
        let Some(buffers) = &mut self.buffers else { return false };
        let written = !(dirty || !buffers.used) || paint().is_some_and(|canvas| buffers.upload(target.host, target.list, &canvas));
        buffers.copy(target.list, target.back, geometry.origin);
        written
    }
}

impl Menu {

}

/// The mouse and keyboard bindings (`bindings.ini`, F1's MOUSE AND KEYBOARD) as KEY BINDINGS
/// edits them: a line's keys replaced by the one pressed, written at once.
mod binds {
    use std::path::PathBuf;
    use std::sync::atomic::Ordering::Relaxed;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

    pub(super) const SENSITIVITY: &str = "Sensitivity";
    /// The name in the file, and on the line.
    pub(super) const ROWS: [(&str, &str); 21] = [
        ("MoveUp", "MOVE FORWARD"),
        ("MoveDown", "MOVE BACK"),
        ("MoveLeft", "MOVE LEFT"),
        ("MoveRight", "MOVE RIGHT"),
        ("RT", "RT (SHOOT, ACCELERATE)"),
        ("LT", "LT (AIM, BRAKE)"),
        ("A", "A (CONFIRM)"),
        ("B", "B (CROUCH, BACK)"),
        ("X", "X (RELOAD)"),
        ("Y", "Y (CAR IN OR OUT)"),
        ("LB", "LB (EQUIPMENT)"),
        ("RB", "RB (COVER)"),
        ("LS", "LEFT STICK CLICK"),
        ("RS", "RIGHT STICK CLICK"),
        ("Menu", "MENU"),
        ("View", "VIEW (MAP)"),
        ("DpadUp", "D-PAD UP"),
        ("DpadDown", "D-PAD DOWN"),
        ("DpadLeft", "D-PAD LEFT"),
        ("DpadRight", "D-PAD RIGHT"),
        (SENSITIVITY, "MOUSE SENSITIVITY"),
    ];

    pub(super) struct Binds {
        file: PathBuf,
        text: String,
        pub(super) at: usize,
        /// Waiting for a key: what was held when the wait began (it must be let go first).
        pub(super) waiting: Option<[bool; 256]>,
    }

    impl Binds {
        /// The file the game was started with (VICTORY_MNK_BINDINGS), if any.
        pub(super) fn open() -> Option<Binds> {
            Self::read(PathBuf::from(std::env::var_os("VICTORY_MNK_BINDINGS")?))
        }

        /// The bindings in `file`, if it reads.
        pub(super) fn read(file: PathBuf) -> Option<Binds> {
            let text = std::fs::read_to_string(&file).ok()?;
            let text = match victory_core::pad::current_keyboard_bindings(&text) {
                std::borrow::Cow::Borrowed(_) => text,
                std::borrow::Cow::Owned(updated) => updated,
            };
            Some(Binds { file, text, at: 0, waiting: None })
        }

        #[cfg(test)]
        pub(super) fn of(text: &str) -> Binds {
            Binds { file: PathBuf::new(), text: text.to_owned(), at: 0, waiting: None }
        }

        /// What the file sets `name` to, upper case ("" if nothing).
        pub(super) fn value(&self, name: &str) -> String {
            self.text.lines().find_map(|l| setting(l, name)).map(|v| v.trim().to_ascii_uppercase()).unwrap_or_default()
        }

        /// `name` set to `value` (its first line replaced, others of it dropped), written.
        /// What the list shows changes only once the file took it: the text was changed first,
        /// so after a write that failed (a read-only file, a folder gone, a full disk) the list
        /// showed a key the game did not use, under COULD NOT SAVE, and the next line that did
        /// save wrote that key with it.
        pub(super) fn set(&mut self, name: &str, value: &str) -> bool {
            let text = with(&self.text, name, value);
            let written = std::fs::write(&self.file, &text).is_ok();
            if written {
                self.text = text;
                crate::MNK_BINDINGS_CHANGED.fetch_add(1, Relaxed);
            }
            written
        }

        /// The sensitivity a step up or down (0.015 each), written; the new value.
        pub(super) fn sensitivity(&mut self, step: isize) -> Option<String> {
            let now = self.value(SENSITIVITY).parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.135);
            let next = format!("{:.3}", (now + 0.015 * step as f32).clamp(0.015, 1.5));
            self.set(SENSITIVITY, &next).then_some(next)
        }

        pub(super) fn listen(&mut self) {
            self.waiting = Some(held());
        }

        /// While waiting: a key or mouse button pressed since (not Esc, which cancels, nor F1).
        pub(super) fn heard(&mut self) -> Heard {
            self.heard_from(super::focused(), held)
        }

        /// [`Binds::heard`]'s rule, with `ours` (a window of ours is in front) and the keys held
        /// now given. `GetAsyncKeyState` answers for the whole desktop, not for our window: the
        /// menu's own keys are only counted while we are in front (`watch_keys`), but a wait for
        /// a key went on after Alt+Tab or a click on another window, and the next key typed or
        /// button clicked there was written to `bindings.ini`. So a wait ends, with the line as
        /// it was, as soon as we are not in front, before any key is asked for.
        pub(super) fn heard_from(&mut self, ours: bool, held: impl FnOnce() -> [bool; 256]) -> Heard {
            let Some(was) = self.waiting.as_mut() else { return Heard::Nothing };
            if !ours {
                self.waiting = None;
                return Heard::Lost;
            }
            let now = held();
            let key = (1..255).find(|&vk| now[vk] && !was[vk] && !matches!(vk, 0x1B | 0x70)).map(|vk| vk as u8);
            *was = now;
            match key {
                Some(vk) => {
                    self.waiting = None;
                    Heard::Key(vk)
                }
                None => Heard::Nothing,
            }
        }
    }

    /// What a frame of [`Binds::heard`] came to.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum Heard {
        /// Not waiting, or nothing pressed yet.
        Nothing,
        /// This key or mouse button: the wait is over.
        Key(u8),
        /// Another program is in front: the wait is over and nothing is bound.
        Lost,
    }

    fn held() -> [bool; 256] {
        let mut down = [false; 256];
        for (vk, d) in down.iter_mut().enumerate().skip(1).take(254) {
            // SAFETY: a plain query.
            *d = unsafe { GetAsyncKeyState(vk as i32) } < 0;
        }
        down
    }

    /// The value of a `name = value` line (case aside), comments cut.
    fn setting<'a>(line: &'a str, name: &str) -> Option<&'a str> {
        let (k, v) = line.split('#').next()?.split_once('=')?;
        k.trim().eq_ignore_ascii_case(name).then_some(v)
    }

    fn with(text: &str, name: &str, value: &str) -> String {
        let end = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let mut out: Vec<String> = Vec::new();
        let mut done = false;
        for line in text.lines() {
            if setting(line, name).is_some() {
                if !done {
                    out.push(format!("{name} = {value}"));
                    done = true;
                }
                continue;
            }
            out.push(line.to_owned());
        }
        if !done {
            out.push(format!("{name} = {value}"));
        }
        out.join(end) + end
    }

    /// A key as the bindings file names it (what the input module reads).
    pub(super) fn name(vk: u8) -> String {
        match vk {
            b'A'..=b'Z' | b'0'..=b'9' => (vk as char).to_string(),
            1 => "Mouse1".into(),
            2 => "Mouse2".into(),
            4 => "Mouse3".into(),
            5 => "Mouse4".into(),
            6 => "Mouse5".into(),
            8 => "Backspace".into(),
            9 => "Tab".into(),
            13 => "Enter".into(),
            16 => "Shift".into(),
            17 => "Ctrl".into(),
            18 => "Alt".into(),
            32 => "Space".into(),
            37 => "Left".into(),
            38 => "Up".into(),
            39 => "Right".into(),
            40 => "Down".into(),
            _ => format!("0x{vk:02X}"),
        }
    }

    #[cfg(test)]
    pub(super) fn edited(text: &str, name: &str, value: &str) -> String {
        with(text, name, value)
    }
}

#[cfg(test)]
mod tests;
