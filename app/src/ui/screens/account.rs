//! Sign in with My Signet, which also approves online play. Reached only on the
//! way into online play (and from Settings and the multiplayer menu to manage the
//! account), and it always offers the way on without one: nearby play.

use super::{common, Ctx, Screen, Transition};
use crate::ui::{feedback, theme, widgets::{self, Btn}};
use egui::{pos2, vec2, Rect};

pub struct AccountScreen {
    online: bool,
    next: Option<Box<dyn Screen>>,
    t: f32,
    manage: bool,
    /// Managing, and the player was signed in: once signed out, go back.
    was_in: bool,
    confirm_signout: bool,
}

impl AccountScreen {
    /// Sign-in on the way into online play: Back returns to where the player
    /// came from.
    pub fn login_for(next: Box<dyn Screen>) -> Self { Self { online: false, ..Self::online(Some(next)) } }
    pub fn online(next: Option<Box<dyn Screen>>) -> Self { Self { online: true, next, t: 0.0, manage: false, was_in: false, confirm_signout: false } }
    pub fn manage() -> Self { Self { manage: true, ..Self::online(None) } }
    pub fn sample() -> Self { Self { online: false, ..Self::online(None) } }
}

impl Screen for AccountScreen {
    fn name(&self) -> &'static str { if self.online { "play_online" } else { "signin" } }
    fn update(&mut self, ctx: &mut Ctx) -> Transition {
        common::begin(ctx, &mut self.t);
        let ready = ctx.account.as_ref().is_some_and(|a| if self.online { a.online_allowed() } else { a.signed_in() && !a.busy() });
        if self.manage {
            let signed_in = ctx.account.as_ref().is_some_and(|a| a.signed_in());
            if !signed_in && ctx.account.as_ref().is_some_and(|a| !a.busy()) {
                if self.was_in { return Transition::Pop; }
                // Nobody signed in: this is the page to sign in on.
                self.manage = false;
            }
            self.was_in |= signed_in;
            return Transition::None;
        }
        if ready {
            return self.next.take().map(Transition::Replace).unwrap_or(Transition::Pop);
        }
        Transition::None
    }
    fn back(&mut self, ctx: &mut Ctx) -> Transition {
        if let Some(account) = ctx.account.as_mut() { account.cancel(); }
        Transition::Pop
    }
    fn draw(&mut self, ctx: &mut Ctx, egui: &egui::Context) -> Transition {
        let safe = ctx.viewport.safe;
        let mut out = Transition::None;
        common::page(ctx.viewport.screen, ctx.time as f32, egui, 0.1, |ui, _| {
            let title = if self.manage { "My Signet account" } else if self.online { "Play online" } else { "Sign in with My Signet" };
            let hd = widgets::header(ui, safe, title, widgets::enter(self.t, 0));
            if hd.back.clicked() { out = self.back(ctx); }
            let body = hd.body;
            // A fixed-height card at the top: the buttons sit at its bottom edge, so a tall portrait body must not stretch it.
            let card_h = body.height().min(430.0);
            let card = Rect::from_min_size(pos2(body.center().x - body.width().min(610.0) / 2.0, body.top() + 12.0), vec2(body.width().min(610.0), card_h));
            let p = ui.painter().clone();
            widgets::panel(&p, card, 22.0);
            let signed_in = ctx.account.as_ref().is_some_and(|a| a.signed_in());
            let persona;
            let copy = if self.manage {
                let name = ctx.account.as_ref().and_then(|a| a.name()).unwrap_or_else(|| "your persona".into());
                let allowed = ctx.account.as_ref().is_some_and(|a| a.online_allowed());
                persona = format!("Signed in as {name}. {} Sign out to choose another persona. Signing out ends any online game.", if allowed { "Online play is approved." } else { "Ask My Signet before playing online." });
                persona.as_str()
            } else if self.online && signed_in {
                "Other players will know your My Signet persona plays Cluster Flock. My Signet approves online play. For a dependant persona, your guardian answers on their phone. You can still play solo and nearby while waiting."
            } else {
                "Only online play needs a My Signet sign-in. Solo, Bluetooth and same Wi-Fi games never do. Choose your persona in My Signet and approve the sign-in, then return here. Your persona's secret key stays in My Signet."
            };
            let g = p.layout(copy.into(), theme::ui_medium(16.0), theme::TEXT, card.width() - 32.0);
            p.galley(card.min + vec2(16.0, 14.0), g.clone(), theme::TEXT);
            let message = ctx.account.as_ref().map(|a| a.message.as_str()).unwrap_or("");
            let status = p.layout(message.into(), theme::ui_medium(14.0), theme::SAND, card.width() - 32.0);
            p.galley(card.min + vec2(16.0, 28.0 + g.size().y), status, theme::SAND);
            let busy = ctx.account.as_ref().is_some_and(|a| a.busy());
            let link_ready = ctx.account.as_ref().is_some_and(|a| a.link_ready);
            let label = if busy && link_ready { "Open My Signet" } else if busy { "Connecting…" } else if self.online && signed_in { "Ask My Signet" } else { "Sign in with My Signet" };
            let rect = Rect::from_center_size(pos2(card.center().x, card.bottom() - 130.0), vec2((card.width() - 32.0).min(340.0), 46.0));
            if widgets::button(ui, rect, "signet-action", &Btn::primary(label).enabled(!busy || link_ready)).clicked() {
                if let Some(account) = ctx.account.as_mut() {
                    if busy { account.reopen(); } else if self.online && signed_in { account.ask_online(); } else { account.sign_in(); }
                }
            }
            if busy {
                let cancel = Rect::from_center_size(pos2(card.center().x, card.bottom() - 84.0), vec2(140.0, 32.0));
                if widgets::button(ui, cancel, "signet-cancel", &Btn::new("Cancel")).clicked() {
                    if let Some(account) = ctx.account.as_mut() { account.cancel(); }
                }
            } else if self.manage {
                let rect = Rect::from_center_size(pos2(card.center().x, card.bottom() - 74.0), vec2(220.0, 32.0));
                let label = if self.confirm_signout { "Confirm sign out" } else { "Sign out" };
                if widgets::button(ui, rect, "signet-signout", &Btn::new(label)).clicked() {
                    if self.confirm_signout {
                        if let Some(account) = ctx.account.as_mut() { account.sign_out(); }
                    } else { self.confirm_signout = true; }
                }
            }
            // On the way into online play: the way on without it, whatever My Signet is doing.
            if !self.manage {
                let label = if signed_in { "Play nearby instead" } else { "Play nearby without signing in" };
                let rect = Rect::from_center_size(pos2(card.center().x, card.bottom() - 37.0), vec2((card.width() - 32.0).min(340.0), 46.0));
                if widgets::button(ui, rect, "signet-nearby", &Btn::new(label).size(17.0)).clicked() {
                    feedback::select(ctx);
                    if let Some(account) = ctx.account.as_mut().filter(|a| a.busy()) { account.cancel(); }
                    out = Transition::Replace(Box::new(super::nearby::NearbyScreen::new()));
                }
            }
        });
        out
    }
}

/// Signed out, or not approved for online play: a guest in nearby games.
pub fn is_guest(ctx: &Ctx) -> bool {
    ctx.account.as_ref().is_some_and(|a| !a.online_allowed())
}

/// A tap to host online, join by code or join a Keep keeps its screen underneath while approval is
/// requested.
pub fn gate(ctx: &Ctx) -> Option<Transition> {
    ctx.account.as_ref().filter(|a| !a.online_allowed())
        .map(|_| Transition::Push(Box::new(AccountScreen::online(None))))
}
