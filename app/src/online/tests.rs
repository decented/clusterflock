//! The app glue: an offline-hosted room through to a running match, the
//! Bluetooth door over the in-memory radio (`ble_fake`) with the Accept gate
//! and the post-Accept host check, and the player-facing words.

use super::*;
use crate::platform::ble_fake::{FakeAir, FakeBle};
use std::time::{Duration, Instant};

/// The app's online slot is one per process: every test that puts a session in it takes this
/// lock first (and leaves the slot and the screen seam clean on both ends).
use super::TEST_SLOT_LOCK as SLOT_LOCK;

struct SlotGuard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        leave();
        crate::ui::screens::online_flow::seam::reset();
    }
}

fn slot_lock() -> SlotGuard {
    let g = SLOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    leave();
    crate::ui::screens::online_flow::seam::reset();
    SlotGuard(g)
}

fn pump_until(sessions: &mut [&mut OnlineSession], secs: u64, mut f: impl FnMut(&[&mut OnlineSession]) -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        for s in sessions.iter_mut() {
            s.pump(InputFrame::default());
            s.end_frame();
        }
        if f(sessions) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

#[test]
fn an_offline_room_with_a_bot_starts_a_match_the_run_screen_can_drive() {
    let mut s = OnlineSession::offline_host("Ann", 2, HostConfig::new(7));
    assert!(pump_until(&mut [&mut s], 5, |s| s[0].lobby().is_some()));
    assert!(s.is_host());
    assert!(!s.can_start(), "one seat is not enough");
    assert!(s.add_bot());
    assert!(pump_until(&mut [&mut s], 5, |s| s[0].lobby().is_some_and(|l| l.seats.len() == 2)));
    assert!(s.can_start());
    assert!(s.start());
    assert!(pump_until(&mut [&mut s], 5, |s| *s[0].phase() == ClientPhase::Running));
    let d = s.driver();
    d.update(0, InputFrame::default());
    let v = d.view().expect("a view");
    assert_eq!(v.names.len(), 2);
    assert!(v.online);
    assert!(d.results().is_none());
    s.leave();
    assert!(s.dead_reason().is_some());
}

#[test]
fn the_slot_holds_one_session_and_leave_empties_it() {
    let _slot = slot_lock();
    put(OnlineSession::offline_host("A", 0, HostConfig::new(1)));
    assert!(is_some());
    assert_eq!(with(|s| s.is_host()), Some(true));
    // Re-entrant use is refused, not deadlocked.
    assert_eq!(with(|_| with(|_| ())), Some(None));
    pump_auto();
    end_frame();
    leave();
    assert!(!is_some());
    assert!(with(|_| ()).is_none());
}

fn quiet_net(tag: &str) -> NetConfig {
    let dir = std::env::temp_dir().join(format!("flock-app-{tag}-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let mut c = net::net_config(&dir);
    c.relays.clear();
    c.stun.clear();
    c.lan_beacon = false;
    c
}

/// Bluetooth end to end on the fake radio: the joiner sees the advert,
/// connects, waits for Accept (named by its verified persona), is seated
/// through the Bluetooth door, and then verifies the host's persona.
#[test]
fn bluetooth_door_on_the_fake_radio_needs_accept() {
    let air = FakeAir::new();
    let host_radio: Arc<dyn Ble> = Arc::new(FakeBle::new(air.clone()));
    let join_radio: Arc<dyn Ble> = Arc::new(FakeBle::new(air));
    let net_h = quiet_net("bt-host");
    let host_id = net::test_identity();
    let quic = net::host_room(&net_h, &host_id, "Ann's flock");
    let mut host = OnlineSession::network_host(net_h, host_id.clone(), quic, "Ann", 0, HostConfig::new(3));
    assert!(pump_until(&mut [&mut host], 10, |s| s[0].lobby().is_some()));
    host.start_bluetooth_with(host_radio, 0).expect("door opens");
    assert!(matches!(host.bluetooth(), BtStatus::On { .. }));

    join_radio.start_scan().unwrap();
    let seen = join_radio.seen();
    assert_eq!(seen.len(), 1);
    assert!(bluetooth_room_name(&seen[0]).starts_with("Bluetooth game"));
    let net_j = quiet_net("bt-join");
    let join_id = net::test_identity();
    let mut joiner = OnlineSession::bluetooth_client(join_radio, &net_j, &join_id, &seen[0], "Bo", 1).unwrap();
    assert_eq!(joiner.joined_by(), JoinedBy::Bluetooth);
    assert!(
        pump_until(&mut [&mut host, &mut joiner], 15, |s| !s[0].pending_joiners().is_empty() && *s[1].phase() == ClientPhase::Waiting),
        "joiner waits: {:?}",
        joiner.phase()
    );
    let p = host.pending_joiners()[0].clone();
    assert_eq!(p.name, "Bo");
    let (_, joiner_persona) = net::own_persona(&join_id).unwrap();
    assert_eq!(p.persona.as_deref(), Some(joiner_persona.as_str()));
    assert!(joiner.lobby().is_none(), "no lobby before Accept");
    assert!(host.accept(p.peer));
    assert!(pump_until(&mut [&mut host, &mut joiner], 15, |s| *s[1].phase() == ClientPhase::Lobby), "{:?}", joiner.phase());
    let (_, host_persona) = net::own_persona(&host_id).unwrap();
    assert_eq!(joiner.host_persona(), Some(host_persona.as_str()));
    assert!(pump_until(&mut [&mut host, &mut joiner], 5, |s| s[0].lobby().is_some_and(|l| l.seats.len() == 2)));
    let seat = host.lobby().unwrap().seats.iter().find(|s| !s.host).unwrap().clone();
    assert_eq!(seat.path, flock_session::SeatPath::Bluetooth);
    assert_eq!(seat.persona.as_deref(), Some(joiner_persona.as_str()));
    // Host leaves: the joiner is told.
    host.leave();
    assert!(pump_until(&mut [&mut joiner], 10, |s| s[0].host_left()), "{:?}", joiner.phase());
    assert_eq!(joiner.dead_reason().as_deref(), Some("The host left the game."));
}

#[test]
fn words() {
    assert_eq!(join_link("ABCDEF"), "gameflock://join#ABCDEF");
    assert_eq!(crate::platform::parse_join_link(&join_link("ABCDEF")), Some("ABCDEF".into()));
    assert_eq!(spaced_code("KWTQPM"), "KWT QPM");
    assert_eq!(dead_text(&ClientPhase::HostLeft).as_deref(), Some("The host left the game."));
    // A full room reads the same whether its host says so or its door does.
    let door = net::join_failure_text(&decented_net::FailReason::RoomFull, decented_net::JoinStage::Handshake);
    assert_eq!(dead_text(&ClientPhase::Failed(door)).as_deref(), Some("That game is full."));
    assert_eq!(dead_text(&ClientPhase::Closed("lobby full".into())).as_deref(), Some("That game is full."));
    assert!(dead_text(&ClientPhase::Lobby).is_none());
    assert_eq!(quality(Some(50)), 0);
    assert_eq!(quality(Some(500)), 2);
    // The app tag that namespaces rooms and attestations is the account's app id.
    assert_eq!(flock_session::net::APP_TAG, crate::account::APP_ID);
}

// ─── the multiplayer screens, end to end ────────────────────────────────────
//
// Two real `Engine`s (router, egui, the screens) in one process, taking turns
// with the process's one online slot: each phone keeps its session in a stash
// and swaps it into the slot for its own frame. The screens open sessions
// through `online_flow`'s seam, which these tests point at a loopback hub (or
// the fake Bluetooth radio). Real clocks, so the loops sleep a little.

mod flow {
    use super::*;
    use crate::cli::Options;
    use crate::engine::Engine;
    use crate::haptics::NoHaptics;
    use crate::platform::data_dir::Profile;
    use crate::platform::os::RecordingPlatform;
    use crate::platform::TouchPhase;
    use crate::ui::screens::online_flow::seam;
    use crate::ui::screens::{bluetooth::BluetoothScreen, lobby::LobbyScreen, multiplayer::MultiplayerScreen, Screen};
    use crate::ui::widgets;
    use flock_core::{Phase, PlayerId};
    use flock_session::{LinkPath, LoopbackConfig, LoopbackHub};
    use std::rc::Rc;

    struct Phone {
        e: Engine,
        stash: Option<OnlineSession>,
        name: &'static str,
    }

    impl Phone {
        fn new(name: &'static str, first: Box<dyn Screen>) -> Phone {
            let dir = std::env::temp_dir().join(format!("gameflock-flow-{name}-{}", std::process::id()));
            let opts = Options { shot: Some("test".into()), ..Default::default() };
            let e = Engine::new(first, Profile::default(), dir, opts, Box::new(RecordingPlatform::default()), Box::new(NoHaptics::default()));
            Phone { e, stash: None, name }
        }

        fn frame(&mut self) {
            if let Some(s) = self.stash.take() {
                put(s);
            }
            self.e.frame(1.0 / 60.0, (1080, 2400), 2.625, egui::RawInput::default());
            self.stash = take();
        }

        fn top(&self) -> &'static str {
            self.e.screen_name()
        }

        fn names(&self) -> Vec<&'static str> {
            self.e.router.names()
        }

        fn s(&self) -> &OnlineSession {
            self.stash.as_ref().unwrap_or_else(|| panic!("{} has no session (screens: {:?})", self.name, self.names()))
        }

        fn toast(&self) -> Option<String> {
            self.e.svc.toast.as_ref().map(|t| t.text.clone())
        }

        /// Let the entry animations and fades play out.
        fn settle(&mut self) {
            for _ in 0..150 {
                self.frame();
            }
        }

        /// Tap the button `salt` of the screen on top: find its rectangle in a frame, press, release.
        fn click(&mut self, salt: &str) {
            widgets::BUTTON_RECTS.with(|v| *v.borrow_mut() = Some(Vec::new()));
            self.frame();
            let hit = widgets::BUTTON_RECTS.with(|v| v.borrow().as_ref().and_then(|v| v.iter().rev().find(|(s, ..)| s == salt).map(|(_, r, c)| (*r, *c))));
            widgets::BUTTON_RECTS.with(|v| *v.borrow_mut() = None);
            let (rect, clip) = hit.unwrap_or_else(|| panic!("{}: no button {salt:?} on {:?}", self.name, self.top()));
            assert!(clip.contains(rect.center()), "{}: button {salt:?} is outside its clip", self.name);
            let ppp = self.e.ppp() as f64;
            let px = (rect.center().x as f64 * ppp, rect.center().y as f64 * ppp);
            self.e.touch_event(1, TouchPhase::Started, px);
            self.frame();
            self.e.touch_event(1, TouchPhase::Ended, px);
            self.frame();
        }
    }

    fn run_until(a: &mut Phone, b: &mut Phone, secs: u64, mut done: impl FnMut(&Phone, &Phone) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            a.frame();
            b.frame();
            if done(a, b) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        false
    }

    fn both_settle(a: &mut Phone, b: &mut Phone) {
        for _ in 0..150 {
            a.frame();
            b.frame();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Host and guest sessions on one loopback hub, opened by the menu cards and the join keypad.
    fn loopback_seam() -> Rc<LoopbackHub> {
        let hub = Rc::new(LoopbackHub::new(LoopClock::real(), 42));
        seam::SEAM.with(|s| {
            let mut s = s.borrow_mut();
            let h = hub.clone();
            s.host = Some(Box::new(move || {
                let (host, me) = host_with_local_player(Some(Box::new(h.host())), HostConfig::new(5), "Ann", 0);
                Ok(OnlineSession::wrap(me, Some(host), None, JoinedBy::Host))
            }));
            let h = hub.clone();
            s.join_code = Some(Box::new(move |code| {
                assert_eq!(code, "KWTQPM");
                let link = h.connect_as(LoopbackConfig::PERFECT, LinkPath::Direct, Some("npub1guest".into()));
                Ok(OnlineSession::wrap(ClientSession::new(Box::new(link), "Bo", 1), None, None, JoinedBy::Code))
            }));
        });
        hub
    }

    /// Both phones on the menu; the host opens a room, the guest types its code: both in the lobby.
    fn into_the_lobby(a: &mut Phone, b: &mut Phone) {
        a.settle();
        a.click("mp-0"); // Host a game
        a.settle();
        assert_eq!(a.names(), ["multiplayer", "lobby"]);
        assert!(a.stash.as_ref().is_some_and(|s| s.is_host()), "the room is in the app's slot");

        b.settle();
        b.click("mp-1"); // Join with code
        b.settle();
        assert_eq!(b.names(), ["multiplayer", "join"]);
        for c in "KWTQPM".chars() {
            b.click(&format!("join-key-{c}"));
        }
        b.click("join-go");
        assert!(
            run_until(a, b, 15, |a, b| b.top() == "lobby" && a.s().lobby().is_some_and(|l| l.seats.len() == 2)),
            "guest seated: host {:?}, guest {:?} / {:?}",
            a.stash.as_ref().map(|s| s.phase().clone()),
            b.stash.as_ref().map(|s| s.phase().clone()),
            b.names()
        );
        assert_eq!(b.names(), ["multiplayer", "lobby"]);
        seam::SEAM.with(|s| assert_eq!(s.borrow().joined, ["KWTQPM"]));
        assert_eq!(b.s().joined_by(), JoinedBy::Code);
    }

    fn running(p: &Phone) -> bool {
        p.top() == "run" && *p.s().phase() == ClientPhase::Running
    }

    #[test]
    fn menu_host_lobby_guest_joins_by_code_start_run_results_rematch() {
        let _slot = slot_lock();
        let _hub = loopback_seam();
        let mut a = Phone::new("host", Box::new(MultiplayerScreen::new()));
        let mut b = Phone::new("guest", Box::new(MultiplayerScreen::new()));
        into_the_lobby(&mut a, &mut b);
        both_settle(&mut a, &mut b);

        // The guest takes a free colour; the host sees it.
        let before = b.s().lobby().unwrap().seat(b.s().my_seat().unwrap()).unwrap().colour;
        b.stash.as_mut().unwrap().set_colour((before + 1) % 6);
        assert!(run_until(&mut a, &mut b, 5, |a, _| a.s().lobby().unwrap().seats.iter().any(|s| !s.host && s.colour == (before + 1) % 6)));

        // Start: the run screen opens on both phones.
        a.click("lobby-start");
        assert!(run_until(&mut a, &mut b, 20, |a, b| running(a) && running(b)), "run screens: {:?} / {:?}", a.names(), b.names());
        assert_eq!(a.names(), ["multiplayer", "run"]);
        assert_eq!(a.s().lobby().unwrap().seats.len(), 2);

        // The match is on; end it (both runners out), and the results come up on both.
        assert!(run_until(&mut a, &mut b, 20, |a, _| a.s().me().view().is_some_and(|v| v.phase == Phase::Running)));
        let ids: Vec<PlayerId> = a.s().me().view().unwrap().names.iter().map(|n| n.0).collect();
        {
            let host = a.stash.as_mut().unwrap().host.as_mut().unwrap();
            let w = host.world_mut().expect("the match runs");
            for id in &ids {
                w.force_eliminate(*id);
            }
        }
        assert!(
            run_until(&mut a, &mut b, 20, |a, b| a.top() == "results" && b.top() == "results" && *a.s().phase() == ClientPhase::Results && *b.s().phase() == ClientPhase::Results),
            "results: {:?} / {:?}",
            a.names(),
            b.names()
        );
        assert_eq!(a.s().results().unwrap().rows.len(), 2);

        // Rematch: both ask, the 3-2-1 runs, round 1 starts on the run screens again.
        both_settle(&mut a, &mut b);
        a.click("results-again");
        b.click("results-again");
        assert!(run_until(&mut a, &mut b, 25, |a, b| running(a) && running(b)), "rematch: {:?} / {:?}", a.names(), b.names());
        assert_eq!(a.s().me().view().unwrap().round, 1);
        assert_eq!(b.s().me().view().unwrap().round, 1);
    }

    #[test]
    fn the_host_leaving_sends_guests_back_to_the_menu_with_a_toast() {
        let _slot = slot_lock();
        let _hub = loopback_seam();
        let mut a = Phone::new("host", Box::new(MultiplayerScreen::new()));
        let mut b = Phone::new("guest", Box::new(MultiplayerScreen::new()));
        into_the_lobby(&mut a, &mut b);
        both_settle(&mut a, &mut b);
        // The host presses Back: the room closes.
        a.e.request_back();
        assert!(run_until(&mut a, &mut b, 10, |a, b| a.top() == "multiplayer" && b.top() == "multiplayer"), "{:?} / {:?}", a.names(), b.names());
        assert_eq!(b.toast().as_deref(), Some("The host left the game."));
        assert_eq!(a.toast().as_deref(), Some("Room closed"));
        assert!(b.stash.is_none() && a.stash.is_none(), "no room is left in either slot");
    }

    #[test]
    fn bluetooth_join_through_the_screens_waits_for_the_hosts_accept() {
        let _slot = slot_lock();
        let air = FakeAir::new();
        let host_radio: Arc<dyn Ble> = Arc::new(FakeBle::new(air.clone()));
        let join_radio: Arc<dyn Ble> = Arc::new(FakeBle::new(air));
        let net_h = quiet_net("flow-bt-host");
        let host_id = net::test_identity();
        let quic = net::host_room(&net_h, &host_id, "Ann's flock");
        let host = OnlineSession::network_host(net_h, host_id.clone(), quic, "Ann", 0, HostConfig::new(3));
        let net_j = quiet_net("flow-bt-join");
        let join_id = net::test_identity();
        let (jr, hr) = (join_radio.clone(), host_radio.clone());
        let jid = join_id.clone();
        seam::SEAM.with(|s| {
            let mut s = s.borrow_mut();
            s.radio = Some(jr.clone());
            s.start_bluetooth = Some(Box::new(move |sess, colour| sess.start_bluetooth_with(hr.clone(), colour)));
            s.bluetooth_join = Some(Box::new(move |seen| OnlineSession::bluetooth_client(jr.clone(), &net_j, &jid, seen, "Bo", 1)));
        });
        let mut a = Phone::new("host", Box::new(LobbyScreen::bluetooth_host()));
        a.stash = Some(host);
        let mut b = Phone::new("guest", Box::new(BluetoothScreen::new()));
        // The host's lobby opens the Bluetooth door; the guest's list finds it.
        assert!(run_until(&mut a, &mut b, 15, |a, _| matches!(a.s().bluetooth(), BtStatus::On { .. })), "door: {:?}", a.s().bluetooth());
        assert!(run_until(&mut a, &mut b, 10, |_, _| join_radio.seen().len() == 1));
        both_settle(&mut a, &mut b);
        b.click("bt-join-0");
        assert!(run_until(&mut a, &mut b, 5, |_, b| b.top() == "join"), "the connecting page: {:?}", b.names());
        // The joiner waits; the host is asked, naming the verified persona.
        assert!(
            run_until(&mut a, &mut b, 20, |a, b| !a.s().pending_joiners().is_empty() && b.stash.as_ref().is_some_and(|s| *s.phase() == ClientPhase::Waiting)),
            "waiting: {:?}",
            b.stash.as_ref().map(|s| s.phase().clone())
        );
        let (_, joiner_persona) = net::own_persona(&join_id).unwrap();
        assert_eq!(a.s().pending_joiners()[0].persona.as_deref(), Some(joiner_persona.as_str()));
        assert!(b.s().lobby().is_none(), "no lobby before Accept");
        // Accept on the host's screen.
        a.click("lobby-accept");
        assert!(run_until(&mut a, &mut b, 20, |a, b| b.top() == "lobby" && a.s().lobby().is_some_and(|l| l.seats.len() == 2)), "after accept: {:?}", b.names());
        let seat = a.s().lobby().unwrap().seats.iter().find(|s| !s.host).unwrap().clone();
        assert_eq!(seat.path, flock_session::SeatPath::Bluetooth);
        let (_, host_persona) = net::own_persona(&host_id).unwrap();
        assert_eq!(b.s().host_persona(), Some(host_persona.as_str()));
        assert!(a.s().pending_joiners().is_empty());
    }

    // ─── without a sign-in ──────────────────────────────────────────────────

    impl Phone {
        /// A phone whose player never signed in, with the account page a real install has.
        fn signed_out(name: &'static str, first: Box<dyn Screen>) -> Phone {
            let mut p = Phone::new(name, first);
            let _ = std::fs::remove_dir_all(&p.e.svc.data_dir);
            p.e.svc.account = Some(crate::account::Account::open(&p.e.svc.data_dir));
            p.e.svc.profile.set_typed_name(name);
            p
        }

        fn buttons(&mut self) -> Vec<String> {
            widgets::BUTTON_RECTS.with(|v| *v.borrow_mut() = Some(Vec::new()));
            self.frame();
            widgets::BUTTON_RECTS.with(|v| v.borrow_mut().take()).unwrap().into_iter().map(|(s, ..)| s).collect()
        }
    }

    /// The room `s` hosts, as Nearby lists it on this machine.
    fn listed(s: &OnlineSession) -> LanRoom {
        let link = s.link.as_ref().expect("hosting");
        let until = Instant::now() + Duration::from_secs(10);
        let port = loop {
            if let Some(a) = link.with_lan(|q| q.local_addr()) {
                break a.port();
            }
            assert!(Instant::now() < until, "the room never opened");
            std::thread::sleep(Duration::from_millis(5));
        };
        LanRoom {
            name: "A room".into(),
            code: "KWTQPM".into(),
            player_count: 1,
            max_players: 6,
            addr: (std::net::Ipv4Addr::LOCALHOST, port).into(),
            token: link.with_lan(|q| q.handle().expect("handle").lan_token()),
        }
    }

    /// The nearby-only room the app opens, off this machine's real network.
    fn quiet_nearby_seam(tag: &'static str) {
        seam::SEAM.with(|s| {
            s.borrow_mut().host_nearby = Some(Box::new(move || {
                let mut net = quiet_net(tag);
                net = net.lan_only();
                let id = crate::account::identity_for_nearby(&net.data_dir)?;
                let quic = net::host_room(&net, &id, "Ann's flock");
                Ok(OnlineSession::network_host_nearby(net, id, quic, "Ann", 0, HostConfig::new(5)))
            }));
        });
    }

    #[test]
    fn a_fresh_signed_out_install_reaches_home_and_plays_solo() {
        let _slot = slot_lock();
        let mut a = Phone::signed_out("fresh", Box::new(crate::ui::screens::splash::SplashScreen::new()));
        for _ in 0..600 {
            a.frame();
            assert!(["splash", "home"].contains(&a.top()), "{:?}", a.names());
        }
        assert_eq!(a.names(), ["home"]);
        a.click("home-solo");
        a.settle();
        assert_eq!(a.names(), ["home", "run"]);
    }

    /// Both ends signed out, from the menu to the match: no sign-in screen, no
    /// code, nothing to share, and no name that looks checked.
    #[test]
    fn signed_out_players_host_join_and_play_nearby() {
        let _slot = slot_lock();
        quiet_nearby_seam("guest-host");
        let mut a = Phone::signed_out("Ann", Box::new(MultiplayerScreen::new()));
        a.settle();
        a.click("mp-2"); // Nearby
        a.settle();
        assert_eq!(a.names(), ["multiplayer", "nearby"]);
        a.click("nearby-host");
        a.settle();
        assert_eq!(a.names(), ["multiplayer", "lobby"]);
        assert!(a.s().nearby_only() && !a.s().needs_approval());
        assert_eq!(a.s().code(), None);
        for gone in ["lobby-copy", "lobby-link", "lobby-share"] {
            assert!(!a.buttons().iter().any(|b| b == gone), "{gone}");
        }

        let room = listed(a.s());
        let mut b = Phone::signed_out("Bo", Box::new(MultiplayerScreen::new()));
        b.e.router.apply(crate::ui::screens::Transition::Push(Box::new(crate::ui::screens::nearby::NearbyScreen::listing(vec![room]))));
        b.settle();
        b.click("nearby-join-0");
        assert!(run_until(&mut a, &mut b, 20, |a, b| b.top() == "lobby" && a.s().lobby().is_some_and(|l| l.seats.len() == 2)), "{:?} {:?}", b.names(), b.toast());
        assert_eq!(b.names(), ["multiplayer", "lobby"]);
        assert_eq!(b.s().joined_by(), JoinedBy::Nearby);
        assert_eq!(b.s().host_persona(), None);
        let seats = b.s().lobby().unwrap().seats.clone();
        assert!(seats.iter().any(|s| s.name == "Bo"));
        assert!(seats.iter().all(|s| s.persona.is_none()));

        both_settle(&mut a, &mut b);
        a.click("lobby-start");
        assert!(run_until(&mut a, &mut b, 20, |a, b| running(a) && running(b)), "{:?} / {:?}", a.names(), b.names());
    }

    /// A signed-in host's online room lets a guest in over the LAN, who sees
    /// the host's persona.
    #[test]
    fn a_signed_out_player_joins_a_signed_in_host_nearby() {
        let _slot = slot_lock();
        let host_id = net::test_identity();
        let net_h = quiet_net("in-host");
        let quic = net::host_room(&net_h, &host_id, "Ann's flock");
        let mut a = Phone::new("Ann-in", Box::new(LobbyScreen::new()));
        a.stash = Some(OnlineSession::network_host(net_h, host_id.clone(), quic, "Ann", 0, HostConfig::new(3)));
        let room = listed(a.s());
        let mut b = Phone::signed_out("Bob", Box::new(crate::ui::screens::nearby::NearbyScreen::listing(vec![room])));
        b.settle();
        b.click("nearby-join-0");
        assert!(run_until(&mut a, &mut b, 20, |a, b| b.top() == "lobby" && a.s().lobby().is_some_and(|l| l.seats.len() == 2)), "{:?} {:?}", b.names(), b.toast());
        let (_, persona) = net::own_persona(&host_id).unwrap();
        assert_eq!(b.s().host_persona(), Some(persona.as_str()));
        let seats = a.s().lobby().unwrap().seats.clone();
        assert_eq!(seats.iter().find(|s| s.host).unwrap().persona.as_deref(), Some(persona.as_str()));
        assert_eq!(seats.iter().find(|s| !s.host).unwrap().persona, None);
    }

    /// Bluetooth with neither player signed in, through the screens: the room is
    /// nearby-only, and Accept is still needed.
    #[test]
    fn signed_out_players_play_over_bluetooth_after_accept() {
        let _slot = slot_lock();
        quiet_nearby_seam("guest-bt-host");
        let air = FakeAir::new();
        let host_radio: Arc<dyn Ble> = Arc::new(FakeBle::new(air.clone()));
        let join_radio: Arc<dyn Ble> = Arc::new(FakeBle::new(air));
        seam::SEAM.with(|s| s.borrow_mut().radio = Some(host_radio.clone()));
        let mut a = Phone::signed_out("AnnBt", Box::new(BluetoothScreen::host_tab()));
        a.settle();
        a.click("bt-host");
        a.settle();
        assert_eq!(a.names(), ["lobby"]);
        assert!(a.s().nearby_only());
        assert!(matches!(a.s().bluetooth(), BtStatus::On { .. }), "{:?}", a.s().bluetooth());

        // From here on the seam's radio is the joiner's; the host's door is open already.
        seam::SEAM.with(|s| s.borrow_mut().radio = Some(join_radio.clone()));
        let mut b = Phone::signed_out("BoBt", Box::new(BluetoothScreen::new()));
        assert!(run_until(&mut a, &mut b, 10, |_, _| join_radio.seen().len() == 1));
        both_settle(&mut a, &mut b);
        b.click("bt-join-0");
        assert!(run_until(&mut a, &mut b, 20, |a, _| !a.s().pending_joiners().is_empty()), "{:?} {:?}", b.names(), b.toast());
        let p = a.s().pending_joiners()[0].clone();
        assert_eq!((p.name.as_str(), p.persona), ("BoBt", None));
        both_settle(&mut a, &mut b);
        assert_eq!(b.top(), "join", "not in before Accept");
        a.click("lobby-accept");
        assert!(run_until(&mut a, &mut b, 20, |a, b| b.top() == "lobby" && a.s().lobby().is_some_and(|l| l.seats.len() == 2)), "{:?} {:?}", b.names(), b.toast());
        assert_eq!(b.s().host_persona(), None);
    }

    /// Every way online asks for the sign-in, opens nothing, and offers nearby
    /// play instead.
    #[test]
    fn every_online_way_in_asks_a_signed_out_player_to_sign_in_and_offers_nearby() {
        let _slot = slot_lock();
        seam::SEAM.with(|s| {
            let mut s = s.borrow_mut();
            s.host = Some(Box::new(|| panic!("hosted online without a sign-in")));
            s.join_code = Some(Box::new(|_| panic!("dialled a code without a sign-in")));
            s.join_invite = Some(Box::new(|_, _| panic!("dialled a Keep without a sign-in")));
        });
        let menu = || Box::new(MultiplayerScreen::new()) as Box<dyn Screen>;
        let nearby = || Box::new(crate::ui::screens::nearby::NearbyScreen::listing(Vec::new())) as Box<dyn Screen>;
        let keep = format!("gameflock://keep/{}/{}", "ab".repeat(32), "cd".repeat(32));
        type First<'a> = &'a dyn Fn() -> Box<dyn Screen>;
        let ways: [(First, &str); 5] = [(&menu, "mp-0"), (&menu, "mp-1"), (&menu, "mp-keeps"), (&menu, "mp-paste-invite"), (&nearby, "nearby-code")];
        for (first, salt) in ways {
            let mut p = Phone::signed_out("gate", first());
            p.e.svc.platform = Box::new(RecordingPlatform { clipboard: Some(keep.clone()), ..Default::default() });
            p.settle();
            p.click(salt);
            p.settle();
            assert!(["signin", "play_online"].contains(&p.top()), "{salt}: {:?}", p.names());
            p.click("signet-nearby");
            p.settle();
            assert_eq!(p.top(), "nearby", "{salt}");
            assert!(p.stash.is_none());
        }
        // Launch links, from Home and while a nearby screen is up.
        for launch in ["gameflock://join#KWTQPM".to_string(), keep] {
            for first in [Box::new(crate::ui::screens::home::HomeScreen::new()) as Box<dyn Screen>, nearby(), Box::new(BluetoothScreen::new())] {
                let mut p = Phone::signed_out("gate-link", first);
                let mut os = RecordingPlatform::default();
                os.launch.push_back(launch.clone());
                p.e.svc.platform = Box::new(os);
                p.settle();
                p.settle();
                assert_eq!(p.top(), "signin", "{launch}: {:?}", p.names());
                assert!(p.stash.is_none());
            }
        }
    }

    /// A room link that arrives while a nearby join is connecting is an online
    /// join: the sign-in is asked for, and nothing is dialled.
    #[test]
    fn a_link_during_a_nearby_join_asks_for_the_sign_in() {
        let _slot = slot_lock();
        seam::SEAM.with(|s| s.borrow_mut().join_code = Some(Box::new(|_| panic!("dialled a code without a sign-in"))));
        let mut p = Phone::signed_out("mid-link", Box::new(crate::ui::screens::settings::SettingsScreen::new()));
        p.e.router.apply(crate::ui::screens::Transition::Push(Box::new(crate::ui::screens::join::JoinScreen::connecting(crate::ui::screens::online_common::Door::Nearby, "A room"))));
        // A nearby join that has not got through yet.
        let mut room = listed(&{
            let net = quiet_net("mid-link-host");
            let id = net::test_identity();
            let quic = net::host_room(&net, &id, "x");
            OnlineSession::network_host(net, id, quic, "x", 0, HostConfig::new(1))
        });
        room.addr = "127.0.0.1:9".parse().unwrap();
        p.stash = Some(OnlineSession::join_nearby(&p.e.svc.data_dir, &room, "Bo", 0).unwrap());
        p.settle();
        assert_eq!(p.names(), ["settings", "join"]);
        assert!(p.stash.is_some(), "still connecting");
        crate::ui::screens::online_flow::stash_join(crate::keeps::JoinTarget::Code("KWTQPM".into()));
        p.settle();
        assert_eq!(p.names(), ["settings", "signin"]);
        assert!(p.stash.is_none(), "the nearby join was left");
    }

    /// The approval ends mid-game (here: the player is signed out): an online
    /// game is left, a nearby one goes on.
    #[test]
    fn losing_the_approval_ends_an_online_game_and_not_a_nearby_one() {
        let _slot = slot_lock();
        let room = |nearby: bool| {
            let net = quiet_net(if nearby { "end-near" } else { "end-online" });
            let id = net::test_identity();
            let quic = net::host_room(&net, &id, "Ann's flock");
            if nearby {
                OnlineSession::network_host_nearby(net, id, quic, "Ann", 0, HostConfig::new(1))
            } else {
                OnlineSession::network_host(net, id, quic, "Ann", 0, HostConfig::new(1))
            }
        };
        let loopback = |by: JoinedBy| {
            let link = LoopbackHub::new(LoopClock::real(), 1).connect_as(LoopbackConfig::PERFECT, LinkPath::Lan, None);
            OnlineSession::wrap(ClientSession::new(Box::new(link), "Bo", 1), None, None, by)
        };
        // With frames, and from the background tick with none.
        for background in [false, true] {
            let run = |s: OnlineSession| {
                put(s);
                let mut p = Phone::signed_out("end", Box::new(crate::ui::screens::settings::SettingsScreen::new()));
                for _ in 0..5 {
                    if background {
                        p.e.background_tick();
                    } else {
                        p.e.frame(1.0 / 60.0, (1080, 2400), 2.625, egui::RawInput::default());
                    }
                }
                (take(), p.toast())
            };
            let ended = Some("My Signet approval ended, so you left the game.".to_string());
            for by in [JoinedBy::Code, JoinedBy::Keep] {
                let (s, toast) = run(loopback(by));
                assert!(s.is_none(), "{by:?}");
                assert_eq!(toast, ended);
            }
            let (s, toast) = run(room(false));
            assert!(s.is_none());
            assert_eq!(toast, ended);
            for by in [JoinedBy::Nearby, JoinedBy::Bluetooth] {
                let (s, toast) = run(loopback(by));
                assert!(s.is_some(), "{by:?} goes on");
                assert_eq!(toast, None);
            }
            let (s, toast) = run(room(true));
            let mut s = s.expect("a nearby-only room goes on");
            assert_eq!(toast, None);
            assert!(pump_until(&mut [&mut s], 5, |s| s[0].lobby().is_some_and(|l| l.seats[0].persona.is_none())), "the host's seat has no persona any more");
            assert_eq!(net::own_persona(&s.net.as_ref().unwrap().1), None);
        }
    }

    /// The name others will see can be changed where it is shown.
    #[test]
    fn a_signed_out_player_changes_their_name_on_the_menu() {
        let _slot = slot_lock();
        let mut p = Phone::signed_out("Ann", Box::new(MultiplayerScreen::new()));
        p.settle();
        p.click("mp-name");
        p.settle();
        for key in ["kp-bs", "kp-bs", "kp-bs", "kp-B", "kp-O", "kp-done"] {
            p.click(key);
        }
        p.frame();
        assert_eq!(p.e.svc.profile.play_name().to_lowercase(), "bo");
        assert!(!p.buttons().iter().any(|b| b.starts_with("kp-")), "the keypad is closed");
        assert_eq!(Profile::load(&p.e.svc.data_dir).name.to_lowercase(), "bo", "saved");
        // Back closes the keypad, not the menu.
        p.click("mp-name");
        p.frame();
        p.e.request_back();
        p.settle();
        assert_eq!(p.names(), ["multiplayer"]);
    }

    #[test]
    fn nearby_play_uses_no_relay_or_stun() {
        let dir = std::env::temp_dir();
        let c = nearby_net_config(&dir);
        assert!(c.relays.is_empty() && c.stun.is_empty() && !c.relay_fallback);
        assert!(!net_config(&dir).relays.is_empty(), "online play still does");
    }

    /// A signed-in player the nearby host has down as a guest is told once,
    /// quietly, and plays on; someone who is not signed in is told nothing.
    #[test]
    fn a_signed_in_player_the_host_could_not_check_is_told_once() {
        let _slot = slot_lock();
        for approved in [true, false] {
            let mut a = Phone::new("Ann-unchecked", Box::new(LobbyScreen::new()));
            let (net_h, id) = (quiet_net("unchecked-host"), net::test_identity());
            let quic = net::host_room(&net_h, &id, "Ann's flock");
            a.stash = Some(OnlineSession::network_host(net_h, id, quic, "Ann", 0, HostConfig::new(3)));
            let room = listed(a.s());
            let mut b = Phone::new("Bo-unchecked", Box::new(LobbyScreen::new()));
            let mut s = OnlineSession::join_nearby(&quiet_net("unchecked-join").data_dir, &room, "Bo", 1).unwrap();
            assert!(!s.approved, "no sign-in here");
            // As if this phone's approval were good and only the host thought otherwise.
            s.approved = approved;
            b.stash = Some(s);
            let told = run_until(&mut a, &mut b, 6, |_, b| b.toast().as_deref() == Some(crate::ui::screens::lobby::UNCHECKED_TEXT));
            assert_eq!(told, approved);
            assert_eq!(b.top(), "lobby");
            assert!(b.s().lobby().is_some_and(|l| l.seats.len() == 2), "still playing");
            assert!(!b.s().host_could_not_check_me(), "said once");
        }
    }

    /// The app's own client link passes on which joins need the player's
    /// persona: online ones, whatever happens on the link.
    #[test]
    fn only_a_nearby_dial_may_be_seated_as_a_guest() {
        let (net, id) = (quiet_net("dials"), net::test_identity());
        let room = LanRoom { name: "R".into(), code: "KWTQPM".into(), player_count: 1, max_players: 6, addr: "127.0.0.1:9".parse().unwrap(), token: Default::default() };
        let (_, mine) = net::own_persona(&id).unwrap();
        let (a, _b) = decented_net::virtual_pair("joiner", "host", 8);
        let online = [net::join_code(&net, &id, "KWTQPM"), net::join_invite(&net, &id, &[1; 32], id.pubkey().to_bytes())];
        let nearby = [net::join_nearby(&net, &id, &room), net::join_bluetooth(&net, &id, a)];
        for (links, anyones) in [(online, false), (nearby, true)] {
            for link in links.map(|l| DetachedClient(Some(l))) {
                assert!(link.accepts_own_seat(Some(&mine)));
                assert_eq!(link.accepts_own_seat(None), anyones);
                assert_eq!(link.accepts_own_seat(Some("npub1somebodyelse")), anyones);
            }
        }
    }

    /// Nothing is saved from a host who is not signed in, not even a pass that
    /// names the very key its link proved. The signed-in host's is.
    #[test]
    fn a_pass_from_a_host_who_is_not_signed_in_saves_no_keep() {
        let _slot = slot_lock();
        for signed_in in [false, true] {
            let net_h = quiet_net("pass-host");
            let id = if signed_in { net::test_identity() } else { Identity::load_or_create(&quiet_net("pass-guest").data_dir).unwrap() };
            let quic = net::host_room(&net_h, &id, "Tick \u{2714}\u{FE0F} Keep");
            let mut h = OnlineSession::network_host(net_h, id.clone(), quic, "Ann", 0, HostConfig::new(3));
            let room = listed(&h);
            let mut j = OnlineSession::join_nearby(&quiet_net("pass-join").data_dir, &room, "Bo", 1).unwrap();
            assert!(pump_until(&mut [&mut h, &mut j], 20, |s| s[1].lobby().is_some()));
            let peer = 1..64;
            let pass = flock_session::KeepPass { host_key: id.pubkey().to_bytes(), secret: [5; 32] };
            let sent = peer.filter(|p| h.host.as_mut().unwrap().send_keep_pass(*p, pass.clone())).count();
            assert_eq!(sent, 1, "one joiner");
            let mut got = Vec::new();
            for _ in 0..100 {
                for s in [&mut h, &mut j] {
                    s.pump(InputFrame::default());
                    s.end_frame();
                }
                std::thread::sleep(Duration::from_millis(5));
                got.extend(j.take_keep_passes());
            }
            assert_eq!(got.len(), signed_in as usize);
            if signed_in {
                assert!(!got[0].1.as_deref().unwrap_or("").contains('\u{2714}'), "{:?}", got[0].1);
            }
        }
    }

    /// The count on a Nearby room is of links, some of which may never become
    /// players, so it does not stop anyone from trying.
    #[test]
    fn a_nearby_room_with_many_links_can_still_be_joined() {
        let _slot = slot_lock();
        let (net, id) = (quiet_net("links-host"), net::test_identity());
        let quic = net::host_room(&net, &id, "Ann's flock");
        let host = OnlineSession::network_host(net, id, quic, "Ann", 0, HostConfig::new(3));
        for (player_count, max_players) in [(6, 6), (16, 16)] {
            let room = LanRoom { player_count, max_players, ..listed(&host) };
            let mut b = Phone::signed_out("Bo-links", Box::new(crate::ui::screens::nearby::NearbyScreen::listing(vec![room])));
            b.settle();
            b.click("nearby-join-0");
            b.settle();
            assert_eq!(b.top(), "join");
        }
    }

    // ─── every way out of a room ────────────────────────────────────────────

    use crate::ui::screens::{home::HomeScreen, nearby::NearbyScreen, settings::SettingsScreen, Transition};

    impl Phone {
        fn push(&mut self, s: Box<dyn Screen>) {
            self.e.router.apply(Transition::Push(s));
            self.settle();
        }

        fn back(&mut self) {
            self.e.request_back();
            self.frame();
        }

        /// The room is closed and the player is on the menu, from where Back
        /// still goes on down to the first screen.
        fn is_out(&mut self, route: &str) {
            self.settle();
            assert!(self.stash.is_none(), "{route}: the room is still open under {:?}", self.names());
            assert_eq!(self.top(), "multiplayer", "{route}: {:?}", self.names());
            while self.names().len() > 1 {
                let below = self.names().len() - 1;
                self.back();
                self.settle();
                assert_eq!(self.names().len(), below, "{route}: Back is stuck on {:?}", self.names());
            }
            assert!(self.stash.is_none(), "{route}");
        }

        /// The host adds a bot and starts.
        fn start_with_a_bot(&mut self) {
            self.stash.as_mut().expect("hosting").add_bot();
            self.settle();
            self.click("lobby-start");
            self.run_until_top("run");
            self.settle();
            assert!(running(self), "{:?}", self.names());
        }

        fn run_until_top(&mut self, top: &str) {
            let until = Instant::now() + Duration::from_secs(20);
            while self.top() != top {
                assert!(Instant::now() < until, "never on {top}: {:?}", self.names());
                self.frame();
                std::thread::sleep(Duration::from_millis(4));
            }
        }
    }

    /// Every way a signed-out player comes to host a nearby room.
    const ROUTES: [&str; 6] = ["menu", "sign-in page", "settings", "settings, Bluetooth", "Nearby alone", "Bluetooth alone"];

    /// In the lobby of a nearby room, come to by `route`.
    fn hosting_by(route: &str) -> Phone {
        quiet_nearby_seam("ways-out");
        let first: Box<dyn Screen> = match route {
            "Nearby alone" => Box::new(NearbyScreen::listing(Vec::new())),
            "Bluetooth alone" => Box::new(BluetoothScreen::host_tab()),
            _ => Box::new(HomeScreen::new()),
        };
        seam::SEAM.with(|s| s.borrow_mut().radio = Some(Arc::new(FakeBle::new(FakeAir::new())) as Arc<dyn Ble>));
        let mut a = Phone::signed_out("Ann-out", first);
        a.settle();
        match route {
            "menu" => {
                a.push(Box::new(MultiplayerScreen::new()));
                a.click("mp-2");
            }
            "sign-in page" => {
                a.push(Box::new(MultiplayerScreen::new()));
                a.click("mp-0");
                a.settle();
                a.click("signet-nearby");
            }
            "settings" | "settings, Bluetooth" => {
                a.push(Box::new(SettingsScreen::new()));
                a.click("set-account");
                a.settle();
                a.click("signet-nearby");
            }
            _ => {}
        }
        a.settle();
        if route.ends_with("Bluetooth") {
            a.click("nearby-bluetooth");
            a.settle();
            a.e.router.apply(Transition::Replace(Box::new(BluetoothScreen::host_tab())));
            a.settle();
        }
        let bluetooth = a.top() == "bluetooth";
        a.click(if bluetooth { "bt-host" } else { "nearby-host" });
        a.settle();
        assert_eq!(a.top(), "lobby", "{route}: {:?}", a.names());
        assert!(a.s().is_host());
        a
    }

    #[test]
    fn backing_out_of_a_lobby_closes_the_room_and_lands_on_the_menu_by_every_route() {
        let _slot = slot_lock();
        for route in ROUTES {
            let mut a = hosting_by(route);
            a.back();
            assert_eq!(a.toast().as_deref(), Some("Room closed"), "{route}");
            a.is_out(route);
        }
    }

    #[test]
    fn leaving_a_match_closes_the_room_and_lands_on_the_menu_by_every_route() {
        let _slot = slot_lock();
        for route in ROUTES {
            let mut a = hosting_by(route);
            a.start_with_a_bot();
            a.back();
            assert!(running(&a), "the first Back only asks");
            a.back();
            assert!(a.stash.is_none(), "{route}: closed at once, not when some other screen notices");
            a.is_out(route);
        }
    }

    #[test]
    fn leaving_the_results_closes_the_room_and_lands_on_the_menu() {
        let _slot = slot_lock();
        for button in [false, true] {
            let mut a = hosting_by("settings");
            a.start_with_a_bot();
            let until = Instant::now() + Duration::from_secs(20);
            while !a.s().me().view().is_some_and(|v| v.phase == Phase::Running) {
                assert!(Instant::now() < until);
                a.frame();
                std::thread::sleep(Duration::from_millis(4));
            }
            let ids: Vec<PlayerId> = a.s().me().view().unwrap().names.iter().map(|n| n.0).collect();
            let w = a.stash.as_mut().unwrap().host.as_mut().unwrap().world_mut().expect("the match runs");
            ids.iter().for_each(|id| w.force_eliminate(*id));
            a.run_until_top("results");
            a.settle();
            if button {
                a.click("results-leave");
            } else {
                a.back();
            }
            a.is_out("results");
        }
    }

    /// The session is closed by something other than its screen (the approval
    /// ending does this), in the lobby, in a match, and before the lobby was up.
    #[test]
    fn a_session_closed_elsewhere_leaves_none_of_its_screens_up() {
        let _slot = slot_lock();
        for in_match in [false, true] {
            let mut a = hosting_by("settings");
            if in_match {
                a.start_with_a_bot();
            }
            a.stash = None;
            a.e.svc.toast = None;
            a.frame();
            assert_eq!(a.toast(), None, "whoever closed it says why");
            a.is_out("closed elsewhere");
        }
        let mut a = Phone::signed_out("Ann-late", Box::new(HomeScreen::new()));
        a.push(Box::new(LobbyScreen::new()));
        a.is_out("closed before the lobby was up");
    }

    /// A joiner whose host goes, in the lobby and mid-match, with no menu below.
    #[test]
    fn a_joiner_whose_host_leaves_lands_on_the_menu_with_the_reason() {
        let _slot = slot_lock();
        for in_match in [false, true] {
            let hub = LoopbackHub::new(LoopClock::real(), 7);
            let (host, me) = host_with_local_player(Some(Box::new(hub.host())), HostConfig::new(5), "Ann", 0);
            let mut a = Phone::new("Ann-goes", Box::new(LobbyScreen::new()));
            a.stash = Some(OnlineSession::wrap(me, Some(host), None, JoinedBy::Host));
            let link = hub.connect_as(LoopbackConfig::PERFECT, LinkPath::Lan, None);
            let mut b = Phone::signed_out("Bo-stays", Box::new(SettingsScreen::new()));
            b.stash = Some(OnlineSession::wrap(ClientSession::new(Box::new(link), "Bo", 1), None, None, JoinedBy::Nearby));
            b.e.router.apply(Transition::Push(Box::new(crate::ui::screens::join::JoinScreen::connecting(crate::ui::screens::online_common::Door::Nearby, "A room"))));
            assert!(run_until(&mut a, &mut b, 15, |a, b| b.top() == "lobby" && a.s().lobby().is_some_and(|l| l.seats.len() == 2)));
            both_settle(&mut a, &mut b);
            assert_eq!(b.names(), ["settings", "lobby"]);
            if in_match {
                a.click("lobby-start");
                assert!(run_until(&mut a, &mut b, 20, |a, b| running(a) && running(b)));
                both_settle(&mut a, &mut b);
                a.back();
            }
            a.back();
            assert!(a.stash.is_none());
            assert!(run_until(&mut a, &mut b, 5, |_, b| b.stash.is_none()), "in a match: {in_match}: {:?}", b.names());
            assert_eq!(b.toast().as_deref(), Some("The host left the game."));
            b.is_out("host left");
            a.is_out("host leaving");
        }
    }
}
