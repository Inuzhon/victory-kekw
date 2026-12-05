//! `vi.show_menu` in the mod menu's style: a plum panel in the top right
//! corner with a condensed bold title, rows between hairlines, a white
//! gradient behind the selected row, an item counter and key prompts (A and
//! B buttons when the player last used a controller). A
//! smaller port of `palmhook-menu`'s renderer for a title and a list of
//! labels. Lengths are for a 1080-line display and scale with it.

use lua_host::MenuFrame;
use palmhook_ui::{
    paint::{self, Canvas, palette},
    tiny_skia::Pixmap,
};

use crate::{
    overlay::{self, Font, Writer},
    pad::{self, Device},
};

const WIDTH: f32 = 560.0;
const MARGIN_X: f32 = 64.0;
/// Top of the first menu, below the game's wanted stars in that corner.
const TOP_Y: f32 = 112.0;
/// Space between two mods' menus.
const GAP: f32 = 16.0;
const PAD: f32 = 28.0;
const TITLE_PX: f32 = 40.0;
const TITLE_H: f32 = 30.0;
const RULE_GAP: f32 = 14.0;
const ROW_H: f32 = 44.0;
const ROW_PX: f32 = 20.0;
const FOOT_GAP: f32 = 16.0;
const FOOT_H: f32 = 34.0;
const RADIUS: f32 = 6.0;

/// Menu height at 1080 lines.
fn height(frame: &MenuFrame) -> f32 {
    PAD + TITLE_H + 2.0 * RULE_GAP + 1.0 + ROW_H * frame.rows.len() as f32 + FOOT_GAP + FOOT_H + PAD
}

/// Where a menu goes.
pub(crate) struct Place {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Places the tick's menus in the top right corner, one below the other.
pub(crate) struct Stack {
    width: f32,
    s: f32,
    next_y: f32,
}

impl Stack {
    pub(crate) fn new((width, height): (u32, u32)) -> Self {
        let s = (height as f32 / 1080.0).clamp(0.5, 3.0);
        Self {
            width: width as f32,
            s,
            next_y: (TOP_Y * s).round(),
        }
    }

    pub(crate) fn scale(&self) -> f32 {
        self.s
    }

    pub(crate) fn place(&mut self, frame: &MenuFrame) -> Place {
        let (w, h) = ((WIDTH * self.s).round(), (height(frame) * self.s).round());
        let place = Place {
            x: (self.width - w - (MARGIN_X * self.s).round()).max(0.0),
            y: self.next_y,
            w,
            h,
        };
        self.next_y += h + (GAP * self.s).round();
        place
    }
}

/// Draw `frame` with its top left corner at `x, y`.
pub(crate) fn draw(
    pixmap: &mut Pixmap,
    writer: &mut Writer,
    frame: &MenuFrame,
    device: Device,
    x: f32,
    y: f32,
    s: f32,
) {
    let (w, h) = ((WIDTH * s).round(), (height(frame) * s).round());
    paint::fill_round_rect(
        pixmap,
        x,
        y,
        w,
        h,
        RADIUS * s,
        &[(0.0, palette::panel_top()), (1.0, palette::panel_bottom())],
        true,
    );
    {
        let mut c = Canvas {
            pixmap: &mut *pixmap,
            s,
        };
        c.stroke_rounded(
            x + 0.5,
            y + 0.5,
            w - 1.0,
            h - 1.0,
            RADIUS * s,
            1.0,
            palette::white(0.10),
        );
    }
    let x0 = x + PAD * s;
    let inner = w - 2.0 * PAD * s;

    // Title, then a hairline.
    let mut top = y + PAD * s;
    let title_px = TITLE_PX * s;
    let title = writer.fit(Font::Display, &frame.title.to_uppercase(), title_px, inner);
    writer.draw(
        pixmap,
        Font::Display,
        &title,
        x0,
        top + TITLE_H * s / 2.0,
        title_px,
        0.4 * s,
        palette::white(1.0),
    );
    top += (TITLE_H + RULE_GAP) * s;
    Canvas {
        pixmap: &mut *pixmap,
        s,
    }
    .fill_rect(
        x0,
        top.round(),
        inner,
        s.max(1.0).round(),
        palette::white(0.4),
    );
    top += (1.0 + RULE_GAP) * s;

    // Rows.
    let row_h = ROW_H * s;
    let row_px = ROW_PX * s;
    for (index, label) in frame.rows.iter().enumerate() {
        let selected = index == frame.selected;
        if selected {
            paint::fill_round_rect(
                pixmap,
                x0 - 8.0 * s,
                top,
                inner + 16.0 * s,
                row_h,
                2.0 * s,
                &[
                    (0.0, palette::white(1.0)),
                    (0.55, palette::white(0.82)),
                    (1.0, palette::white(0.38)),
                ],
                false,
            );
        } else {
            Canvas {
                pixmap: &mut *pixmap,
                s,
            }
            .fill_rect(
                x0 - 8.0 * s,
                (top + row_h).round() - 1.0,
                inner + 16.0 * s,
                1.0,
                palette::white(0.14),
            );
        }
        let ink = if selected {
            palette::ink()
        } else {
            palette::white(0.95)
        };
        let text = writer.fit(Font::Body, label, row_px, inner - 12.0 * s);
        writer.draw(
            pixmap,
            Font::Body,
            &text,
            x0 + 6.0 * s,
            top + row_h / 2.0,
            row_px,
            0.0,
            ink,
        );
        top += row_h;
    }

    // Counter and prompts.
    let foot_mid = y + h - PAD * s - FOOT_H * s / 2.0;
    let px = 19.0 * s;
    let after = writer.draw(
        pixmap,
        Font::Body,
        &(frame.selected + 1).to_string(),
        x0,
        foot_mid,
        px,
        0.0,
        palette::white(0.95),
    );
    writer.draw(
        pixmap,
        Font::Body,
        &format!("  /  {}", frame.rows.len()),
        after,
        foot_mid,
        px,
        0.0,
        palette::white(0.5),
    );
    let prompt_px = 18.0 * s;
    let mut right = x0 + inner;
    let prompts = match device {
        Device::Keyboard => [("BACK", "BKSP", None), ("SELECT", "ENTER", None)],
        Device::Gamepad => [("BACK", "B", Some(pad::B)), ("SELECT", "A", Some(pad::A))],
    };
    for (label, key, button) in prompts {
        // Round pad buttons a little larger than the flat key caps.
        let cap = (if button.is_some() { 26.0 } else { 22.0 } * s).round();
        let key_w = overlay::keycap_width(writer, key, cap, button);
        let key_x = (right - key_w).round();
        overlay::draw_keycap(
            pixmap,
            writer,
            key,
            key_x,
            (foot_mid - cap / 2.0).round(),
            cap,
            key_w,
            true,
            button,
            false,
        );
        let label_w = writer.width(Font::Display, label, prompt_px, 0.5 * s);
        let label_x = key_x - 8.0 * s - label_w;
        writer.draw(
            pixmap,
            Font::Display,
            label,
            label_x,
            foot_mid,
            prompt_px,
            0.5 * s,
            palette::white(0.95),
        );
        right = label_x - 18.0 * s;
    }
}
