//! The network adapters of this PC: their addresses and how fast each is.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};

/// An address of this PC, on an adapter that is up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adapter {
    /// The adapter's name, as the system shows it: "Ethernet 2", "eth0".
    pub name: String,
    /// The address.
    pub ip: IpAddr,
    /// How many of its leading bits are the network's.
    pub prefix: u8,
    /// Its link speed in Mbit/s, for a cabled network card. `None` for
    /// anything else (VPN, virtual switch, bridge, Wi-Fi): what those claim
    /// says little about how fast they are.
    pub mbit: Option<u32>,
    /// It is not a real network card, as far as known.
    pub is_virtual: bool,
}

impl Adapter {
    /// Whether `ip` is in this address's own network, so that no router is
    /// on the way.
    pub fn reaches_directly(&self, ip: IpAddr) -> bool {
        match (self.ip, ip) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                let shift = 32u32.saturating_sub(self.prefix.into());
                let net = |x: Ipv4Addr| u32::from(x).checked_shr(shift).unwrap_or(0);
                self.prefix > 0 && net(a) == net(b)
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                let shift = 128u32.saturating_sub(self.prefix.into());
                let net = |x: Ipv6Addr| u128::from(x).checked_shr(shift).unwrap_or(0);
                self.prefix > 0 && net(a) == net(b)
            }
            _ => false,
        }
    }
}

/// The addresses of this PC's adapters that are up, without loopback.
pub fn adapters() -> io::Result<Vec<Adapter>> {
    Ok(if_addrs::get_if_addrs()?
        .into_iter()
        .filter(|i| i.is_oper_up() && !i.is_loopback())
        .map(|i| {
            let link = sys::link(&i);
            Adapter {
                ip: i.ip(),
                prefix: match &i.addr {
                    if_addrs::IfAddr::V4(a) => a.prefixlen,
                    if_addrs::IfAddr::V6(a) => a.prefixlen,
                },
                mbit: link.mbit.filter(|m| *m > 0 && !link.is_virtual),
                is_virtual: link.is_virtual,
                name: i.name,
            }
        })
        .collect())
}

/// The address of this PC that a connection to `ip` leaves from, as the
/// system's routes are now. Nothing is sent.
pub fn local_address_to(ip: IpAddr) -> Option<IpAddr> {
    let any: IpAddr = match ip {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = UdpSocket::bind((any, 0)).ok()?;
    // Connecting a UDP socket only picks the route.
    socket.connect((ip, 9)).ok()?;
    let local = socket.local_addr().ok()?.ip();
    (!local.is_unspecified()).then_some(local)
}

/// What the system says about an adapter.
struct Link {
    mbit: Option<u32>,
    is_virtual: bool,
}

#[cfg(windows)]
mod sys {
    use super::Link;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetIfEntry2, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, MIB_IF_ROW2,
    };

    /// `InterfaceAndOperStatusFlags`: a network card, with a socket for a
    /// cable (or an antenna).
    const HARDWARE: u8 = 1;
    const CONNECTOR: u8 = 1 << 2;

    pub fn link(i: &if_addrs::Interface) -> Link {
        let unknown = Link {
            mbit: None,
            is_virtual: true,
        };
        let Some(index) = i.index else {
            return unknown;
        };
        let mut row = MIB_IF_ROW2 {
            InterfaceIndex: index,
            ..Default::default()
        };
        // SAFETY: `row` is a valid, initialized MIB_IF_ROW2 that lives
        // through the call; its index says which adapter to fill it for.
        if unsafe { GetIfEntry2(&raw mut row) } != 0 {
            return unknown;
        }
        let flags = row.InterfaceAndOperStatusFlags._bitfield;
        let card = flags & HARDWARE != 0 && flags & CONNECTOR != 0;
        let speed = row.TransmitLinkSpeed.min(row.ReceiveLinkSpeed);
        Link {
            mbit: (card && row.Type == IF_TYPE_ETHERNET_CSMACD)
                .then(|| u32::try_from(speed / 1_000_000).ok())
                .flatten(),
            is_virtual: !(card && matches!(row.Type, IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211)),
        }
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use super::Link;
    use std::path::Path;

    pub fn link(i: &if_addrs::Interface) -> Link {
        // An address label can follow the name: "eth0:1".
        let name = i.name.split(':').next().unwrap_or_default();
        let dir = Path::new("/sys/class/net").join(name);
        // Only a real card has a device behind it.
        let card = !name.is_empty() && dir.join("device").exists();
        let wireless = dir.join("wireless").exists() || dir.join("phy80211").exists();
        Link {
            // -1 where the driver does not know.
            mbit: (card && !wireless)
                .then(|| std::fs::read_to_string(dir.join("speed")).ok())
                .flatten()
                .and_then(|s| s.trim().parse().ok()),
            is_virtual: !card,
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod sys {
    use super::Link;

    /// Speeds are not read here; a Mac's own cards are en0, en1 and so on.
    pub fn link(i: &if_addrs::Interface) -> Link {
        Link {
            mbit: None,
            is_virtual: !i.name.starts_with("en"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ip: &str, prefix: u8) -> Adapter {
        Adapter {
            name: "Ethernet".into(),
            ip: ip.parse().unwrap(),
            prefix,
            mbit: None,
            is_virtual: false,
        }
    }

    #[test]
    fn the_same_network_is_told_by_the_prefix() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let a = at("192.0.2.10", 24);
        assert!(a.reaches_directly(ip("192.0.2.200")));
        assert!(!a.reaches_directly(ip("198.51.100.1")));
        assert!(!a.reaches_directly(ip("2001:db8::1")));
        assert!(at("192.0.2.10", 32).reaches_directly(ip("192.0.2.10")));
        assert!(!at("192.0.2.10", 32).reaches_directly(ip("192.0.2.11")));
        assert!(!at("192.0.2.10", 0).reaches_directly(ip("192.0.2.11")));
        let six = at("2001:db8:0:1::5", 64);
        assert!(six.reaches_directly(ip("2001:db8:0:1::9")));
        assert!(!six.reaches_directly(ip("2001:db8:0:2::9")));
    }

    #[test]
    fn the_adapters_of_this_pc_are_listed_without_loopback() {
        for a in adapters().unwrap() {
            assert!(!a.ip.is_loopback(), "{a:?}");
            assert!(!a.name.is_empty(), "{a:?}");
            assert!(a.mbit.is_none() || !a.is_virtual, "{a:?}");
            assert_ne!(a.mbit, Some(0));
            assert!(a.reaches_directly(a.ip));
        }
    }

    #[test]
    fn loopback_is_reached_from_loopback() {
        let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        assert_eq!(local_address_to(lo), Some(lo));
    }
}
