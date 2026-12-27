//! Nearby games: rooms heard on this Wi-Fi's beacon, live. Tap one to join it
//! directly (no internet needed), or host one for this Wi-Fi. Neither needs a
//! sign-in: a player without one is a guest, known by the name they typed.
//! There is no Accept step on this door, so the page says so. Bluetooth games have their own page
//! (`bluetooth.rs`), one tap away at the foot.

use super::bluetooth::BluetoothScreen;
use super::join::JoinScreen;
use super::lobby::LobbyScreen;
use super::name_pad::NamePad;
use super::online_common::{self, Door};
use super::online_flow;
use super::{common, Ctx, Screen, Transition};
use crate::online;
use crate::ui::art::{self, rgba};
use crate::ui::icons::{self, Icon};
use crate::ui::widgets::{self, Btn, S2, S3};
use crate::ui::{feedback, theme};
use egui::{pos2, vec2, Align2, Rect, Stroke};
use flock_session::net::{LanBrowser, LanRoom};
use flock_session::proto::MAX_SEATS;

pub struct NearbyScreen {
    browser: Option<LanBrowser>,
    rooms: Vec<LanRoom>,
    started: bool,
    listening: bool,
    /// Holding the Wi-Fi multicast lock.
    locked: bool,
    /// Screenshots: show `rooms` and never open a browser.
    sample: bool,
    /// Screenshots: as a player who is not signed in sees it.
    force_guest: bool,
    pad: Option<NamePad>,
    t: f32,
    scroll: f32,
}

impl Default for NearbyScreen {
    fn default() -> Self {
        Self::new()
    }
}

impl NearbyScreen {
    pub fn new() -> NearbyScreen {
        NearbyScreen { browser: None, rooms: Vec::new(), started: false, listening: true, locked: false, sample: false, force_guest: false, pad: None, t: 0.0, scroll: 0.0 }
    }

    /// A fixed list (screenshots).
    pub fn sample() -> NearbyScreen {
        let room = |name: &str, code: &str, n: u8, last: u8| LanRoom {
            name: name.into(),
            code: code.into(),
            player_count: n,
            max_players: 6,
            addr: std::net::SocketAddr::from(([192, 168, 1, last], 41000 + last as u16)),
            token: "00".into(),
        };
        NearbyScreen {
            rooms: vec![room("Mo's flock", "KWTQPM", 2, 24), room("Friday flock", "HDXNZB", 5, 31), room("Rider's flock", "PCRVAS", 6, 40)],
            started: true,
            sample: true,
            ..NearbyScreen::new()
        }
    }

    /// Nothing nearby yet (screenshots).
    pub fn empty_sample() -> NearbyScreen {
        NearbyScreen { started: true, sample: true, ..NearbyScreen::new() }
    }

    /// The rooms given, joined for real, with no browser (tests).
    #[cfg(test)]
    pub fn listing(rooms: Vec<LanRoom>) -> NearbyScreen {
        NearbyScreen { rooms, started: true, ..NearbyScreen::new() }
    }

    /// [`Self::sample`] for a player who is not signed in (screenshots).
    pub fn guest_sample() -> NearbyScreen {
        NearbyScreen { force_guest: true, ..NearbyScreen::sample() }
    }

    /// [`Self::empty_sample`] for a player who is not signed in (screenshots).
    pub fn guest_empty_sample() -> NearbyScreen {
        NearbyScreen { force_guest: true, ..NearbyScreen::empty_sample() }
    }

    fn stop(&mut self, ctx: &mut Ctx) {
        self.browser = None;
        if self.locked {
            self.locked = false;
            ctx.platform.set_multicast_lock(false);
        }
    }
}

impl Screen for NearbyScreen {
    fn name(&self) -> &'static str {
        "nearby"
    }

    fn on_background(&mut self, ctx: &mut Ctx) {
        feedback::on_background();
        // Release the LAN port while away; the list starts again on the next frame back.
        if !self.sample {
            self.stop(ctx);
            self.started = false;
        }
    }

    fn update(&mut self, ctx: &mut Ctx) -> Transition {
        common::begin(ctx, &mut self.t);
        if !self.started {
            self.started = true;
            // Android drops multicast packets without the lock.
            ctx.platform.set_multicast_lock(true);
            self.locked = true;
            let b = online::browse_nearby(ctx.data_dir);
            self.listening = b.is_listening();
            log::info!("nearby: browsing (listening {})", self.listening);
            self.browser = Some(b);
        }
        if let Some(b) = self.browser.as_mut() {
            let rooms = b.poll();
            if rooms.len() != self.rooms.len() {
                log::info!("nearby: {} room(s) in range", rooms.len());
            }
            self.rooms = rooms;
        }
        // A join link while here: that room instead.
        if let Some(target) = online_flow::take_join() {
            self.stop(ctx);
            return Transition::Replace(Box::new(JoinScreen::with_target(target)));
        }
        Transition::None
    }

    fn back(&mut self, ctx: &mut Ctx) -> Transition {
        feedback::back(ctx);
        if self.pad.take().is_some() {
            return Transition::None;
        }
        self.stop(ctx);
        Transition::Pop
    }

    fn draw(&mut self, ctx: &mut Ctx, ui: &egui::Context) -> Transition {
        let safe = ctx.viewport.safe;
        let (t, tm) = (self.t, ctx.time as f32);
        let rooms = self.rooms.clone();
        let listening = self.listening;
        let bt_here = !matches!(online_flow::radio().state(), crate::platform::ble::BleState::Unsupported) || self.sample;
        let mut join: Option<usize> = None;
        let (mut leave, mut by_code, mut bluetooth, mut host, mut rename) = (false, false, false, false, false);
        let guest = self.force_guest || super::account::is_guest(ctx);
        let name = ctx.profile.play_name().to_string();
        let mut pad = self.pad.take();
        let pad_open = pad.is_some();
        let mut scroll = self.scroll;
        common::page(ctx.viewport.screen, tm, ui, 0.6, |ui, _| {
            let hd = widgets::header(ui, safe, "Nearby games", widgets::enter(t, 0));
            if hd.back.clicked() {
                leave = true;
            }
            let body = hd.body;
            let p = ui.painter().clone();
            let foot_h = 48.0;
            let foot_rows = if guest { 3.0 } else { 2.0 };
            let note_h = 20.0;
            let foot_total = foot_h * foot_rows + S2 * (foot_rows - 1.0) + note_h;
            let list = Rect::from_min_max(body.min, pos2(body.right(), body.bottom() - foot_total - S3));
            let row_h = 66.0;
            let gap = S2;
            if rooms.is_empty() {
                let card = Rect::from_min_size(list.min + vec2(0.0, 6.0), vec2(list.width(), 168.0));
                widgets::panel(&p, card, 22.0);
                // radar sweep
                let c = pos2(card.left() + 56.0, card.center().y);
                for k in 0..3 {
                    let ph = ((tm * 0.8 + k as f32 / 3.0) % 1.0).clamp(0.0, 1.0);
                    p.circle_stroke(c, 12.0 + ph * 34.0, Stroke::new(2.0_f32, rgba(0xF7, 0x93, 0x1A, 0.7 * (1.0 - ph))));
                }
                icons::draw(&p, Icon::Nearby, c, 34.0, theme::SAND);
                let tx = card.left() + 112.0;
                let (head, sub) = if listening {
                    ("Looking for games\u{2026}", "Both phones need to be on the same Wi-Fi. One hosts a nearby game, the other finds it here.")
                } else {
                    ("Can't listen on this network", "Something else is using the Nearby port, or Wi-Fi is off. Try Bluetooth instead.")
                };
                let size = art::fit_size(&p, head, theme::title, 22.0, card.right() - tx - 14.0);
                p.text(pos2(tx, card.top() + 48.0), Align2::LEFT_CENTER, head, theme::title(size), theme::TEXT);
                let g = p.layout(sub.to_string(), theme::ui_medium(13.0), theme::TEXT_DIM, card.right() - 16.0 - tx);
                p.galley(pos2(tx, card.top() + 72.0), g, theme::TEXT_DIM);
            } else {
                let total = rooms.len() as f32 * (row_h + gap);
                let max_scroll = (total - list.height()).max(0.0);
                let drag = ui.interact(list, egui::Id::new("nearby-list"), egui::Sense::drag());
                if drag.dragged() {
                    scroll = (scroll - drag.drag_delta().y).clamp(0.0, max_scroll);
                }
                let clip = p.with_clip_rect(list.expand(4.0));
                for (i, room) in rooms.iter().enumerate() {
                    let r = Rect::from_min_size(pos2(list.left(), list.top() + i as f32 * (row_h + gap) - scroll), vec2(list.width(), row_h));
                    if r.bottom() < list.top() || r.top() > list.bottom() {
                        continue;
                    }
                    let e = widgets::enter(t, 1 + i);
                    widgets::staged(ui, e, vec2(0.0, 28.0), |ui, off| {
                        let r = r.translate(off);
                        // Everyone linked over Wi-Fi, even who has yet to say Hello, and nobody on
                        // Bluetooth. So it never means "full": a full room is still listed, and its
                        // host tells whoever tries.
                        let seats = room.max_players.min(MAX_SEATS as u8);
                        let resp = ui.interact(r.intersect(list), egui::Id::new(("nearby-row", i)), egui::Sense::click());
                        let (scale, _) = widgets::press_fx(ui, egui::Id::new(("nearby-row", i)), &resp);
                        let rr = Rect::from_center_size(r.center(), r.size() * scale);
                        widgets::panel(&clip, rr, 18.0);
                        icons::draw(&clip, Icon::Nearby, pos2(rr.left() + 30.0, rr.center().y), 28.0, theme::SAND);
                        let name = online::plain_name(&room.name);
                        let name_size = art::fit_size(&clip, &name, theme::title, 20.0, rr.width() - 200.0);
                        clip.text(pos2(rr.left() + 58.0, rr.center().y - 11.0), Align2::LEFT_CENTER, name, theme::title(name_size), theme::TEXT);
                        clip.text(pos2(rr.left() + 58.0, rr.center().y + 13.0), Align2::LEFT_CENTER, format!("Same Wi-Fi  \u{b7}  {}", room.addr.ip()), theme::ui_medium(11.5), theme::TEXT_DIM);
                        let count = format!("{}/{seats}", room.player_count.min(seats));
                        clip.text(pos2(rr.right() - 96.0, rr.center().y - 6.0), Align2::RIGHT_CENTER, count, theme::numbers(21.0), theme::GOLD);
                        clip.text(pos2(rr.right() - 96.0, rr.center().y + 14.0), Align2::RIGHT_CENTER, "flockers", theme::ui_medium(9.5), theme::TEXT_DIM);
                        let jb = Rect::from_center_size(pos2(rr.right() - 50.0, rr.center().y), vec2(74.0, 38.0));
                        if widgets::button(ui, jb, &format!("nearby-join-{i}"), &Btn::primary("Join").size(17.0)).clicked() || resp.clicked() {
                            join = Some(i);
                        }
                    });
                }
            }
            // ── the foot ──
            let fy = body.bottom() - foot_total;
            let mut y = fy;
            if widgets::button(ui, Rect::from_min_size(pos2(body.left(), y), vec2(body.width(), foot_h)), "nearby-host", &Btn::primary("Host a nearby game").icon(Icon::Host).size(18.0)).clicked() {
                host = true;
            }
            y += foot_h;
            p.text(pos2(body.center().x, y + note_h / 2.0 + 1.0), Align2::CENTER_CENTER, "Anyone on the same Wi-Fi can join it.", theme::ui_medium(12.0), theme::TEXT);
            y += note_h + S2;
            let half = if bt_here { (body.width() - S2) / 2.0 } else { body.width() };
            if bt_here && widgets::button(ui, Rect::from_min_size(pos2(body.left(), y), vec2(half, foot_h)), "nearby-bluetooth", &Btn::new("Bluetooth").size(16.0)).clicked() {
                bluetooth = true;
            }
            if widgets::button(ui, Rect::from_min_size(pos2(body.right() - half, y), vec2(half, foot_h)), "nearby-code", &Btn::ghost("Join with code").size(16.0)).clicked() {
                by_code = true;
            }
            y += foot_h + S2;
            if guest {
                rename = online_common::name_row(ui, Rect::from_min_size(pos2(body.left(), y), vec2(body.width(), foot_h)), "nearby-name", &name);
            }
            online_common::run_name_pad(&mut pad, ctx, ui);
        });
        self.scroll = scroll;
        self.pad = pad;
        if pad_open {
            return Transition::None;
        }
        if rename {
            feedback::tap(ctx);
            self.pad = Some(NamePad::new(&ctx.profile.name));
        }
        if leave {
            return self.back(ctx);
        }
        if host {
            feedback::select(ctx);
            if self.sample {
                ctx.say("This is a preview.");
                return Transition::None;
            }
            // Our own beacon would otherwise be in our own list.
            self.stop(ctx);
            match online_flow::open_host_nearby(ctx) {
                Ok(()) => return Transition::Replace(Box::new(LobbyScreen::new())),
                Err(e) => {
                    ctx.say(e);
                    self.started = false;
                }
            }
            return Transition::None;
        }
        if by_code {
            feedback::select(ctx);
            self.stop(ctx);
            return Transition::Replace(Box::new(JoinScreen::new()));
        }
        if bluetooth {
            feedback::select(ctx);
            self.stop(ctx);
            return Transition::Replace(Box::new(BluetoothScreen::new()));
        }
        if let Some(i) = join {
            if let Some(room) = rooms.get(i) {
                feedback::select(ctx);
                match online_flow::open_nearby(ctx, room) {
                    Ok(()) => {
                        self.stop(ctx);
                        return Transition::Replace(Box::new(JoinScreen::connecting(Door::Nearby, &online::plain_name(&room.name))));
                    }
                    Err(e) => ctx.say(e),
                }
            }
        }
        Transition::None
    }
}
