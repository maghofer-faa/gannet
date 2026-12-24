//! Which of another PC's addresses to use: the one with the fastest
//! connection between the two PCs, as far as that is known.
//!
//! A PC says in its announcement how fast the network card behind each of
//! its addresses is. This PC knows its own card for each of them, and the
//! slower of the two counts. An address is used only after the PC there
//! proved that it is the one meant.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use gannet_sys::net::Adapter;

/// How long an address may take to answer while there are others to try.
pub const TRY_FOR: Duration = Duration::from_secs(1);
/// How long the address that worked is used for browsing before the choice
/// is made again. A copy always chooses.
pub const KEEP_FOR: Duration = Duration::from_secs(30);

/// Speeds of a PC's addresses in Mbit/s, as announced; 0: not known, or not
/// to be relied on (a VPN, a virtual switch, Wi-Fi).
pub type Links = BTreeMap<IpAddr, u32>;

/// Most bytes of an announced value: a TXT entry has at most 255 with its
/// key.
const TXT_MOST: usize = 250;

/// This PC's links, to announce: of `only` if it listens on one address.
pub fn links(adapters: &[Adapter], only: Option<IpAddr>) -> Links {
    adapters
        .iter()
        .filter(|a| only.is_none_or(|ip| ip == a.ip) && !link_local_v6(a.ip))
        .map(|a| (a.ip, a.mbit.unwrap_or(0)))
        .collect()
}

/// `links` for a TXT entry: "192.0.2.5=10000,198.51.100.5=1000". What does
/// not fit is left out, IPv6 first.
pub fn links_text(links: &Links) -> String {
    let mut text = String::new();
    // IPv4 sorts before IPv6.
    for (ip, mbit) in links {
        let one = format!("{ip}={mbit}");
        if text.len() + 1 + one.len() > TXT_MOST {
            break;
        }
        if !text.is_empty() {
            text.push(',');
        }
        text.push_str(&one);
    }
    text
}

/// Read [`links_text`]; anything not understood is skipped.
pub fn parse_links(text: &str) -> Links {
    text.split(',')
        .filter_map(|one| {
            let (ip, mbit) = one.split_once('=')?;
            Some((ip.trim().parse().ok()?, mbit.trim().parse().ok()?))
        })
        .collect()
}

/// How much is known about a way to the other PC, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Known {
    /// Cabled cards in the same network; the speed counts.
    Speed,
    /// A network card here, but a router on the way, or a link whose speed
    /// is not known.
    Card,
    /// A VPN, a virtual switch or the like here.
    Virtual,
    /// This PC itself, or no way there.
    None,
}

/// A way to the other PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Way {
    /// Where to connect to.
    pub addr: SocketAddr,
    /// The adapter it goes through here, if known.
    pub adapter: Option<String>,
    /// That adapter's speed in Mbit/s.
    pub here: Option<u32>,
    /// The speed at the other PC, where it said so.
    pub there: Option<u32>,
    known: Known,
}

impl Way {
    /// What to count on, in Mbit/s; 0 when not known.
    fn mbit(&self) -> u32 {
        match self.known {
            Known::Speed => self
                .here
                .unwrap_or(0)
                .min(self.there.filter(|m| *m > 0).unwrap_or(u32::MAX)),
            _ => 0,
        }
    }
}

/// "192.0.2.5:7700 through Ethernet 2 (10 Gbit/s)".
impl std::fmt::Display for Way {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.addr)?;
        if let Some(name) = &self.adapter {
            write!(f, " through {name}")?;
        }
        let there = self.there.filter(|m| *m > 0);
        match (self.here, there) {
            (Some(here), Some(there)) if there < here => write!(
                f,
                " ({}, {} at the other PC)",
                speed_text(here),
                speed_text(there)
            ),
            (Some(here), _) => write!(f, " ({})", speed_text(here)),
            (None, _) => Ok(()),
        }
    }
}

/// "2.5 Gbit/s", "100 Mbit/s".
fn speed_text(mbit: u32) -> String {
    if mbit >= 1000 {
        format!("{} Gbit/s", f64::from(mbit) / 1000.0)
    } else {
        format!("{mbit} Mbit/s")
    }
}

/// The ways to `addresses`, the one to try first in front. `links` is what
/// the other PC announced, `adapters` this PC's, `local_to` the address
/// here that a connection there leaves from.
pub fn ways(
    addresses: &[SocketAddr],
    links: &Links,
    adapters: &[Adapter],
    local_to: impl Fn(IpAddr) -> Option<IpAddr>,
) -> Vec<Way> {
    let mut ways: Vec<Way> = Vec::new();
    for addr in addresses {
        if ways.iter().any(|w| w.addr == *addr) {
            continue;
        }
        let ip = addr.ip();
        let there = links.get(&ip).copied();
        let mine = adapters.iter().any(|a| a.ip == ip);
        let adapter = local_to(ip).and_then(|l| adapters.iter().find(|a| a.ip == l));
        let known = match adapter {
            _ if mine || ip.is_loopback() => Known::None,
            None => Known::None,
            Some(a) if a.is_virtual => Known::Virtual,
            Some(a) if a.mbit.is_some() && a.reaches_directly(ip) && there != Some(0) => {
                Known::Speed
            }
            Some(_) => Known::Card,
        };
        ways.push(Way {
            addr: *addr,
            adapter: adapter.map(|a| a.name.clone()),
            here: adapter.and_then(|a| a.mbit),
            there,
            known,
        });
    }
    // Loopback leads to this PC, unless there is nothing else.
    if ways.iter().any(|w| !w.addr.ip().is_loopback()) {
        ways.retain(|w| !w.addr.ip().is_loopback());
    }
    // Stable: equal ones stay in the order given.
    ways.sort_by_key(|w| {
        let ip = w.addr.ip();
        let family = (ip.is_ipv6(), link_local_v6(ip));
        (w.known, std::cmp::Reverse(w.mbit()), family)
    });
    ways
}

fn link_local_v6(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V6(v6) if (v6.segments()[0] & 0xffc0) == 0xfe80)
}

/// The first of `ways` where `answers` finds the right PC. `skipped` hears
/// of each one before it that did not work, and why. A single one is taken
/// as it is: connecting to it tells the same.
pub fn first_that_answers(
    ways: Vec<Way>,
    mut answers: impl FnMut(&Way) -> Result<(), String>,
    mut skipped: impl FnMut(&Way, &str),
) -> Option<Way> {
    if ways.len() < 2 {
        return ways.into_iter().next();
    }
    ways.into_iter().find(|w| match answers(w) {
        Ok(()) => true,
        Err(why) => {
            skipped(w, &why);
            false
        }
    })
}

/// The address that worked last for a PC, for the next questions.
#[derive(Debug, Clone, Copy)]
pub struct Kept {
    pub addr: SocketAddr,
    pub at: Instant,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(name: &str, ip: &str, mbit: Option<u32>) -> Adapter {
        Adapter {
            name: name.into(),
            ip: ip.parse().unwrap(),
            prefix: if ip.contains(':') { 64 } else { 24 },
            mbit,
            is_virtual: false,
        }
    }

    fn vpn(name: &str, ip: &str) -> Adapter {
        Adapter {
            is_virtual: true,
            ..card(name, ip, None)
        }
    }

    fn at(a: &[&str]) -> Vec<SocketAddr> {
        a.iter().map(|a| a.parse().unwrap()).collect()
    }

    /// Routes as a PC has them: the adapter in the same network, else the
    /// first one (its default route).
    fn order(addresses: &[&str], links: &str, adapters: &[Adapter]) -> Vec<String> {
        let to = |ip: IpAddr| {
            adapters
                .iter()
                .find(|a| a.reaches_directly(ip))
                .or_else(|| adapters.iter().find(|a| a.ip.is_ipv4() == ip.is_ipv4()))
                .map(|a| a.ip)
        };
        ways(&at(addresses), &parse_links(links), adapters, to)
            .iter()
            .map(|w| w.addr.to_string())
            .collect()
    }

    const OFFICE: &str = "192.0.2.5:7700";
    const FAST: &str = "198.51.100.5:7700";

    #[test]
    fn the_fastest_link_comes_first() {
        let mine = [
            card("Ethernet", "192.0.2.10", Some(1000)),
            card("Ethernet 2", "198.51.100.10", Some(10_000)),
        ];
        // An older gannet announces no speeds: this PC's own count.
        assert_eq!(order(&[OFFICE, FAST], "", &mine), [FAST, OFFICE]);
        let both = "192.0.2.5=1000,198.51.100.5=10000";
        assert_eq!(order(&[OFFICE, FAST], both, &mine), [FAST, OFFICE]);
        // The slower end counts.
        let slow_there = "192.0.2.5=1000,198.51.100.5=100";
        assert_eq!(order(&[OFFICE, FAST], slow_there, &mine), [OFFICE, FAST]);
        // Equally fast: as they were given.
        let same = "192.0.2.5=1000,198.51.100.5=1000";
        assert_eq!(order(&[OFFICE, FAST], same, &mine), [OFFICE, FAST]);
        assert_eq!(order(&[FAST, OFFICE], same, &mine), [FAST, OFFICE]);
        // Each once.
        assert_eq!(order(&[FAST, FAST], same, &mine), [FAST]);
    }

    #[test]
    fn what_virtual_adapters_claim_does_not_count() {
        // Even if one claimed a speed, it would come after a real card.
        let mut tunnel = vpn("VPN", "198.51.100.10");
        tunnel.mbit = Some(100_000);
        let mine = [card("Ethernet", "192.0.2.10", Some(100)), tunnel];
        assert_eq!(order(&[FAST, OFFICE], "", &mine), [OFFICE, FAST]);
        // Virtual at the other end (announced as 0): after a known one,
        // before a virtual one here.
        let mine = [
            card("Ethernet", "192.0.2.10", Some(1000)),
            card("Ethernet 2", "198.51.100.10", Some(10_000)),
            vpn("VPN", "203.0.113.10"),
        ];
        let links = "192.0.2.5=1000,198.51.100.5=0,203.0.113.5=10000";
        let third = "203.0.113.5:7700";
        assert_eq!(
            order(&[third, FAST, OFFICE], links, &mine),
            [OFFICE, FAST, third]
        );
    }

    #[test]
    fn a_router_on_the_way_comes_after_a_direct_link() {
        let mine = [
            card("Ethernet", "192.0.2.10", Some(10_000)),
            card("Ethernet 2", "198.51.100.10", Some(1000)),
        ];
        let far = "203.0.113.5:7700";
        let links = "203.0.113.5=10000,198.51.100.5=1000";
        assert_eq!(order(&[far, FAST], links, &mine), [FAST, far]);
    }

    #[test]
    fn loopback_and_this_pcs_own_addresses_come_last_or_not_at_all() {
        let mine = [
            card("Ethernet", "192.0.2.10", Some(1000)),
            // Many PCs have this same address on a virtual switch.
            vpn("vEthernet", "203.0.113.1"),
        ];
        let own = "203.0.113.1:7700";
        let lo = "127.0.0.1:7700";
        assert_eq!(order(&[lo, own, OFFICE], "", &mine), [OFFICE, own]);
        assert_eq!(order(&[lo], "", &mine), [lo]);
        // No adapter at all: still something to try, IPv4 first.
        let six = "[2001:db8::5]:7700";
        assert_eq!(order(&[six, OFFICE], "", &[]), [OFFICE, six]);
    }

    #[test]
    fn of_equal_ones_ipv4_comes_before_ipv6() {
        let mine = [
            card("Ethernet", "192.0.2.10", Some(1000)),
            card("Ethernet", "2001:db8::10", Some(1000)),
            card("Ethernet", "fe80::10", Some(1000)),
        ];
        let list = ["[fe80::5]:7700", "[2001:db8::5]:7700", OFFICE];
        assert_eq!(order(&list, "", &mine), [list[2], list[1], list[0]]);
    }

    #[test]
    fn announced_speeds_are_read_back_and_fit() {
        let mine = [
            card("Ethernet 2", "198.51.100.10", Some(10_000)),
            vpn("VPN", "203.0.113.10"),
            card("Ethernet", "fe80::10", Some(1000)),
        ];
        let all = links(&mine, None);
        let text = links_text(&all);
        assert_eq!(text, "198.51.100.10=10000,203.0.113.10=0");
        assert_eq!(parse_links(&text), all);
        let one = links(&mine, Some("203.0.113.10".parse().unwrap()));
        assert_eq!(links_text(&one), "203.0.113.10=0");
        assert!(parse_links("").is_empty());
        assert_eq!(parse_links("x,=,1.2.3=4,192.0.2.5=9,192.0.2.6=-1").len(), 1);
        let many: Links = (0..40)
            .map(|n| (format!("2001:db8::{n:x}").parse().unwrap(), 1000))
            .chain([("192.0.2.5".parse().unwrap(), 1000)])
            .collect();
        let text = links_text(&many);
        assert!(text.len() <= TXT_MOST && text.starts_with("192.0.2.5="));
        assert!(parse_links(&text).len() > 5);
    }

    #[test]
    fn the_next_one_is_tried_when_one_does_not_answer() {
        let mine = [
            card("Ethernet", "192.0.2.10", Some(1000)),
            card("Ethernet 2", "198.51.100.10", Some(10_000)),
        ];
        let to = |ip: IpAddr| {
            let a = mine.iter().find(|a| a.reaches_directly(ip))?;
            Some(a.ip)
        };
        let all = || ways(&at(&[OFFICE, FAST]), &Links::new(), &mine, to);
        let mut skipped = Vec::new();
        let used = first_that_answers(
            all(),
            |w| match w.addr.to_string() == FAST {
                true => Err("timed out".into()),
                false => Ok(()),
            },
            |w, why| skipped.push(format!("{w}: {why}")),
        );
        assert_eq!(used.unwrap().addr.to_string(), OFFICE);
        assert_eq!(
            skipped,
            ["198.51.100.5:7700 through Ethernet 2 (10 Gbit/s): timed out"]
        );
        let none = first_that_answers(all(), |_| Err("no".into()), |_, _| {});
        assert_eq!(none, None);
        // With one there is nothing to choose, so nothing is asked.
        let one = vec![all().remove(0)];
        let used = first_that_answers(one, |_| panic!("asked"), |_, _| {});
        assert_eq!(used.unwrap().addr.to_string(), FAST);
    }

    #[test]
    fn a_way_says_where_it_goes_and_how_fast() {
        let mine = [card("Ethernet 2", "198.51.100.10", Some(2500))];
        let way = |links: &str| {
            let local = |_| Some(mine[0].ip);
            ways(&at(&[FAST]), &parse_links(links), &mine, local)[0].to_string()
        };
        let there = "198.51.100.5:7700 through Ethernet 2";
        assert_eq!(way(""), format!("{there} (2.5 Gbit/s)"));
        assert_eq!(way("198.51.100.5=10000"), format!("{there} (2.5 Gbit/s)"));
        assert_eq!(
            way("198.51.100.5=100"),
            format!("{there} (2.5 Gbit/s, 100 Mbit/s at the other PC)")
        );
        assert_eq!(way("198.51.100.5=0"), format!("{there} (2.5 Gbit/s)"));
        let unknown = ways(&at(&[OFFICE]), &Links::new(), &[], |_| None);
        assert_eq!(unknown[0].to_string(), OFFICE);
    }
}
