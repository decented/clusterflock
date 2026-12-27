//! My Signet owns sign-in and online approval. Only online play needs them:
//! solo, Bluetooth and same Wi-Fi play need neither, and while nobody is signed
//! in this module opens no connection until the player asks to sign in.

use decented_net::Identity;
use decented_signet::{PermissionAsk, PermissionEvent, SignIn, SignInEvent, Signet, SignetConfig, SignOutOutcome, Task};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const APP_ID: &str = "gameflock";

// Signet Play 0.8 uses nostr 0.44, while Fray uses 0.45. Reuse the same
// per-install runtime key without serialising it or touching the key file.
fn signet_keys(identity: &Identity) -> nostr::Keys {
    let key = nostr::SecretKey::from_slice(identity.keys().secret_key().as_secret_bytes())
        .expect("a validated Fray runtime key");
    nostr::Keys::new(key)
}

fn config(dir: &Path) -> SignetConfig {
    let mut cfg = SignetConfig::new(dir, APP_ID, "Cluster Flock", Some("gameflock://signin".into()));
    // A dependant's guardian has ten minutes to answer in My Signet.
    cfg.pairing_timeout = cfg.permission_wait;
    cfg.signin_origin = Some("https://decented.org".into());
    // My Signet answers on relay.primal.net now; older builds still use nos.lol.
    cfg.signin_relays = ["wss://relay.primal.net", "wss://nos.lol", "wss://relay.damus.io"].map(String::from).to_vec();
    cfg.relays = crate::platform::relays();
    cfg.permission_reason = Some("Cluster Flock shows the other players that it's really you.".into());
    cfg
}

pub struct Account {
    dir: PathBuf,
    signet: Option<Signet>,
    login: Option<SignIn>,
    permission: Option<PermissionAsk>,
    signing_out: Option<Task<SignOutOutcome>>,
    link_at: Option<Instant>,
    wait_since: Option<Instant>,
    pub message: String,
    pub link_ready: bool,
    open_link: bool,
}

impl Account {
    pub fn open(dir: &Path) -> Self {
        let mut account = Self { dir: dir.into(), signet: None, login: None, permission: None,
            signing_out: None, link_at: None, wait_since: None, message: String::new(), link_ready: false, open_link: false };
        account.reload();
        account
    }

    /// Read the stored sign-in, if there is one.
    fn reload(&mut self) {
        self.signet = None;
        if has_sign_in(&self.dir) { self.open_signet(); }
    }

    fn open_signet(&mut self) {
        match Identity::load_or_create(&self.dir) {
            Ok(identity) => self.signet = Some(Signet::open(config(&self.dir), signet_keys(&identity))),
            Err(reason) => { self.signet = None; self.message = format!("Couldn't open this device's account: {reason}"); }
        }
    }

    pub fn signed_in(&self) -> bool { self.signet.as_ref().is_some_and(Signet::is_signed_in) }
    pub fn online_allowed(&self) -> bool { self.signet.as_ref().is_some_and(|s| s.is_signed_in() && s.attestation_json().is_some()) }
    pub fn name(&self) -> Option<String> { self.signet.as_ref().and_then(Signet::display_name) }
    pub fn busy(&self) -> bool { self.login.is_some() || self.permission.is_some() || self.signing_out.is_some() }

    fn retire_key(&mut self) -> Result<(), String> {
        match std::fs::remove_file(self.dir.join("identity.key")) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(format!("Couldn't replace this device's sign-in key: {e}")),
        }
        self.reload();
        Ok(())
    }

    pub fn sign_in(&mut self) {
        if self.busy() || self.signed_in() { return; }
        if self.signet.is_none() { self.open_signet(); }
        if self.signet.as_ref().is_some_and(|s| s.sign_in_refusal().is_some()) {
            if let Err(reason) = self.retire_key() { self.message = reason; return; }
            if self.signet.is_none() { self.open_signet(); }
        }
        if let Some(s) = &self.signet {
            self.login = Some(s.sign_in_with_signet());
            self.message = "Connecting to My Signet…".into();
            self.link_ready = false;
        }
    }

    pub fn ask_online(&mut self) {
        if self.busy() || !self.signed_in() { return; }
        self.permission = self.signet.as_ref().map(Signet::ask_online_permission);
        self.wait_since = Some(Instant::now());
        self.link_ready = false;
        self.message = "Preparing the approval request…".into();
    }

    pub fn cancel(&mut self) {
        if let Some(login) = self.login.take() { login.cancel(); }
        if let Some(ask) = self.permission.take() { ask.cancel(); }
        self.link_ready = false;
        self.open_link = false;
        self.message = "Cancelled. You can try again.".into();
        self.close_if_signed_out();
    }

    /// Nobody is signed in and nothing is being asked: close My Signet, and its
    /// relay connection with it. The next sign-in opens it again.
    fn close_if_signed_out(&mut self) {
        if !self.busy() && !self.signed_in() { self.signet = None; }
    }

    pub fn sign_out(&mut self) {
        self.cancel();
        self.signing_out = self.signet.as_ref().map(Signet::sign_out);
        self.message = "Signing out…".into();
    }

    pub fn resume(&self) {
        if let Some(ask) = &self.permission { ask.reconnect(); }
    }

    pub fn reopen(&mut self) {
        // My Signet rejects an old permission link. Keep the original wait deadline.
        if self.permission.is_some() && self.link_at.is_some_and(|at| at.elapsed() >= Duration::from_secs(240)) {
            let remaining = self.signet.as_ref().map(Signet::permission_wait).unwrap_or_default()
                .saturating_sub(self.wait_since.map(|at| at.elapsed()).unwrap_or_default());
            if remaining < Duration::from_secs(30) {
                self.cancel();
                self.message = "No answer yet. Ask My Signet again.".into();
                return;
            }
            self.permission = self.signet.as_ref().map(|s| s.ask_online_permission_within(remaining));
            self.link_ready = false;
        } else { self.open_link = true; }
    }

    pub fn tick(&mut self, platform: &mut dyn crate::platform::Platform) {
        while let Some(event) = self.login.as_ref().and_then(SignIn::poll) {
            match event {
                SignInEvent::AwaitingApproval => {
                    self.link_ready = true; self.open_link = true;
                    self.message = "Approve the sign-in in My Signet, then come back here.".into();
                }
                SignInEvent::Connected { .. } | SignInEvent::AwaitingSignature => self.message = "Signed in. Finishing with My Signet…".into(),
                SignInEvent::Attested { .. } | SignInEvent::NoBunker { .. } => {
                    self.login = None; self.link_ready = false; self.message = "Signed in with My Signet.".into();
                }
                SignInEvent::AttestationFailed { reason } => {
                    self.login = None; self.link_ready = false;
                    self.message = format!("Signed in. Ask My Signet before playing online: {reason}");
                }
                SignInEvent::Failed { reason } => {
                    self.login = None; self.link_ready = false; self.message = reason;
                    self.close_if_signed_out();
                }
            }
        }
        while let Some(event) = self.permission.as_ref().and_then(PermissionAsk::poll) {
            match event {
                PermissionEvent::Waiting => {
                    self.link_at = Some(Instant::now()); self.link_ready = true; self.open_link = true;
                    self.message = "In My Signet, allow online play or ask your guardian. Keep My Signet open until they answer, then come back here.".into();
                }
                PermissionEvent::Approved(_) => {
                    self.permission = None; self.link_ready = false; self.message = "Online play approved.".into();
                }
                PermissionEvent::Denied => { self.permission = None; self.link_ready = false; self.message = "Not allowed this time. You can still play solo and nearby.".into(); }
                PermissionEvent::TimedOut => { self.permission = None; self.link_ready = false; self.message = "No answer yet. Ask again and keep My Signet open.".into(); }
                PermissionEvent::Failed { reason } => { self.permission = None; self.link_ready = false; self.message = reason; }
            }
        }
        if let Some(outcome) = self.signing_out.as_ref().and_then(Task::poll) {
            self.signing_out = None;
            if outcome.rotate_runtime_key {
                self.signet = None;
                if let Err(reason) = self.retire_key() { self.message = reason; return; }
            }
            self.message = "Signed out. Solo and nearby games still work.".into();
        }
        if std::mem::take(&mut self.open_link) {
            let link = self.login.as_ref().map(SignIn::app_link)
                .or_else(|| self.permission.as_ref().map(PermissionAsk::app_link)).unwrap_or("");
            if !link.is_empty() {
                if let Err(reason) = platform.open_url(link) { self.message = reason; }
            }
        }
    }
}

/// Whether a sign-in is stored in `dir`, read from the files alone: opening a
/// [`Signet`] dials its relays. The names are those of the pinned signet-play.
fn has_sign_in(dir: &Path) -> bool {
    ["session.json", "signin.json"].iter().any(|f| dir.join("signet").join(f).exists())
}

/// This device's identity for a nearby game (same Wi-Fi or Bluetooth): with
/// the approval while there is a valid one, without it for everyone else, who
/// plays as a guest.
pub fn identity_for_nearby(dir: &Path) -> Result<Identity, String> {
    if has_sign_in(dir) {
        if let Ok(identity) = identity_for_online(dir) { return Ok(identity); }
    }
    Identity::load_or_create(dir)
}

/// Every online host/join path checks the persisted approval again, before opening sockets.
pub fn identity_for_online(dir: &Path) -> Result<Identity, String> {
    let identity = Identity::load_or_create(dir)?;
    let signet = Signet::open(config(dir), signet_keys(&identity));
    if !signet.is_signed_in() { return Err("Sign in with My Signet to play online.".into()); }
    let attestation = signet.attestation_json().ok_or("Ask My Signet to approve online play first.")?;
    Ok(identity.with_attestation(attestation))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use decented_signet::relay::FakeNetwork;
    use nostr::{EventBuilder, Keys, Kind, PublicKey, Tag, Timestamp, UnsignedEvent, Url};
    use nostr::{nips::nip44, util::JsonUtil};
    use serde_json::{json, Value};
    use crate::platform::os::RecordingPlatform;
    use std::sync::Arc;

    #[test]
    fn signet_uses_the_transport_runtime_key() {
        let id = Identity::ephemeral();
        assert_eq!(signet_keys(&id).public_key().to_bytes(), id.pubkey().to_bytes());
    }

    const RELAY: &str = "wss://gameflock-test.invalid";
    fn field(link: &str, key: &str) -> String {
        Url::parse(link).unwrap().query_pairs().find(|(k, _)| k == key).unwrap().1.into_owned()
    }
    fn response(net: &FakeNetwork, persona: &Keys, link: &str, permission: bool, allowed: bool) {
        let challenge = field(link, "challenge");
        let session = PublicKey::from_hex(&field(link, "sessionPubkey")).unwrap();
        let (body, status) = if !permission {
            let auth = EventBuilder::new(Kind::Custom(21236), "")
                .tags([Tag::parse(["challenge", &challenge]).unwrap(), Tag::parse(["origin", &field(link, "origin")]).unwrap()])
                .sign_with_keys(persona).unwrap();
            (json!({"type":"signet-auth-response", "requestId":challenge, "authEvent":auth, "displayName":"Test player"}), "approved")
        } else if allowed {
            let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(field(link, "template")).unwrap();
            let mut unsigned: Value = serde_json::from_slice(&raw).unwrap();
            unsigned["created_at"] = json!(Timestamp::now().as_secs());
            let event = serde_json::from_value::<UnsignedEvent>(unsigned).unwrap().sign_with_keys(persona).unwrap();
            (json!({"type":"signet-app-permission-response", "permission":"online-play", "challenge":challenge, "event":event}), "approved")
        } else {
            (json!({"type":"signet-app-permission-response", "permission":"online-play", "challenge":challenge, "denied":true}), "rejected")
        };
        let rumor = EventBuilder::new(Kind::Custom(29999), body.to_string())
            .tags([Tag::parse(["session", &challenge]).unwrap(), Tag::parse(["status", status]).unwrap()])
            .build(persona.public_key());
        // My Signet replies within the fresh request's relay filter; the generic
        // NIP-59 builder backdates a wrap by up to two days.
        let sealed = nip44::encrypt(persona.secret_key(), &session, rumor.as_json(), nip44::Version::V2).unwrap();
        let seal = EventBuilder::new(Kind::Seal, sealed).sign_with_keys(persona).unwrap();
        let ephemeral = Keys::generate();
        let wrapped = nip44::encrypt(ephemeral.secret_key(), &session, seal.as_json(), nip44::Version::V2).unwrap();
        let wrap = EventBuilder::new(Kind::GiftWrap, wrapped).tag(Tag::public_key(session)).sign_with_keys(&ephemeral).unwrap();
        assert!(net.hub(RELAY).publish(&wrap));
    }
    fn wait(account: &mut Account, platform: &mut RecordingPlatform, done: impl Fn(&Account, &RecordingPlatform) -> bool) {
        let until = Instant::now() + Duration::from_secs(8);
        while !done(account, platform) {
            account.tick(platform);
            assert!(Instant::now() < until, "timed out: {}", account.message);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Nobody signed in: no Signet is opened, so no relay is dialled, at launch
    /// or for a nearby game.
    #[test]
    fn a_signed_out_account_opens_no_connection() {
        let dir = std::env::temp_dir().join(format!("gameflock-signet-quiet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let account = Account::open(&dir);
        assert!(account.signet.is_none());
        assert!(!account.signed_in() && !account.online_allowed() && !account.busy());
        assert_eq!(account.name(), None);
        assert!(identity_for_online(&dir).is_err());
        let first = identity_for_nearby(&dir).unwrap();
        assert_eq!(first.attestation(), None);
        assert_eq!(identity_for_nearby(&dir).unwrap().pubkey(), first.pubkey());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Cancelled with nobody signed in: My Signet is closed, its relay
    /// connection with it, as at launch.
    #[test]
    fn a_cancelled_sign_in_closes_the_connection() {
        let dir = std::env::temp_dir().join(format!("gameflock-signet-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut account = Account::open(&dir);
        let identity = Identity::load_or_create(&dir).unwrap();
        let net = Arc::new(FakeNetwork::new());
        let mut cfg = config(&dir);
        cfg.relays = vec![RELAY.into()]; cfg.signin_relays = vec![RELAY.into()];
        account.signet = Some(Signet::with_connector(cfg, signet_keys(&identity), net.clone()));
        let mut platform = RecordingPlatform::default();
        account.sign_in();
        wait(&mut account, &mut platform, |_, p| !p.opened.is_empty());
        assert!(net.hub(RELAY).open_subscriptions() > 0 && Arc::strong_count(&net) > 1);
        account.cancel();
        assert!(account.signet.is_none() && !account.busy());
        // The connector is the last thing a Signet lets go of.
        wait(&mut account, &mut platform, |_, _| net.hub(RELAY).open_subscriptions() == 0 && Arc::strong_count(&net) == 1);
        assert_eq!(account.message, "Cancelled. You can try again.");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn dependant_login_does_not_allow_online_until_a_signed_approval_and_survives_restart() {
        let dir = std::env::temp_dir().join(format!("gameflock-signet-flow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut account = Account::open(&dir);
        let identity = Identity::load_or_create(&dir).unwrap();
        let net = FakeNetwork::new();
        let mut cfg = config(&dir);
        cfg.relays = vec![RELAY.into()]; cfg.signin_relays = vec![RELAY.into()];
        account.signet = Some(Signet::with_connector(cfg, signet_keys(&identity), Arc::new(net.clone())));
        let mut platform = RecordingPlatform::default();
        let persona = Keys::generate();
        account.sign_in();
        wait(&mut account, &mut platform, |_, p| !p.opened.is_empty());
        assert_eq!(field(&platform.opened[0], "name"), "Cluster Flock");
        response(&net, &persona, &platform.opened[0], false, true);
        wait(&mut account, &mut platform, |a, _| a.signed_in() && !a.busy());
        assert_eq!(account.name().as_deref(), Some("Test player"));
        assert!(!account.online_allowed());
        assert!(identity_for_online(&dir).is_err());
        assert!(has_sign_in(&dir));
        assert_eq!(identity_for_nearby(&dir).unwrap().attestation(), None, "signed in, not approved: a guest nearby");
        account.ask_online();
        wait(&mut account, &mut platform, |_, p| p.opened.len() >= 2);
        response(&net, &persona, &platform.opened[1], true, false);
        wait(&mut account, &mut platform, |a, _| !a.busy());
        assert!(!account.online_allowed());
        assert!(account.signed_in());
        account.ask_online();
        account.cancel();
        assert!(account.signed_in() && !account.busy(), "cancelling a question is not signing out");
        account.ask_online();
        wait(&mut account, &mut platform, |_, p| p.opened.len() >= 3);
        response(&net, &persona, &platform.opened[2], true, true);
        wait(&mut account, &mut platform, |a, _| !a.busy());
        assert!(account.online_allowed());
        assert!(identity_for_online(&dir).unwrap().attestation().is_some());
        assert_eq!(identity_for_nearby(&dir).unwrap().attestation(), identity_for_online(&dir).unwrap().attestation());
        let restored = Account::open(&dir);
        assert!(restored.signed_in()); assert!(restored.online_allowed());
        drop(restored);
        account.sign_out();
        wait(&mut account, &mut platform, |a, _| !a.busy());
        assert!(!account.signed_in()); assert!(!account.online_allowed());
        assert_ne!(Identity::load_or_create(&dir).unwrap().pubkey(), identity.pubkey());
        assert!(identity_for_online(&dir).is_err());
        assert!(!has_sign_in(&dir));
        assert_eq!(identity_for_nearby(&dir).unwrap().attestation(), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
