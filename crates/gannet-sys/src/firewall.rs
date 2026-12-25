//! The firewalls common on Linux, firewalld and ufw: whether one keeps other
//! PCs out, and opening what gannet needs in it.
//!
//! Looking never asks for a password. That is also why it can't always tell
//! ([`Closed::sure`]): ufw shows its rules only to an administrator, and so
//! does firewalld on some systems. Of those, some let everybody read the
//! rules that firewalld has saved. Other systems have nothing to look at here.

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
    let ask = may_read_firewalld();
    let mut sure = ask;
    let open: Vec<_> = (zones.iter())
        .map(|z| {
            let rules = if ask {
                ask_firewalld(&[&format!("--zone={z}"), "--list-all"]).map(|r| Rules::listed(&r))
            } else {
                saved_zone(z).map(|r| Rules::saved(&r))
            };
            // Not known: as if closed, but not for sure. Nor is it with the
            // saved rules: what is open until the next restart isn't there.
            sure &= rules.is_some();
            let rules = rules.unwrap_or_default();
            (
                z.as_str(),
                rules.open(port, "tcp"),
                rules.has_mdns() || rules.open(MDNS_PORT, "udp"),
            )
        })
        .collect();
    Closed::in_firewalld(port, sure, &open)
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

/// The file of a firewalld zone, where this user may read it.
fn saved_zone(name: &str) -> Option<String> {
    if name.contains('/') {
        return None;
    }
    // Only zones that were changed are in the first one.
    let read = |dir: &str| std::fs::read_to_string(format!("{dir}/{name}.xml"));
    match read("/etc/firewalld/zones") {
        Err(e) if e.kind() == io::ErrorKind::NotFound => read("/usr/lib/firewalld/zones").ok(),
        saved => saved.ok(),
    }
}

/// What a zone of firewalld lets in, as far as it matters here.
#[derive(Debug, Default)]
struct Rules {
    everything: bool,
    services: Vec<String>,
    /// Ports or ranges of them ("7700", "1025-65535"), and the protocol.
    ports: Vec<(String, String)>,
}

impl Rules {
    /// By the zone's `--list-all`.
    fn listed(text: &str) -> Self {
        let value = |key: &str| {
            (text.lines())
                .find_map(|l| l.trim().strip_prefix(key)?.strip_prefix(':'))
                .unwrap_or_default()
                .trim()
        };
        Self {
            everything: value("target") == "ACCEPT",
            services: (value("services").split_whitespace())
                .map(str::to_owned)
                .collect(),
            ports: (value("ports").split_whitespace())
                .filter_map(|p| p.split_once('/'))
                .map(|(port, protocol)| (port.to_owned(), protocol.to_owned()))
                .collect(),
        }
    }

    /// By the zone's file.
    fn saved(xml: &str) -> Self {
        let mut rules = Self::default();
        // A rich rule has ports and services too, and may refuse them.
        let mut in_rule = false;
        let mut rest = xml;
        while let Some(start) = rest.find('<') {
            rest = &rest[start..];
            let end = if rest.starts_with("<!--") { "-->" } else { ">" };
            let Some((tag, after)) = rest.split_once(end) else {
                break;
            };
            rest = after;
            let name = tag[1..]
                .split(|c: char| c.is_whitespace() || c == '/')
                .next();
            match name {
                Some("rule") => in_rule = !tag.ends_with('/'),
                // "</rule": nothing before the slash.
                Some("") if tag == "</rule" => in_rule = false,
                _ if in_rule => {}
                Some("zone") => {
                    rules.everything = attribute(tag, "target").as_deref() == Some("ACCEPT");
                }
                Some("service") => rules.services.extend(attribute(tag, "name")),
                Some("port") => {
                    rules
                        .ports
                        .extend(attribute(tag, "port").zip(attribute(tag, "protocol")));
                }
                _ => {}
            }
        }
        rules
    }

    fn has_mdns(&self) -> bool {
        self.everything || self.services.iter().any(|s| s == "mdns")
    }

    fn open(&self, port: u16, protocol: &str) -> bool {
        self.everything
            || self.ports.iter().any(|(range, p)| {
                let (from, to) = range.split_once('-').unwrap_or((range, range));
                p == protocol
                    && matches!((from.parse(), to.parse()), (Ok(from), Ok(to))
                        if (from..=to).contains(&port))
            })
    }
}

/// The value of `name` in an XML tag.
fn attribute(tag: &str, name: &str) -> Option<String> {
    tag.split_whitespace().find_map(|part| {
        let value = part.strip_prefix(name)?.strip_prefix('=')?;
        let quote = value.chars().next().filter(|c| "\"'".contains(*c))?;
        Some(value[1..].split_once(quote)?.0.to_owned())
    })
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
        let open = |t, s, p| {
            let rules = Rules::listed(&zone(t, s, p));
            let mdns = rules.has_mdns() || rules.open(MDNS_PORT, "udp");
            (rules.open(7700, "tcp"), mdns)
        };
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
    fn a_zones_file_says_what_is_saved() {
        let rules = Rules::saved(
            r#"<?xml version="1.0" encoding="utf-8"?>
<zone>
  <short>Public</short>
  <!-- <port port="1-65535" protocol="tcp"/> -->
  <service name="ssh"/>
  <port port="7700" protocol="tcp"/>
  <port protocol='udp' port='5353-5355' />
  <source-port port="7705" protocol="tcp"/>
  <rule family="ipv4">
    <port port="7701" protocol="tcp"/>
    <reject/>
  </rule>
  <port port="7702" protocol="tcp"/>
</zone>"#,
        );
        assert!(rules.open(7700, "tcp") && rules.open(7702, "tcp"));
        assert!(rules.open(5353, "udp") && !rules.has_mdns());
        for closed in [22, 7701, 7705, 5353] {
            assert!(!rules.open(closed, "tcp"), "{closed}");
        }
        assert_eq!(rules.services, ["ssh"]);
        let trusted = Rules::saved(r#"<zone target="ACCEPT"><short>Trusted</short></zone>"#);
        assert!(trusted.open(7700, "tcp") && trusted.has_mdns());
        let mdns = Rules::saved(r#"<zone version="1"><service name="mdns"/></zone>"#);
        assert!(mdns.has_mdns() && !mdns.open(7700, "tcp"));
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
