//! The agent's settings file (`settings.toml`): what it exports and where it
//! listens. Command-line `--listen` / `--export` win over it for one run and
//! are never written to it.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::ToSocketAddrs as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// File name inside the state directory.
pub const FILE_NAME: &str = "settings.toml";

/// Contents of the settings file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// The name people see for this PC; none: its two words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Sender address such as `0.0.0.0:7700`; none: receive only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listen: Option<String>,
    /// `false`: this PC was made invisible (it keeps its listen address but
    /// does not listen or announce itself). Unset: visible when `listen`
    /// is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visible: Option<bool>,
    /// Exported folders by name.
    pub exports: BTreeMap<String, PathBuf>,
    /// Who may see each export. An export not listed here is open to
    /// anyone on the network, as every export was before trusted devices.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub audiences: BTreeMap<String, AudienceSetting>,
    /// Users allowed to use the agent's API. Not enforced yet.
    pub allowed_users: Vec<String>,
    /// Where accepted drops go (a folder per sending PC); none: the
    /// default, [`default_receive_folder`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receive_folder: Option<PathBuf>,
    /// Ask where to put each accepted drop.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ask_receive_folder: bool,
    /// `false`: the PC may go to sleep by itself while files are copied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_awake: Option<bool>,
    /// Only copy to and from other PCs encrypted. Off, a copy is encrypted
    /// if the other PC has it on.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub encrypt: bool,
}

/// Downloads/gannet in the home folder of the account the agent runs as.
pub fn default_receive_folder() -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join("Downloads").join("gannet")
}

impl Settings {
    /// Where accepted drops go.
    pub fn receive_folder(&self) -> PathBuf {
        self.receive_folder
            .clone()
            .unwrap_or_else(default_receive_folder)
    }
}

/// Who may see an export, as the settings file says it: `"anyone"`,
/// `"trusted"`, or a list of device fingerprints (hex).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AudienceSetting {
    /// Anyone on the network, or all trusted devices.
    Group(AudienceGroup),
    /// Only these devices, by fingerprint.
    Devices(Vec<String>),
}

/// The two named audiences.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudienceGroup {
    /// Anyone who can reach this PC, older agents included.
    Anyone,
    /// The devices this PC trusts.
    Trusted,
}

impl AudienceSetting {
    /// For the sender. A fingerprint that is not 64 hex digits is an error.
    pub fn to_core(&self) -> Result<gannet_core::sender::Audience, String> {
        use gannet_core::sender::Audience;
        Ok(match self {
            Self::Group(AudienceGroup::Anyone) => Audience::Anyone,
            Self::Group(AudienceGroup::Trusted) => Audience::Trusted,
            Self::Devices(list) => Audience::Devices(
                list.iter()
                    .map(|fp| {
                        gannet_api::identity::parse_fingerprint(fp)
                            .ok_or_else(|| format!("{fp:?} is not a device fingerprint"))
                    })
                    .collect::<Result<_, _>>()?,
            ),
        })
    }
}

/// Audiences of the exports in `exports`, for the sender. Entries for
/// exports that do not exist are left out; a broken one makes that export
/// trusted-only, never open.
pub fn resolve_audiences(
    exports: &BTreeMap<String, PathBuf>,
    audiences: &BTreeMap<String, AudienceSetting>,
) -> std::collections::HashMap<String, gannet_core::sender::Audience> {
    audiences
        .iter()
        .filter(|(name, _)| exports.contains_key(*name))
        .map(|(name, a)| {
            (
                name.clone(),
                a.to_core()
                    .unwrap_or(gannet_core::sender::Audience::Trusted),
            )
        })
        .collect()
}

/// Why settings could not be read, written or accepted.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// The file exists but cannot be read.
    #[error("cannot read {path}: {source}")]
    Read {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: std::io::Error,
    },
    /// The file is not valid settings TOML.
    #[error("{path} is not a valid settings file: {source}")]
    Parse {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: toml::de::Error,
    },
    /// Writing the file failed.
    #[error("cannot save {path}: {source}")]
    Write {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: std::io::Error,
    },
    /// A value was refused; the message says which and why.
    #[error("{0}")]
    Invalid(String),
}

impl Settings {
    /// Read `path`. A missing file is the default settings.
    pub fn load(path: &Path) -> Result<Self, SettingsError> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(SettingsError::Read {
                    path: path.into(),
                    source,
                });
            }
        };
        toml::from_str(&text).map_err(|source| SettingsError::Parse {
            path: path.into(),
            source,
        })
    }

    /// Write to `path` atomically: a temporary file next to it, synced to
    /// disk, then renamed over the old file, so a crash leaves either the old
    /// or the new settings, never half of them.
    pub fn save(&self, path: &Path) -> Result<(), SettingsError> {
        let err = |source| SettingsError::Write {
            path: path.into(),
            source,
        };
        let text = toml::to_string_pretty(self)
            .map_err(|e| SettingsError::Invalid(format!("cannot encode settings: {e}")))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(err)?;
        }
        let tmp = path.with_extension("toml.tmp");
        {
            let mut f = std::fs::File::create(&tmp).map_err(err)?;
            f.write_all(text.as_bytes()).map_err(err)?;
            f.sync_all().map_err(err)?;
        }
        std::fs::rename(&tmp, path).map_err(err)?;
        // Make the rename itself durable (Unix; NTFS journals it).
        #[cfg(unix)]
        if let Some(dir) = path.parent() {
            std::fs::File::open(dir)
                .and_then(|d| d.sync_all())
                .map_err(err)?;
        }
        Ok(())
    }
}

/// Check one export: a usable name and an existing folder. Returns the
/// folder's canonical path, which the sender reads from.
pub fn check_export(name: &str, path: &Path) -> Result<PathBuf, SettingsError> {
    if name.trim().is_empty() {
        return Err(SettingsError::Invalid("an export name is empty".into()));
    }
    if name.contains(['/', '\\']) || name != name.trim() {
        return Err(SettingsError::Invalid(format!(
            "export name {name:?} must not contain slashes or surrounding spaces"
        )));
    }
    let canonical = std::fs::canonicalize(path)
        .map_err(|e| SettingsError::Invalid(format!("export {name}: {} {e}", path.display())))?;
    if !canonical.is_dir() {
        return Err(SettingsError::Invalid(format!(
            "export {name}: {} is not a folder",
            path.display()
        )));
    }
    Ok(canonical)
}

/// Check a list of exports as given by a client: names unique and every
/// export valid. Returns them by name, with the paths as given.
pub fn check_exports(
    list: impl IntoIterator<Item = (String, PathBuf)>,
) -> Result<BTreeMap<String, PathBuf>, SettingsError> {
    let mut out = BTreeMap::new();
    for (name, path) in list {
        check_export(&name, &path)?;
        if out.insert(name.clone(), path).is_some() {
            return Err(SettingsError::Invalid(format!(
                "export name {name:?} is used twice"
            )));
        }
    }
    Ok(out)
}

/// Canonical paths of valid exports, for the sender.
pub fn resolve_exports(
    exports: &BTreeMap<String, PathBuf>,
) -> Result<std::collections::HashMap<String, PathBuf>, SettingsError> {
    exports
        .iter()
        .map(|(name, path)| Ok((name.clone(), check_export(name, path)?)))
        .collect()
}

/// Check a listen address: `host:port` that resolves.
pub fn check_listen(addr: &str) -> Result<(), SettingsError> {
    match addr.to_socket_addrs().map(|mut a| a.next()) {
        Ok(Some(_)) => Ok(()),
        _ => Err(SettingsError::Invalid(format!(
            "listen address {addr:?} is not host:port, e.g. 0.0.0.0:7700"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_default_and_saved_settings_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state").join(FILE_NAME);
        assert_eq!(Settings::load(&path).unwrap(), Settings::default());
        let s = Settings {
            name: Some("Scanner room".into()),
            listen: Some("0.0.0.0:7700".into()),
            visible: Some(false),
            exports: [
                ("scans".to_string(), tmp.path().to_path_buf()),
                ("grades".to_string(), tmp.path().to_path_buf()),
                ("edit".to_string(), tmp.path().to_path_buf()),
            ]
            .into(),
            audiences: [
                (
                    "grades".to_string(),
                    AudienceSetting::Group(AudienceGroup::Trusted),
                ),
                (
                    "edit".to_string(),
                    AudienceSetting::Devices(vec!["ab".repeat(32)]),
                ),
            ]
            .into(),
            allowed_users: vec![],
            receive_folder: Some(tmp.path().join("in")),
            ask_receive_folder: true,
            keep_awake: Some(false),
            encrypt: true,
        };
        s.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("grades = \"trusted\""), "{text}");
        assert_eq!(Settings::load(&path).unwrap(), s);
        assert!(!path.with_extension("toml.tmp").exists());
        // Saving again replaces the file.
        let s2 = Settings {
            listen: None,
            ..s.clone()
        };
        s2.save(&path).unwrap();
        assert_eq!(Settings::load(&path).unwrap(), s2);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[exports]"), "{text}");
    }

    #[test]
    fn a_broken_file_is_an_error_not_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(FILE_NAME);
        std::fs::write(&path, "listen = [").unwrap();
        assert!(matches!(
            Settings::load(&path),
            Err(SettingsError::Parse { .. })
        ));
        std::fs::write(&path, "colour = \"blue\"").unwrap();
        assert!(Settings::load(&path).is_err(), "unknown keys are refused");
    }

    #[test]
    fn exports_must_be_existing_folders_with_unique_names() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let file = tmp.path().join("f.txt");
        std::fs::write(&file, "x").unwrap();
        let ok = check_exports([("a".to_string(), dir.clone())]).unwrap();
        assert_eq!(ok.len(), 1);
        for (name, path, why) in [
            ("", dir.clone(), "empty"),
            ("a/b", dir.clone(), "slashes"),
            ("x", tmp.path().join("missing"), "missing"),
            ("x", file.clone(), "not a folder"),
        ] {
            let e = check_exports([(name.to_string(), path)]).unwrap_err();
            assert!(matches!(e, SettingsError::Invalid(_)), "{why}: {e}");
        }
        let e = check_exports([("a".to_string(), dir.clone()), ("a".to_string(), dir)]);
        assert!(e.unwrap_err().to_string().contains("twice"));
    }

    #[test]
    fn listen_addresses_are_checked() {
        assert!(check_listen("0.0.0.0:7700").is_ok());
        assert!(check_listen("127.0.0.1:0").is_ok());
        assert!(check_listen("7700").is_err());
        assert!(check_listen("").is_err());
    }
}
