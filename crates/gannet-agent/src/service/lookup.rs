//! PCs the network search does not find: the ones added by address, and
//! trusted ones, at the addresses they had before. Over a VPN or behind a
//! router they can be reached all the same. Each is asked who it is while
//! somebody looks at the devices; a trusted PC has to prove its key, so
//! another one that has its old address now is not taken for it.

use std::net::IpAddr;

use super::*;

/// How long until an address is asked again.
const ASK_AGAIN: Duration = Duration::from_secs(15);
/// How long to wait for a connection, and for the answer.
const CONNECT: Duration = Duration::from_secs(2);
const ANSWER: Duration = Duration::from_secs(4);
/// How long a caller that wants the answers waits for them.
pub(super) const WAIT: Duration = Duration::from_secs(3);

/// Which addresses were asked, and when.
#[derive(Debug, Default)]
pub(super) struct Lookups(Mutex<HashMap<String, Asked>>);

#[derive(Debug)]
struct Asked {
    at: Instant,
    waiting: bool,
}

impl Lookups {
    /// Whether an answer is still awaited.
    pub(super) fn asking(&self) -> bool {
        lock(&self.0).values().any(|a| a.waiting)
    }

    /// Whether to ask `address` now; it then counts as asked.
    fn start(&self, address: &str) -> bool {
        let mut asked = lock(&self.0);
        if (asked.get(address)).is_some_and(|a| a.waiting || a.at.elapsed() < ASK_AGAIN) {
            return false;
        }
        let now = Asked {
            at: Instant::now(),
            waiting: true,
        };
        asked.insert(address.to_owned(), now);
        true
    }

    fn done(&self, address: &str) {
        if let Some(a) = lock(&self.0).get_mut(address) {
            a.waiting = false;
        }
    }

    /// Forget all but `wanted`, so that one added again is asked at once.
    fn keep(&self, wanted: impl Fn(&str) -> bool) {
        lock(&self.0).retain(|address, a| a.waiting || wanted(address));
    }
}

impl AgentService {
    /// Ask, in the background, who is at the addresses of devices that are
    /// not found on the network.
    pub(super) fn look_up(&self) {
        let Some(discovery) = &self.inner.discovery else {
            return;
        };
        let found = discovery.found();
        // The address, and the fingerprint of the PC meant (empty: any).
        let mut wanted: BTreeMap<String, String> = BTreeMap::new();
        for d in self.inner.trust.iter().flat_map(|t| t.devices()) {
            if !found.iter().any(|(fp, _)| *fp == d.fingerprint) {
                wanted.extend(d.addresses.into_iter().map(|a| (a, d.fingerprint.clone())));
            }
        }
        for a in discovery.added() {
            if !found.iter().any(|(_, at)| at.contains(&a)) {
                // Whoever is there: that is what was asked for.
                wanted.insert(a, String::new());
            }
        }
        discovery.keep_answers(|a| wanted.contains_key(a));
        self.inner.lookups.keep(|a| wanted.contains_key(a));
        for (address, device) in wanted {
            if !self.inner.lookups.start(&address) {
                continue;
            }
            let (service, asked) = (self.clone(), address.clone());
            let started = std::thread::Builder::new()
                .name("gannet-lookup".into())
                .spawn(move || {
                    service.ask_who(&address, &device);
                    service.inner.lookups.done(&address);
                });
            if started.is_err() {
                self.inner.lookups.done(&asked);
            }
        }
    }

    fn ask_who(&self, address: &str, device: &str) {
        let Some(discovery) = &self.inner.discovery else {
            return;
        };
        let cfg = gannet_core::receiver::browse::BrowseConfig {
            connect_timeout: CONNECT,
            answer_timeout: ANSWER,
            ..self.browse_config(device)
        };
        // Not there: it is asked again later.
        let Ok(addr) = resolve(address) else {
            return;
        };
        let Ok(Some((fp, protocol))) = gannet_core::receiver::browse::who_answers(addr, &cfg)
        else {
            return;
        };
        let fingerprint = gannet_api::identity::fingerprint_hex(&fp);
        let words = gannet_api::identity::words(&fp);
        let trusted = (self.inner.trust.iter())
            .flat_map(|t| t.devices())
            .find(|d| d.fingerprint == fingerprint);
        if trusted.is_some() {
            self.remember(&fingerprint, &[addr.to_string()]);
        }
        let who = Announcement {
            fingerprint,
            name: trusted.map_or_else(|| words.clone(), |d| d.name),
            words,
            // It does not say.
            os: String::new(),
            protocol,
            links: route::Links::new(),
        };
        discovery.answered(address, addr, who);
    }

    /// Keep where the trusted PCs on the network are, to ask there when
    /// they are not found.
    pub(super) fn remember_addresses(&self) {
        for (fp, addresses) in (self.inner.discovery.iter()).flat_map(Discovery::found) {
            // Neither leads there from another network.
            let only_here = |a: &str| match a.parse::<SocketAddr>().map(|a| a.ip()) {
                Ok(IpAddr::V6(ip)) if (ip.segments()[0] & 0xffc0) == 0xfe80 => true,
                Ok(ip) => ip.is_loopback(),
                Err(_) => false,
            };
            let kept: Vec<String> = (addresses.into_iter()).filter(|a| !only_here(a)).collect();
            self.remember(&fp, &kept);
        }
    }

    fn remember(&self, fingerprint: &str, addresses: &[String]) {
        if let Some(Err(e)) = (self.inner.trust.as_ref()).map(|t| t.seen_at(fingerprint, addresses))
        {
            eprintln!("cannot keep where a trusted device is: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_asked_once_until_it_is_time_again() {
        let l = Lookups::default();
        assert!(l.start("a:1"));
        assert!(!l.start("a:1"), "still asking");
        assert!(l.asking());
        l.done("a:1");
        assert!(!l.asking());
        assert!(!l.start("a:1"), "just asked");
        // Taken out and added again.
        l.keep(|_| false);
        assert!(l.start("a:1"));
    }

    #[test]
    fn where_trusted_pcs_are_found_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, guest) = ("07".repeat(32), "08".repeat(32));
        let trust = Trust::load(tmp.path(), None).unwrap();
        trust.add(&[7; 32], "Home PC").unwrap();
        let discovery = Discovery::without_mdns(&"0c".repeat(32), tmp.path());
        for fp in [&home, &guest] {
            let who = Announcement {
                fingerprint: fp.clone(),
                words: String::new(),
                name: String::new(),
                os: String::new(),
                protocol: 11,
                links: route::Links::new(),
            };
            let at = ["127.0.0.1:7700", "192.0.2.5:7700", "[fe80::5]:7700"].map(str::to_owned);
            discovery.record_seen(fp, who, at.into());
        }
        let service = AgentService::builder(tmp.path())
            .discovery(discovery)
            .trust(Arc::clone(&trust))
            .build();
        service.remember_addresses();
        assert_eq!(trust.addresses(&home), ["192.0.2.5:7700"]);
        assert!(trust.addresses(&guest).is_empty());
        // Found on the network: nobody is asked at an address.
        service.look_up();
        assert!(!service.inner.lookups.asking());
    }
}
