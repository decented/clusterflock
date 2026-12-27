//! Playing close by without signing in, on real QUIC over loopback, Fray's
//! in-memory relay and its virtual (Bluetooth) links: who a host lets in as a
//! guest, who it still refuses, and which hosts a joiner accepts.

use std::time::{Duration, Instant};

use decented_net::relay::FakeRelayHub;
use decented_net::{LanRoom, Listener, ListenerConfig};
use decented_signet::attestation::{unsigned_attestation, VALIDITY_SECS};
use flock_core::InputFrame;

use crate::client::{ClientPhase, ClientSession, HOST_UNVERIFIED, SEAT_UNVERIFIED};
use crate::door::{HostLink, Radio};
use crate::host::{HostAuthority, HostConfig, HELLO_MS, HOST_NOT_SIGNED_IN, MAX_LINKS, PENDING_MS};
use crate::net::{self, Admission, Identity, NetConfig, QuicClient, QuicHost};
use crate::proto::{SeatPath, SeatView, ToClient, ToHost, MAX_SEATS};
use crate::transport::{ClientNetEvent, ClientTransport, HostNetEvent, HostTransport, LinkPath, PeerKey, LOCAL_PEER_BASE};

/// What a dishonest host tells a joiner about their own seat.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Lie {
    /// They are close by and not signed in, and it needs no checking itself.
    Guest,
    /// They are signed in as somebody else.
    SomebodyElse,
    /// They are not in the room.
    Unlisted,
}

/// A dishonest host's transport.
struct Liar(HostLink<QuicHost>, Lie);
impl HostTransport for Liar {
    fn poll(&mut self) -> Option<HostNetEvent> {
        let ev = self.0.poll()?;
        Some(match ev {
            HostNetEvent::Joined { peer, .. } if self.1 == Lie::Guest => {
                self.0.send_reliable(peer, crate::proto::encode(&ToClient::HostAttestation(String::new())));
                HostNetEvent::Joined { peer, path: LinkPath::Lan, persona: None }
            }
            ev => ev,
        })
    }
    fn send_reliable(&mut self, peer: PeerKey, bytes: Vec<u8>) {
        let bytes = match crate::proto::decode::<ToClient>(&bytes) {
            Some(ToClient::Lobby(mut v)) => {
                match self.1 {
                    Lie::Guest => {}
                    Lie::SomebodyElse => v.seats.iter_mut().filter(|s| !s.host).for_each(|s| s.persona = Some("npub1somebodyelse".into())),
                    Lie::Unlisted => v.seats.retain(|s| s.host),
                }
                crate::proto::encode(&ToClient::Lobby(v))
            }
            _ => bytes,
        };
        self.0.send_reliable(peer, bytes)
    }
    fn send_lossy(&mut self, peer: PeerKey, bytes: Vec<u8>) {
        self.0.send_lossy(peer, bytes)
    }
    fn kick(&mut self, peer: PeerKey) {
        self.0.kick(peer)
    }
    fn disconnect(&mut self, peer: PeerKey) {
        self.0.disconnect(peer)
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
        Room::open(id, guests, None)
    }

    /// [`Room::new`] by a host that lies about who joined ([`Liar`]).
    fn dishonest(id: Identity, lie: Lie) -> Room {
        Room::open(id, true, Some(lie))
    }

    fn open(id: Identity, guests: bool, lie: Option<Lie>) -> Room {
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
        let room = net::room_info("Room".into());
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
        let mut host = HostAuthority::new(if let Some(lie) = lie { Box::new(Liar(link.clone(), lie)) } else { Box::new(link.clone()) }, HostConfig { nearby_guests: guests, ..HostConfig::new(3) });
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
        ClientSession::new(Box::new(QuicClient::new(handle, id)), "Code", 0)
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
    for c in [&code, &invite] {
        assert_eq!(*c.phase(), ClientPhase::Failed(net::GUEST_REFUSED.into()), "they never signed in");
    }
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
        assert_eq!(*c.phase(), ClientPhase::Failed(net::APPROVAL_REFUSED.into()), "they did sign in");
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
    let mut room = Room::dishonest(net::test_identity(), Lie::Guest);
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
    let mut room = Room::dishonest(Identity::ephemeral(), Lie::Guest);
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

// ─── the joiner's own seat ──────────────────────────────────────────────────

/// A signed-in host that seats an online joiner as somebody else, or leaves
/// them off the list, is left too. Nearby it does not matter.
#[test]
fn a_host_that_swaps_or_hides_an_online_joiners_seat_is_left() {
    for lie in [Lie::SomebodyElse, Lie::Unlisted] {
        let mut room = Room::dishonest(net::test_identity(), lie);
        let me = net::test_identity();
        for mut c in [room.by_code(&me), room.by_invite(&me)] {
            assert!(!room.settle(&mut c), "{lie:?}: {:?}", c.phase());
            assert_eq!(*c.phase(), ClientPhase::Failed(SEAT_UNVERIFIED.into()), "{lie:?}");
        }
        let mut lan = room.by_lan(&me);
        assert!(room.settle(&mut lan), "{lie:?}: {:?}", lan.phase());
        room.run_for(&mut lan, 300);
        assert_eq!(*lan.phase(), ClientPhase::Lobby, "{lie:?}");
    }
}

/// An in-process link that asks for its own seat as an online join does.
struct Online(crate::transport::LoopbackClient);
const ME: &str = "npub1me";
impl ClientTransport for Online {
    fn poll(&mut self) -> Option<ClientNetEvent> {
        self.0.poll()
    }
    fn send_reliable(&mut self, bytes: Vec<u8>) {
        self.0.send_reliable(bytes)
    }
    fn send_lossy(&mut self, bytes: Vec<u8>) {
        self.0.send_lossy(bytes)
    }
    fn rtt_ms(&self) -> Option<u32> {
        self.0.rtt_ms()
    }
    fn close(&mut self) {
        self.0.close()
    }
    fn accepts_own_seat(&self, persona: Option<&str>) -> bool {
        persona == Some(ME)
    }
}

/// What the host says, in the order it says it.
#[test]
fn an_online_joiner_checks_its_seat_once_seated_and_at_the_start() {
    let seat = |id: u8, persona: Option<&str>| SeatView {
        id, name: "x".into(), colour: id, hat: 255, ready: false, bot: false, host: id == 0, path: SeatPath::Network, persona: persona.map(str::to_string), player: None,
    };
    let list = |mine: Option<SeatView>| {
        let mut l = HostAuthority::new(Box::new(crate::transport::NullHostTransport), HostConfig::new(1)).lobby_view();
        l.seats = std::iter::once(seat(0, Some("npub1host"))).chain(mine).collect();
        ToClient::Lobby(l)
    };
    let welcome = || ToClient::Welcome { proto: crate::proto::PROTO_VERSION, seat: 1 };
    let me = || list(Some(seat(1, Some(ME))));
    let start = || {
        let players = (0..2).map(|i| flock_core::PlayerSpec::new(flock_core::PlayerId(i), "x", i, None)).collect();
        let config = flock_core::MatchConfig { seed: 1, mode: flock_core::Mode::Multi, players, tuning: Default::default(), round: 0 };
        ToClient::Start { config, start_host_ms: 0, you: flock_core::PlayerId(1), run: 1 }
    };
    let left = || ClientPhase::Failed(SEAT_UNVERIFIED.into());
    let cases: Vec<(&str, Vec<ToClient>, ClientPhase)> = vec![
        ("in order", vec![welcome(), me(), me(), start()], ClientPhase::Running),
        ("a list from before the seat", vec![list(None), welcome(), me(), start()], ClientPhase::Running),
        ("seated, no list yet", vec![welcome()], ClientPhase::Lobby),
        ("seated after a list without us", vec![list(None), welcome()], ClientPhase::Lobby),
        ("a guest", vec![welcome(), list(Some(seat(1, None)))], left()),
        ("somebody else", vec![welcome(), list(Some(seat(1, Some("npub1other"))))], left()),
        ("somebody else, from before the seat", vec![list(Some(seat(1, Some("npub1other")))), welcome()], left()),
        ("not listed", vec![welcome(), list(None)], left()),
        ("not listed any more", vec![welcome(), me(), list(None)], left()),
        ("started without ever being listed", vec![welcome(), start()], left()),
        ("started after a list without us", vec![list(None), welcome(), start()], left()),
    ];
    for (case, said, want) in cases {
        let (clock, t) = crate::LoopClock::manual();
        let hub = crate::LoopbackHub::new(clock, 1);
        let mut c = ClientSession::new(Box::new(Online(hub.connect_as(crate::LoopbackConfig::PERFECT, LinkPath::Direct, None))), "Bo", 0);
        let mut h = hub.host();
        let mut said = Some(said);
        for now in 1..100 {
            t.store(now, std::sync::atomic::Ordering::Relaxed);
            while let Some(ev) = h.poll() {
                if let HostNetEvent::Joined { peer, .. } = ev {
                    for m in said.take().expect("one joiner") {
                        h.send_reliable(peer, crate::proto::encode(&m));
                    }
                }
            }
            c.update(now, InputFrame::default());
        }
        assert!(said.is_none());
        assert_eq!(*c.phase(), want, "{case}");
        if want == left() {
            assert!(c.view().is_none(), "{case}: no match is played");
        }
    }
}

/// The real host never trips the check, whatever happens around the joiner:
/// others join, change, leave and are removed, rounds start and end.
#[test]
fn an_honest_host_never_trips_the_seat_check() {
    let (clock, t) = crate::LoopClock::manual();
    let hub = crate::LoopbackHub::new(clock, 1);
    let (mut host, mut own) = crate::host_with_local_player(Some(Box::new(hub.host())), HostConfig { nearby_guests: true, ..HostConfig::new(3) }, "Ann", 0);
    host.set_host_identity(Some("{host}".into()), Some("npub1host".into()));
    let far = crate::LoopbackConfig { latency_ms: 60, jitter_ms: 40, lossy_loss: 0.1 };
    let mut c = ClientSession::new(Box::new(Online(hub.connect_as(far, LinkPath::Direct, Some(ME.into())))), "Me", 1);
    let mut others: Vec<ClientSession> = Vec::new();
    for k in 1..2500u64 {
        t.store(k * 16, std::sync::atomic::Ordering::Relaxed);
        match k {
            40 | 80 | 120 => {
                let path = if k == 80 { LinkPath::Bluetooth } else { LinkPath::Lan };
                others.push(ClientSession::new(Box::new(hub.connect_as(far, path, None)), "Other", 2));
            }
            200 => others[0].leave(),
            260 => assert!(host.kick(host.lobby_view().seats.iter().find(|s| s.name == "Other").expect("still in").id)),
            300 => assert!(host.add_bot()),
            340 => host.set_host_identity(None, None),
            400 | 1400 => assert!(host.start()),
            1000 => {
                let w = host.world_mut().expect("a match");
                (0..3).for_each(|i| w.force_eliminate(flock_core::PlayerId(i)));
            }
            1300 => assert!(host.to_lobby()),
            _ => {}
        }
        if let Some(p) = host.pending_joiners().first().map(|p| p.peer) {
            host.accept_pending(p);
        }
        host.update(k * 16);
        for s in std::iter::once(&mut own).chain(&mut others) {
            s.update(k * 16, InputFrame::default());
        }
        c.update(k * 16, InputFrame::default());
        assert!(!c.phase().is_dead(), "at {k}: {:?}", c.phase());
        if (500..990).contains(&k) || k > 1500 && k < 1600 {
            assert_eq!(*c.phase(), ClientPhase::Running, "at {k}");
        }
    }
}

/// Whose approval it is does not depend on this phone's clock: the host goes by
/// its own.
#[test]
fn the_joiners_own_persona_is_known_whatever_its_clock_says() {
    let room = Room::new(net::test_identity(), true);
    let runtime = Identity::ephemeral();
    for id in [approved_for(&runtime, -86_400), approved_for(&runtime, 2 * VALIDITY_SECS as i64), net::test_identity()] {
        let event: nostr::Event = serde_json::from_str(id.attestation().unwrap()).unwrap();
        let mine = decented_net::npub_of(&decented_net::PublicKey::from_byte_array(event.pubkey.to_bytes()));
        let link = net::join_addr(&room.cfg, &id, "127.0.0.1:9".parse().unwrap(), &"0".repeat(64));
        assert!(link.accepts_own_seat(Some(&mine)));
        assert!(!link.accepts_own_seat(Some("npub1other")) && !link.accepts_own_seat(None));
    }
    // With no approval of its own there is no seat it could be.
    let link = net::join_addr(&room.cfg, &runtime, "127.0.0.1:9".parse().unwrap(), &"0".repeat(64));
    assert!(!link.accepts_own_seat(None) && !link.accepts_own_seat(Some("npub1other")));
}

// ─── links that say nothing ─────────────────────────────────────────────────

impl Room {
    /// The host alone, for `ms`; its clock runs `ahead` of the real one.
    fn host_for(&mut self, ms: u64, ahead: u64) {
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline {
            self.host.update(self.start.elapsed().as_millis() as u64 + 1 + ahead);
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    /// A link that will never say Hello.
    fn silent(&self, id: &Identity, bluetooth: bool) -> decented_net::ClientHandle {
        if bluetooth {
            let (a, b) = decented_net::virtual_pair("joiner", "host", 64);
            self.radio.try_send(b).expect("queue a link");
            decented_net::join_virtual(&self.cfg, id, a)
        } else {
            decented_net::join_lan(&self.cfg, id, &self.listed())
        }
    }
}

/// The last thing that happened to a link: `Some(true)` in, `Some(false)` out.
fn standing(h: &decented_net::ClientHandle) -> Option<bool> {
    let mut last = None;
    while let Some(ev) = h.poll() {
        match ev {
            decented_net::ClientEvent::Connected { .. } => last = Some(true),
            decented_net::ClientEvent::Failed { .. } | decented_net::ClientEvent::Disconnected { .. } => last = Some(false),
            _ => {}
        }
    }
    last
}

#[test]
fn links_that_never_say_hello_are_dropped_and_may_come_back() {
    for bluetooth in [false, true] {
        let mut room = Room::new(net::test_identity(), true);
        let id = Identity::ephemeral();
        let quiet: Vec<_> = (0..4).map(|_| room.silent(&id, bluetooth)).collect();
        room.host_for(1500, 0);
        assert!(quiet.iter().all(|h| standing(h) == Some(true)), "bluetooth: {bluetooth}");
        room.host_for(1000, HELLO_MS);
        assert!(quiet.iter().all(|h| standing(h) == Some(false)), "bluetooth: {bluetooth}");
        // Not a ban: the same phone plays when it does say Hello.
        let mut c = if bluetooth { room.by_bluetooth(&id) } else { room.by_lan(&id) };
        assert!(room.settle(&mut c), "{:?}", c.phase());
    }
}

/// Someone nearby holds more links than the room has seats, on both doors, and
/// opens new ones all the time: players still get in, one after the other.
#[test]
fn silent_links_opened_over_and_over_do_not_keep_players_out() {
    let mut room = Room::new(net::test_identity(), true);
    let mut quiet = std::collections::VecDeque::new();
    let mut opened = 0usize;
    for round in 0..4 {
        // Every link the doors would hold, and some.
        for k in 0..12 {
            quiet.push_back(room.silent(&Identity::ephemeral(), k % 2 == 0));
            opened += 1;
            room.host_for(30, 0);
        }
        let mut c = match round {
            0 => room.by_code(&net::test_identity()),
            1 => room.by_bluetooth(&net::test_identity()),
            2 => room.by_lan(&Identity::ephemeral()),
            _ => room.by_bluetooth(&Identity::ephemeral()),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while c.lobby().is_none() {
            assert!(!c.phase().is_dead() && Instant::now() < deadline, "round {round}: {:?}", c.phase());
            quiet.push_back(room.silent(&Identity::ephemeral(), opened % 2 == 0));
            opened += 1;
            for _ in 0..15 {
                room.step(&mut c);
                if let Some(p) = room.host.pending_joiners().first().map(|p| p.peer) {
                    room.host.accept_pending(p);
                }
            }
        }
        // They keep the seat; the client handle may go.
        assert_eq!(room.host.human_count(), round + 1);
        std::mem::forget(c);
    }
    assert!(opened > 2 * MAX_LINKS, "{opened}");
}

/// Records who was turned away by a disconnect (never a ban).
type Dropped = std::sync::Arc<std::sync::Mutex<Vec<PeerKey>>>;
struct Script(std::sync::mpsc::Receiver<HostNetEvent>, Dropped);
impl HostTransport for Script {
    fn poll(&mut self) -> Option<HostNetEvent> {
        self.0.try_recv().ok()
    }
    fn send_reliable(&mut self, _: PeerKey, _: Vec<u8>) {}
    fn send_lossy(&mut self, _: PeerKey, _: Vec<u8>) {}
    fn kick(&mut self, peer: PeerKey) {
        panic!("{peer} was banned");
    }
    fn disconnect(&mut self, peer: PeerKey) {
        self.1.lock().unwrap().push(peer);
    }
    fn set_open(&mut self, _: bool) {}
    fn rtt_ms(&self, _: PeerKey) -> Option<u32> {
        None
    }
    fn shutdown(&mut self) {}
}

/// Which silent peers go first, and who never does. An approval changes nothing:
/// anyone can sign one for themselves.
#[test]
fn a_filling_door_drops_its_oldest_silent_links_and_no_one_who_spoke() {
    let (tx, rx) = std::sync::mpsc::channel();
    let dropped = Dropped::default();
    let mut host = HostAuthority::new(Box::new(Script(rx, dropped.clone())), HostConfig { nearby_guests: true, ..HostConfig::new(1) });
    let took = || std::mem::take(&mut *dropped.lock().unwrap());
    let join = |peer: PeerKey, path: LinkPath, approved: bool| {
        tx.send(HostNetEvent::Joined { peer, path, persona: approved.then(|| format!("npub1{peer}")) }).unwrap();
    };
    let hello = |peer: PeerKey| {
        let m = ToHost::Hello { proto: crate::proto::PROTO_VERSION, name: "x".into(), colour: 0, hat: 255 };
        tx.send(HostNetEvent::Reliable { peer, bytes: crate::proto::encode(&m) }).unwrap();
    };
    // The host's own player, one seated over the LAN, two waiting over Bluetooth.
    join(LOCAL_PEER_BASE, LinkPath::Local, false);
    for (peer, path) in [(1, LinkPath::Lan), (101, LinkPath::Bluetooth), (102, LinkPath::Bluetooth)] {
        join(peer, path, false);
        hello(peer);
    }
    // An approved player who has not spoken yet, then guests, a while apart.
    join(2, LinkPath::Direct, true);
    host.update(1);
    let room_left = MAX_LINKS as u32 - 1 - 2 - 2;
    for k in 0..room_left {
        join(10 + k, LinkPath::Lan, false);
        host.update(2 + k as u64);
    }
    assert_eq!(took(), [0; 0], "places are left");
    join(50, LinkPath::Lan, false);
    host.update(100);
    assert_eq!(took(), [2], "the oldest makes room, approved or not");
    // Bluetooth is a door of its own.
    join(103, LinkPath::Bluetooth, false);
    host.update(101);
    assert_eq!(took(), [0; 0]);
    // Ten seconds on, everyone who said nothing goes; the two waiting stay.
    host.update(HELLO_MS + 1);
    assert_eq!(took(), [0; 0], "not before");
    host.update(HELLO_MS + 200);
    let mut gone = took();
    gone.sort_unstable();
    let mut want: Vec<PeerKey> = (10..10 + room_left).chain([50, 103]).collect();
    want.sort_unstable();
    assert_eq!(gone, want);
    assert_eq!((host.human_count(), host.pending_joiners().len()), (1, 2));
    host.update(PENDING_MS);
    assert_eq!(took(), [0; 0], "waiting for Accept has its own limit");
    host.update(PENDING_MS + 2);
    let mut gone = took();
    gone.sort_unstable();
    assert_eq!(gone, [101, 102]);
}

/// The links a door holds before it drops silent ones to keep two places free.
const HELD: usize = MAX_LINKS - 1 - 2;

impl Room {
    /// Peers linked through one door, whether or not they have said Hello.
    fn linked(&self, bluetooth: bool) -> usize {
        if bluetooth {
            self.link.bluetooth_peers()
        } else {
            self.link.with_lan(|q| q.admissions().len())
        }
    }

    fn by_door(&self, id: &Identity, bluetooth: bool) -> ClientSession {
        if bluetooth {
            self.by_bluetooth(id)
        } else {
            self.by_lan(id)
        }
    }

    /// `c` leaves, and the host has seen it go.
    fn empty_seat(&mut self, mut c: ClientSession) {
        c.leave();
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.host.human_count() > 0 {
            assert!(Instant::now() < deadline, "still seated");
            self.step(&mut c);
        }
    }
}

/// Every place a door keeps for links is held by one that says nothing, and is
/// again before each player comes. The silent links may all carry an approval
/// they signed themselves: guests and approved players get in all the same.
#[test]
fn a_door_held_by_silent_links_lets_every_player_in_whatever_approval_the_links_show() {
    for bluetooth in [false, true] {
        for silent in ["approved", "guests", "mixed"] {
            let mut room = Room::new(net::test_identity(), true);
            let mut quiet = Vec::new();
            for k in 0..10 {
                let deadline = Instant::now() + Duration::from_secs(60);
                while room.linked(bluetooth) < HELD {
                    let approved = silent == "approved" || (silent == "mixed" && quiet.len() % 2 == 0);
                    let id = if approved { net::test_identity() } else { Identity::ephemeral() };
                    let before = room.linked(bluetooth);
                    quiet.push(room.silent(&id, bluetooth));
                    let opened = Instant::now();
                    while room.linked(bluetooth) <= before && opened.elapsed() < Duration::from_secs(2) {
                        room.host_for(5, 0);
                    }
                    assert!(Instant::now() < deadline, "the door was never filled");
                }
                // Five guests and five approved players, in turn.
                let guest = k % 2 == 0;
                let mut c = room.by_door(&if guest { Identity::ephemeral() } else { net::test_identity() }, bluetooth);
                let case = format!("bluetooth {bluetooth}, silent {silent}, player {k}, guest {guest}");
                assert!(room.settle(&mut c), "{case}: {:?}", c.phase());
                assert_eq!(room.seat(&c).persona.is_none(), guest, "{case}");
                room.empty_seat(c);
            }
        }
    }
}

/// Five new silent links a second at one door, half of them "approved", for as
/// long as it takes: guests and approved players get in. This is the ordinary
/// case, on real links; the next test says what is guaranteed.
#[test]
fn a_steady_flood_of_silent_links_does_not_keep_players_out() {
    for bluetooth in [false, true] {
        let mut room = Room::new(net::test_identity(), true);
        let mut quiet = Vec::new();
        let started = Instant::now();
        let mut flood = |room: &Room| {
            while started.elapsed().as_millis() as usize / 200 > quiet.len() {
                let id = if quiet.len() % 2 == 0 { net::test_identity() } else { Identity::ephemeral() };
                quiet.push(room.silent(&id, bluetooth));
                if bluetooth {
                    // The radio hands links over a few at a time.
                    break;
                }
            }
        };
        while started.elapsed() < Duration::from_secs(4) {
            flood(&room);
            room.host_for(10, 0);
        }
        for k in 0..4 {
            let id = if k % 2 == 0 { Identity::ephemeral() } else { net::test_identity() };
            let mut c = room.by_door(&id, bluetooth);
            let deadline = Instant::now() + Duration::from_secs(20);
            while c.lobby().is_none() {
                assert!(!c.phase().is_dead() && Instant::now() < deadline, "bluetooth {bluetooth}, player {k}: {:?}", c.phase());
                flood(&room);
                room.step(&mut c);
                if let Some(p) = room.host.pending_joiners().first().map(|p| p.peer) {
                    room.host.accept_pending(p);
                }
            }
            room.empty_seat(c);
        }
    }
}

/// What is guaranteed under a steady flood, to the millisecond, and no more.
/// A door has 13 places for links. Whoever has said Hello keeps theirs; the
/// silent share the rest, and the oldest goes first. So a joiner is safe until
/// as many newer links have come as there are places for silent ones. At five
/// a second that is 2.6 s at an empty door, 1.8 s with four players seated
/// through it, and 0.6 s at a Bluetooth door with five seated and five waiting.
/// A joiner slower than that is dropped, without a ban, and may try again; a
/// faster flood makes the time shorter.
#[test]
fn under_a_steady_flood_a_joiner_has_this_long_to_say_hello() {
    const EVERY_MS: u64 = 200;
    for path in [LinkPath::Lan, LinkPath::Bluetooth] {
        let bluetooth = path == LinkPath::Bluetooth;
        // Who has already said Hello: up to five seated, then up to five waiting.
        for spoke in 0..=if bluetooth { 10 } else { 5u32 } {
            for in_time in [true, false] {
                let case = format!("{path:?}, {spoke} spoke, in time {in_time}");
                let (tx, rx) = std::sync::mpsc::channel();
                let dropped = Dropped::default();
                let mut host = HostAuthority::new(Box::new(Script(rx, dropped.clone())), HostConfig { nearby_guests: true, ..HostConfig::new(1) });
                let join = |peer: PeerKey, approved: bool| {
                    tx.send(HostNetEvent::Joined { peer, path, persona: approved.then(|| format!("npub1{peer}")) }).unwrap();
                };
                let hello = |peer: PeerKey| {
                    let m = ToHost::Hello { proto: crate::proto::PROTO_VERSION, name: "x".into(), colour: 0, hat: 255 };
                    tx.send(HostNetEvent::Reliable { peer, bytes: crate::proto::encode(&m) }).unwrap();
                };
                for peer in 1..=spoke {
                    join(peer, false);
                    hello(peer);
                    host.update(1);
                    if bluetooth && peer <= 5 {
                        assert!(host.accept_pending(peer), "{case}");
                    }
                }
                let mut next: PeerKey = 100;
                let mut flood = |host: &mut HostAuthority, at: u64| {
                    join(next, next % 2 == 0);
                    next += 1;
                    host.update(at);
                };
                // The door is full of silent links well before the joiner comes.
                (1..=20).for_each(|k| flood(&mut host, k * EVERY_MS));
                let came = 20 * EVERY_MS;
                const JOINER: PeerKey = 5000;
                join(JOINER, false);
                host.update(came);
                let places = HELD as u64 - spoke as u64;
                for k in 1..places {
                    flood(&mut host, came + k * EVERY_MS);
                }
                assert!(!dropped.lock().unwrap().contains(&JOINER), "{case}");
                if in_time {
                    hello(JOINER);
                    host.update(came + places * EVERY_MS - 1);
                }
                (places..places + 20).for_each(|k| flood(&mut host, came + k * EVERY_MS));
                let gone = dropped.lock().unwrap().clone();
                assert_eq!(gone.contains(&JOINER), !in_time, "{case}");
                assert!(gone.iter().all(|p| *p > spoke), "{case}: someone who spoke was dropped");
                assert_eq!(host.human_count() + host.pending_joiners().len(), spoke as usize + usize::from(in_time), "{case}");
                // Those who came last are never the ones to go.
                assert!((next - places as PeerKey + 1..next).all(|p| !gone.contains(&p)), "{case}");
            }
        }
    }
}

// ─── a full room ────────────────────────────────────────────────────────────

/// Every seat is taken: whoever comes next is told so in the host's own words,
/// by the Nearby list (seen before or after the last seat went), by code and by
/// Bluetooth. When a seat is free again they get in.
#[test]
fn a_full_room_says_it_is_full_at_every_door() {
    let mut room = Room::new(net::test_identity(), true);
    let seen_before = room.listed();
    let mut seated = Vec::new();
    for _ in 0..MAX_SEATS {
        let mut c = room.by_lan(&Identity::ephemeral());
        assert!(room.settle(&mut c), "{:?}", c.phase());
        seated.push(c);
    }
    room.host_for(100, 0);
    assert_eq!(room.host.human_count(), MAX_SEATS);
    let late = |room: &Room, listing: &LanRoom| ClientSession::new(Box::new(net::join_nearby(&room.cfg, &Identity::ephemeral(), listing)), "Late", 0);
    let joins = [
        ("seen before", late(&room, &seen_before)),
        ("seen now", late(&room, &room.listed())),
        ("code", room.by_code(&net::test_identity())),
        ("bluetooth", room.by_bluetooth(&Identity::ephemeral())),
        ("bluetooth, approved", room.by_bluetooth(&net::test_identity())),
    ];
    for (route, mut c) in joins {
        assert!(!room.settle(&mut c), "{route}");
        assert_eq!(*c.phase(), ClientPhase::Closed("lobby full".into()), "{route}");
    }
    assert_eq!((room.host.human_count(), room.host.pending_joiners().len()), (MAX_SEATS, 0));
    let mut gone = seated.pop().expect("six");
    gone.leave();
    room.run_for(&mut gone, 300);
    let mut c = late(&room, &seen_before);
    assert!(room.settle(&mut c), "{:?}", c.phase());
}
