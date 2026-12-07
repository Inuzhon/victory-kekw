use super::*;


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

pub(crate) fn width(&self) -> i32 {
        self.text.chars().count() as i32 * 8 * SCALE + 2 * PAD
    }

    /// The line on its backing, as the overlay showed it before labels.
pub(crate) fn picture(&self) -> Picture {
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

pub(crate) fn color(value: u32) -> Color {
    let [r, g, b, a] = rgba(value);
    Color::from_rgba8(r, g, b, a)
}

pub(crate) fn bitmap_glyph(character: char) -> [u8; 8] {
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

pub(crate) enum Load {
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
pub(crate) fn bitmap_scale(size: f32) -> i32 {
    ((size * 0.7 / 7.0).round() as i32).max(1)
}

/// Measures and draws text with the TrueType fonts, or the bitmap font
/// when they are missing.
pub(crate) struct Writer<'a>(pub Option<&'a mut Fonts>);
