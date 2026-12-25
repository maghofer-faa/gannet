//! The firewalls common on Linux, firewalld and ufw: whether one keeps other
//! PCs out, and opening what gannet needs in it.
//!
//! Looking never asks for a password. That is also why it can't always tell:
//! ufw shows its rules only to an administrator, and firewalld does so on some
//! systems ([`Closed::sure`]). Other systems have nothing to look at here.

use std::collections::BTreeSet;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Command, Stdio};

/// How other PCs find this one (mDNS).
pub const MDNS_PORT: u16 = 5353;

/// A firewall that is on and does not let other PCs reach gannet, or may not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Closed {
    /// "firewalld" or "ufw".
    pub firewall: &'static str,
    /// The port gannet listens on (TCP).
    pub port: u16,
    /// That port is closed.
    pub listening: bool,
    /// mDNS is closed.
    pub finding: bool,
    /// The rules say so. Otherwise they could not be read.
    pub sure: bool,
    /// The firewalld zones concerned.
    zones: Vec<Zone>,
}

/// A zone of firewalld, and what is closed in it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Zone {
    name: String,
    listening: bool,
    finding: bool,
}

/// Why the ports were not opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    /// The password was not given.
    Declined,
    /// Nothing on this desktop can ask for the password.
    CannotAsk,
    /// What the system or the firewall said.
    Failed(String),
}

impl Closed {
    /// ufw is on, with rules that can't be read.
    pub fn in_ufw(port: u16) -> Self {
        Self {
            firewall: "ufw",
            port,
            listening: true,
            finding: true,
            sure: false,
            zones: Vec::new(),
        }
    }

    /// firewalld is on. `zones`: each with whether gannet's port and mDNS are
    /// open in it. `None` when nothing is closed.
    pub fn in_firewalld(port: u16, sure: bool, zones: &[(&str, bool, bool)]) -> Option<Self> {
        let zones: Vec<_> = zones
            .iter()
            .map(|&(name, listening, finding)| Zone {
                name: name.to_owned(),
                listening: !listening,
                finding: !finding,
            })
            .filter(|z| z.listening || z.finding)
            .collect();
        (!zones.is_empty()).then(|| Self {
            firewall: "firewalld",
            port,
            listening: zones.iter().any(|z| z.listening),
            finding: zones.iter().any(|z| z.finding),
            sure,
            zones,
        })
    }

    /// What tells this apart from the same on another port, in another
    /// firewall or in other zones, without spaces.
    pub fn key(&self) -> String {
        let mut key = format!("{}:{}", self.firewall, self.port);
        for z in &self.zones {
            key.push(':');
            key.extend(z.name.chars().filter(|c| !c.is_whitespace()));
        }
        key
    }

    /// What is opened: "TCP 7700 and UDP 5353".
    pub fn ports(&self) -> String {
        let tcp = self.listening.then(|| format!("TCP {}", self.port));
        let udp = self.finding.then(|| format!("UDP {MDNS_PORT}"));
        let both: Vec<_> = tcp.into_iter().chain(udp).collect();
        both.join(" and ")
    }

    /// The commands that open them, as an administrator. They hold at once
    /// and after a restart.
    pub fn commands(&self) -> Vec<String> {
        if self.firewall == "ufw" {
            return vec![
                format!("ufw allow {}/tcp", self.port),
                format!("ufw allow {MDNS_PORT}/udp"),
            ];
        }
        let mut commands = Vec::new();
        for z in &self.zones {
            let zone = quoted(&z.name);
            let port = (z.listening).then(|| format!("--add-port={}/tcp", self.port));
            let mdns = (z.finding).then(|| "--add-service=mdns".to_owned());
            for add in port.into_iter().chain(mdns) {
                // Not `--reload` after the permanent one: that would drop
                // what others opened for the time being.
                commands.push(format!("firewall-cmd --permanent --zone={zone} {add}"));
                commands.push(format!("firewall-cmd --zone={zone} {add}"));
            }
        }
        commands
    }

    /// The commands to run in a terminal.
    pub fn for_terminal(&self) -> String {
        let lines: Vec<_> = (self.commands().iter())
            .map(|c| format!("sudo {c}\n"))
            .collect();
        lines.concat()
    }

    /// Open the ports. The desktop asks for an administrator's password once,
    /// so this waits for the user.
    pub fn open(&self) -> Result<(), OpenError> {
        // The desktop shows them when it asks.
        let script = self.commands().join(" && ");
        let out = system("pkexec")
            // Without a window to ask in, it would ask in the terminal gannet
            // was started from, where nobody looks.
            .args(["--disable-internal-agent", "/bin/sh", "-c", &script])
            .output();
        match out {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => Err(refusal(
                out.status.code(),
                &String::from_utf8_lossy(&out.stderr),
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(OpenError::CannotAsk),
            Err(e) => Err(OpenError::Failed(e.to_string())),
        }
    }
}

/// Look whether a firewall keeps other PCs from this one, which listens on
/// `listen`. `None`: not as far as known. Takes about a second where
/// firewalld runs.
pub fn check(listen: SocketAddr) -> Option<Closed> {
    if !cfg!(target_os = "linux") || listen.ip().is_loopback() {
        return None;
    }
    if let Some(active) = ask_firewalld(&["--get-active-zones"]) {
        return in_firewalld(listen, &active);
    }
    let conf = std::fs::read_to_string(Path::new("/etc/ufw/ufw.conf")).ok()?;
    ufw_is_on(&conf).then(|| Closed::in_ufw(listen.port()))
}

fn in_firewalld(listen: SocketAddr, active: &str) -> Option<Closed> {
    let default = ask_firewalld(&["--get-default-zone"])?;
    let zones = zones_of(&network_cards(listen), active, default.trim());
    let port = listen.port();
    if !may_read_firewalld() {
        let unknown: Vec<_> = (zones.iter()).map(|z| (z.as_str(), false, false)).collect();
        return Closed::in_firewalld(port, false, &unknown);
    }
    let known: Option<Vec<_>> = (zones.iter())
        .map(|z| {
            let rules = ask_firewalld(&[&format!("--zone={z}"), "--list-all"])?;
            let (listening, finding) = open_in_zone(&rules, port);
            Some((z.as_str(), listening, finding))
        })
        .collect();
    Closed::in_firewalld(port, true, &known?)
}

/// The network cards other PCs reach `listen` through.
fn network_cards(listen: SocketAddr) -> BTreeSet<String> {
    let mut adapters = crate::net::adapters().unwrap_or_default();
    if !listen.ip().is_unspecified() {
        adapters.retain(|a| a.ip == listen.ip());
    } else if adapters.iter().any(|a| !a.is_virtual) {
        // Not a VPN or the network of containers: what those let in is for
        // the user to say.
        adapters.retain(|a| !a.is_virtual);
    } else {
        // Such as a bridge, with the card behind it.
        let out = crate::net::local_address_to([192, 0, 2, 1].into());
        adapters.retain(|a| Some(a.ip) == out);
    }
    (adapters.iter())
        // An address label can follow the name: "eth0:1".
        .filter_map(|a| a.name.split(':').next().map(str::to_owned))
        .collect()
}

/// What `firewall-cmd` answers, if firewalld runs and lets this user ask.
fn ask_firewalld(args: &[&str]) -> Option<String> {
    let out = system("firewall-cmd")
        .env("LC_ALL", "C")
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether firewalld shows its rules to this user without a password.
/// Asking firewalld itself would bring up the question for it.
fn may_read_firewalld() -> bool {
    system("pkcheck")
        .args(["--action-id", "org.fedoraproject.FirewallD1.config.info"])
        .args(["--process", &std::process::id().to_string()])
        .output()
        .is_ok_and(|out| out.status.success())
}

/// A program of the system.
fn system(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .stdin(Stdio::null())
        // Of an AppImage: its libraries are not for the system's programs.
        .env_remove("LD_LIBRARY_PATH");
    command
}

/// The zones `cards` are in, given what `--get-active-zones` says. A card in
/// none is in the default zone, and so is a PC without a network now.
fn zones_of(cards: &BTreeSet<String>, active: &str, default: &str) -> BTreeSet<String> {
    let mut zone = "";
    let mut zones = BTreeSet::new();
    let mut found = BTreeSet::new();
    for line in active.lines() {
        if !line.starts_with(char::is_whitespace) {
            // "public", or "public (default)" since firewalld 2.
            zone = line.split_whitespace().next().unwrap_or_default();
        } else if let Some(list) = line.trim().strip_prefix("interfaces:") {
            for card in list.split_whitespace().filter(|c| cards.contains(*c)) {
                zones.insert(zone.to_owned());
                found.insert(card);
            }
        }
    }
    if found.len() < cards.len() || cards.is_empty() {
        zones.insert(default.to_owned());
    }
    zones
}

/// Whether TCP `port` and mDNS are open, by a zone's `--list-all`.
fn open_in_zone(rules: &str, port: u16) -> (bool, bool) {
    let value = |key: &str| {
        (rules.lines())
            .find_map(|l| l.trim().strip_prefix(key)?.strip_prefix(':'))
            .unwrap_or_default()
            .trim()
    };
    if value("target") == "ACCEPT" {
        return (true, true);
    }
    let open = |port: u16, protocol: &str| {
        value("ports").split_whitespace().any(|p| {
            let Some((range, proto)) = p.split_once('/') else {
                return false;
            };
            let (from, to) = range.split_once('-').unwrap_or((range, range));
            proto == protocol
                && matches!((from.parse(), to.parse()), (Ok(from), Ok(to))
                    if (from..=to).contains(&port))
        })
    };
    let mdns = value("services").split_whitespace().any(|s| s == "mdns");
    (open(port, "tcp"), mdns || open(MDNS_PORT, "udp"))
}

/// Whether ufw is switched on, by its `ufw.conf`.
fn ufw_is_on(conf: &str) -> bool {
    conf.lines()
        .filter_map(|l| l.trim().strip_prefix("ENABLED="))
        .next_back()
        .is_some_and(|v| v.trim_matches(['"', '\'', ' ']).eq_ignore_ascii_case("yes"))
}

/// Why `pkexec` did not run the commands, or what they said.
fn refusal(code: Option<i32>, said: &str) -> OpenError {
    if code == Some(126) {
        return OpenError::Declined;
    }
    if said.contains("No authentication agent found") {
        return OpenError::CannotAsk;
    }
    if said.contains("Not authorized") {
        let why = "the password was wrong, or that account is not an administrator's";
        return OpenError::Failed(why.into());
    }
    let line = said.lines().map(str::trim).find(|l| !l.is_empty());
    let why = line.unwrap_or("the system refused");
    let why = why
        .strip_prefix("Error executing command as another user: ")
        .unwrap_or(why);
    OpenError::Failed(why.trim_end_matches('.').to_owned())
}

/// `word` for a shell.
fn quoted(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|&n| n.to_owned()).collect()
    }

    /// As firewalld 2.1 answers, and 1.x (no "(default)").
    #[test]
    fn a_card_is_in_its_zone_or_the_default_one() {
        let active = "docker\n  interfaces: docker0\nhome\n  interfaces: wlan0 eth1\n\
                      public (default)\n  interfaces: eth0\n  sources: 10.0.0.0/8\n";
        let zones = |cards: &[&str]| zones_of(&set(cards), active, "public");
        assert_eq!(zones(&["wlan0"]), set(&["home"]));
        assert_eq!(zones(&["wlan0", "eth0"]), set(&["home", "public"]));
        assert_eq!(zones(&["wlan0", "eth7"]), set(&["home", "public"]));
        assert_eq!(zones(&[]), set(&["public"]));
        assert_eq!(zones_of(&set(&["eth0"]), "", "work"), set(&["work"]));
    }

    #[test]
    fn a_zones_rules_say_what_is_open() {
        let zone = |target: &str, services: &str, ports: &str| {
            format!(
                "public (default, active)\n  target: {target}\n  interfaces: eth0\n  sources: \n  \
                 services: {services}\n  ports: {ports}\n  protocols: \n  forward-ports: \n  \
                 source-ports: 7700/tcp\n  rich rules: \n"
            )
        };
        let open = |t, s, p| open_in_zone(&zone(t, s, p), 7700);
        assert_eq!(open("default", "dhcpv6-client ssh", ""), (false, false));
        assert_eq!(open("default", "mdns ssh", "7700/tcp"), (true, true));
        assert_eq!(open("default", "", "7700/udp 5353/tcp"), (false, false));
        // Fedora Workstation's own zone.
        let ranges = "1025-65535/udp 1025-65535/tcp";
        assert_eq!(open("default", "ssh", ranges), (true, true));
        assert_eq!(open("ACCEPT", "", ""), (true, true));
        assert_eq!(open("%%REJECT%%", "mdns", ""), (false, true));
    }

    #[test]
    fn only_what_is_closed_is_opened() {
        let zones = [("home", true, false), ("trusted", true, true)];
        let closed = Closed::in_firewalld(7701, true, &zones).unwrap();
        assert!(!closed.listening && closed.finding);
        assert_eq!(closed.ports(), "UDP 5353");
        assert_eq!(closed.key(), "firewalld:7701:home");
        assert_eq!(
            closed.for_terminal(),
            "sudo firewall-cmd --permanent --zone=home --add-service=mdns\n\
             sudo firewall-cmd --zone=home --add-service=mdns\n"
        );
        let closed = Closed::in_firewalld(7701, false, &[("my zone", false, true)]).unwrap();
        assert_eq!(
            closed.commands()[1],
            "firewall-cmd --zone='my zone' --add-port=7701/tcp"
        );
        assert_eq!(closed.key(), "firewalld:7701:myzone");
        assert_eq!(Closed::in_firewalld(7701, true, &zones[1..]), None);
        let ufw = Closed::in_ufw(7700);
        assert_eq!(ufw.ports(), "TCP 7700 and UDP 5353");
        assert_eq!(ufw.commands(), ["ufw allow 7700/tcp", "ufw allow 5353/udp"]);
    }

    #[test]
    fn ufw_says_in_its_file_whether_it_is_on() {
        assert!(ufw_is_on("# x\nENABLED=yes\nLOGLEVEL=low\n"));
        assert!(!ufw_is_on("# ENABLED=yes\nENABLED=no\n"));
        assert!(!ufw_is_on(""));
    }

    #[test]
    fn a_refusal_says_why() {
        let no_agent = "Error executing command as another user: No authentication agent found.\n";
        assert_eq!(refusal(Some(127), no_agent), OpenError::CannotAsk);
        let dismissed = "Error executing command as another user: Request dismissed\n";
        assert_eq!(refusal(Some(126), dismissed), OpenError::Declined);
        let wrong = "Error executing command as another user: Not authorized\n\nThis incident";
        assert!(matches!(
            refusal(Some(127), wrong),
            OpenError::Failed(why) if why.starts_with("the password was wrong")
        ));
        assert_eq!(
            refusal(Some(112), "Error: INVALID_ZONE: x\n"),
            OpenError::Failed("Error: INVALID_ZONE: x".into())
        );
    }

    #[test]
    fn a_pc_that_only_listens_to_itself_needs_nothing() {
        assert_eq!(check(([127, 0, 0, 1], 7700).into()), None);
    }
}
