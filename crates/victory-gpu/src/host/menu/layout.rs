//! Shared geometry for the F1 renderer and input. GDI draws the panel only when
//! it changes; Present copies the resulting rectangle into the back buffer.

use std::{ptr, slice, sync::OnceLock};
use windows::Win32::Graphics::Dxgi::Common::*;
use windows_sys::Win32::{Foundation::RECT, Graphics::Gdi::*};

const WIDTH: i32 = 896;
const HEIGHT: i32 = 568;
const RAIL: i32 = 176;
const LIST: i32 = 200;
const RIGHT: i32 = WIDTH - 24;
const ROW_TOP: i32 = 112;
const ROW_HEIGHT: i32 = 28;
const LESS: i32 = 506;
const MORE: i32 = 697;
pub(super) const ROWS: usize = 11;
const CLOSE: Area = Area(836, 16, 36, 36);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Category {
    Display,
    Picture,
    Frames,
    Rays,
    Controls,
    Performance,
    Environment,
    Mods,
    Saves,
    Maintenance,
}

impl Category {
    pub(super) const ALL: [Self; 10] = [
        Self::Display, Self::Picture, Self::Frames, Self::Rays, Self::Controls,
        Self::Performance, Self::Environment, Self::Mods, Self::Saves, Self::Maintenance,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Display => "Display",
            Self::Picture => "Picture",
            Self::Frames => "Frames",
            Self::Rays => "Ray tracing",
            Self::Controls => "Controls",
            Self::Performance => "Performance",
            Self::Environment => "Environment",
            Self::Mods => "MODS",
            Self::Saves => "Saves",
            Self::Maintenance => "Maintenance",
        }
    }

    pub(super) fn step(self, direction: isize) -> Self {
        Self::ALL[(self as isize + direction).rem_euclid(Self::ALL.len() as isize) as usize]
    }
}

#[derive(Clone, Copy)]
struct Area(i32, i32, i32, i32);

impl Area {
    fn contains(self, (x, y): (i32, i32)) -> bool {
        let Self(left, top, width, height) = self;
        (left..left + width).contains(&x) && (top..top + height).contains(&y)
    }
}

fn tab(index: usize) -> Area {
    Area(16, 84 + 36 * index as i32, RAIL - 32, 32)
}

fn row_area(slot: usize) -> Area {
    Area(LIST, ROW_TOP + ROW_HEIGHT * slot as i32, RIGHT - LIST, ROW_HEIGHT)
}

#[derive(Clone, Copy)]
pub(super) struct Geometry {
    pub origin: (u32, u32),
    pub size: (u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Hit {
    Category(Category),
    Close,
    Row(usize, isize),
}

impl Geometry {
    pub(super) fn new((width, height): (u32, u32)) -> Option<Self> {
        if width < 320 || height < 240 {
            return None;
        }
        let scale = (height as f64 / 896.0)
            .min(width as f64 * 0.94 / f64::from(WIDTH))
            .min(height as f64 * 0.90 / f64::from(HEIGHT));
        let size = ((f64::from(WIDTH) * scale).round() as u32, (f64::from(HEIGHT) * scale).round() as u32);
        Some(Self { origin: ((width - size.0) / 2, (height - size.1) / 2), size })
    }

    pub(super) fn hit(self, (x, y): (u32, u32), rows: &[usize]) -> Option<Hit> {
        let x = x.checked_sub(self.origin.0)?;
        let y = y.checked_sub(self.origin.1)?;
        if x >= self.size.0 || y >= self.size.1 {
            return None;
        }
        // Invert the rounded-down edges in Canvas::rect, including the first pixel of a control.
        let pos = (((u64::from(x + 1) * WIDTH as u64 - 1) / u64::from(self.size.0)) as i32,
                   ((u64::from(y + 1) * HEIGHT as u64 - 1) / u64::from(self.size.1)) as i32);
        if CLOSE.contains(pos) {
            return Some(Hit::Close);
        }
        if let Some((_, &category)) = Category::ALL.iter().enumerate().find(|(i, _)| tab(*i).contains(pos)) {
            return Some(Hit::Category(category));
        }
        let (slot, &row) = rows.iter().enumerate().find(|(i, _)| row_area(*i).contains(pos))?;
        let y = row_area(slot).1;
        let step = if Area(LESS, y, 28, ROW_HEIGHT).contains(pos) { -1 }
            else if Area(MORE, y, 28, ROW_HEIGHT).contains(pos) { 1 }
            else { 0 };
        Some(Hit::Row(row, step))
    }

    #[cfg(test)]
    fn at(self, x: i32, y: i32) -> (u32, u32) {
        (self.origin.0 + x as u32 * self.size.0 / WIDTH as u32,
         self.origin.1 + y as u32 * self.size.1 / HEIGHT as u32)
    }

    #[cfg(test)]
    pub(super) fn row_at(self, slot: usize, step: isize) -> (u32, u32) {
        let x = match step { -1 => LESS + 14, 1 => MORE + 14, _ => LIST + 16 };
        self.at(x, row_area(slot).1 + ROW_HEIGHT / 2)
    }

    #[cfg(test)]
    pub(super) fn category_at(self, category: Category) -> (u32, u32) {
        let Area(x, y, w, h) = tab(category as usize);
        self.at(x + w / 2, y + h / 2)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Control {
    Choice,
    Action,
}

pub(super) struct Row {
    pub label: String,
    pub value: String,
    pub state: &'static str,
    pub control: Control,
    pub selected: bool,
}

impl Row {
    pub(super) fn action(label: String, selected: bool) -> Self {
        Self { label, value: String::new(), state: "", control: Control::Action, selected }
    }
}

pub(super) struct Page<'a> {
    pub category: Category,
    pub title: &'a str,
    pub rows: Vec<Row>,
    pub first: usize,
    pub total: usize,
    pub about: String,
    pub note: &'a str,
    pub empty: &'a str,
    pub back: bool,
    pub help: &'a str,
}

type Colour = u32;
const fn rgb(r: u32, g: u32, b: u32) -> Colour { r | g << 8 | b << 16 }
const BASE: Colour = rgb(24, 24, 24);
const RAIL_FILL: Colour = rgb(19, 19, 19);
const SURFACE: Colour = rgb(31, 31, 31);
const LINE: Colour = rgb(49, 49, 49);
const FOCUS: Colour = rgb(62, 51, 35);
const ACCENT: Colour = rgb(244, 194, 118);
const TEXT: Colour = rgb(241, 238, 232);
const MUTED: Colour = rgb(172, 171, 168);

#[derive(Clone, Copy)]
enum Type {
    Title,
    Section,
    Body,
    Small,
}

/// A top-down 32-bit DIB. All GDI handles stay on the drawing thread.
pub(super) struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u32,
    size: (u32, u32),
    logical: (i32, i32),
    fonts: [HFONT; 4],
}

impl Canvas {
    fn new(size: (u32, u32), logical: (i32, i32)) -> Option<Self> {
        let mut info = BITMAPINFO::default();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size.0 as i32,
            biHeight: -(size.1 as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        };
        // SAFETY: local DIB descriptor and out pointer. The DIB belongs to this DC until Drop.
        unsafe {
            let dc = CreateCompatibleDC(ptr::null_mut());
            if dc.is_null() { return None; }
            let mut bits = ptr::null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                if !bitmap.is_null() { DeleteObject(bitmap); }
                DeleteDC(dc);
                return None;
            }
            let previous = SelectObject(dc, bitmap);
            if previous.is_null() {
                DeleteObject(bitmap);
                DeleteDC(dc);
                return None;
            }
            SetBkMode(dc, TRANSPARENT as i32);
            let fonts = [(27, 600), (19, 600), (15, 400), (13, 400)].map(|(height, weight)| {
                let height = (height * size.1 as i32 / logical.1).max(7);
                CreateFontW(-height, 0, 0, 0, weight, 0, 0, 0,
                    u32::from(DEFAULT_CHARSET), 0, 0, u32::from(ANTIALIASED_QUALITY), 0,
                    windows_sys::w!("Segoe UI"))
            });
            Some(Self { dc, bitmap, previous, bits: bits.cast(), size, logical, fonts })
        }
    }

    fn rect(&self, Area(x, y, w, h): Area) -> RECT {
        let scale_x = |v| v * self.size.0 as i32 / self.logical.0;
        let scale_y = |v| v * self.size.1 as i32 / self.logical.1;
        RECT { left: scale_x(x), top: scale_y(y), right: scale_x(x + w), bottom: scale_y(y + h) }
    }

    fn fill(&self, area: Area, colour: Colour) {
        let rect = self.rect(area);
        // SAFETY: this DC and the temporary brush are live through FillRect.
        unsafe {
            let brush = CreateSolidBrush(colour);
            if !brush.is_null() {
                FillRect(self.dc, &rect, brush);
                DeleteObject(brush);
            }
        }
    }

    fn text(&self, area: Area, text: &str, kind: Type, colour: Colour, flags: u32) {
        if text.is_empty() { return; }
        let mut rect = self.rect(area);
        let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let font = self.fonts[kind as usize];
        // SAFETY: NUL-terminated UTF-16 with a nonzero character count and a local rectangle.
        unsafe {
            let previous = if font.is_null() { ptr::null_mut() } else { SelectObject(self.dc, font) };
            SetTextColor(self.dc, colour);
            DrawTextW(self.dc, wide.as_ptr(), (wide.len() - 1) as i32, &mut rect, flags | DT_NOPREFIX);
            if !previous.is_null() { SelectObject(self.dc, previous); }
        }
    }

    fn line(&self, area: Area, text: &str, kind: Type, colour: Colour, align: u32) {
        self.text(area, text, kind, colour, align | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    }

    pub(super) fn menu(size: (u32, u32), page: &Page<'_>) -> Option<Self> {
        let ui = Self::new(size, (WIDTH, HEIGHT))?;
        ui.fill(Area(0, 0, WIDTH, HEIGHT), BASE);
        ui.fill(Area(1, 69, RAIL - 1, 451), RAIL_FILL);
        ui.fill(Area(0, 68, WIDTH, 1), LINE);
        ui.fill(Area(RAIL, 69, 1, 451), LINE);
        ui.fill(Area(0, 520, WIDTH, 1), LINE);
        ui.line(Area(24, 12, 300, 44), "Settings", Type::Title, TEXT, DT_LEFT);
        ui.line(Area(488, 16, 324, 36), "Changes save automatically", Type::Small, MUTED, DT_RIGHT);
        ui.fill(CLOSE, SURFACE);
        ui.line(CLOSE, "×", Type::Section, TEXT, DT_CENTER);
        for (index, category) in Category::ALL.into_iter().enumerate() {
            let area = tab(index);
            let selected = category == page.category;
            if selected { ui.fill(area, FOCUS); }
            ui.line(Area(area.0 + 12, area.1, area.2 - 24, area.3),
                category.title(), Type::Body, if selected { ACCENT } else { MUTED }, DT_LEFT);
        }

        ui.line(Area(LIST, 76, RIGHT - LIST, 32), if page.title.is_empty() { page.category.title() } else { page.title },
            Type::Section, TEXT, DT_LEFT);
        for (slot, row) in page.rows.iter().enumerate() {
            let area = row_area(slot);
            let y = area.1;
            if row.selected { ui.fill(area, FOCUS); }
            let choice = row.control == Control::Choice;
            let environment = page.category == Category::Environment;
            let label_right = if environment { 632 } else if choice || !row.value.is_empty() { LESS - 8 } else { RIGHT - 136 };
            ui.line(Area(LIST + 12, y, label_right - LIST - 12, ROW_HEIGHT), &row.label, Type::Body, TEXT, DT_LEFT);
            if choice {
                let colour = if row.selected { ACCENT } else { MUTED };
                ui.line(Area(LESS, y, 28, ROW_HEIGHT), "‹", Type::Section, colour, DT_CENTER);
                ui.line(Area(MORE, y, 28, ROW_HEIGHT), "›", Type::Section, colour, DT_CENTER);
            }
            let value_area = if environment { Area(644, y, RIGHT - 656, ROW_HEIGHT) }
                else { Area(LESS + 28, y, MORE - LESS - 28, ROW_HEIGHT) };
            ui.line(value_area, &row.value, Type::Body, TEXT, if environment { DT_RIGHT } else { DT_CENTER });
            ui.line(Area(MORE + 32, y, RIGHT - MORE - 44, ROW_HEIGHT), row.state, Type::Small,
                if row.state == "Restart required" { ACCENT } else { MUTED }, DT_RIGHT);
            if !row.selected { ui.fill(Area(LIST + 12, y + ROW_HEIGHT - 1, RIGHT - LIST - 24, 1), LINE); }
        }
        if !page.empty.is_empty() {
            let y = ROW_TOP + page.rows.len() as i32 * ROW_HEIGHT + 4;
            ui.line(Area(LIST + 12, y, RIGHT - LIST - 24, ROW_HEIGHT), page.empty, Type::Body, MUTED, DT_LEFT);
        }
        if page.total > ROWS {
            let height = ROWS as i32 * ROW_HEIGHT;
            let thumb = (height * ROWS as i32 / page.total as i32).max(16);
            let y = ROW_TOP + (height - thumb) * page.first as i32 / (page.total - ROWS) as i32;
            ui.fill(Area(RIGHT + 6, ROW_TOP, 3, height), LINE);
            ui.fill(Area(RIGHT + 6, y, 3, thumb), MUTED);
        }

        ui.fill(Area(LIST, 436, RIGHT - LIST, 70), SURFACE);
        ui.text(Area(LIST + 12, 443, RIGHT - LIST - 24, 43), &page.about, Type::Small, MUTED, DT_WORDBREAK);
        ui.line(Area(LIST + 12, 483, RIGHT - LIST - 24, 21), page.note, Type::Small, ACCENT, DT_LEFT);

        let pad = crate::settings_pad_mode() != crate::SettingsPadMode::Off;
        let help = if !page.help.is_empty() {
            page.help
        } else if pad {
            "LB / RB  Section      D-pad  Select / adjust      A  Open      B  Back"
        } else if page.back {
            "Q / E  Section      ↑ / ↓  Select      ← / →  Adjust      Enter  Open      Esc  Back"
        } else {
            "Q / E  Section      ↑ / ↓  Select      ← / →  Adjust      Enter  Open      F1 / Esc  Close"
        };
        ui.line(Area(24, 521, WIDTH - 48, 46), help, Type::Small, MUTED, DT_LEFT);
        Some(ui)
    }

    pub(super) fn counter(size: (u32, u32), text: &str) -> Option<Self> {
        let w = size.0 as i32;
        // About 15px of text at 1080p, scaled with the counter height.
        let ui = Self::new(size, (w, 28))?;
        ui.fill(Area(0, 0, w, 28), BASE);
        ui.line(Area(8, 0, w - 16, 28), text, Type::Body, TEXT, DT_LEFT);
        Some(ui)
    }

    fn pixels(&self) -> &[u32] {
        // SAFETY: GDI flushes this thread's draw calls before we read the live DIB.
        unsafe {
            GdiFlush();
            slice::from_raw_parts(self.bits, self.size.0 as usize * self.size.1 as usize)
        }
    }

    pub(super) fn write(&self, format: DXGI_FORMAT, pitch: usize, output: &mut [u8]) {
        let width = self.size.0 as usize;
        let halves = LINEAR_HALF.get_or_init(|| std::array::from_fn(|value| {
            if value == 0 { return 0; }
            let s = value as f32 / 255.0;
            let linear = if s <= 0.04045 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) };
            // Every nonzero 8-bit channel converts to a normal positive half.
            ((linear.to_bits() - 0x3800_0000 + 0x1000) >> 13) as u16
        }));
        for (input, output) in self.pixels().chunks_exact(width).zip(output.chunks_exact_mut(pitch)) {
            if format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                for (&bgra, dst) in input.iter().zip(output.chunks_exact_mut(8)) {
                    let [b, g, r, _] = bgra.to_le_bytes();
                    for (dst, channel) in dst.chunks_exact_mut(2).zip([halves[r as usize], halves[g as usize], halves[b as usize], 0x3c00]) {
                        dst.copy_from_slice(&channel.to_le_bytes());
                    }
                }
            } else {
                for (&bgra, dst) in input.iter().zip(output.chunks_exact_mut(4)) {
                    let [b, g, r, _] = bgra.to_le_bytes();
                    match format {
                        DXGI_FORMAT_R10G10B10A2_UNORM => {
                            let ten = |v| (u32::from(v) * 1023 + 127) / 255;
                            dst.copy_from_slice(&(ten(r) | ten(g) << 10 | ten(b) << 20 | 3 << 30).to_le_bytes());
                        }
                        DXGI_FORMAT_B8G8R8A8_UNORM => dst.copy_from_slice(&[b, g, r, 255]),
                        _ => dst.copy_from_slice(&[r, g, b, 255]),
                    }
                }
            }
        }
    }
}

static LINEAR_HALF: OnceLock<[u16; 256]> = OnceLock::new();

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: release the GDI objects once, after deselecting the DIB.
        unsafe {
            SelectObject(self.dc, self.previous);
            DeleteObject(self.bitmap);
            for font in self.fonts {
                if !font.is_null() { DeleteObject(font); }
            }
            DeleteDC(self.dc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paints_a_page_with_empty_values_and_no_status_message() {
        let page = Page {
            category: Category::Maintenance,
            title: "",
            rows: vec![Row::action("Save for next start".into(), true)],
            first: 0,
            total: 1,
            about: "Settings are saved as they change.".into(),
            note: "",
            empty: "",
            back: false,
            help: "",
        };
        let canvas = Canvas::menu((WIDTH as u32, HEIGHT as u32), &page).expect("menu DIB");
        let pixels = canvas.pixels();
        assert_eq!(pixels.len(), (WIDTH * HEIGHT) as usize);
        assert_eq!(pixels[0] & 0x00ff_ffff, 0x181818);
        assert_eq!(pixels[(ROW_TOP * WIDTH + LIST) as usize] & 0x00ff_ffff, 0x3e3323);
    }
}
