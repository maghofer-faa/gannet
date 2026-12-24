//! Finding other agents on the LAN with DNS-SD over mDNS (`_gannet._tcp`),
//! and the devices a user added by address.
//!
//! The agent always browses, so even a PC that only receives sees who is
//! around; it announces itself only while it listens (visible). Each
//! announcement carries the PC's fingerprint, two words, name, OS and peer
//! protocol in its TXT record. mDNS stays within one subnet; devices on
//! other subnets are added by address and remembered in `devices.toml`.

use std::collections::BTreeMap;
use std::net::{SocketAddr, ToSocketAddrs as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::{Deserialize, Serialize};

use crate::route::{Links, links_text, parse_links};

/// The DNS-SD service type gannet agents announce.
pub const SERVICE_TYPE: &str = "_gannet._tcp.local.";
/// File of devices added by address, in the state directory.
pub const DEVICES_FILE: &str = "devices.toml";

/// What an agent says about itself in its announcement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announcement {
    /// SHA-256 of its public key, lowercase hex.
    pub fingerprint: String,
    /// Its two words.
    pub words: String,
    /// The name people see (its own name, or its two words).
    pub name: String,
    /// `windows`, `linux`, `macos`.
    pub os: String,
    /// Its peer protocol version.
    pub protocol: u32,
    /// How fast its addresses are (empty from gannet 0.7 and older).
    pub links: Links,
}

impl Announcement {
    /// The TXT record: short keys, each well under 255 bytes.
    pub fn txt(&self) -> Vec<(&'static str, String)> {
        vec![
            ("fp", self.fingerprint.clone()),
            ("w", self.words.clone()),
            // A name is at most 40 characters, so at most 160 bytes.
            ("n", self.name.clone()),
            ("os", self.os.clone()),
            ("p", self.protocol.to_string()),
            ("l", links_text(&self.links)),
        ]
    }

    /// Read an announcement from TXT values (`get` looks a key up). One
    /// without a valid fingerprint is not a gannet agent's.
    pub fn parse<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Option<Self> {
        let fingerprint = get("fp")?.to_ascii_lowercase();
        gannet_api::identity::parse_fingerprint(&fingerprint)?;
        let words = get("w").unwrap_or_default().to_owned();
        Some(Self {
            name: get("n")
                .filter(|n| !n.is_empty())
                .map_or_else(|| words.clone(), str::to_owned),
            words,
            os: get("os").unwrap_or_default().to_owned(),
            protocol: get("p").and_then(|p| p.parse().ok()).unwrap_or(0),
            links: get("l").map(parse_links).unwrap_or_default(),
            fingerprint,
        })
    }
}

/// A device this agent knows: seen on the network, added by address, or
/// both.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Device {
    /// What it announced; `None` for an added device not seen yet.
    pub announced: Option<Announcement>,
    /// `ip:port` to reach it: from its announcement, or as added.
    pub addresses: Vec<String>,
    /// Seen on the network now.
    pub discovered: bool,
    /// Added by address (and remembered).
    pub added: bool,
    /// When it was last seen, seconds since the Unix epoch; 0: never.
    pub last_seen_unix: u64,
}

/// Devices added by address, as kept in `devices.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AddedDevices {
    /// `host:port` of each, in the order added.
    pub addresses: Vec<String>,
}

impl AddedDevices {
    /// Read the file; a missing or broken one is an empty list.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = toml::to_string(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(tmp, path)
    }
}

/// A seen announcement and where it came from.
#[derive(Debug, Clone)]
struct Seen {
    announced: Announcement,
    addresses: Vec<String>,
    last_seen_unix: u64,
}

#[derive(Debug, Default)]
struct State {
    /// By mDNS full name (what removals name).
    seen: BTreeMap<String, Seen>,
    added: AddedDevices,
    /// Why mDNS is not running, if it is not.
    error: Option<String>,
    /// The full name this agent announces under, while visible.
    announced_as: Option<String>,
}

/// Discovery for one agent. Cheap to clone.
#[derive(Clone)]
pub struct Discovery {
    own_fingerprint: String,
    devices_path: PathBuf,
    daemon: Option<ServiceDaemon>,
    state: Arc<Mutex<State>>,
}

impl std::fmt::Debug for Discovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Discovery")
            .field("running", &self.daemon.is_some())
            .finish_non_exhaustive()
    }
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Discovery {
    /// Start browsing for other agents. When mDNS cannot start (no network,
    /// a firewall), discovery still keeps the added devices and says why
    /// in [`Discovery::error`].
    pub fn start(own_fingerprint: &str, state_dir: &Path) -> Self {
        let devices_path = state_dir.join(DEVICES_FILE);
        let state = Arc::new(Mutex::new(State {
            added: AddedDevices::load(&devices_path),
            ..State::default()
        }));
        let daemon = match ServiceDaemon::new().and_then(|d| Ok((d.browse(SERVICE_TYPE)?, d))) {
            Ok((events, daemon)) => {
                let (shared, own) = (state.clone(), own_fingerprint.to_owned());
                let started = std::thread::Builder::new()
                    .name("gannet-discovery".into())
                    .spawn(move || {
                        while let Ok(event) = events.recv() {
                            handle(&shared, &own, event);
                        }
                    });
                match started {
                    Ok(_) => Some(daemon),
                    Err(e) => {
                        lock(&state).error = Some(format!("cannot start discovery: {e}"));
                        None
                    }
                }
            }
            Err(e) => {
                lock(&state).error = Some(format!("cannot start mDNS: {e}"));
                None
            }
        };
        Self {
            own_fingerprint: own_fingerprint.to_owned(),
            devices_path,
            daemon,
            state,
        }
    }

    /// Discovery without mDNS (tests): only added devices.
    pub fn without_mdns(own_fingerprint: &str, state_dir: &Path) -> Self {
        let devices_path = state_dir.join(DEVICES_FILE);
        Self {
            own_fingerprint: own_fingerprint.to_owned(),
            state: Arc::new(Mutex::new(State {
                added: AddedDevices::load(&devices_path),
                error: Some("mDNS is off".into()),
                ..State::default()
            })),
            devices_path,
            daemon: None,
        }
    }

    /// Why mDNS is not running, if it is not.
    pub fn error(&self) -> Option<String> {
        lock(&self.state).error.clone()
    }

    /// Whether this agent announces itself now.
    pub fn is_announcing(&self) -> bool {
        lock(&self.state).announced_as.is_some()
    }

    /// Announce this agent listening on `listen` (replacing an earlier
    /// announcement, so a new name shows at once). An agent that listens on
    /// every interface (0.0.0.0) is announced with all of this PC's
    /// addresses; one bound to an address, with that address only.
    pub fn announce(&self, listen: SocketAddr, me: &Announcement) -> Result<(), String> {
        let Some(daemon) = &self.daemon else {
            return Err(self.error().unwrap_or_else(|| "mDNS is not running".into()));
        };
        self.withdraw();
        // The instance name only needs to be unique; people see the TXT
        // record's name.
        let instance = format!("gannet-{}", &me.fingerprint[..16]);
        let host = format!("{}.local.", host_label());
        let txt = me.txt();
        let info = if listen.ip().is_unspecified() {
            ServiceInfo::new(SERVICE_TYPE, &instance, &host, "", listen.port(), &txt[..])
                .map_err(|e| e.to_string())?
                .enable_addr_auto()
        } else {
            ServiceInfo::new(
                SERVICE_TYPE,
                &instance,
                &host,
                listen.ip(),
                listen.port(),
                &txt[..],
            )
            .map_err(|e| e.to_string())?
        };
        let fullname = info.get_fullname().to_owned();
        daemon.register(info).map_err(|e| e.to_string())?;
        lock(&self.state).announced_as = Some(fullname);
        Ok(())
    }

    /// Stop announcing this agent.
    pub fn withdraw(&self) {
        let name = lock(&self.state).announced_as.take();
        if let (Some(daemon), Some(name)) = (&self.daemon, name) {
            let _ = daemon.unregister(&name);
        }
    }

    /// Add a device by `host:port` and remember it. The address must
    /// resolve.
    pub fn add(&self, address: &str) -> Result<(), String> {
        let address = address.trim();
        match address.to_socket_addrs().map(|mut a| a.next()) {
            Ok(Some(_)) => {}
            _ => {
                return Err(format!(
                    "{address:?} is not host:port, e.g. scanner1:7700 or 192.168.1.20:7700"
                ));
            }
        }
        let mut s = lock(&self.state);
        if !s.added.addresses.iter().any(|a| a == address) {
            s.added.addresses.push(address.to_owned());
            s.added
                .save(&self.devices_path)
                .map_err(|e| format!("cannot save {}: {e}", self.devices_path.display()))?;
        }
        Ok(())
    }

    /// Forget a device added by address.
    pub fn remove(&self, address: &str) -> Result<(), String> {
        let mut s = lock(&self.state);
        let before = s.added.addresses.len();
        s.added.addresses.retain(|a| a != address.trim());
        if s.added.addresses.len() != before {
            s.added
                .save(&self.devices_path)
                .map_err(|e| format!("cannot save {}: {e}", self.devices_path.display()))?;
        }
        Ok(())
    }

    /// The devices known now: one per fingerprint for those seen, added
    /// addresses joined to the device seen there, the rest as added.
    pub fn devices(&self) -> Vec<Device> {
        let s = lock(&self.state);
        merge(
            s.seen.values().cloned().collect(),
            &s.added.addresses,
            &self.own_fingerprint,
        )
    }

    /// Record an announcement as if it was seen (tests).
    #[doc(hidden)]
    pub fn record_seen(&self, fullname: &str, announced: Announcement, addresses: Vec<String>) {
        lock(&self.state).seen.insert(
            fullname.to_owned(),
            Seen {
                announced,
                addresses,
                last_seen_unix: now_unix(),
            },
        );
    }
}

/// The local host's name for the mDNS host record.
fn host_label() -> String {
    let env = |k| std::env::var(k).ok().filter(|v: &String| !v.is_empty());
    env("COMPUTERNAME")
        .or_else(|| env("HOSTNAME"))
        .unwrap_or_else(|| "gannet".into())
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn handle(state: &Mutex<State>, own: &str, event: ServiceEvent) {
    match event {
        ServiceEvent::ServiceResolved(r) => {
            let Some(announced) = Announcement::parse(|k| r.get_property_val_str(k)) else {
                return;
            };
            if announced.fingerprint == own {
                return;
            }
            let mut addresses: Vec<String> = r
                .get_addresses()
                .iter()
                .map(|ip| SocketAddr::new(ip.to_ip_addr(), r.port).to_string())
                .collect();
            addresses.sort();
            lock(state).seen.insert(
                r.fullname.clone(),
                Seen {
                    announced,
                    addresses,
                    last_seen_unix: now_unix(),
                },
            );
        }
        ServiceEvent::ServiceRemoved(_, fullname) => {
            lock(state).seen.remove(&fullname);
        }
        _ => {}
    }
}

/// Join what was seen with what was added: a device seen under several
/// names (interfaces) is one device; an added address that a seen device
/// answers on marks that device added.
fn merge(seen: Vec<Seen>, added: &[String], own: &str) -> Vec<Device> {
    let mut by_fp: BTreeMap<String, Device> = BTreeMap::new();
    for s in seen {
        if s.announced.fingerprint == own {
            continue;
        }
        let d = by_fp
            .entry(s.announced.fingerprint.clone())
            .or_insert_with(|| Device {
                announced: Some(s.announced.clone()),
                discovered: true,
                ..Device::default()
            });
        for a in s.addresses {
            if !d.addresses.contains(&a) {
                d.addresses.push(a);
            }
        }
        d.last_seen_unix = d.last_seen_unix.max(s.last_seen_unix);
    }
    let mut devices: Vec<Device> = by_fp.into_values().collect();
    for a in added {
        match devices.iter_mut().find(|d| d.addresses.contains(a)) {
            Some(d) => d.added = true,
            None => devices.push(Device {
                addresses: vec![a.clone()],
                added: true,
                ..Device::default()
            }),
        }
    }
    devices.sort_by_key(display_name);
    devices
}

/// The name a device is listed by.
pub fn display_name(d: &Device) -> String {
    match &d.announced {
        Some(a) => a.name.clone(),
        None => d.addresses.first().cloned().unwrap_or_default(),
    }
}

/// This OS, as announced.
pub fn this_os() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ann(fp_byte: char, name: &str) -> Announcement {
        Announcement {
            fingerprint: fp_byte.to_string().repeat(64),
            words: "Wise Cherry".into(),
            name: name.into(),
            os: "linux".into(),
            protocol: 6,
            links: [("10.0.0.5".parse().unwrap(), 2500)].into(),
        }
    }

    #[test]
    fn announcements_round_trip_through_txt() {
        let a = ann('a', "Scanner room");
        let txt = a.txt();
        let get = |k: &str| {
            txt.iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(Announcement::parse(get), Some(a));
        // No fingerprint, or a bad one: not a gannet agent.
        assert_eq!(Announcement::parse(|_| None), None);
        assert_eq!(Announcement::parse(|k| (k == "fp").then_some("xyz")), None);
        // No name: its two words.
        let words_only = Announcement::parse(|k| match k {
            "fp" => Some("ab".repeat(32).leak()),
            "w" => Some("Wise Cherry"),
            _ => None,
        })
        .unwrap();
        assert_eq!(words_only.name, "Wise Cherry");
        assert!(txt.iter().all(|(k, v)| k.len() + v.len() < 255));
    }

    #[test]
    fn devices_merge_by_key_and_added_addresses_join_them() {
        let seen = vec![
            Seen {
                announced: ann('a', "Scanner room"),
                addresses: vec!["10.0.0.5:7700".into()],
                last_seen_unix: 10,
            },
            // The same PC on a second interface.
            Seen {
                announced: ann('a', "Scanner room"),
                addresses: vec!["192.168.1.5:7700".into()],
                last_seen_unix: 12,
            },
            Seen {
                announced: ann('b', "Grading"),
                addresses: vec!["10.0.0.9:7700".into()],
                last_seen_unix: 11,
            },
            // This PC itself.
            Seen {
                announced: ann('c', "Me"),
                addresses: vec!["10.0.0.1:7700".into()],
                last_seen_unix: 11,
            },
        ];
        let added = vec!["10.0.0.9:7700".to_owned(), "far-away:7700".to_owned()];
        let devices = merge(seen, &added, &"c".repeat(64));
        let names: Vec<String> = devices.iter().map(display_name).collect();
        assert_eq!(names, ["Grading", "Scanner room", "far-away:7700"]);
        assert!(devices[0].discovered && devices[0].added);
        assert_eq!(devices[1].addresses.len(), 2);
        assert_eq!(devices[1].last_seen_unix, 12);
        assert!(!devices[2].discovered && devices[2].added);
        assert_eq!(devices[2].announced, None);
    }

    #[test]
    fn added_devices_are_remembered() {
        let tmp = tempfile::tempdir().unwrap();
        let d = Discovery::without_mdns(&"c".repeat(64), tmp.path());
        d.add("127.0.0.1:7700").unwrap();
        d.add("127.0.0.1:7700").unwrap();
        assert!(d.add("no port").is_err());
        let again = Discovery::without_mdns(&"c".repeat(64), tmp.path());
        assert_eq!(again.devices().len(), 1);
        again.remove("127.0.0.1:7700").unwrap();
        assert!(
            Discovery::without_mdns(&"c".repeat(64), tmp.path())
                .devices()
                .is_empty()
        );
    }

    /// Two agents on this machine find each other over real mDNS. Needs a
    /// network that passes multicast, so it runs only with
    /// GANNET_MDNS_TEST=1.
    #[test]
    fn two_agents_find_each_other_over_mdns() {
        if std::env::var_os("GANNET_MDNS_TEST").is_none() {
            eprintln!("skipped: set GANNET_MDNS_TEST=1 to run");
            return;
        }
        let (ta, tb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = Discovery::start(&"a".repeat(64), ta.path());
        let b = Discovery::start(&"b".repeat(64), tb.path());
        assert_eq!(a.error(), None);
        a.announce("0.0.0.0:47700".parse().unwrap(), &ann('a', "Agent A"))
            .unwrap();
        b.announce("127.0.0.1:47701".parse().unwrap(), &ann('b', "Agent B"))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let seen_by_b = b.devices().iter().any(|d| display_name(d) == "Agent A");
            let seen_by_a = a.devices().iter().any(|d| display_name(d) == "Agent B");
            if seen_by_a && seen_by_b {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the agents did not find each other"
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        // Neither lists itself.
        assert!(!a.devices().iter().any(|d| display_name(d) == "Agent A"));
        // B is bound to loopback: only that address is announced.
        let b_seen = a
            .devices()
            .into_iter()
            .find(|d| display_name(d) == "Agent B")
            .unwrap();
        assert_eq!(b_seen.addresses, ["127.0.0.1:47701"]);
    }
}
