//! The in-game keypad for the player's name (no OS text field). Settings and
//! the nearby screens open it over their page.

use super::{common, Ctx};
use crate::platform::data_dir::NAME_MAX;
use crate::ui::art::{ease_out_back, ease_out_cubic, phase, rgba};
use crate::ui::icons::Icon;
use crate::ui::widgets::{self, Btn};
use crate::ui::{art, feedback, theme};
use egui::{pos2, vec2, Align2, Rect};

/// The name being typed.
pub struct NamePad {
    buf: String,
    shift: bool,
    /// Seconds open.
    age: f32,
}

impl NamePad {
    pub fn new(name: &str) -> NamePad {
        NamePad { buf: name.to_string(), shift: name.is_empty(), age: 0.0 }
    }

    /// A name half typed (screenshots).
    pub fn sample() -> NamePad {
        NamePad { buf: "Fluffy".into(), shift: false, age: 1.0 }
    }

    pub fn tick(&mut self, dt: f32) {
        self.age += dt;
    }

    /// Keep what was typed as the player's name.
    pub fn save(&self, ctx: &mut Ctx) {
        ctx.profile.set_typed_name(&self.buf);
        ctx.save_profile();
        feedback::select(ctx);
    }

    fn press(&mut self, c: char) {
        if self.buf.chars().count() < NAME_MAX {
            self.buf.push(if self.shift { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() });
            self.shift = self.buf.ends_with(' ');
        }
    }

    fn backspace(&mut self) {
        self.buf.pop();
        if self.buf.is_empty() || self.buf.ends_with(' ') {
            self.shift = true;
        }
    }

    /// The modal keypad: the name field, digits, QWERTY, shift, backspace, space, Done.
    /// `Some(true)`: Done, `Some(false)`: Cancel.
    pub fn draw(&mut self, ctx: &mut Ctx, ui: &mut egui::Ui, safe: Rect) -> Option<bool> {
        let k = self;
        let mut close = None;
        let e = ease_out_back(phase(k.age, 0.0, 0.32)).min(1.04);
        let p0 = ui.painter().clone();
        p0.rect_filled(ctx.viewport.screen, 0.0, rgba(6, 2, 14, 0.82 * ease_out_cubic(phase(k.age, 0.0, 0.2))));
        widgets::staged(ui, phase(k.age, 0.0, 0.2), vec2(0.0, 0.0), |ui, _| {
            let w = (safe.width() - 16.0).min(640.0);
            let h = (safe.height() - 16.0).min(340.0);
            let card = Rect::from_min_size(pos2(safe.center().x - w / 2.0, safe.bottom() - 8.0 - h + (1.0 - e.min(1.0)) * 30.0), vec2(w, h));
            let p = ui.painter().clone();
            widgets::panel_solid(&p, card, 22.0);
            let inner = card.shrink(12.0);
            // the field
            let field_h = 48.0;
            let field = Rect::from_min_size(inner.min, vec2(inner.width() - 96.0, field_h));
            widgets::well(&p, field, 14.0);
            let caret_on = (ctx.time * 2.0).fract() < 0.6;
            let tx = field.left() + 14.0;
            let max = NAME_MAX;
            {
                let name_size = art::fit_size(&p, &k.buf, theme::title, 28.0, field.width() - 66.0);
                let g = p.layout_no_wrap(k.buf.clone(), theme::title(name_size), theme::TEXT);
                art::outlined(&p, pos2(tx, field.center().y), Align2::LEFT_CENTER, &k.buf, theme::title(name_size), theme::TEXT, theme::OUTLINE, 2.0, 0.0);
                if caret_on && k.buf.chars().count() < max {
                    let cx = tx + g.size().x + 3.0;
                    p.rect_filled(Rect::from_center_size(pos2(cx, field.center().y), vec2(3.0, 28.0)), 1.5, theme::ACCENT);
                }
            }
            p.text(pos2(field.right() - 10.0, field.center().y), Align2::RIGHT_CENTER, format!("{}/{}", k.buf.chars().count(), max), theme::ui_bold(11.5), theme::TEXT_DIM);
            // cancel
            let cancel = Rect::from_min_size(pos2(inner.right() - 88.0, inner.top()), vec2(88.0, field_h));
            if widgets::button(ui, cancel, "kp-cancel", &Btn::ghost("Cancel").size(15.0)).clicked() {
                close = Some(false);
            }
            // keys
            let rows = ["1234567890", "QWERTYUIOP", "ASDFGHJKL", "ZXCVBNM"];
            let gap = if common::Layout::new(safe).portrait { 3.0 } else { 6.0 };
            let top = inner.top() + field_h + 10.0;
            let kh = ((inner.bottom() - top) - gap * 4.0) / 5.0;
            let kw = (inner.width() - gap * 9.0) / 10.0;
            for (ri, keys) in rows.iter().enumerate() {
                let n = keys.chars().count();
                let mut x0 = inner.left() + (inner.width() - (n as f32 * kw + (n as f32 - 1.0) * gap)) / 2.0;
                if ri == 3 {
                    // shift and backspace flank the last row
                    let side = kw * 1.5;
                    let total = side * 2.0 + n as f32 * kw + (n as f32 + 1.0) * gap;
                    x0 = inner.left() + (inner.width() - total) / 2.0;
                    let y = top + ri as f32 * (kh + gap);
                    let sh = Rect::from_min_size(pos2(x0, y), vec2(side, kh));
                    if widgets::button(ui, sh, "kp-shift", &Btn::new("").icon(Icon::Jump).selected(k.shift)).clicked() {
                        feedback::tap(ctx);
                        k.shift = !k.shift;
                    }
                    x0 += side + gap;
                    let bs = Rect::from_min_size(pos2(x0 + n as f32 * (kw + gap), y), vec2(side, kh));
                    if widgets::button(ui, bs, "kp-bs", &Btn::new("").icon(Icon::Backspace)).clicked() {
                        feedback::tap(ctx);
                        k.backspace();
                    }
                }
                for (ci, c) in keys.chars().enumerate() {
                    let r = Rect::from_min_size(pos2(x0 + ci as f32 * (kw + gap), top + ri as f32 * (kh + gap)), vec2(kw, kh));
                    let shown = if c.is_ascii_digit() || k.shift { c } else { c.to_ascii_lowercase() };
                    if widgets::button(ui, r, &format!("kp-{c}"), &Btn::new(&shown.to_string()).size(21.0)).clicked() {
                        feedback::tap(ctx);
                        k.press(c);
                    }
                }
            }
            // space and done
            let y = top + 4.0 * (kh + gap);
            let portrait = common::Layout::new(safe).portrait;
            let done_w = if portrait { inner.width() * 0.30 } else { 190.0 };
            let space_x = inner.left() + if portrait { 0.0 } else { kw * 1.5 + gap };
            let space_w = inner.width() - done_w - gap - if portrait { 0.0 } else { 2.0 * (kw * 1.5 + gap) };
            let space = Rect::from_min_size(pos2(space_x, y), vec2(space_w, kh));
            if widgets::button(ui, space, "kp-space", &Btn::new("space").size(15.0)).clicked() {
                feedback::tap(ctx);
                if !k.buf.is_empty() && !k.buf.ends_with(' ') && k.buf.chars().count() < NAME_MAX {
                    k.buf.push(' ');
                    k.shift = true;
                }
            }
            let done = Rect::from_min_size(pos2(space.right() + gap, y), vec2(done_w, kh));
            if widgets::button(ui, done, "kp-done", &Btn::primary("Done").icon(Icon::Check).size(22.0)).clicked() {
                close = Some(true);
            }
        });
        close
    }
}
