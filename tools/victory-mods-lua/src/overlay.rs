//! The overlay: everything the mods draw in a tick (`vi.draw_text`,
//! `vi.draw_rect`, `vi.draw_label`, `vi.draw_keycap`, `vi.show_menu`)
//! becomes one picture, in call order, the size of what was drawn.
//!
//! Labels, key caps and the menu use the mod menu's TrueType fonts
//! (`palmhook_ui::text`), loaded once on first use. Without them they fall
//! back to the 8x8 bitmap font that `vi.draw_text` uses.

// Drawing helpers take a position, a size and a style.
#![allow(clippy::too_many_arguments)]

use std::path::PathBuf;

use font8x8::{BASIC_FONTS, LATIN_FONTS, UnicodeFonts};
use lua_host::MenuFrame;
use palmhook::companion::Picture;
use palmhook_ui::{
    paint::{self, Canvas, palette},
    text::{Face, Fonts},
    tiny_skia::{Color, FillRule, Paint, Path, PathBuilder, Pixmap, Stroke, Transform},
};

use crate::{
    menu,
    pad::{self, Device},
};

/// Each glyph pixel is drawn this many screen pixels wide and tall.
pub(crate) const SCALE: i32 = 2;
/// Space between a line's backing box and its text.
pub(crate) const PAD: i32 = 4;
/// Height of one line's box.
pub(crate) const LINE_HEIGHT: i32 = 8 * SCALE + 2 * PAD;
/// Longest text one `vi.draw_text` call draws, in characters.
pub(crate) const MAX_CHARS: usize = 200;
/// Positions are clamped to this square.
pub(crate) const MAX_POSITION: i32 = 4000;
/// Longest label or key cap text, in characters.
pub(crate) const MAX_LABEL_CHARS: usize = 200;
/// Label and key cap sizes, in pixels.
pub(crate) const MIN_SIZE: f32 = 6.0;
pub(crate) const MAX_SIZE: f32 = 160.0;
pub(crate) const DEFAULT_SIZE: f32 = 22.0;

const BACKING: [u8; 4] = [16, 20, 28, 200];

/// One line of bitmap text with its top left corner in screen pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TextItem {
    pub x: i32,
    pub y: i32,
    pub text: String,
    /// Straight red, green, blue, alpha.
    pub rgba: [u8; 4],
}

impl TextItem {
    /// Clamp the position and keep printable characters only.
    pub(crate) fn new(x: i32, y: i32, text: &str, rgba: [u8; 4]) -> Self {
        Self {
            x: x.clamp(0, MAX_POSITION),
            y: y.clamp(0, MAX_POSITION),
            text: text
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_CHARS)
                .collect(),
            rgba,
        }
    }

    fn width(&self) -> i32 {
        self.text.chars().count() as i32 * 8 * SCALE + 2 * PAD
    }

    /// The line on its backing, as the overlay showed it before labels.
    fn picture(&self) -> Picture {
        let mut picture = Picture::new(self.width() as u32, LINE_HEIGHT as u32);
        picture.fill_rect(0, 0, self.width() as u32, LINE_HEIGHT as u32, BACKING);
        for (column, character) in self.text.chars().enumerate() {
            let glyph = bitmap_glyph(character);
            let glyph_left = PAD + column as i32 * 8 * SCALE;
            for (row, bits) in glyph.iter().enumerate() {
                for bit in 0..8 {
                    if bits & (1 << bit) != 0 {
                        picture.fill_rect(
                            glyph_left + bit * SCALE,
                            PAD + row as i32 * SCALE,
                            SCALE as u32,
                            SCALE as u32,
                            self.rgba,
                        );
                    }
                }
            }
        }
        picture
    }
}

/// `0xRRGGBBAA` as bytes.
pub(crate) fn rgba(color: u32) -> [u8; 4] {
    color.to_be_bytes()
}

fn color(value: u32) -> Color {
    let [r, g, b, a] = rgba(value);
    Color::from_rgba8(r, g, b, a)
}

fn bitmap_glyph(character: char) -> [u8; 8] {
    BASIC_FONTS
        .get(character)
        .or_else(|| LATIN_FONTS.get(character))
        .or_else(|| BASIC_FONTS.get('?'))
        .unwrap_or_default()
}

/// Which of the three faces a label uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Font {
    /// Bahnschrift condensed bold, the game's heading style.
    Display,
    /// Segoe UI regular.
    Body,
    /// Segoe UI semibold.
    Strong,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Align {
    Left,
    Center,
    Right,
}

/// How a label is drawn.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Style {
    pub size: f32,
    pub font: Font,
    pub color: u32,
    pub align: Align,
    pub shadow: bool,
    pub tracking: f32,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            size: DEFAULT_SIZE,
            font: Font::Body,
            color: 0xFFFF_FFFF,
            align: Align::Left,
            shadow: false,
            tracking: 0.0,
        }
    }
}

/// TrueType text; `left` and `top` are its line box's corner.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Label {
    pub left: f32,
    pub top: f32,
    pub text: String,
    pub style: Style,
    pub width: f32,
}

/// A key prompt: a rounded cap `size` tall with the key's name in it, or a
/// controller button's glyph when `pad` holds its bit.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Keycap {
    pub left: f32,
    pub top: f32,
    pub text: String,
    pub size: f32,
    pub filled: bool,
    pub width: f32,
    pub pad: Option<u32>,
    /// Face buttons in the controller's own colours instead of the game's
    /// white prompts.
    pub colors: bool,
}

/// A filled rectangle, a vertical gradient when `bottom` is set.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Fill {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub color: u32,
    pub bottom: Option<u32>,
    pub radius: f32,
}

/// One thing a mod drew.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Item {
    Text(TextItem),
    Rect(Fill),
    Label(Label),
    Keycap(Keycap),
    /// A menu, with prompts for the device used last.
    Menu(MenuFrame, Device),
}

/// The TrueType fonts, read on first use and kept for the process.
pub(crate) struct UiFonts {
    dir: Option<PathBuf>,
    state: Load,
    reported: bool,
}

enum Load {
    Untried,
    Ready(Box<Fonts>),
    Failed(String),
}

impl UiFonts {
    /// Fonts from `dir`, or the mod menu's folder (`VI_MOD_MENU_FONTS` or
    /// the Windows font folder).
    pub(crate) fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            state: Load::Untried,
            reported: false,
        }
    }

    /// The fonts, loading them on the first call; `None` if they failed.
    pub(crate) fn get(&mut self) -> Option<&mut Fonts> {
        if let Load::Untried = self.state {
            let dir = self
                .dir
                .clone()
                .unwrap_or_else(palmhook_ui::text::fonts_dir);
            self.state = match Fonts::load_from(&dir) {
                Ok(fonts) => Load::Ready(Box::new(fonts)),
                Err(error) => Load::Failed(error.to_string()),
            };
        }
        match &mut self.state {
            Load::Ready(fonts) => Some(fonts),
            _ => None,
        }
    }

    /// Why loading failed, the first time it is asked after a failure.
    pub(crate) fn unreported_error(&mut self) -> Option<String> {
        match &self.state {
            Load::Failed(error) if !self.reported => {
                self.reported = true;
                Some(error.clone())
            }
            _ => None,
        }
    }
}

/// Height of a label's line box: its capitals sit in the middle.
pub(crate) fn line_height(size: f32) -> f32 {
    (size * 1.25).round()
}

/// Bitmap glyph pixels per font pixel for a label `size` tall.
fn bitmap_scale(size: f32) -> i32 {
    ((size * 0.7 / 7.0).round() as i32).max(1)
}

/// Measures and draws text with the TrueType fonts, or the bitmap font
/// when they are missing.
pub(crate) struct Writer<'a>(pub Option<&'a mut Fonts>);

impl Writer<'_> {
    fn face(&mut self, font: Font) -> Option<&mut Face> {
        let fonts = self.0.as_deref_mut()?;
        Some(match font {
            Font::Display => &mut fonts.display,
            Font::Body => &mut fonts.body,
            Font::Strong => &mut fonts.strong,
        })
    }

    /// Width of `text` at `size` with `tracking` between letters.
    pub(crate) fn width(&mut self, font: Font, text: &str, size: f32, tracking: f32) -> f32 {
        match self.face(font) {
            Some(face) => face.width(text, size, tracking),
            None => {
                let n = text.chars().count() as f32;
                n * 8.0 * bitmap_scale(size) as f32 + tracking * (n - 1.0).max(0.0)
            }
        }
    }

    /// Draw `text` from `x` with its capitals centred on `centre_y`.
    /// Returns the pen position after it.
    pub(crate) fn draw(
        &mut self,
        pixmap: &mut Pixmap,
        font: Font,
        text: &str,
        x: f32,
        centre_y: f32,
        size: f32,
        tracking: f32,
        rgba: Color,
    ) -> f32 {
        match self.face(font) {
            Some(face) => face.fill_centred_caps(pixmap, text, x, centre_y, size, tracking, rgba),
            None => {
                let k = bitmap_scale(size);
                let top = (centre_y - 3.5 * k as f32).round() as i32;
                let paint = rgba.premultiply().to_color_u8();
                let paint = [paint.red(), paint.green(), paint.blue(), paint.alpha()];
                let mut pen = x;
                for character in text.chars() {
                    let left = pen.round() as i32;
                    for (row, bits) in bitmap_glyph(character).iter().enumerate() {
                        for bit in 0..8 {
                            if bits & (1 << bit) != 0 {
                                blend_rect(
                                    pixmap,
                                    left + bit * k,
                                    top + row as i32 * k,
                                    k,
                                    k,
                                    paint,
                                );
                            }
                        }
                    }
                    pen += 8.0 * k as f32 + tracking;
                }
                pen - tracking
            }
        }
    }

    /// `text` cut to fit `max` pixels, ending in an ellipsis when cut.
    pub(crate) fn fit(&mut self, font: Font, text: &str, size: f32, max: f32) -> String {
        if self.width(font, text, size, 0.0) <= max {
            return text.to_owned();
        }
        let ellipsis = if self.face(font).is_some_and(|face| face.has('\u{2026}')) {
            "\u{2026}"
        } else {
            "..."
        };
        let mut cut: String = text.to_owned();
        while !cut.is_empty() {
            cut.pop();
            let candidate = format!("{}{ellipsis}", cut.trim_end());
            if self.width(font, &candidate, size, 0.0) <= max {
                return candidate;
            }
        }
        ellipsis.to_owned()
    }
}

/// Source-over a premultiplied colour on a rectangle of whole pixels.
fn blend_rect(pixmap: &mut Pixmap, x: i32, y: i32, w: i32, h: i32, paint: [u8; 4]) {
    let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
    let (x0, x1) = (x.max(0), (x + w).min(pw));
    let (y0, y1) = (y.max(0), (y + h).min(ph));
    let keep = 255 - u32::from(paint[3]);
    let data = pixmap.data_mut();
    for py in y0..y1 {
        for px in x0..x1 {
            let at = (py as usize * pw as usize + px as usize) * 4;
            for k in 0..4 {
                let under = (u32::from(data[at + k]) * keep + 127) / 255;
                data[at + k] = (u32::from(paint[k]) + under).min(255) as u8;
            }
        }
    }
}

/// Source-over a premultiplied picture with its corner at `x, y`.
fn blend_picture(pixmap: &mut Pixmap, picture: &Picture, x: i32, y: i32) {
    let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
    let (w, h) = (picture.width() as i32, picture.height() as i32);
    let source = picture.pixels();
    let data = pixmap.data_mut();
    for py in y.max(0)..(y + h).min(ph) {
        for px in x.max(0)..(x + w).min(pw) {
            let from = (((py - y) * w + (px - x)) * 4) as usize;
            let at = (py as usize * pw as usize + px as usize) * 4;
            let keep = 255 - u32::from(source[from + 3]);
            for k in 0..4 {
                let under = (u32::from(data[at + k]) * keep + 127) / 255;
                data[at + k] = (u32::from(source[from + k]) + under).min(255) as u8;
            }
        }
    }
}

/// Measure a label: its width and line box height.
pub(crate) fn measure(writer: &mut Writer, text: &str, style: &Style) -> (f32, f32) {
    (
        writer.width(style.font, text, style.size, style.tracking),
        line_height(style.size),
    )
}

/// Text size and padding inside a key cap `size` tall.
fn keycap_text_size(size: f32) -> f32 {
    size * 0.64
}

/// Width of a key cap `size` tall holding `text`, or of the glyph of the
/// pad button `pad`: at least square.
pub(crate) fn keycap_width(writer: &mut Writer, text: &str, size: f32, pad: Option<u32>) -> f32 {
    if let Some(button) = pad {
        return pad_glyph_width(writer, button, size);
    }
    let text_w = writer.width(Font::Display, text, keycap_text_size(size), 0.0);
    (text_w + size * 0.55).max(size).round()
}

/// How a pad button is drawn.
enum Glyph {
    /// A, B, X and Y: a disc in the button's colour.
    Face(Color),
    /// A stick press: a white disc with a ring.
    Stick,
    /// The D-pad with one arm lit: up, down, left or right.
    Dpad(u32),
    /// Bumpers and triggers: a cap rounder at the top.
    Shoulder { top: f32 },
    /// Start and back: a pill.
    Pill,
}

fn glyph(button: u32) -> Glyph {
    let rgb = |r, g, b| Color::from_rgba8(r, g, b, 255);
    match button {
        pad::A => Glyph::Face(rgb(84, 170, 52)),
        pad::B => Glyph::Face(rgb(214, 54, 48)),
        pad::X => Glyph::Face(rgb(38, 118, 214)),
        pad::Y => Glyph::Face(rgb(226, 168, 12)),
        pad::LS | pad::RS => Glyph::Stick,
        pad::UP | pad::DOWN | pad::LEFT | pad::RIGHT => Glyph::Dpad(button),
        pad::LB | pad::RB => Glyph::Shoulder { top: 0.34 },
        pad::LT | pad::RT => Glyph::Shoulder { top: 0.5 },
        _ => Glyph::Pill,
    }
}

/// The text inside a pad glyph.
fn glyph_text(button: u32) -> &'static str {
    match button {
        pad::LS => "L",
        pad::RS => "R",
        other => pad::name_of(other).unwrap_or_default(),
    }
}

fn pad_glyph_width(writer: &mut Writer, button: u32, size: f32) -> f32 {
    match glyph(button) {
        Glyph::Face(_) | Glyph::Stick | Glyph::Dpad(_) => size.round(),
        Glyph::Shoulder { .. } | Glyph::Pill => {
            let text_w = writer.width(Font::Display, glyph_text(button), size * 0.56, 0.0);
            (text_w + size * 0.75).max(size * 1.45).round()
        }
    }
}

/// A rectangle with corner radius `top` above and `bottom` below.
fn two_radius_rect(x: f32, y: f32, w: f32, h: f32, top: f32, bottom: f32) -> Option<Path> {
    let top = top.min(w / 2.0).min(h / 2.0);
    let bottom = bottom.min(w / 2.0).min(h / 2.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + top, y);
    pb.line_to(x + w - top, y);
    pb.quad_to(x + w, y, x + w, y + top);
    pb.line_to(x + w, y + h - bottom);
    pb.quad_to(x + w, y + h, x + w - bottom, y + h);
    pb.line_to(x + bottom, y + h);
    pb.quad_to(x, y + h, x, y + h - bottom);
    pb.line_to(x, y + top);
    pb.quad_to(x, y, x + top, y);
    pb.close();
    pb.finish()
}

fn fill_path(pixmap: &mut Pixmap, path: &Path, color: Color) {
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    pixmap.fill_path(path, &paint, FillRule::Winding, Transform::identity(), None);
}

fn stroke_path(pixmap: &mut Pixmap, path: &Path, width: f32, color: Color) {
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    let stroke = Stroke {
        width,
        ..Stroke::default()
    };
    pixmap.stroke_path(path, &paint, &stroke, Transform::identity(), None);
}

/// Dark backing of outlined glyphs and the D-pad.
fn glyph_backing() -> Color {
    Color::from_rgba8(20, 12, 24, 150)
}

/// The D-pad, `size` square at `x, y`, with the arm for `lit` in white.
fn draw_dpad(pixmap: &mut Pixmap, lit: u32, x: f32, y: f32, size: f32, filled: bool) {
    let arm = size * 0.38;
    let inner = (size - arm) / 2.0;
    let mut pb = PathBuilder::new();
    let points = [
        (inner, 0.0),
        (inner + arm, 0.0),
        (inner + arm, inner),
        (size, inner),
        (size, inner + arm),
        (inner + arm, inner + arm),
        (inner + arm, size),
        (inner, size),
        (inner, inner + arm),
        (0.0, inner + arm),
        (0.0, inner),
        (inner, inner),
    ];
    pb.move_to(x + points[0].0, y + points[0].1);
    for (px, py) in &points[1..] {
        pb.line_to(x + px, y + py);
    }
    pb.close();
    let Some(plus) = pb.finish() else {
        return;
    };
    let backing = if filled {
        Color::from_rgba8(30, 18, 36, 210)
    } else {
        glyph_backing()
    };
    fill_path(pixmap, &plus, backing);
    // The lit arm in white, up to the middle square.
    let reach = inner + arm * 0.12;
    let (ax, ay, aw, ah) = match lit {
        pad::UP => (inner, 0.0, arm, reach),
        pad::DOWN => (inner, size - reach, arm, reach),
        pad::LEFT => (0.0, inner, reach, arm),
        _ => (size - reach, inner, reach, arm),
    };
    Canvas {
        pixmap: &mut *pixmap,
        s: 1.0,
    }
    .fill_rect(x + ax, y + ay, aw, ah, palette::white(1.0));
    stroke_path(pixmap, &plus, (size / 22.0).max(1.0), palette::white(0.9));
}

/// Draw the glyph of pad button `button`, `size` tall, at `x, y`.
fn draw_pad_glyph(
    pixmap: &mut Pixmap,
    writer: &mut Writer,
    button: u32,
    x: f32,
    y: f32,
    size: f32,
    width: f32,
    filled: bool,
    colors: bool,
) {
    let line = (size / 16.0).max(1.0);
    let text = glyph_text(button);
    let (cx, cy, r) = (x + width / 2.0, y + size / 2.0, size / 2.0);
    let centred = |writer: &mut Writer, pixmap: &mut Pixmap, px: f32, ink: Color| {
        let w = writer.width(Font::Display, text, px, 0.0);
        writer.draw(pixmap, Font::Display, text, cx - w / 2.0, cy, px, 0.0, ink);
    };
    match glyph(button) {
        // The game's own prompts are white discs with dark letters (and white
        // rings when outlined); `colors` asks for the controller's colours.
        Glyph::Face(_) if !colors => {
            let disc = PathBuilder::from_circle(cx, cy, r - 0.5);
            if filled {
                if let Some(disc) = &disc {
                    fill_path(pixmap, disc, palette::white(1.0));
                    stroke_path(pixmap, disc, line, Color::from_rgba8(0, 0, 0, 70));
                }
                centred(writer, pixmap, size * 0.62, palette::ink());
            } else {
                if let Some(disc) = &disc {
                    fill_path(pixmap, disc, glyph_backing());
                }
                if let Some(ring) = PathBuilder::from_circle(cx, cy, r - line) {
                    stroke_path(pixmap, &ring, 1.5 * line, palette::white(1.0));
                }
                centred(writer, pixmap, size * 0.62, palette::white(1.0));
            }
        }
        Glyph::Face(colour) => {
            let disc = PathBuilder::from_circle(cx, cy, r - 0.5);
            if filled {
                if let Some(disc) = &disc {
                    fill_path(pixmap, disc, colour);
                    stroke_path(pixmap, disc, line, Color::from_rgba8(0, 0, 0, 70));
                }
                centred(writer, pixmap, size * 0.62, palette::white(1.0));
            } else {
                if let Some(disc) = &disc {
                    fill_path(pixmap, disc, glyph_backing());
                }
                if let Some(ring) = PathBuilder::from_circle(cx, cy, r - line) {
                    stroke_path(pixmap, &ring, 1.5 * line, colour);
                }
                centred(writer, pixmap, size * 0.62, colour);
            }
        }
        Glyph::Stick => {
            let (fill, ink) = if filled {
                (palette::white(1.0), palette::ink())
            } else {
                (glyph_backing(), palette::white(1.0))
            };
            if let Some(disc) = PathBuilder::from_circle(cx, cy, r - 0.5) {
                fill_path(pixmap, &disc, fill);
                if !filled {
                    stroke_path(pixmap, &disc, line, palette::white(0.92));
                }
            }
            if let Some(ring) = PathBuilder::from_circle(cx, cy, r * 0.7) {
                stroke_path(pixmap, &ring, line, ink);
            }
            centred(writer, pixmap, size * 0.5, ink);
        }
        Glyph::Dpad(lit) => draw_dpad(pixmap, lit, x, y, size, filled),
        Glyph::Shoulder { .. } | Glyph::Pill => {
            let shape = match glyph(button) {
                Glyph::Shoulder { top } => {
                    two_radius_rect(x, y, width, size, size * top, size * 0.16)
                }
                _ => two_radius_rect(x, y, width, size, size / 2.0, size / 2.0),
            };
            let ink = if filled {
                palette::ink()
            } else {
                palette::white(1.0)
            };
            if let Some(shape) = &shape {
                if filled {
                    fill_path(pixmap, shape, palette::white(1.0));
                } else {
                    fill_path(pixmap, shape, glyph_backing());
                    stroke_path(pixmap, shape, line, palette::white(0.92));
                }
            }
            centred(writer, pixmap, size * 0.56, ink);
        }
    }
}

/// Draw a key cap, or the glyph of pad button `pad`, with its top left
/// corner at `x, y`.
pub(crate) fn draw_keycap(
    pixmap: &mut Pixmap,
    writer: &mut Writer,
    text: &str,
    x: f32,
    y: f32,
    size: f32,
    width: f32,
    filled: bool,
    pad: Option<u32>,
    colors: bool,
) {
    if let Some(button) = pad {
        draw_pad_glyph(pixmap, writer, button, x, y, size, width, filled, colors);
        return;
    }
    let mut canvas = Canvas { pixmap, s: 1.0 };
    let radius = (size * 0.2).max(2.0);
    let ink = if filled {
        canvas.fill_rounded(x, y, width, size, radius, palette::white(1.0));
        palette::ink()
    } else {
        canvas.fill_rounded(
            x,
            y,
            width,
            size,
            radius,
            Color::from_rgba8(20, 12, 24, 110),
        );
        canvas.stroke_rounded(
            x + 0.75,
            y + 0.75,
            width - 1.5,
            size - 1.5,
            radius,
            1.5,
            palette::white(0.92),
        );
        palette::white(1.0)
    };
    let px = keycap_text_size(size);
    let text_w = writer.width(Font::Display, text, px, 0.0);
    writer.draw(
        pixmap,
        Font::Display,
        text,
        x + (width - text_w) / 2.0,
        y + size / 2.0,
        px,
        0.0,
        ink,
    );
}

fn draw_fill(pixmap: &mut Pixmap, fill: &Fill, dx: f32, dy: f32) {
    let mut stops = vec![(0.0, color(fill.color))];
    if let Some(bottom) = fill.bottom.filter(|&bottom| bottom != fill.color) {
        stops.push((1.0, color(bottom)));
    }
    paint::fill_round_rect(
        pixmap,
        fill.x - dx,
        fill.y - dy,
        fill.w,
        fill.h,
        fill.radius,
        &stops,
        true,
    );
}

fn draw_label(pixmap: &mut Pixmap, writer: &mut Writer, label: &Label, dx: f32, dy: f32) {
    let style = &label.style;
    let (x, top) = (label.left - dx, label.top - dy);
    let centre = top + line_height(style.size) / 2.0;
    if style.shadow {
        let alpha = f32::from(rgba(style.color)[3]) / 255.0;
        let step = (style.size / 22.0).round().max(1.0);
        for (offset, strength) in [(2.0 * step, 0.28), (step, 0.55)] {
            writer.draw(
                pixmap,
                style.font,
                &label.text,
                x + offset,
                centre + offset,
                style.size,
                style.tracking,
                Color::from_rgba(0.04, 0.02, 0.06, strength * alpha).unwrap_or(Color::BLACK),
            );
        }
    }
    writer.draw(
        pixmap,
        style.font,
        &label.text,
        x,
        centre,
        style.size,
        style.tracking,
        color(style.color),
    );
}

/// The area an item may touch: left, top, right, bottom.
fn bounds(item: &Item, menus: &mut menu::Stack) -> (f32, f32, f32, f32) {
    match item {
        Item::Text(text) => (
            text.x as f32,
            text.y as f32,
            (text.x + text.width()) as f32,
            (text.y + LINE_HEIGHT) as f32,
        ),
        Item::Rect(fill) => (fill.x, fill.y, fill.x + fill.w, fill.y + fill.h),
        Item::Label(label) => {
            let size = label.style.size;
            let pad = (size * 0.2).ceil();
            let shadow = if label.style.shadow {
                2.0 * (size / 22.0).round().max(1.0)
            } else {
                0.0
            };
            (
                label.left - 2.0,
                label.top - pad,
                label.left + label.width + 2.0 + shadow,
                label.top + line_height(size) + pad + shadow,
            )
        }
        Item::Keycap(cap) => (
            cap.left - 1.0,
            cap.top - 1.0,
            cap.left + cap.width + 1.0,
            cap.top + cap.size + 1.0,
        ),
        Item::Menu(frame, _) => {
            let place = menus.place(frame);
            (place.x, place.y, place.x + place.w, place.y + place.h)
        }
    }
}

/// One picture holding every item, and where its top left corner goes.
/// `None` when there is nothing to draw. `display` places the menu.
pub(crate) fn compose(
    items: &[Item],
    display: (u32, u32),
    fonts: &mut UiFonts,
) -> Option<(Picture, i32, i32)> {
    let mut menus = menu::Stack::new(display);
    let mut area: Option<(f32, f32, f32, f32)> = None;
    for item in items {
        let (l, t, r, b) = bounds(item, &mut menus);
        area = Some(match area {
            None => (l, t, r, b),
            Some((al, at, ar, ab)) => (al.min(l), at.min(t), ar.max(r), ab.max(b)),
        });
    }
    let (l, t, r, b) = area?;
    let left = (l.floor() as i32).max(0);
    let top = (t.floor() as i32).max(0);
    let right = (r.ceil() as i32).clamp(left + 1, left + Picture::MAX_SIDE as i32);
    let bottom = (b.ceil() as i32).clamp(top + 1, top + Picture::MAX_SIDE as i32);
    let (width, height) = ((right - left) as u32, (bottom - top) as u32);
    let mut pixmap = Pixmap::new(width, height)?;
    let (dx, dy) = (left as f32, top as f32);
    let needs_fonts = items
        .iter()
        .any(|item| !matches!(item, Item::Text(_) | Item::Rect(_)));
    let mut writer = Writer(if needs_fonts { fonts.get() } else { None });
    let mut menus = menu::Stack::new(display);
    for item in items {
        match item {
            Item::Text(text) => {
                blend_picture(&mut pixmap, &text.picture(), text.x - left, text.y - top);
            }
            Item::Rect(fill) => draw_fill(&mut pixmap, fill, dx, dy),
            Item::Label(label) => draw_label(&mut pixmap, &mut writer, label, dx, dy),
            Item::Keycap(cap) => draw_keycap(
                &mut pixmap,
                &mut writer,
                &cap.text,
                cap.left - dx,
                cap.top - dy,
                cap.size,
                cap.width,
                cap.filled,
                cap.pad,
                cap.colors,
            ),
            Item::Menu(frame, device) => {
                let place = menus.place(frame);
                menu::draw(
                    &mut pixmap,
                    &mut writer,
                    frame,
                    *device,
                    place.x - dx,
                    place.y - dy,
                    menus.scale(),
                );
            }
        }
    }
    let picture = Picture::from_premultiplied(width, height, pixmap.take())?;
    Some((picture, left, top))
}
