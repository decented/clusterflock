//! [`HostTransport`] / [`ClientTransport`] over fray-net (QUIC), plus the
//! ways in: host a room (online code and Nearby beacon at once), join by
//! room code, join a room found on the LAN, and Bluetooth (a fray virtual
//! link per joiner).
//!
//! ```ignore
//! let net = flock_session::net::net_config(data_dir);      // app tag "gameflock"
//! let id = identity_with_attestation;                      // the app's Signet-approved identity
//! let host = flock_session::net::host_room(&net, &id, "Ann's flock");  // code via host.code()
//! let client = flock_session::net::join_code(&net, &id, "ABCDEF");
//! let mut browser = flock_session::net::browse_nearby(&net);          // browser.poll() -> Vec<LanRoom>
//! let client = flock_session::net::join_nearby(&net, &id, &room);
//! let bt_host = flock_session::net::host_bluetooth(&net, &id, "1A2B", links);
//! let client = flock_session::net::join_bluetooth(&net, &id, link);
//! ```
//!
//! ## Admission (reviewed code)
//!
//! * Host: every joiner's My Signet attestation must verify for the runtime
//!   key its QUIC handshake proved, for app id [`APP_TAG`], before it is
//!   reported `Joined` (with the verified persona). A failing joiner is
//!   disconnected (not banned) and never reaches the authority. Expiry is
//!   enforced live.
//! * The one exception, off unless the host asks for it
//!   ([`QuicHost::set_nearby_guests`]): a joiner who is close by may play as a
//!   guest, `Joined` with no persona. Close by means the joiner proved the
//!   room's LAN token from a local address ([`Admission::Lan`], Fray's own
//!   finding), or this host is the Bluetooth door ([`host_bluetooth`]). The
//!   path a joiner reports is its own claim and decides nothing. A room code
//!   or an invite always needs the attestation, on the same Wi-Fi too. An
//!   attestation that does not verify goes no further than this file. When a
//!   nearby player's approval runs out they stay, as a guest.
//! * Client, online (code or invite): the host's attestation must verify at
//!   `Connected`, or the join fails, whatever path the link took.
//! * Client, Nearby ([`join_nearby`]: this phone dialled the LAN door itself):
//!   a host whose attestation does not verify is a host who is not signed in,
//!   with no persona.
//! * Client, Bluetooth (`PathKind::Virtual`): fray's virtual host withholds
//!   its attestation from the radio-range welcome, so the check is deferred:
//!   [`ClientTransport::host_check_pending`] stays true until
//!   [`ClientTransport::verify_host`] verifies the attestation the host sends
//!   after Accept (`ToClient::HostAttestation`) against the host key QUIC
//!   proved; [`crate::ClientSession`] shows no lobby until then. As on Nearby,
//!   one that does not verify (or is empty) is a host who is not signed in.

use std::path::Path;

pub use decented_net::{
    Admission, Identity, InviteId, LanBrowser, LanRoom, NetConfig, VirtualLink, VirtualLinkReceiver,
};
use decented_net::{
    Bytes, ClientEvent, ClientHandle, DisconnectReason, FailReason, HostEvent, HostHandle, JoinStage, PathKind, PeerId,
    RoomInfo,
};

use crate::host::MAX_LINKS;
use crate::transport::{ClientNetEvent, ClientTransport, HostIdentity, HostNetEvent, HostTransport, LinkPath, PeerKey};

// Signet Play 0.8 and Fray expose different versions of the public key
// type. Preserve all 32 bytes at the boundary, including for Bluetooth.
fn signet_key(key: decented_net::PublicKey) -> nostr::PublicKey {
    nostr::PublicKey::from_byte_array(key.to_bytes())
}

fn persona_npub(key: nostr::PublicKey) -> String {
    decented_net::npub_of(&decented_net::PublicKey::from_byte_array(key.to_bytes()))
}

/// The app tag that namespaces Flock's room codes, QUIC ALPN, LAN beacon and
/// the attestation's app id. Must equal the app's `account::APP_ID`.
pub const APP_TAG: &str = "gameflock";

const _: () = assert!(decented_net::MAX_RELIABLE_LEN == crate::proto::MAX_RELIABLE_LEN);

/// The close reason a joiner without a valid approval is given. Our own code
/// for it, not text to show: [`GUEST_REFUSED`] or [`APPROVAL_REFUSED`] is what
/// they read.
const NEEDS_SIGN_IN: &str = "needs sign-in";

/// Shown to a joiner refused for want of a valid My Signet approval.
pub const GUEST_REFUSED: &str = "This host only lets in players signed in with My Signet.";

/// Shown instead to a joiner who did send an approval: the host could not
/// verify it, and a wrong clock is the likely reason.
pub const APPROVAL_REFUSED: &str =
    "The host couldn't check your My Signet sign-in. Check both phones have the right date and time.";

/// Network settings for Flock with the data dir where the identity key lives.
pub fn net_config(data_dir: impl AsRef<Path>) -> NetConfig {
    let mut cfg = NetConfig::new(data_dir.as_ref(), APP_TAG);
    // A newer snapshot supersedes queued positions. Keep reliable course
    // rows and lobby messages on their existing budget.
    cfg.lossy_send_queue_bytes = 3072;
    cfg.max_room_players = MAX_LINKS as u8;
    cfg
}

/// This install's network identity (created on first use, stored in `data_dir`).
pub fn load_identity(data_dir: impl AsRef<Path>) -> Result<Identity, String> {
    Identity::load_or_create(data_dir.as_ref())
}

/// A door with more places than the room has seats: the seats are the
/// authority's to give, and a full door would refuse a player before the
/// authority hears of them (see [`MAX_LINKS`]).
pub(crate) fn room_info(name: String) -> RoomInfo {
    RoomInfo { name, max_players: MAX_LINKS as u8 }
}

/// Start hosting a room. The same room is reachable by its room code online
/// and shows up to Nearby browsers on the LAN. Read the code from
/// [`QuicHost::code`] once `is_ready()`.
pub fn host_room(cfg: &NetConfig, id: &Identity, room_name: &str) -> QuicHost {
    let room = room_info(room_name.chars().take(24).collect());
    QuicHost::new(decented_net::host(cfg, id, room))
}

/// Host the Bluetooth door: a QUIC host over the radio's joiner links. The
/// room is named by its radio id only ("Bluetooth game · room 1A2B"), never
/// the host's name; fray withholds the host's attestation from the welcome
/// (anyone in radio range can read it).
pub fn host_bluetooth(cfg: &NetConfig, id: &Identity, room_label: &str, links: VirtualLinkReceiver) -> QuicHost {
    let room = room_info(bluetooth_room_name(room_label));
    QuicHost { bluetooth: true, ..QuicHost::new(decented_net::host_virtual(cfg, id, room, links)) }
}

/// "Bluetooth game · room 1A2B".
pub fn bluetooth_room_name(room_label: &str) -> String {
    format!("Bluetooth game \u{b7} room {}", room_label.chars().take(8).collect::<String>())
}

/// Join by room code (online, through the relays).
pub fn join_code(cfg: &NetConfig, id: &Identity, code: &str) -> QuicClient {
    QuicClient::new(decented_net::join(cfg, id, code), id)
}

/// Join a room at a known address with its LAN admission token (the
/// headless smoke check; tests).
pub fn join_addr(cfg: &NetConfig, id: &Identity, addr: std::net::SocketAddr, lan_token: &str) -> QuicClient {
    QuicClient::new(decented_net::join_addr(cfg, id, addr, lan_token), id)
}

/// Join a room found by [`browse_nearby`]. The host need not be signed in.
pub fn join_nearby(cfg: &NetConfig, id: &Identity, room: &LanRoom) -> QuicClient {
    QuicClient { dialled: Dialled::Lan, ..QuicClient::new(decented_net::join_lan(cfg, id, room), id) }
}

/// Join by invite (online, through the relays): the Keep's runtime public key
/// and the invite's secret are the two halves of an invite link (see
/// [`crate::invite::parse_invite_link`]). Only a host whose key is `host_key`
/// is joined. A failure is worded for a Keep, not a room code: see
/// [`join_failure_text_for`].
pub fn join_invite(cfg: &NetConfig, id: &Identity, secret: &[u8; 32], host_key: [u8; 32]) -> QuicClient {
    QuicClient { invite: true, ..QuicClient::new(decented_net::join_invite(cfg, id, secret, host_key), id) }
}

/// [`join_invite`] over a caller-supplied relay (tests, with Fray's
/// `FakeRelayHub`).
pub fn join_invite_with_relay(
    cfg: &NetConfig,
    id: &Identity,
    secret: &[u8; 32],
    host_key: [u8; 32],
    relay: Box<dyn decented_net::relay::RendezvousRelay>,
) -> QuicClient {
    QuicClient {
        invite: true,
        ..QuicClient::new(decented_net::join_invite_with_relay(cfg, id, secret, host_key, relay), id)
    }
}

/// What a Keep that does not answer an invite join, or turns it away, means
/// to the player. Fray's words are not used: an invite has no code, and a
/// revoked invite gets no answer at all.
pub const INVITE_NO_ANSWER: &str = "The Keep didn't answer. The invite may have been revoked, or the Keep is offline.";
pub const INVITE_NOT_ADMITTED: &str = "The Keep didn't let us in. The invite may have been revoked.";
/// A join turned away because every place is taken.
pub const GAME_FULL: &str = "That game is full.";
/// What a room code that nobody answers means to the player.
pub const CODE_NO_ANSWER: &str = "No game answered that code. Check the code and that the room is still open.";

/// Join over a Bluetooth link (the radio's `connect` result). The host need
/// not be signed in.
pub fn join_bluetooth(cfg: &NetConfig, id: &Identity, link: VirtualLink) -> QuicClient {
    QuicClient { dialled: Dialled::Bluetooth, ..QuicClient::new(decented_net::join_virtual(cfg, id, link), id) }
}

/// Listen for Nearby rooms; `poll()` returns the current list.
pub fn browse_nearby(cfg: &NetConfig) -> LanBrowser {
    decented_net::lan_browse(cfg)
}

/// A failed join's text: the reason, then the stage in brackets.
pub fn join_failure_text(reason: &FailReason, stage: JoinStage) -> String {
    join_failure_text_for(reason, stage, false)
}

/// Whether a join by code or invite failed because no host answered it,
/// a relay's refusal to carry the offer included. Fray reports that refusal
/// only as `Network` text, so the one match on its words is here.
fn nobody_answered(reason: &FailReason, stage: JoinStage) -> bool {
    match reason {
        FailReason::NoAnswer => true,
        FailReason::Network(detail) => {
            matches!(stage, JoinStage::FindingHost) && detail.starts_with("A relay rejected a join offer and no host answered.")
        }
        _ => false,
    }
}

/// As [`join_failure_text`]. A join nobody answered is worded for what was
/// dialled: a Keep (`invite`) or a room code. A Keep that turns an invite
/// away is worded for a Keep too, and a door with no place left says
/// [`GAME_FULL`]; every other reason keeps Fray's words.
pub fn join_failure_text_for(reason: &FailReason, stage: JoinStage, invite: bool) -> String {
    match reason {
        _ if nobody_answered(reason, stage) => format!("{} [{stage:?}]", if invite { INVITE_NO_ANSWER } else { CODE_NO_ANSWER }),
        FailReason::NotAdmitted if invite => format!("{INVITE_NOT_ADMITTED} [{stage:?}]"),
        FailReason::RoomFull => format!("{GAME_FULL} [{stage:?}]"),
        _ => format!("{reason} [{stage:?}]"),
    }
}

/// A joiner that passed the persona check, as an [`AdmissionGate`] sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JoinInfo {
    pub peer: PeerKey,
    /// Which admission token the joiner proved.
    pub admitted_by: Admission,
    /// The joiner's persona public key, from the attestation just verified
    /// (never the runtime key its link proved).
    pub persona: [u8; 32],
    pub path: LinkPath,
}

/// Decides, once the persona check has passed, whether a joiner is let in
/// (`Err` carries why, for logs). A refused peer is disconnected (not banned:
/// it may come back with a valid invite) and never reaches the host as
/// `Joined`. A host with no gate (the phone app) admits as before.
///
/// The gate runs inside [`QuicHost::poll`], under the transport's lock: it
/// must decide quickly, must not block (disk, network, a lock also taken while
/// that lock is held) and must not call back into the transport (for example
/// `HostLink::with_lan`, `peers_admitted_by`), which would deadlock.
pub type AdmissionGate = Box<dyn FnMut(&JoinInfo) -> Result<(), String> + Send>;

/// Whether an admission proves the joiner is on this network. Only the LAN
/// token does, and Fray reports it only when it came from a local address. A
/// code or an invite works from anywhere, so those prove nothing here.
fn proves_lan(by: Admission) -> bool {
    by == Admission::Lan
}

/// The admission rule: the verified persona, or `Ok(None)` for a `guest`, a
/// joiner who may play without one. The attestation itself is dropped here.
fn admit(
    attestation: Option<&str>,
    runtime: &nostr::PublicKey,
    now: u64,
    guest: bool,
) -> Result<Option<decented_signet::attestation::PersonaInfo>, String> {
    match verify_persona(attestation, runtime, now) {
        Ok(info) => Ok(Some(info)),
        Err(_) if guest => Ok(None),
        Err(why) => Err(why),
    }
}

/// An admitted peer's standing.
#[derive(Clone, Copy, Debug)]
struct Approval {
    /// When its approval expires (unix s); `None` for a guest.
    until: Option<u64>,
    /// It may play as a guest, so it stays when the approval runs out.
    may_be_guest: bool,
}

/// A hosted room as a [`HostTransport`]. Room-level events (`Ready`,
/// `Failed`) are kept for the app to read via [`QuicHost::code`] /
/// [`QuicHost::failure`].
pub struct QuicHost {
    handle: Option<HostHandle>,
    ready: bool,
    failure: Option<String>,
    /// Admitted peers and their standing.
    approved: std::collections::HashMap<PeerKey, Approval>,
    paths: std::collections::HashMap<PeerKey, LinkPath>,
    /// Which admission token each approved peer proved.
    admitted: std::collections::HashMap<PeerKey, Admission>,
    gate: Option<AdmissionGate>,
    /// This is the Bluetooth door: known from how it was opened, never from
    /// what a joiner says.
    bluetooth: bool,
    /// Joiners who are close by may play without an attestation.
    nearby_guests: bool,
}

impl QuicHost {
    pub fn new(handle: HostHandle) -> Self {
        QuicHost {
            handle: Some(handle),
            ready: false,
            failure: None,
            approved: Default::default(),
            paths: Default::default(),
            admitted: Default::default(),
            gate: None,
            bluetooth: false,
            nearby_guests: false,
        }
    }

    /// Let people who are close by play without signing in (see the module's
    /// admission rules). Off unless set: a Keep, a dedicated or a headless host
    /// leaves it off, and a listener with an [`AdmissionGate`] never lets a
    /// guest in. Set it before the first `poll`.
    pub fn set_nearby_guests(&mut self, on: bool) {
        self.nearby_guests = on;
    }

    /// How each peer now in the room was let in, and the path it reported.
    #[cfg(test)]
    pub(crate) fn admissions(&self) -> Vec<(Admission, LinkPath)> {
        self.admitted.iter().map(|(peer, by)| (*by, self.paths[peer])).collect()
    }

    /// Whether a joiner admitted by `by` may play as a guest here.
    fn may_be_guest(&self, by: Admission) -> bool {
        self.nearby_guests && self.gate.is_none() && (self.bluetooth || proves_lan(by))
    }

    /// Put a gate in front of admission (see [`AdmissionGate`]). The Keep uses
    /// it to apply its invite rules; the phone app does not set one. Set it
    /// before the first `poll`: peers already admitted are not asked again. It
    /// gates this listener only (a Bluetooth door is a separate `QuicHost`
    /// with its own gate), and the peer keys it sees are this listener's own.
    pub fn set_admission_gate(&mut self, gate: AdmissionGate) {
        self.gate = Some(gate);
    }

    /// The connected, approved peers that came in by this invite, in peer
    /// order.
    pub fn peers_admitted_by(&self, invite: InviteId) -> Vec<PeerKey> {
        let mut peers: Vec<PeerKey> =
            self.admitted.iter().filter(|(_, by)| **by == Admission::Invite(invite)).map(|(&peer, _)| peer).collect();
        peers.sort_unstable();
        peers
    }

    /// How an approved peer was admitted (code, LAN token or invite), while
    /// it is connected.
    pub fn peer_admission(&self, peer: PeerKey) -> Option<Admission> {
        self.admitted.get(&peer).copied()
    }

    /// How an approved peer reached this host, while it is connected.
    pub fn peer_path(&self, peer: PeerKey) -> Option<LinkPath> {
        self.paths.get(&peer).copied()
    }

    /// The room code to show (valid once `is_ready`).
    pub fn code(&self) -> Option<&str> {
        self.handle.as_ref().map(|h| h.code())
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    pub fn handle(&self) -> Option<&HostHandle> {
        self.handle.as_ref()
    }

    /// The listener handle, for calls that need `&mut` (a Keep rotating the
    /// room's code with [`HostHandle::rotate_code`] while its players stay).
    pub fn handle_mut(&mut self) -> Option<&mut HostHandle> {
        self.handle.as_mut()
    }

    /// The listener's current LAN admission token (tests dialling a LAN
    /// address).
    pub fn lan_token(&self) -> Option<String> {
        self.handle.as_ref().map(|h| h.lan_token())
    }

    /// `(connected, configured)` relays.
    pub fn relays(&self) -> (usize, usize) {
        self.handle.as_ref().map(|h| h.relays_connected()).unwrap_or((0, 0))
    }

    pub fn local_addr(&self) -> Option<std::net::SocketAddr> {
        self.handle.as_ref().and_then(|h| h.local_addr())
    }
}

fn link_path(path: PathKind) -> LinkPath {
    match path {
        PathKind::Lan => LinkPath::Lan,
        PathKind::Direct => LinkPath::Direct,
        PathKind::Virtual => LinkPath::Bluetooth,
        PathKind::Relayed => LinkPath::Relayed,
    }
}

impl HostTransport for QuicHost {
    fn poll(&mut self) -> Option<HostNetEvent> {
        let h = self.handle.as_ref()?;
        let now = unix_now();
        // Approval expiry is enforced live: the player is removed, or plays on
        // as a guest where they could have joined as one.
        if let Some((peer, stays)) =
            self.approved.iter().find_map(|(&peer, a)| a.until.is_some_and(|t| t <= now).then_some((peer, a.may_be_guest)))
        {
            if stays {
                log::info!("[net] {peer}'s approval ran out: a guest from now on");
                self.approved.insert(peer, Approval { until: None, may_be_guest: true });
                return Some(HostNetEvent::ApprovalEnded { peer });
            }
            self.approved.remove(&peer);
            self.paths.remove(&peer);
            self.admitted.remove(&peer);
            // Disconnect, not kick: a kick bans the runtime key for the room's
            // life, and a lapsed approval can be renewed (the runtime key does
            // not change), so the player must be able to come back.
            h.disconnect(PeerId(peer));
            return Some(HostNetEvent::Left { peer });
        }
        loop {
            match h.poll()? {
                HostEvent::Ready { .. } => self.ready = true,
                HostEvent::Failed { reason } => self.failure = Some(reason),
                HostEvent::PeerJoined { peer, path, pubkey, attestation, admitted_by, .. } => {
                    // ADMISSION: the persona attestation must verify for the
                    // runtime key this peer's handshake proved, unless the
                    // peer is close by and this room lets guests in.
                    let may_be_guest = self.may_be_guest(admitted_by);
                    let info = match admit(attestation.as_deref(), &signet_key(pubkey), now, may_be_guest) {
                        Ok(info) => info,
                        Err(why) => {
                            log::info!("[net] {peer} refused: {why}");
                            // Refused, not banned: they may sign in and come back,
                            // or play here nearby.
                            h.disconnect_with_reason(peer, NEEDS_SIGN_IN);
                            continue;
                        }
                    };
                    let path = link_path(path);
                    // No persona, no gate: `may_be_guest` is false with a gate set.
                    if let (Some(gate), Some(info)) = (self.gate.as_mut(), info.as_ref()) {
                        let join = JoinInfo { peer: peer.0, admitted_by, persona: info.persona.to_bytes(), path };
                        if let Err(why) = gate(&join) {
                            log::info!("[net] {peer} refused by the gate: {why}");
                            // Not a ban: the person may come back with the right invite.
                            h.disconnect(peer);
                            continue;
                        }
                    }
                    self.approved.insert(peer.0, Approval { until: info.as_ref().map(|i| i.valid_until), may_be_guest });
                    self.admitted.insert(peer.0, admitted_by);
                    self.paths.insert(peer.0, path);
                    if info.is_none() {
                        log::info!("[net] {peer} plays as a guest");
                    }
                    let persona = info.map(|i| persona_npub(i.persona));
                    return Some(HostNetEvent::Joined { peer: peer.0, path, persona });
                }
                HostEvent::PeerLeft { peer, reason } => {
                    self.paths.remove(&peer.0);
                    self.admitted.remove(&peer.0);
                    if self.approved.remove(&peer.0).is_none() {
                        continue;
                    }
                    log::info!("[net] {peer} left: {reason:?}");
                    return Some(HostNetEvent::Left { peer: peer.0 });
                }
                HostEvent::Reliable { peer, bytes } => {
                    if !self.approved.contains_key(&peer.0) {
                        continue;
                    }
                    return Some(HostNetEvent::Reliable { peer: peer.0, bytes: bytes.to_vec() });
                }
                HostEvent::Lossy { peer, bytes } => {
                    if !self.approved.contains_key(&peer.0) {
                        continue;
                    }
                    return Some(HostNetEvent::Lossy { peer: peer.0, bytes: bytes.to_vec() });
                }
            }
        }
    }

    fn send_reliable(&mut self, peer: PeerKey, bytes: Vec<u8>) {
        if let Some(h) = &self.handle {
            h.send_reliable(PeerId(peer), Bytes::from(bytes));
        }
    }

    fn send_lossy(&mut self, peer: PeerKey, bytes: Vec<u8>) {
        if let Some(h) = &self.handle {
            h.send_lossy(PeerId(peer), Bytes::from(bytes));
        }
    }

    fn kick(&mut self, peer: PeerKey) {
        if let Some(h) = &self.handle {
            h.kick(PeerId(peer));
        }
    }

    fn disconnect(&mut self, peer: PeerKey) {
        if let Some(h) = &self.handle {
            h.disconnect(PeerId(peer));
        }
    }

    fn set_open(&mut self, open: bool) {
        if let Some(h) = &self.handle {
            if h.is_open() != open {
                h.set_open(open);
            }
        }
    }

    fn rtt_ms(&self, peer: PeerKey) -> Option<u32> {
        self.handle.as_ref()?.rtt_ms(PeerId(peer))
    }

    fn shutdown(&mut self) {
        if let Some(h) = self.handle.take() {
            h.shutdown();
        }
    }
}

/// Which way this phone itself dialled. Set by the function that dialled,
/// never read from the link: a code join that resolves over the LAN is online.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dialled {
    /// By code, invite or address: the host's attestation must verify.
    Online,
    Lan,
    Bluetooth,
}

/// A join (by code, LAN or Bluetooth) as a [`ClientTransport`].
pub struct QuicClient {
    handle: Option<ClientHandle>,
    dialled: Dialled,
    /// When the host's approval expires (unix s), once verified.
    allowed_until: Option<u64>,
    path: Option<LinkPath>,
    failed: Option<(JoinStage, FailReason)>,
    /// Bluetooth: the host key QUIC proved, kept for the deferred check.
    host_key: Option<nostr::PublicKey>,
    /// Bluetooth: the host's attestation is still to be verified.
    deferred: bool,
    /// Joined by invite, so a failure is worded for a Keep, not a code.
    invite: bool,
    /// This phone sent the host an approval.
    sent_approval: bool,
    /// The persona that approval names (`npub1...`).
    own_persona: Option<String>,
}

impl QuicClient {
    /// An online join by `handle`, dialled as `id`.
    pub fn new(handle: ClientHandle, id: &Identity) -> Self {
        QuicClient {
            handle: Some(handle),
            dialled: Dialled::Online,
            allowed_until: None,
            path: None,
            failed: None,
            host_key: None,
            deferred: false,
            invite: false,
            sent_approval: id.attestation().is_some_and(|a| !a.is_empty()),
            own_persona: persona_named_by(id),
        }
    }

    /// Where and why the join failed, once its `Failed` event was polled.
    pub fn failed_join(&self) -> Option<&(JoinStage, FailReason)> {
        self.failed.as_ref()
    }

    /// How this join reached the host, once connected.
    pub fn link_path(&self) -> Option<LinkPath> {
        self.path
    }

    fn reject(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = std::thread::Builder::new().name("flock-persona-close".into()).spawn(move || handle.shutdown());
        }
    }
}

fn stage_text(stage: JoinStage) -> &'static str {
    match stage {
        JoinStage::Preparing => "Getting ready...",
        JoinStage::FindingHost => "Looking for the room...",
        JoinStage::Connecting => "Connecting...",
        JoinStage::Handshake => "Joining...",
    }
}

impl ClientTransport for QuicClient {
    fn poll(&mut self) -> Option<ClientNetEvent> {
        let h = self.handle.as_ref()?;
        if self.allowed_until.is_some_and(|until| until <= unix_now()) {
            if self.dialled != Dialled::Online {
                self.allowed_until = None;
                return Some(ClientNetEvent::HostApprovalEnded);
            }
            self.reject();
            return Some(ClientNetEvent::Disconnected {
                host_left: false,
                reason: "The host's My Signet approval expired.".into(),
            });
        }
        Some(match h.poll()? {
            ClientEvent::Progress { stage } => ClientNetEvent::Progress(stage_text(stage).into()),
            ClientEvent::Connected { path, host_name, host_pubkey, attestation, .. } => {
                let path = link_path(path);
                self.path = Some(path);
                let mut persona = None;
                if self.dialled == Dialled::Bluetooth {
                    // ADMISSION: a Bluetooth host withholds its attestation
                    // here; it is verified after Accept (`verify_host`).
                    self.host_key = Some(signet_key(host_pubkey));
                    self.deferred = true;
                } else {
                    match verify_persona(attestation.as_deref(), &signet_key(host_pubkey), unix_now()) {
                        Ok(info) => {
                            self.allowed_until = Some(info.valid_until);
                            persona = Some(persona_npub(info.persona));
                        }
                        Err(why) if self.dialled == Dialled::Lan => log::info!("[net] the nearby host is not signed in: {why}"),
                        Err(_) => {
                            self.reject();
                            return Some(ClientNetEvent::Failed(crate::client::HOST_UNVERIFIED.into()));
                        }
                    }
                }
                ClientNetEvent::Connected {
                    host: Some(HostIdentity {
                        name: host_name,
                        pubkey: host_pubkey.to_hex(),
                        npub: decented_net::npub_of(&host_pubkey),
                        persona,
                    }),
                }
            }
            ClientEvent::Failed { stage, reason } => {
                log::info!("[net] join failed at {stage:?}: {reason:?}");
                let text = join_failure_text_for(&reason, stage, self.invite);
                self.failed = Some((stage, reason));
                ClientNetEvent::Failed(text)
            }
            ClientEvent::Reliable(b) => ClientNetEvent::Reliable(b.to_vec()),
            ClientEvent::Lossy(b) => ClientNetEvent::Lossy(b.to_vec()),
            ClientEvent::Disconnected { reason: DisconnectReason::KickedWith(why) } if why == NEEDS_SIGN_IN => {
                ClientNetEvent::Failed(if self.sent_approval { APPROVAL_REFUSED } else { GUEST_REFUSED }.into())
            }
            ClientEvent::Disconnected { reason } => ClientNetEvent::Disconnected {
                host_left: reason == DisconnectReason::HostLeft,
                reason: format!("{reason:?}"),
            },
        })
    }

    fn send_reliable(&mut self, bytes: Vec<u8>) {
        if let Some(h) = &self.handle {
            h.send_reliable(Bytes::from(bytes));
        }
    }

    fn send_lossy(&mut self, bytes: Vec<u8>) {
        if let Some(h) = &self.handle {
            h.send_lossy(Bytes::from(bytes));
        }
    }

    fn rtt_ms(&self) -> Option<u32> {
        self.handle.as_ref()?.rtt_ms()
    }

    fn close(&mut self) {
        if let Some(h) = self.handle.take() {
            h.shutdown();
        }
    }

    fn host_check_pending(&self) -> bool {
        self.deferred
    }

    fn verify_host(&mut self, attestation: &str) -> Result<Option<String>, String> {
        // Only the key this link's handshake proved can be vouched for, and
        // only a Bluetooth join sets one here.
        let key = self.host_key.ok_or("no host key was proved on this link")?;
        let info = admit(Some(attestation), &key, unix_now(), self.dialled == Dialled::Bluetooth)?;
        self.deferred = false;
        self.allowed_until = info.as_ref().map(|i| i.valid_until);
        Ok(info.map(|i| persona_npub(i.persona)))
    }

    fn accepts_own_seat(&self, persona: Option<&str>) -> bool {
        self.dialled != Dialled::Online || (persona.is_some() && persona == self.own_persona.as_deref())
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.as_secs()).unwrap_or(0)
}

/// Verify a My Signet persona attestation for `runtime` (the key a QUIC
/// handshake proved) and this app.
pub fn verify_persona(
    attestation: Option<&str>,
    runtime: &nostr::PublicKey,
    now: u64,
) -> Result<decented_signet::attestation::PersonaInfo, String> {
    let json = attestation.ok_or("Missing My Signet approval")?;
    decented_signet::verify_attestation(APP_TAG, json.as_bytes(), runtime, now).map_err(|e| e.to_string())
}

/// The identity's own attestation and the persona it names (`npub1...`), if
/// it verifies for this app now. The host hands both to
/// [`crate::HostAuthority::set_host_identity`].
pub fn own_persona(id: &Identity) -> Option<(String, String)> {
    let json = id.attestation()?.to_string();
    let info = verify_persona(Some(&json), &signet_key(id.pubkey()), unix_now()).ok()?;
    Some((json, persona_npub(info.persona)))
}

/// The persona the identity's attestation names (`npub1...`), whatever this
/// phone's clock says: the host goes by its own clock.
fn persona_named_by(id: &Identity) -> Option<String> {
    let json = id.attestation()?;
    let event = serde_json::from_str(json).ok()?;
    let while_valid = decented_signet::attestation::valid_until_of(&event)?;
    verify_persona(Some(json), &signet_key(id.pubkey()), while_valid).ok().map(|info| persona_npub(info.persona))
}

/// A runtime identity vouched for by a synthetic `persona`, signed now (the
/// headless host and tests; never the app, which signs in with My Signet).
pub fn sign_identity(runtime: Identity, persona: &nostr::Keys) -> Result<Identity, String> {
    let event = decented_signet::attestation::unsigned_attestation(APP_TAG, &persona.public_key(), &signet_key(runtime.pubkey()), unix_now())
        .sign_with_keys(persona)
        .map_err(|e| e.to_string())?;
    Ok(runtime.with_attestation(serde_json::to_string(&event).map_err(|e| e.to_string())?))
}

/// A throwaway identity with a fresh synthetic persona.
pub fn test_identity() -> Identity {
    sign_identity(Identity::ephemeral(), &nostr::Keys::generate()).expect("signing a fresh identity")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{ClientPhase, ClientSession};
    use crate::door::{HostLink, Radio};
    use crate::host::{HostAuthority, HostConfig};
    use crate::proto::SeatPath;
    use flock_core::InputFrame;
    use nostr::Keys;
    use std::time::{Duration, Instant};

    /// Fray's words for a relay refusing the offer (not exported by Fray).
    const RELAY_REJECTED: &str = "A relay rejected a join offer and no host answered. Check that both peers use a relay that accepts Fray room-code events.";

    #[test]
    fn an_unanswered_join_is_worded_for_a_code_or_an_invite() {
        for reason in [FailReason::NoAnswer, FailReason::Network(RELAY_REJECTED.into())] {
            let text = |invite| join_failure_text_for(&reason, JoinStage::FindingHost, invite);
            assert_eq!(text(true), format!("{INVITE_NO_ANSWER} [FindingHost]"), "{reason:?}");
            assert_eq!(text(false), format!("{CODE_NO_ANSWER} [FindingHost]"), "{reason:?}");
        }
    }

    #[test]
    fn a_door_with_no_place_left_says_the_game_is_full() {
        for invite in [false, true] {
            assert_eq!(join_failure_text_for(&FailReason::RoomFull, JoinStage::Handshake, invite), "That game is full. [Handshake]");
        }
    }

    #[test]
    fn other_network_trouble_keeps_frays_words() {
        let offline = FailReason::Network("offline".into());
        let rejected = FailReason::Network(RELAY_REJECTED.into());
        for invite in [false, true] {
            assert_eq!(join_failure_text_for(&offline, JoinStage::FindingHost, invite), format!("{offline} [FindingHost]"));
            assert_eq!(join_failure_text_for(&rejected, JoinStage::Connecting, invite), format!("{rejected} [Connecting]"));
        }
    }

    #[test]
    fn transport_paths_distinguish_relay_from_direct_and_bluetooth() {
        assert_eq!(link_path(PathKind::Lan), LinkPath::Lan);
        assert_eq!(link_path(PathKind::Direct), LinkPath::Direct);
        assert_eq!(link_path(PathKind::Virtual), LinkPath::Bluetooth);
        assert_eq!(link_path(PathKind::Relayed), LinkPath::Relayed);
    }

    #[test]
    fn network_approval_is_signed_for_this_game_and_the_proven_runtime_key() {
        let persona = Keys::generate();
        let runtime = Identity::ephemeral();
        let proof_key = signet_key(runtime.pubkey());
        let now = unix_now();
        let attest = |app, key: &nostr::PublicKey, at| {
            let event = decented_signet::attestation::unsigned_attestation(app, &persona.public_key(), key, at)
                .sign_with_keys(&persona)
                .unwrap();
            serde_json::to_string(&event).unwrap()
        };
        let valid = attest(APP_TAG, &proof_key, now);
        assert!(verify_persona(Some(&valid), &proof_key, now).is_ok());
        assert!(verify_persona(None, &proof_key, now).is_err());
        assert!(verify_persona(Some("{}"), &proof_key, now).is_err());
        assert!(verify_persona(Some(&valid), &Keys::generate().public_key(), now).is_err());
        assert!(verify_persona(Some(&attest("stampede", &proof_key, now)), &proof_key, now).is_err());
        assert!(verify_persona(Some(&valid), &proof_key, now + 100 * 86400).is_err());
        let tampered = valid.replace("gameflock", "gameflock-edited");
        assert!(verify_persona(Some(&tampered), &proof_key, now).is_err());
        let id = sign_identity(runtime.clone(), &persona).unwrap();
        let (_, npub) = own_persona(&id).unwrap();
        assert_eq!(npub, persona_npub(persona.public_key()));
        assert!(own_persona(&Identity::ephemeral()).is_none());
    }

    fn quiet_cfg(dir: &std::path::Path) -> NetConfig {
        let mut c = net_config(dir);
        c.relays.clear();
        c.lan_beacon = false;
        c.stun.clear();
        c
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

    fn pump(host: &mut HostAuthority, clients: &mut [&mut ClientSession], t0: Instant, until: impl Fn(&HostAuthority, &[&mut ClientSession]) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            let now = t0.elapsed().as_millis() as u64 + 1;
            host.update(now);
            for c in clients.iter_mut() {
                c.update(now, InputFrame::default());
            }
            if until(host, clients) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// Bluetooth over real QUIC on in-memory fray virtual links: the joiner
    /// waits for Accept, is seated through the Bluetooth door with its
    /// verified persona, and verifies the host's persona after Accept.
    #[test]
    fn bluetooth_join_over_virtual_links_needs_accept_and_verifies_the_host_after() {
        let dir = std::env::temp_dir().join(format!("flock-bt-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = quiet_cfg(&dir);
        let host_persona = Keys::generate();
        let host_id = sign_identity(Identity::ephemeral(), &host_persona).unwrap();
        let joiner_persona = Keys::generate();
        let joiner_id = sign_identity(Identity::ephemeral(), &joiner_persona).unwrap();

        let (link_tx, link_rx) = decented_net::virtual_link_queue(4);
        let bt = host_bluetooth(&cfg, &host_id, "1A2B", link_rx);
        let lan = NullLan;
        let door = HostLink::new(lan);
        door.start_bluetooth(Box::new(bt), Box::new(FakeRadio)).unwrap();
        let mut host = HostAuthority::new(Box::new(door.clone()), HostConfig::new(5));
        let (json, npub) = own_persona(&host_id).unwrap();
        host.set_host_identity(Some(json), Some(npub.clone()));

        let (a, b) = decented_net::virtual_pair("joiner", "host", 64);
        link_tx.try_send(b).expect("queue a link");
        let mut me = ClientSession::new(Box::new(join_bluetooth(&cfg, &joiner_id, a)), "Radio", 2);
        let t0 = Instant::now();
        assert!(
            pump(&mut host, &mut [&mut me], t0, |h, c| !h.pending_joiners().is_empty() && *c[0].phase() == ClientPhase::Waiting),
            "joiner waits: {:?}",
            me.phase()
        );
        let p = host.pending_joiners()[0].clone();
        assert_eq!(p.persona.as_deref(), Some(persona_npub(joiner_persona.public_key()).as_str()));
        assert_eq!(host.human_count(), 0);
        assert!(host.accept_pending(p.peer));
        assert!(pump(&mut host, &mut [&mut me], t0, |_, c| *c[0].phase() == ClientPhase::Lobby), "seated: {:?}", me.phase());
        assert_eq!(me.host_persona(), Some(npub.as_str()), "host verified after Accept");
        let l = me.lobby().unwrap();
        assert_eq!(l.seats[0].path, SeatPath::Bluetooth);
        assert_eq!(l.seats[0].persona.as_deref(), p.persona.as_deref());
        host.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Bluetooth host whose attestation does not verify for the key it
    /// proved: a host who is not signed in, and no persona is shown for it.
    #[test]
    fn a_bluetooth_host_with_a_bad_attestation_has_no_persona_after_accept() {
        let dir = std::env::temp_dir().join(format!("flock-bt-bad-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = quiet_cfg(&dir);
        let host_id = sign_identity(Identity::ephemeral(), &Keys::generate()).unwrap();
        let joiner_id = test_identity();
        let (link_tx, link_rx) = decented_net::virtual_link_queue(4);
        let door = HostLink::new(NullLan);
        door.start_bluetooth(Box::new(host_bluetooth(&cfg, &host_id, "1A2B", link_rx)), Box::new(FakeRadio)).unwrap();
        let mut host = HostAuthority::new(Box::new(door), HostConfig::new(6));
        // Someone else's attestation (valid, but for another runtime key).
        let other = test_identity();
        host.set_host_identity(other.attestation().map(str::to_string), None);
        let (a, b) = decented_net::virtual_pair("joiner", "host", 64);
        link_tx.try_send(b).expect("queue a link");
        let mut me = ClientSession::new(Box::new(join_bluetooth(&cfg, &joiner_id, a)), "Radio", 2);
        let t0 = Instant::now();
        assert!(pump(&mut host, &mut [&mut me], t0, |h, _| !h.pending_joiners().is_empty()));
        let peer = host.pending_joiners()[0].peer;
        host.accept_pending(peer);
        assert!(pump(&mut host, &mut [&mut me], t0, |_, c| *c[0].phase() == ClientPhase::Lobby), "{:?}", me.phase());
        assert_eq!(me.host_persona(), None, "someone else's approval names nobody");
        host.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A joiner without a valid attestation never reaches the authority.
    #[test]
    fn a_joiner_without_an_attestation_is_kicked_by_the_transport() {
        let dir = std::env::temp_dir().join(format!("flock-bt-noatt-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = quiet_cfg(&dir);
        let host_id = test_identity();
        let (link_tx, link_rx) = decented_net::virtual_link_queue(4);
        let mut bt = host_bluetooth(&cfg, &host_id, "1A2B", link_rx);
        let (a, b) = decented_net::virtual_pair("joiner", "host", 64);
        link_tx.try_send(b).unwrap();
        let mut c = join_bluetooth(&cfg, &Identity::ephemeral(), a);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut joined = false;
        let mut gone = false;
        while Instant::now() < deadline && !gone {
            while let Some(ev) = bt.poll() {
                joined |= matches!(ev, HostNetEvent::Joined { .. });
            }
            while let Some(ev) = c.poll() {
                gone |= matches!(ev, ClientNetEvent::Disconnected { .. } | ClientNetEvent::Failed(_));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!joined, "never reported as joined");
        assert!(gone, "the joiner was dropped");
        bt.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// L2: a refused admission disconnects without banning the runtime key:
    /// the same key may come back with a valid approval.
    #[test]
    fn a_refused_joiner_is_not_banned_and_can_come_back_approved() {
        let dir = std::env::temp_dir().join(format!("flock-bt-retry-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = quiet_cfg(&dir);
        let host_id = test_identity();
        let (link_tx, link_rx) = decented_net::virtual_link_queue(4);
        let mut bt = host_bluetooth(&cfg, &host_id, "1A2B", link_rx);
        let runtime = Identity::ephemeral();
        let approved = sign_identity(runtime.clone(), &Keys::generate()).unwrap();
        assert_eq!(runtime.pubkey(), approved.pubkey());
        let try_join = |bt: &mut QuicHost, id: &Identity| -> bool {
            let (a, b) = decented_net::virtual_pair("joiner", "host", 64);
            link_tx.try_send(b).unwrap();
            let mut c = join_bluetooth(&cfg, id, a);
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                while let Some(ev) = bt.poll() {
                    if matches!(ev, HostNetEvent::Joined { .. }) {
                        return true;
                    }
                }
                while let Some(ev) = c.poll() {
                    if matches!(ev, ClientNetEvent::Disconnected { .. } | ClientNetEvent::Failed(_)) {
                        return false;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        };
        assert!(!try_join(&mut bt, &runtime), "no approval: refused");
        assert!(try_join(&mut bt, &approved), "the same key is not banned once it has an approval");
        bt.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The admission rule by itself. The path a joiner reports is not one of
    /// its inputs.
    #[test]
    fn only_the_lan_token_or_the_bluetooth_door_makes_a_guest() {
        let invite = Admission::Invite(InviteId::of(&[7; 32]));
        assert!(proves_lan(Admission::Lan));
        for by in [Admission::Code, invite, Admission::Other] {
            assert!(!proves_lan(by), "{by:?}");
        }
        let key = Keys::generate().public_key();
        assert!(admit(None, &key, unix_now(), false).is_err());
        assert_eq!(admit(None, &key, unix_now(), true).map(|p| p.is_none()), Ok(true));
        let dir = std::env::temp_dir().join(format!("flock-doors-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (_tx, links) = decented_net::virtual_link_queue(1);
        let mut bt = host_bluetooth(&quiet_cfg(&dir), &test_identity(), "1A2B", links);
        assert!(!bt.may_be_guest(Admission::Lan), "off unless asked for");
        bt.set_nearby_guests(true);
        assert!(bt.may_be_guest(Admission::Other), "the Bluetooth door knows what it is");
        bt.bluetooth = false;
        assert!(bt.may_be_guest(Admission::Lan));
        for by in [Admission::Code, invite, Admission::Other] {
            assert!(!bt.may_be_guest(by), "{by:?}");
        }
        bt.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A LAN door that never has peers.
    struct NullLan;
    impl HostTransport for NullLan {
        fn poll(&mut self) -> Option<HostNetEvent> {
            None
        }
        fn send_reliable(&mut self, _: PeerKey, _: Vec<u8>) {}
        fn send_lossy(&mut self, _: PeerKey, _: Vec<u8>) {}
        fn kick(&mut self, _: PeerKey) {}
        fn set_open(&mut self, _: bool) {}
        fn rtt_ms(&self, _: PeerKey) -> Option<u32> {
            None
        }
        fn shutdown(&mut self) {}
    }
}
