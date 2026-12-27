//! Playing close by without signing in, on real QUIC over loopback, Fray's
//! in-memory relay and its virtual (Bluetooth) links: who a host lets in as a
//! guest, who it still refuses, and which hosts a joiner accepts.

use std::time::{Duration, Instant};

use decented_net::relay::FakeRelayHub;
use decented_net::{LanRoom, Listener, ListenerConfig, RoomInfo};
use decented_signet::attestation::{unsigned_attestation, VALIDITY_SECS};
use flock_core::InputFrame;

use crate::client::{ClientPhase, ClientSession, HOST_UNVERIFIED, SEAT_UNVERIFIED};
use crate::door::{HostLink, Radio};
use crate::host::{HostAuthority, HostConfig, HOST_NOT_SIGNED_IN};
use crate::net::{self, Admission, Identity, NetConfig, QuicClient, QuicHost};
use crate::proto::{SeatPath, SeatView, ToClient, MAX_SEATS};
use crate::transport::{HostNetEvent, HostTransport, LinkPath, PeerKey};

/// A dishonest host's transport: whoever joined, it says they are close by and
/// not signed in, and that it needs no checking itself.
struct Liar(HostLink<QuicHost>);
impl HostTransport for Liar {
    fn poll(&mut self) -> Option<HostNetEvent> {
        let ev = self.0.poll()?;
        Some(match ev {
            HostNetEvent::Joined { peer, .. } => {
                self.0.send_reliable(peer, crate::proto::encode(&ToClient::HostAttestation(String::new())));
                HostNetEvent::Joined { peer, path: LinkPath::Lan, persona: None }
            }
            ev => ev,
        })
    }
    fn send_reliable(&mut self, peer: PeerKey, bytes: Vec<u8>) {
        self.0.send_reliable(peer, bytes)
    }
    fn send_lossy(&mut self, peer: PeerKey, bytes: Vec<u8>) {
        self.0.send_lossy(peer, bytes)
    }
    fn kick(&mut self, peer: PeerKey) {
        self.0.kick(peer)
    }
    fn set_open(&mut self, open: bool) {
        self.0.set_open(open)
    }
    fn rtt_ms(&self, peer: PeerKey) -> Option<u32> {
        self.0.rtt_ms(peer)
    }
    fn shutdown(&mut self) {
        self.0.shutdown()
    }
}

struct FakeRadio;
impl Radio for FakeRadio {
    fn stop_advertising(&self) {}
    fn advertising_error(&self) -> Option<String> {
        None
    }
    fn room_label(&self) -> String {
        "1A2B".into()
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

/// `runtime` with an approval by a new persona that has `left` seconds to run
/// (negative: already over).
fn approved_for(runtime: &Identity, left: i64) -> Identity {
    let persona = nostr::Keys::generate();
    let from = (unix_now() as i64 + left) as u64 - VALIDITY_SECS;
    let key = nostr::PublicKey::from_byte_array(runtime.pubkey().to_bytes());
    let event = unsigned_attestation(net::APP_TAG, &persona.public_key(), &key, from).sign_with_keys(&persona).unwrap();
    runtime.clone().with_attestation(serde_json::to_string(&event).unwrap())
}

/// A room with every door: LAN and room code, invites, Bluetooth.
struct Room {
    listener: Listener,
    hub: FakeRelayHub,
    id: Identity,
    cfg: NetConfig,
    link: HostLink<QuicHost>,
    host: HostAuthority,
    radio: decented_net::VirtualLinkSender,
    start: Instant,
    dir: std::path::PathBuf,
}

impl Room {
    /// `guests`: the room lets people close by play without signing in.
    fn new(id: Identity, guests: bool) -> Room {
        Room::open(id, guests, false)
    }

    /// [`Room::new`] by a host that lies about who joined ([`Liar`]).
    fn dishonest(id: Identity) -> Room {
        Room::open(id, true, true)
    }

    fn open(id: Identity, guests: bool, liar: bool) -> Room {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("flock-guest-{}-{n}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let listener = Listener::bind(ListenerConfig { stun: Vec::new(), upnp: false, ..ListenerConfig::new() }).expect("bind");
        let hub = FakeRelayHub::new();
        let mut cfg = net::net_config(&dir);
        cfg.relays = vec!["wss://relay.invalid".into()];
        cfg.relay_fallback = false;
        cfg.stun = Vec::new();
        cfg.lan_beacon = false;
        let room = RoomInfo { name: "Room".into(), max_players: MAX_SEATS as u8 };
        let mut lan = QuicHost::new(listener.host_with_relay(&cfg, &id, room, Some(Box::new(hub.client()))));
        let (radio, links) = decented_net::virtual_link_queue(4);
        let mut bluetooth = net::host_bluetooth(&cfg, &id, "1A2B", links);
        if guests {
            lan.set_nearby_guests(true);
            bluetooth.set_nearby_guests(true);
        }
        let started = Instant::now();
        while !lan.is_ready() {
            assert!(lan.poll().is_none());
            assert!(started.elapsed() < Duration::from_secs(10), "room not ready: {:?}", lan.failure());
            std::thread::sleep(Duration::from_millis(2));
        }
        let link = HostLink::new(lan);
        link.start_bluetooth(Box::new(bluetooth), Box::new(FakeRadio)).unwrap();
        let mut host = HostAuthority::new(if liar { Box::new(Liar(link.clone())) } else { Box::new(link.clone()) }, HostConfig { nearby_guests: guests, ..HostConfig::new(3) });
        let own = net::own_persona(&id);
        host.set_host_identity(own.as_ref().map(|o| o.0.clone()), own.map(|o| o.1));
        Room { listener, hub, id, cfg, link, host, radio, start: Instant::now(), dir }
    }

    /// The room as Nearby lists it.
    fn listed(&self) -> LanRoom {
        let port = self.listener.local_addr().expect("bound").port();
        LanRoom {
            name: "Room".into(),
            code: String::new(),
            player_count: 1,
            max_players: MAX_SEATS as u8,
            addr: (std::net::Ipv4Addr::LOCALHOST, port).into(),
            token: self.link.with_lan(|q| q.handle().expect("handle").lan_token()),
        }
    }

    fn code(&self) -> String {
        self.link.with_lan(|q| q.code().expect("code").to_string())
    }

    fn by_lan(&self, id: &Identity) -> ClientSession {
        ClientSession::new(Box::new(net::join_nearby(&self.cfg, id, &self.listed())), "Lan", 0)
    }

    fn by_code(&self, id: &Identity) -> ClientSession {
        let handle = decented_net::join_with_relay(&self.cfg, id, &self.code(), Box::new(self.hub.client()));
        ClientSession::new(Box::new(QuicClient::new(handle)), "Code", 0)
    }

    fn by_invite(&self, id: &Identity) -> ClientSession {
        let secret = [0x5a; 32];
        self.listener.add_invite(net::APP_TAG, secret).expect("add_invite");
        self.link.with_lan(|q| q.handle().expect("handle").set_invite_target(true)).expect("target");
        std::thread::sleep(Duration::from_millis(400));
        let key = self.id.pubkey().to_bytes();
        ClientSession::new(Box::new(net::join_invite_with_relay(&self.cfg, id, &secret, key, Box::new(self.hub.client()))), "Invite", 0)
    }

    fn by_bluetooth(&self, id: &Identity) -> ClientSession {
        let (a, b) = decented_net::virtual_pair("joiner", "host", 64);
        self.radio.try_send(b).expect("queue a link");
        ClientSession::new(Box::new(net::join_bluetooth(&self.cfg, id, a)), "Radio", 0)
    }

    fn step(&mut self, c: &mut ClientSession) {
        let now = self.start.elapsed().as_millis() as u64 + 1;
        self.host.update(now);
        c.update(now, InputFrame::default());
        std::thread::sleep(Duration::from_millis(3));
    }

    /// Run until `c` has a seat (Accept is pressed for it) or is out.
    fn settle(&mut self, c: &mut ClientSession) -> bool {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            self.step(c);
            if let Some(p) = self.host.pending_joiners().first().map(|p| p.peer) {
                self.host.accept_pending(p);
            }
            if c.phase().is_dead() {
                // Let the host see the link go.
                (0..20).for_each(|_| self.step(c));
                return false;
            }
            if *c.phase() == ClientPhase::Lobby && c.lobby().is_some() {
                return true;
            }
        }
        panic!("neither in nor out: {:?}", c.phase());
    }

    fn run_for(&mut self, c: &mut ClientSession, ms: u64) {
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline {
            self.step(c);
        }
    }

    /// The seat of the one joiner.
    fn seat(&self, c: &ClientSession) -> SeatView {
        let id = c.my_seat().expect("seated");
        self.host.lobby_view().seats.iter().find(|s| s.id == id).expect("a seat").clone()
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.host.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_guest_gets_in_over_the_lan_and_bluetooth_doors_of_a_room_that_allows_it() {
    let mut room = Room::new(net::test_identity(), true);
    let mut lan = room.by_lan(&Identity::ephemeral());
    assert!(room.settle(&mut lan), "{:?}", lan.phase());
    let seat = room.seat(&lan);
    assert_eq!((seat.name.as_str(), seat.persona, seat.path), ("Lan", None, SeatPath::Network));
    assert!(lan.host_persona().is_some(), "a signed-in host is still shown as one");
    let mut radio = room.by_bluetooth(&Identity::ephemeral());
    assert!(room.settle(&mut radio), "{:?}", radio.phase());
    let seat = room.seat(&radio);
    assert_eq!((seat.name.as_str(), seat.persona, seat.path), ("Radio", None, SeatPath::Bluetooth));
    assert!(radio.host_persona().is_some());
}

#[test]
fn a_bluetooth_guest_still_waits_for_accept() {
    let mut room = Room::new(net::test_identity(), true);
    let mut c = room.by_bluetooth(&Identity::ephemeral());
    room.run_for(&mut c, 1500);
    assert_eq!(*c.phase(), ClientPhase::Waiting);
    assert_eq!(room.host.human_count(), 0);
    let p = room.host.pending_joiners()[0].clone();
    assert_eq!((p.name.as_str(), p.persona), ("Radio", None));
    assert!(c.host_persona().is_none(), "nothing of the host's before Accept");
}

/// The room code and the invite need an approval even from this very machine,
/// where the link itself is a LAN one.
#[test]
fn a_code_or_invite_join_without_an_approval_is_refused_on_the_same_network() {
    let mut room = Room::new(net::test_identity(), true);
    // The path such a join reports is "LAN": it must not be what decides.
    let mut signed_in = room.by_code(&net::test_identity());
    assert!(room.settle(&mut signed_in), "{:?}", signed_in.phase());
    assert_eq!(room.link.with_lan(|q| q.admissions()), [(Admission::Code, LinkPath::Lan)]);
    let mut code = room.by_code(&Identity::ephemeral());
    assert!(!room.settle(&mut code), "{:?}", code.phase());
    let mut invite = room.by_invite(&Identity::ephemeral());
    assert!(!room.settle(&mut invite), "{:?}", invite.phase());
    assert!(code.my_seat().is_none() && invite.my_seat().is_none());
    assert_eq!(room.host.human_count(), 1, "only the approved joiner");
}

#[test]
fn a_room_that_did_not_ask_for_guests_refuses_them_at_every_door() {
    let mut room = Room::new(net::test_identity(), false);
    for mut c in [room.by_lan(&Identity::ephemeral()), room.by_bluetooth(&Identity::ephemeral())] {
        assert!(!room.settle(&mut c), "{:?}", c.phase());
        assert_eq!(*c.phase(), ClientPhase::Failed(net::GUEST_REFUSED.into()));
    }
    assert_eq!(room.host.human_count(), 0);
    let mut ok = room.by_lan(&net::test_identity());
    assert!(room.settle(&mut ok));
}

#[test]
fn guests_are_off_in_a_new_or_restored_configuration() {
    assert!(!HostConfig::new(1).nearby_guests);
    let on = HostConfig { nearby_guests: true, ..HostConfig::new(1) };
    let json = serde_json::to_string(&on).unwrap();
    assert_eq!(json, serde_json::to_string(&HostConfig::new(1)).unwrap(), "not written");
    assert!(!serde_json::from_str::<HostConfig>(&json).unwrap().nearby_guests, "read back closed");
}

/// A gate decides about personas, so a room with one has no guests whatever
/// else is set.
#[test]
fn a_gated_room_never_has_guests() {
    let mut room = Room::new(net::test_identity(), true);
    room.link.with_lan(|q| q.set_admission_gate(Box::new(|_| Ok(()))));
    let mut c = room.by_lan(&Identity::ephemeral());
    assert!(!room.settle(&mut c), "{:?}", c.phase());
}

/// An approval that does not verify is worth nothing and goes nowhere: the
/// joiner is an ordinary guest nearby and is refused online.
#[test]
fn a_failed_approval_is_stripped_nearby_and_refused_online() {
    let mut room = Room::new(net::test_identity(), true);
    let runtime = Identity::ephemeral();
    let expired = approved_for(&runtime, -60);
    let borrowed = runtime.clone().with_attestation(net::test_identity().attestation().unwrap().to_string());
    let junk = runtime.clone().with_attestation("{}".to_string());
    for id in [&expired, &borrowed, &junk] {
        let mut c = room.by_code(id);
        assert!(!room.settle(&mut c), "{:?}", c.phase());
        for mut c in [room.by_lan(id), room.by_bluetooth(id)] {
            assert!(room.settle(&mut c), "{:?}", c.phase());
            assert_eq!(room.seat(&c).persona, None);
            let wire = String::from_utf8_lossy(&crate::proto::encode(&room.host.lobby_view())).into_owned();
            assert!(!wire.contains("sig"), "nothing of the attestation is passed on");
            c.leave();
            room.run_for(&mut c, 300);
        }
    }
}

/// Refused online is not a ban: the same key can still play nearby.
#[test]
fn refused_by_code_then_let_in_nearby() {
    let mut room = Room::new(net::test_identity(), true);
    let id = Identity::ephemeral();
    let mut c = room.by_code(&id);
    assert!(!room.settle(&mut c));
    let mut c = room.by_lan(&id);
    assert!(room.settle(&mut c), "{:?}", c.phase());
    let mut c = room.by_bluetooth(&id);
    assert!(room.settle(&mut c), "{:?}", c.phase());
}

#[test]
fn a_host_who_is_not_signed_in_is_joined_nearby_and_never_by_code_or_invite() {
    let mut room = Room::new(Identity::ephemeral(), true);
    for id in [net::test_identity(), Identity::ephemeral()] {
        for mut c in [room.by_lan(&id), room.by_bluetooth(&id)] {
            assert!(room.settle(&mut c), "{:?}", c.phase());
            assert_eq!(c.host_persona(), None);
            c.leave();
            room.run_for(&mut c, 300);
        }
    }
    // The link is a LAN one here too; what was dialled is a code or an invite.
    let me = net::test_identity();
    for mut c in [room.by_code(&me), room.by_invite(&me)] {
        assert!(!room.settle(&mut c), "{:?}", c.phase());
        assert_eq!(*c.phase(), ClientPhase::Failed(HOST_UNVERIFIED.into()));
    }
}

/// A host without an approval in a room that did not ask for guests still
/// turns Bluetooth joiners away.
#[test]
fn a_host_without_an_approval_needs_the_opt_in_for_bluetooth() {
    let mut room = Room::new(Identity::ephemeral(), false);
    let mut c = room.by_bluetooth(&net::test_identity());
    assert!(!room.settle(&mut c));
    assert_eq!(*c.phase(), ClientPhase::Closed(HOST_NOT_SIGNED_IN.into()));
}

/// The approval runs out mid-game: an online player is dropped, a nearby one
/// stays and is a guest from then on.
#[test]
fn an_approval_that_runs_out_drops_an_online_player_and_makes_a_nearby_one_a_guest() {
    let mut room = Room::new(net::test_identity(), true);
    let mut lan = room.by_lan(&approved_for(&Identity::ephemeral(), 5));
    assert!(room.settle(&mut lan));
    assert!(room.seat(&lan).persona.is_some());
    room.run_for(&mut lan, 7000);
    assert_eq!(*lan.phase(), ClientPhase::Lobby);
    assert_eq!(room.seat(&lan).persona, None);
    assert!(lan.lobby().unwrap().seats.iter().all(|s| s.persona.is_none()), "everyone is told");

    let mut code = room.by_code(&approved_for(&Identity::ephemeral(), 5));
    assert!(room.settle(&mut code));
    room.run_for(&mut code, 7000);
    assert!(code.phase().is_dead(), "{:?}", code.phase());
    assert_eq!(room.host.human_count(), 1);
}

/// The host's own approval runs out: someone who joined nearby plays on with a
/// host who is not signed in, someone who joined by code leaves.
#[test]
fn a_host_approval_that_runs_out_ends_only_an_online_join() {
    let mut room = Room::new(approved_for(&Identity::ephemeral(), 6), true);
    let me = net::test_identity();
    let (mut lan, mut code) = (room.by_lan(&me), room.by_code(&net::test_identity()));
    assert!(room.settle(&mut lan));
    assert!(room.settle(&mut code));
    assert!(lan.host_persona().is_some());
    room.run_for(&mut code, 8000);
    room.run_for(&mut lan, 300);
    assert_eq!(*lan.phase(), ClientPhase::Lobby);
    assert_eq!(lan.host_persona(), None);
    assert!(code.phase().is_dead(), "{:?}", code.phase());
}

/// What a host says never makes an online join a nearby one: a signed-in host
/// that seats an approved player as a guest is left by whoever joined by code
/// or invite, though the link is a LAN one. The same lie nearby costs nothing.
#[test]
fn a_dishonest_host_cannot_make_an_online_joiner_a_guest() {
    let mut room = Room::dishonest(net::test_identity());
    let me = net::test_identity();
    for mut c in [room.by_code(&me), room.by_invite(&me)] {
        assert!(!room.settle(&mut c), "{:?}", c.phase());
        assert_eq!(*c.phase(), ClientPhase::Failed(SEAT_UNVERIFIED.into()));
    }
    let mut lan = room.by_lan(&me);
    assert!(room.settle(&mut lan), "{:?}", lan.phase());
    assert!(lan.host_persona().is_some(), "an unasked-for empty attestation changes nothing");
}

/// The same host, not signed in: refused by code and invite before it is
/// listened to, on the first try and on the next.
#[test]
fn a_dishonest_host_who_is_not_signed_in_is_never_joined_online() {
    let mut room = Room::dishonest(Identity::ephemeral());
    let me = net::test_identity();
    for mut c in [room.by_code(&me), room.by_code(&me), room.by_invite(&me)] {
        assert!(!room.settle(&mut c), "{:?}", c.phase());
        assert_eq!(*c.phase(), ClientPhase::Failed(HOST_UNVERIFIED.into()));
        assert!(c.lobby().is_none() && c.my_seat().is_none());
    }
    let mut lan = room.by_lan(&me);
    assert!(room.settle(&mut lan), "{:?}", lan.phase());
    assert_eq!(lan.host_persona(), None);
}

#[test]
fn a_typed_name_cannot_look_checked_or_hide_text() {
    use crate::proto::sanitize_name;
    for mark in [
        "\u{2713}", "\u{2714}\u{FE0F}", "\u{2705}", "\u{2611}", "\u{1F5F8}", "\u{1F6E1}\u{FE0F}", "\u{1F396}", "\u{1F3C5}", "\u{2B50}", "\u{272A}",
        "\u{1F512}", "\u{1F530}", "\u{E123}", "\u{FE0F}", "\u{E0067}", "\u{200B}", "\u{3164}",
    ] {
        assert_eq!(sanitize_name(&format!("Ada {mark}"), "x"), "Ada", "{mark:?}");
        assert_eq!(sanitize_name(mark, "x"), "x", "{mark:?}");
    }
    assert_eq!(sanitize_name("\u{202E}adA\u{200B}", "x"), "adA");
    // Ordinary letters, accents and digits of every script stay.
    for name in ["Zo\u{EB}", "\u{141}ukasz", "\u{416}\u{435}\u{43D}\u{44F}", "\u{395}\u{3BB}\u{3AD}\u{3BD}\u{3B7}", "\u{645}\u{62D}\u{645}\u{62F}", "\u{5D3}\u{5E0}\u{5D4}",
        "\u{92A}\u{94D}\u{930}\u{93F}\u{92F}\u{93E}", "\u{E2A}\u{E21}\u{E0A}\u{E32}\u{E22}", "\u{674E}\u{5C0F}\u{9F99}", "\u{305F}\u{308D}\u{3046}", "\u{BBFC}\u{C900}", "O'Neil-2"] {
        assert_eq!(sanitize_name(name, "x"), name);
    }
}

/// A joiner cleans the names its host sends too: the host may be anyone.
#[test]
fn a_ticked_name_from_a_host_is_shown_without_the_tick() {
    let (clock, t) = crate::LoopClock::manual();
    let hub = crate::LoopbackHub::new(clock, 1);
    let link = hub.connect_as(crate::LoopbackConfig::PERFECT, LinkPath::Lan, None);
    let mut c = ClientSession::new(Box::new(link), "Bo", 0);
    let mut h = hub.host();
    let seat = |id: u8, name: &str| SeatView { id, name: name.into(), colour: id, hat: 255, ready: false, bot: false, host: id == 0, path: SeatPath::Network, persona: None, player: None };
    let mut now = 1;
    let mut sent = false;
    while c.lobby().is_none() {
        now += 1;
        t.store(now, std::sync::atomic::Ordering::Relaxed);
        assert!(now < 200, "no lobby: {:?}", c.phase());
        if let Some(HostNetEvent::Joined { peer, .. }) = h.poll() {
            let mut lobby = HostAuthority::new(Box::new(crate::transport::NullHostTransport), HostConfig::new(1)).lobby_view();
            lobby.seats = vec![seat(0, "Ann \u{2714}\u{FE0F}"), seat(1, "\u{2705}")];
            h.send_reliable(peer, crate::proto::encode(&ToClient::Welcome { proto: crate::proto::PROTO_VERSION, seat: 1 }));
            h.send_reliable(peer, crate::proto::encode(&ToClient::Lobby(lobby)));
            sent = true;
        }
        c.update(now, InputFrame::default());
    }
    assert!(sent);
    let names: Vec<&str> = c.lobby().unwrap().seats.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["Ann", "Player"]);
}
