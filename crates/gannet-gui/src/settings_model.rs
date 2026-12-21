//! What the Settings sheet edits and says, without GPUI: the values it sends
//! with UpdateSettings, why a save failed and how to apply a change that
//! needs a restart. Unit-tested directly.

use gannet_api::SettingField;
use gannet_api::v1::{AgentInfo, AgentSettings, Export, UpdateSettingsResponse};

/// The service name `gannet-agent service install` uses unless told another.
const DEFAULT_SERVICE: &str = "gannet-agent";

/// One export row as typed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportRow {
    /// Name receivers ask for.
    pub name: String,
    /// Folder on this PC.
    pub path: String,
    /// Who may see it (`ExportAudience`; 0 for a new row: trusted PCs).
    pub audience: i32,
    /// The chosen PCs, for `EXPORT_DEVICES` (kept as they are).
    pub devices: Vec<String>,
}

/// How an export's audience reads in Settings.
pub fn audience_label(audience: i32) -> &'static str {
    use gannet_api::v1::ExportAudience;
    match ExportAudience::try_from(audience).unwrap_or(ExportAudience::Unspecified) {
        ExportAudience::ExportAnyone => "Anyone",
        ExportAudience::ExportDevices => "Chosen PCs",
        // A new export is for trusted PCs, as the agent makes it.
        ExportAudience::ExportTrusted | ExportAudience::Unspecified => "Trusted PCs",
    }
}

/// The settings as the sheet holds them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SettingsValues {
    /// The name people see for this PC; empty: its two words.
    pub device_name: String,
    /// Sender address; empty: receive only.
    pub listen: String,
    /// Exports, in the order shown.
    pub exports: Vec<ExportRow>,
    /// Accounts (or a group) allowed to use the agent, in the order shown.
    pub allowed_users: Vec<String>,
    /// Where accepted files go; empty: Downloads/gannet.
    pub receive_folder: String,
    /// Ask where to put each accepted offer.
    pub ask_receive_folder: bool,
}

impl SettingsValues {
    /// The values of the agent's settings file.
    pub fn from_api(s: &AgentSettings) -> Self {
        Self {
            device_name: s.device_name.clone(),
            listen: s.listen.clone(),
            exports: s
                .exports
                .iter()
                .map(|e| ExportRow {
                    name: e.name.clone(),
                    path: e.path.clone(),
                    audience: e.audience,
                    devices: e.devices.clone(),
                })
                .collect(),
            allowed_users: s.allowed_users.clone(),
            receive_folder: s.receive_folder.clone(),
            ask_receive_folder: s.ask_receive_folder,
        }
    }

    /// The UpdateSettings request. Rows keep their positions, so a refusal
    /// that names row N is about the Nth row shown; surrounding spaces,
    /// which the agent refuses or drops, are trimmed.
    pub fn request(&self) -> AgentSettings {
        AgentSettings {
            device_name: self.device_name.trim().to_owned(),
            listen: self.listen.trim().to_owned(),
            exports: self
                .exports
                .iter()
                .map(|e| Export {
                    name: e.name.trim().to_owned(),
                    path: e.path.trim().to_owned(),
                    // Unspecified (a new row): trusted PCs only.
                    audience: e.audience,
                    devices: e.devices.clone(),
                })
                .collect(),
            allowed_users: self
                .allowed_users
                .iter()
                .map(|u| u.trim().to_owned())
                .collect(),
            receive_folder: self.receive_folder.trim().to_owned(),
            ask_receive_folder: self.ask_receive_folder,
            ..Default::default()
        }
    }
}

/// Why a save did not happen, and which field it is about when the agent
/// said so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveError {
    /// The refused field, if the agent named one.
    pub field: Option<SettingField>,
    /// The agent's message (or why it could not be asked).
    pub message: String,
}

impl SaveError {
    /// A failure that is not about one field.
    pub fn general(message: impl Into<String>) -> Self {
        Self {
            field: None,
            message: message.into(),
        }
    }
}

/// What a save came to.
pub type SaveResult = Result<UpdateSettingsResponse, SaveError>;

/// For a saved change that only applies after a restart: the agent's
/// reason and how to restart it, for the agent described by `info`.
pub fn restart_note(saved: &UpdateSettingsResponse, info: Option<&AgentInfo>) -> Option<String> {
    if !saved.restart_needed {
        return None;
    }
    let why = sentence(&saved.message);
    let how = restart_how(info);
    Some(if why.is_empty() {
        format!("Restart the agent to apply this. {how}")
    } else {
        format!("{why} {how}")
    })
}

/// How to restart the agent: the service commands for a service, else the
/// console program.
pub fn restart_how(info: Option<&AgentInfo>) -> String {
    match info.map(|i| i.service.as_str()).filter(|s| !s.is_empty()) {
        Some(name) => {
            let name_arg = if name == DEFAULT_SERVICE {
                String::new()
            } else {
                format!(" --name {name}")
            };
            format!(
                "The agent runs as the Windows service {name}. In a command prompt run as \
                 administrator, run \"gannet-agent service stop{name_arg}\", then \
                 \"gannet-agent service start{name_arg}\"."
            )
        }
        None => "Stop gannet-agent (Ctrl+C in its window) and start it again.".to_owned(),
    }
}

/// The read-only facts about how the agent runs, as (label, value) pairs.
pub fn service_facts(info: &AgentInfo) -> Vec<(&'static str, String)> {
    // An agent from before these fields reports no account.
    let old = info.account.is_empty() && info.service.is_empty();
    let runs_as = if !info.service.is_empty() {
        format!("Windows service {}", info.service)
    } else if old {
        "Unknown (the agent is older than this program)".to_owned()
    } else {
        "Console program".to_owned()
    };
    let or_unknown = |s: &str| {
        if s.is_empty() {
            "Unknown".to_owned()
        } else {
            s.to_owned()
        }
    };
    let log = if !info.log_path.is_empty() {
        info.log_path.clone()
    } else if old {
        "Unknown".to_owned()
    } else {
        "In the agent's console window".to_owned()
    };
    vec![
        ("Runs as", runs_as),
        ("Account", or_unknown(&info.account)),
        ("State folder", or_unknown(&info.state_dir)),
        ("Settings file", or_unknown(&info.settings_path)),
        ("Log", log),
    ]
}

/// How this PC is named, for the Settings sheet: the name others see, its
/// two words and its short code. `None` from an agent before identities.
pub fn this_pc(info: &AgentInfo) -> Option<(String, String, String)> {
    let fp = gannet_api::identity::parse_fingerprint(&info.fingerprint)?;
    let words = info.device_words.clone();
    let shown = if info.device_name.is_empty() {
        words.clone()
    } else {
        info.device_name.clone()
    };
    Some((shown, words, gannet_api::identity::short_code(&fp)))
}

/// A suggested export name for a picked folder: its last component.
pub fn folder_name(path: &str) -> String {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim_end_matches(':')
        .to_owned()
}

/// `text` with a capital first letter and a full stop.
pub fn sentence(text: &str) -> String {
    let text = text.trim();
    let mut c = text.chars();
    let mut out: String = match c.next() {
        Some(first) => first.to_uppercase().chain(c).collect(),
        None => return String::new(),
    };
    if !out.ends_with('.') {
        out.push('.');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_keeps_row_positions_and_trims() {
        let v = SettingsValues {
            device_name: " Scanner room ".into(),
            listen: " 0.0.0.0:7700 ".into(),
            exports: vec![
                ExportRow {
                    name: "reel ".into(),
                    path: " /reel".into(),
                    audience: gannet_api::v1::ExportAudience::ExportAnyone as i32,
                    ..Default::default()
                },
                ExportRow::default(),
            ],
            allowed_users: vec!["".into(), " OFFICE\\anna".into()],
            receive_folder: " D:/in ".into(),
            ask_receive_folder: true,
        };
        let r = v.request();
        assert_eq!(r.receive_folder, "D:/in");
        assert_eq!(
            r.exports[0].audience,
            gannet_api::v1::ExportAudience::ExportAnyone as i32
        );
        assert_eq!(audience_label(r.exports[0].audience), "Anyone");
        assert_eq!(audience_label(0), "Trusted PCs", "a new row");
        assert!(r.ask_receive_folder);
        assert_eq!(r.device_name, "Scanner room");
        assert_eq!(r.listen, "0.0.0.0:7700");
        assert_eq!(
            (r.exports[0].name.as_str(), r.exports[0].path.as_str()),
            ("reel", "/reel")
        );
        assert_eq!(
            r.exports.len(),
            2,
            "an empty row is sent, so the agent names it"
        );
        assert_eq!(r.allowed_users, ["", "OFFICE\\anna"]);
        assert_eq!(SettingsValues::from_api(&r).exports[0].name, "reel");
    }

    #[test]
    fn a_restart_note_says_how_to_restart_this_agent() {
        let saved = UpdateSettingsResponse {
            restart_needed: true,
            message: "Listening on 0.0.0.0:7701 starts after a restart (now 0.0.0.0:7700).".into(),
            ..Default::default()
        };
        let service = AgentInfo {
            service: "gannet-agent".into(),
            ..Default::default()
        };
        let note = restart_note(&saved, Some(&service)).unwrap();
        assert!(note.starts_with("Listening on 0.0.0.0:7701"), "{note}");
        assert!(
            note.contains("\"gannet-agent service stop\", then \"gannet-agent service start\""),
            "{note}"
        );
        assert!(note.contains("administrator"), "{note}");
        let other = AgentInfo {
            service: "gannet-b".into(),
            ..Default::default()
        };
        assert!(
            restart_note(&saved, Some(&other))
                .unwrap()
                .contains("service stop --name gannet-b")
        );
        assert!(restart_note(&saved, None).unwrap().contains("Ctrl+C"));
        let applied = UpdateSettingsResponse {
            message: "Exports apply now.".into(),
            ..Default::default()
        };
        assert_eq!(restart_note(&applied, Some(&service)), None);
    }

    #[test]
    fn service_facts_cover_service_console_and_older_agents() {
        let svc = AgentInfo {
            service: "gannet-agent".into(),
            account: "SYSTEM".into(),
            state_dir: r"C:\ProgramData\gannet".into(),
            settings_path: r"C:\ProgramData\gannet\settings.toml".into(),
            log_path: r"C:\ProgramData\gannet\logs\agent.log".into(),
            ..Default::default()
        };
        let facts = service_facts(&svc);
        let labels: Vec<&str> = facts.iter().map(|(l, _)| *l).collect();
        assert_eq!(
            labels,
            ["Runs as", "Account", "State folder", "Settings file", "Log"]
        );
        assert_eq!(facts[0].1, "Windows service gannet-agent");
        assert_eq!(facts[4].1, r"C:\ProgramData\gannet\logs\agent.log");
        let console = AgentInfo {
            account: "PC1\\alex".into(),
            ..Default::default()
        };
        assert_eq!(service_facts(&console)[0].1, "Console program");
        assert_eq!(
            service_facts(&console)[4].1,
            "In the agent's console window"
        );
        let old = service_facts(&AgentInfo::default());
        assert!(old[0].1.starts_with("Unknown"));
    }

    #[test]
    fn a_picked_folder_suggests_its_name() {
        assert_eq!(folder_name(r"E:\scans\reel1\"), "reel1");
        assert_eq!(folder_name("/mnt/scans"), "scans");
        assert_eq!(folder_name(r"E:\"), "E");
        assert_eq!(sentence("export x: missing"), "Export x: missing.");
    }
}
