//! Trusted devices (`trusted.toml`) and pairing.
//!
//! A device becomes trusted by pairing: one PC asks ([`Trust::start_pairing`]),
//! the other PC's user sees the request with a six-digit code and accepts
//! ([`Trust::answer`]); both PCs show the same code, computed from both
//! keys, and then keep each other's fingerprint. Trusted devices see the
//! exports meant for them (`gannet_core::sender::Audience`).

use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use gannet_api::identity::{fingerprint_hex, parse_fingerprint, words};
use gannet_core::auth::{Expect, Fingerprint, LocalKey, pair_code};
use gannet_core::receiver::browse::{self, BrowseConfig};
use gannet_core::sender::{PairDecision, PairingHandler, Sender};
use serde::{Deserialize, Serialize};

/// File name inside the state directory.
pub const FILE_NAME: &str = "trusted.toml";
/// How long a request to pair waits for the other PC's user.
pub const PAIR_WAIT: Duration = Duration::from_secs(120);
/// Most addresses kept of a trusted device.
const MOST_ADDRESSES: usize = 8;
/// How long a finished outgoing pairing stays listed, so a client sees how
/// it ended.
const KEEP_FINISHED: Duration = Duration::from_secs(600);

/// One trusted device, as `trusted.toml` keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedDevice {
    /// SHA-256 of its public key, lowercase hex.
    pub fingerprint: String,
    /// The name it had when it was paired (or last paired again).
    pub name: String,
    /// When it was paired, seconds since the Unix epoch.
    pub since_unix: u64,
    /// Ask before taking what it sends (trusted PCs' sends land without
    /// asking otherwise).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ask: bool,
    /// Where it was reached or seen, latest first (`ip:port`). It is looked
    /// for there when it is not found on the network, as over a VPN.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TrustedFile {
    device: Vec<TrustedDevice>,
}

/// Where a pairing stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairState {
    /// Waiting for a user's answer (or, outgoing, for the connection).
    Waiting,
    /// Both PCs trust each other now.
    Accepted,
    /// The other user said no, or the request ran out.
    Declined(String),
    /// It could not be asked.
    Failed(String),
}

/// One pairing, either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pairing {
    /// "in-<fingerprint>" or "out-<n>".
    pub id: String,
    /// The other PC asked this one.
    pub incoming: bool,
    /// The other PC's name (empty until known).
    pub name: String,
    /// The other PC's fingerprint (`None` until its key is proved).
    pub fingerprint: Option<Fingerprint>,
    /// The six digits, once both keys are known.
    pub code: String,
    /// The address asked (outgoing).
    pub address: String,
    /// Where it stands.
    pub state: PairState,
}

struct Incoming {
    pairing: Pairing,
    answer: mpsc::Sender<bool>,
    /// Tells this request from a newer one by the same device.
    seq: u64,
}

struct Outgoing {
    pairing: Pairing,
    ended: Option<Instant>,
}

/// Trusted devices and pairings of this agent. Shared by the sender (which
/// receives requests to pair) and the local API.
pub struct Trust {
    path: PathBuf,
    key: Option<Arc<LocalKey>>,
    devices: Mutex<Vec<TrustedDevice>>,
    /// This PC's name, as the settings have it now.
    name: Mutex<String>,
    /// Only use encrypted connections.
    encrypt: AtomicBool,
    incoming: Mutex<BTreeMap<Fingerprint, Incoming>>,
    outgoing: Mutex<BTreeMap<u64, Outgoing>>,
    next_out: std::sync::atomic::AtomicU64,
    /// The sender, told whenever the trusted devices change.
    sender: OnceLock<Weak<Sender>>,
    /// Tests: how long a request waits for an answer.
    wait: Mutex<Duration>,
}

impl std::fmt::Debug for Trust {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Trust")
            .field("path", &self.path)
            .field("devices", &lock(&self.devices).len())
            .finish_non_exhaustive()
    }
}

/// Why `trusted.toml` could not be read or written.
#[derive(Debug, thiserror::Error)]
#[error("{path}: {why}")]
pub struct TrustError {
    path: PathBuf,
    why: String,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Trust {
    /// Read `trusted.toml` in `state_dir` (none yet: nobody is trusted).
    /// Without `key` this PC cannot pair.
    pub fn load(state_dir: &Path, key: Option<Arc<LocalKey>>) -> Result<Arc<Self>, TrustError> {
        let path = state_dir.join(FILE_NAME);
        let err = |why: String| TrustError {
            path: path.clone(),
            why,
        };
        let file: TrustedFile = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).map_err(|e| err(e.to_string()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => TrustedFile::default(),
            Err(e) => return Err(err(e.to_string())),
        };
        let devices = file
            .device
            .into_iter()
            .filter(|d| parse_fingerprint(&d.fingerprint).is_some())
            .collect();
        Ok(Arc::new(Self {
            path,
            key,
            devices: Mutex::new(devices),
            name: Mutex::new(String::new()),
            encrypt: AtomicBool::new(false),
            incoming: Mutex::new(BTreeMap::new()),
            outgoing: Mutex::new(BTreeMap::new()),
            next_out: std::sync::atomic::AtomicU64::new(1),
            sender: OnceLock::new(),
            wait: Mutex::new(PAIR_WAIT),
        }))
    }

    /// Tell `sender` who is trusted, now and after every change.
    pub fn attach_sender(&self, sender: &Arc<Sender>) {
        let _ = self.sender.set(Arc::downgrade(sender));
        sender.set_trusted(self.fingerprints());
    }

    /// This PC's name, sent to devices it pairs with.
    pub fn set_name(&self, name: &str) {
        *lock(&self.name) = name.to_owned();
    }

    /// Only use encrypted connections from now on, or any.
    pub fn set_encrypt(&self, on: bool) {
        self.encrypt.store(on, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn set_wait(&self, wait: Duration) {
        *lock(&self.wait) = wait;
    }

    /// The trusted devices, by name.
    pub fn devices(&self) -> Vec<TrustedDevice> {
        let mut list = lock(&self.devices).clone();
        list.sort_by_key(|d| d.name.to_lowercase());
        list
    }

    /// Whether `fp` is trusted.
    pub fn is_trusted(&self, fp: &Fingerprint) -> bool {
        let hex = fingerprint_hex(fp);
        lock(&self.devices).iter().any(|d| d.fingerprint == hex)
    }

    /// Whether to ask before taking what trusted `fp` sends.
    pub fn asks(&self, fp: &Fingerprint) -> bool {
        let hex = fingerprint_hex(fp);
        lock(&self.devices)
            .iter()
            .any(|d| d.fingerprint == hex && d.ask)
    }

    /// Ask (or not) before taking what trusted `fp` sends. Returns whether
    /// it is trusted.
    pub fn set_ask(&self, fp: &Fingerprint, ask: bool) -> Result<bool, TrustError> {
        let hex = fingerprint_hex(fp);
        let found = {
            let mut devices = lock(&self.devices);
            match devices.iter_mut().find(|d| d.fingerprint == hex) {
                Some(d) => {
                    d.ask = ask;
                    true
                }
                None => false,
            }
        };
        if found {
            self.save()?;
        }
        Ok(found)
    }

    /// Where trusted `fp` (hex) was last, latest first.
    pub fn addresses(&self, fp: &str) -> Vec<String> {
        lock(&self.devices)
            .iter()
            .find(|d| d.fingerprint.eq_ignore_ascii_case(fp))
            .map(|d| d.addresses.clone())
            .unwrap_or_default()
    }

    /// Remember that `fp` (hex) is at `now`, if it is trusted. Saves only
    /// when an address is new.
    pub fn seen_at(&self, fp: &str, now: &[String]) -> Result<(), TrustError> {
        {
            let mut devices = lock(&self.devices);
            let Some(d) = devices.iter_mut().find(|d| d.fingerprint == fp) else {
                return Ok(());
            };
            let mut next: Vec<String> = Vec::new();
            for a in now.iter().chain(&d.addresses) {
                if next.len() < MOST_ADDRESSES && !next.contains(a) {
                    next.push(a.clone());
                }
            }
            if next.iter().all(|a| d.addresses.contains(a)) {
                return Ok(());
            }
            d.addresses = next;
        }
        self.save()
    }

    fn fingerprints(&self) -> Vec<Fingerprint> {
        lock(&self.devices)
            .iter()
            .filter_map(|d| parse_fingerprint(&d.fingerprint))
            .collect()
    }

    /// Trust `fp` (or update its name) and save.
    pub fn add(&self, fp: &Fingerprint, name: &str) -> Result<(), TrustError> {
        let hex = fingerprint_hex(fp);
        let name = if name.trim().is_empty() {
            words(fp)
        } else {
            name.trim().to_owned()
        };
        {
            let mut devices = lock(&self.devices);
            match devices.iter_mut().find(|d| d.fingerprint == hex) {
                Some(d) => d.name = name,
                None => devices.push(TrustedDevice {
                    fingerprint: hex,
                    name,
                    since_unix: now_unix(),
                    ask: false,
                    addresses: Vec::new(),
                }),
            }
        }
        self.changed()
    }

    /// Stop trusting `fp`. Returns whether it was trusted.
    pub fn remove(&self, fp: &Fingerprint) -> Result<bool, TrustError> {
        let hex = fingerprint_hex(fp);
        let removed = {
            let mut devices = lock(&self.devices);
            let before = devices.len();
            devices.retain(|d| d.fingerprint != hex);
            devices.len() != before
        };
        if removed {
            self.changed()?;
        }
        Ok(removed)
    }

    /// Save and tell the sender.
    fn changed(&self) -> Result<(), TrustError> {
        if let Some(sender) = self.sender.get().and_then(Weak::upgrade) {
            sender.set_trusted(self.fingerprints());
        }
        self.save()
    }

    fn save(&self) -> Result<(), TrustError> {
        let err = |e: &dyn std::fmt::Display| TrustError {
            path: self.path.clone(),
            why: e.to_string(),
        };
        let file = TrustedFile {
            device: lock(&self.devices).clone(),
        };
        let text = toml::to_string_pretty(&file).map_err(|e| err(&e))?;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| err(&e))?;
        }
        let tmp = self.path.with_extension("toml.tmp");
        {
            let mut f = std::fs::File::create(&tmp).map_err(|e| err(&e))?;
            f.write_all(text.as_bytes()).map_err(|e| err(&e))?;
            f.sync_all().map_err(|e| err(&e))?;
        }
        std::fs::rename(&tmp, &self.path).map_err(|e| err(&e))
    }

    /// Pairings in progress and recently ended: incoming first.
    pub fn pairings(&self) -> Vec<Pairing> {
        let mut list: Vec<Pairing> = lock(&self.incoming)
            .values()
            .map(|i| i.pairing.clone())
            .collect();
        let mut out = lock(&self.outgoing);
        out.retain(|_, o| o.ended.is_none_or(|t| t.elapsed() < KEEP_FINISHED));
        list.extend(out.values().map(|o| o.pairing.clone()));
        list
    }

    /// Answer the request from `fp`. Returns whether there was one.
    pub fn answer(&self, fp: &Fingerprint, accept: bool) -> bool {
        match lock(&self.incoming).remove(fp) {
            Some(i) => {
                let _ = i.answer.send(accept);
                true
            }
            None => false,
        }
    }

    /// Ask the PC at `addr` to pair, in the background. With `expect` set,
    /// only the device with that fingerprint is asked. Returns the new
    /// pairing as it starts.
    pub fn start_pairing(
        self: &Arc<Self>,
        addr: SocketAddr,
        expect: Option<Fingerprint>,
    ) -> Pairing {
        let n = self
            .next_out
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut pairing = Pairing {
            id: format!("out-{n}"),
            incoming: false,
            name: String::new(),
            fingerprint: expect,
            code: String::new(),
            address: addr.to_string(),
            state: PairState::Waiting,
        };
        if let (Some(fp), Some(key)) = (expect, &self.key) {
            pairing.code = pair_code(key.fingerprint(), &fp);
        }
        lock(&self.outgoing).insert(
            n,
            Outgoing {
                pairing: pairing.clone(),
                ended: None,
            },
        );
        let me = Arc::clone(self);
        std::thread::spawn(move || me.run_outgoing(n, addr, expect));
        pairing
    }

    fn run_outgoing(&self, n: u64, addr: SocketAddr, expect: Option<Fingerprint>) {
        let update = |f: &dyn Fn(&mut Pairing)| {
            if let Some(o) = lock(&self.outgoing).get_mut(&n) {
                f(&mut o.pairing);
            }
        };
        let end = |state: PairState| {
            if let Some(o) = lock(&self.outgoing).get_mut(&n) {
                o.pairing.state = state.clone();
                o.ended = Some(Instant::now());
            }
        };
        let Some(key) = self.key.clone() else {
            end(PairState::Failed("this PC has no key to pair with".into()));
            return;
        };
        let cfg = BrowseConfig {
            key: Some(Arc::clone(&key)),
            expect: expect.map_or(Expect::Anyone, Expect::Device),
            encrypt: self.encrypt.load(Ordering::Relaxed),
            ..Default::default()
        };
        if expect.is_none_or(|fp| fp != *key.fingerprint()) {
            let name = lock(&self.name).clone();
            let wait = *lock(&self.wait) + Duration::from_secs(10);
            let result = browse::request_pairing(addr, &cfg, &name, wait, |fp| {
                let code = pair_code(key.fingerprint(), fp);
                let fp = *fp;
                update(&move |p| {
                    p.fingerprint = Some(fp);
                    p.code = code.clone();
                });
            });
            match result {
                Ok(out) if out.peer == *key.fingerprint() => {
                    end(PairState::Failed("that is this PC".into()));
                }
                Ok(out) => {
                    let name = out.name.clone();
                    update(&move |p| p.name = name.clone());
                    if out.accepted {
                        match self.add(&out.peer, &out.name) {
                            Ok(()) => {
                                let at = [addr.to_string()];
                                if let Err(e) = self.seen_at(&fingerprint_hex(&out.peer), &at) {
                                    eprintln!("cannot keep the address of {}: {e}", out.name);
                                }
                                end(PairState::Accepted);
                            }
                            Err(e) => end(PairState::Failed(e.to_string())),
                        }
                    } else {
                        end(PairState::Declined(out.reason));
                    }
                }
                Err(e) => end(PairState::Failed(e.to_string())),
            }
        } else {
            end(PairState::Failed("that is this PC".into()));
        }
    }
}

/// The sender's side of pairing: the request waits for this PC's user.
#[derive(Debug)]
pub struct PairingRequests(pub Arc<Trust>);

impl PairingHandler for PairingRequests {
    fn request(&self, peer: Fingerprint, name: &str) -> PairDecision {
        let trust = &self.0;
        let my_name = lock(&trust.name).clone();
        let Some(key) = &trust.key else {
            return PairDecision {
                accepted: false,
                name: my_name,
                reason: "this PC has no key".into(),
            };
        };
        if peer == *key.fingerprint() {
            return PairDecision {
                accepted: false,
                name: my_name,
                reason: "that is this PC".into(),
            };
        }
        // Already trusted (the other PC lost its list): say yes again and
        // keep its new name.
        if trust.is_trusted(&peer) {
            let _ = trust.add(&peer, name);
            return PairDecision {
                accepted: true,
                name: my_name,
                reason: String::new(),
            };
        }
        let (tx, rx) = mpsc::channel();
        let seq = trust
            .next_out
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let shown = if name.trim().is_empty() {
            words(&peer)
        } else {
            name.trim().to_owned()
        };
        {
            let mut incoming = lock(&trust.incoming);
            // A newer request from the same device replaces the older one.
            if let Some(old) = incoming.remove(&peer) {
                let _ = old.answer.send(false);
            }
            incoming.insert(
                peer,
                Incoming {
                    pairing: Pairing {
                        id: format!("in-{}", fingerprint_hex(&peer)),
                        incoming: true,
                        name: shown.clone(),
                        fingerprint: Some(peer),
                        code: pair_code(key.fingerprint(), &peer),
                        address: String::new(),
                        state: PairState::Waiting,
                    },
                    answer: tx,
                    seq,
                },
            );
        }
        let wait = *lock(&trust.wait);
        let answer = rx.recv_timeout(wait);
        {
            // Gone already if answered; remove it if it ran out.
            let mut incoming = lock(&trust.incoming);
            if answer.is_err() && incoming.get(&peer).is_some_and(|i| i.seq == seq) {
                incoming.remove(&peer);
            }
        }
        let (accepted, reason) = match answer {
            Ok(true) => match trust.add(&peer, &shown) {
                Ok(()) => (true, String::new()),
                Err(e) => (false, format!("cannot save the trusted devices: {e}")),
            },
            Ok(false) => (false, "declined".into()),
            Err(_) => (false, "no answer in time".into()),
        };
        PairDecision {
            accepted,
            name: my_name,
            reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_devices_are_kept_across_restarts_and_can_be_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Trust::load(tmp.path(), None).unwrap();
        let (a, b) = ([1u8; 32], [2u8; 32]);
        t.add(&a, "Scanner room").unwrap();
        t.add(&b, "").unwrap();
        // Pairing again updates the name, not the date or the count.
        t.add(&a, "Scanner room 2").unwrap();

        let again = Trust::load(tmp.path(), None).unwrap();
        let names: Vec<String> = again.devices().into_iter().map(|d| d.name).collect();
        assert_eq!(names, [words(&b), "Scanner room 2".to_string()]);
        assert!(again.is_trusted(&a));

        assert!(again.remove(&a).unwrap());
        assert!(!again.remove(&a).unwrap());
        let third = Trust::load(tmp.path(), None).unwrap();
        assert!(!third.is_trusted(&a));
        assert!(third.is_trusted(&b));
    }

    #[test]
    fn the_latest_addresses_of_trusted_devices_are_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Trust::load(tmp.path(), None).unwrap();
        let (a, b) = ([1u8; 32], [2u8; 32]);
        let (hex_a, hex_b) = (fingerprint_hex(&a), fingerprint_hex(&b));
        t.add(&a, "Scanner room").unwrap();
        let at = |n: usize| format!("192.0.2.{n}:7700");
        t.seen_at(&hex_a, &[at(1)]).unwrap();
        t.seen_at(&hex_a, &[at(2), at(1)]).unwrap();
        // Not trusted: nothing is kept.
        t.seen_at(&hex_b, &[at(3)]).unwrap();
        assert_eq!(t.addresses(&hex_a), [at(2), at(1)]);
        assert!(t.addresses(&hex_b).is_empty());
        // Pairing again keeps them, and so does a restart.
        t.add(&a, "Scanner room 2").unwrap();
        let again = Trust::load(tmp.path(), None).unwrap();
        assert_eq!(again.addresses(&hex_a), [at(2), at(1)]);
        // The oldest make room.
        for n in 3..20 {
            again.seen_at(&hex_a, &[at(n)]).unwrap();
        }
        let kept = again.addresses(&hex_a);
        assert_eq!(kept.len(), MOST_ADDRESSES);
        assert_eq!(kept[0], at(19));
        // Nothing new: the file is left alone.
        std::fs::remove_file(tmp.path().join(FILE_NAME)).unwrap();
        again.seen_at(&hex_a, &[at(18), at(19)]).unwrap();
        assert!(!tmp.path().join(FILE_NAME).exists());
    }

    #[test]
    fn a_list_from_before_addresses_is_read() {
        let tmp = tempfile::tempdir().unwrap();
        let hex = "ab".repeat(32);
        let text = format!("[[device]]\nfingerprint = \"{hex}\"\nname = \"x\"\nsince_unix = 5\n");
        std::fs::write(tmp.path().join(FILE_NAME), text).unwrap();
        let t = Trust::load(tmp.path(), None).unwrap();
        assert_eq!(t.devices().len(), 1);
        assert!(t.addresses(&hex).is_empty());
    }

    #[test]
    fn an_unanswered_request_runs_out_and_is_declined() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Trust::load(tmp.path(), Some(Arc::new(LocalKey::generate()))).unwrap();
        t.set_wait(Duration::from_millis(50));
        let d = PairingRequests(Arc::clone(&t)).request([9; 32], "Edit bay");
        assert!(!d.accepted);
        assert_eq!(d.reason, "no answer in time");
        assert!(t.pairings().is_empty());
        assert!(!t.is_trusted(&[9; 32]));
    }

    #[test]
    fn an_answered_request_trusts_the_device_and_shows_the_code_meanwhile() {
        let tmp = tempfile::tempdir().unwrap();
        let key = Arc::new(LocalKey::generate());
        let t = Trust::load(tmp.path(), Some(Arc::clone(&key))).unwrap();
        t.set_name("Scanner room");
        let peer = [9; 32];
        let handler = PairingRequests(Arc::clone(&t));
        let waiting = std::thread::spawn(move || handler.request(peer, "Edit bay"));
        let shown = loop {
            if let Some(p) = t.pairings().into_iter().next() {
                break p;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(shown.incoming);
        assert_eq!(shown.name, "Edit bay");
        assert_eq!(shown.code, pair_code(key.fingerprint(), &peer));
        assert!(t.answer(&peer, true));
        let d = waiting.join().unwrap();
        assert!(d.accepted);
        assert_eq!(d.name, "Scanner room");
        assert!(t.is_trusted(&peer));
        assert!(t.pairings().is_empty());
    }
}
