//! Where the picker is: a folder of this PC, or one in another PC's export.

use std::path::{Path, PathBuf};

use super::folder;

/// A device that exports something to this PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub name: String,
    /// `host:port`.
    pub address: String,
    /// Its fingerprint.
    pub fingerprint: String,
    pub exports: Vec<String>,
}

/// A folder of another PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct There {
    /// The device's `host:port`.
    pub address: String,
    /// Its fingerprint; empty when it is only known by its address.
    pub fingerprint: String,
    /// What it is called.
    pub device: String,
    /// The export; `""` for the list of them.
    pub root: String,
    /// The folder in it, `/`-separated; `""` for the export itself.
    pub path: String,
}

impl There {
    /// The list of what `device` exports.
    pub fn exports_of(device: &Device) -> Self {
        Self {
            address: device.address.clone(),
            fingerprint: device.fingerprint.clone(),
            device: device.name.clone(),
            root: String::new(),
            path: String::new(),
        }
    }

    /// The list of what its device exports.
    pub fn top(&self) -> Self {
        Self {
            root: String::new(),
            path: String::new(),
            ..self.clone()
        }
    }

    /// The folder meant by `text`: `device/export/folder`, or one in it.
    fn typed(&self, text: &str) -> Option<Self> {
        let text = text.trim().replace('\\', "/");
        let mut names = text.split('/').filter(|n| !n.is_empty()).peekable();
        names.peek()?;
        let mut to = self.clone();
        if names.next_if_eq(&self.device.as_str()).is_some() {
            to = self.top();
        }
        Some(names.fold(to, |at, name| at.join(name)))
    }

    /// What is called `name` in it.
    pub fn join(&self, name: &str) -> Self {
        let mut to = self.clone();
        if self.root.is_empty() {
            name.clone_into(&mut to.root);
        } else if self.path.is_empty() {
            name.clone_into(&mut to.path);
        } else {
            to.path = format!("{}/{name}", self.path);
        }
        to
    }

    /// The folder above it; above an export, the list of them.
    pub fn above(&self) -> Option<Self> {
        let mut up = self.clone();
        if let Some((above, _)) = self.path.rsplit_once('/') {
            above.clone_into(&mut up.path);
        } else if !self.path.is_empty() {
            up.path.clear();
        } else if !self.root.is_empty() {
            up.root.clear();
        } else {
            return None;
        }
        Some(up)
    }

    /// Its own name.
    pub fn name(&self) -> &str {
        match (self.path.rsplit('/').next(), self.root.as_str()) {
            (Some(name), _) if !name.is_empty() => name,
            (_, "") => &self.device,
            (_, root) => root,
        }
    }
}

/// A folder the picker can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    Here(PathBuf),
    There(There),
}

impl Place {
    /// Its path, if it is on this PC.
    pub fn here(&self) -> Option<&Path> {
        match self {
            Self::Here(path) => Some(path),
            Self::There(_) => None,
        }
    }

    /// The folder meant by `text`, typed or pasted while in this one.
    pub fn typed(&self, text: &str) -> Option<Self> {
        match self {
            Self::Here(path) => folder::typed(text, path).map(Self::Here),
            // A path of this PC leads back here.
            Self::There(_) if folder::is_path(text) => {
                folder::typed(text, Path::new("")).map(Self::Here)
            }
            Self::There(there) => there.typed(text).map(Self::There),
        }
    }

    pub fn join(&self, name: &str) -> Self {
        match self {
            Self::Here(path) => Self::Here(path.join(name)),
            Self::There(there) => Self::There(there.join(name)),
        }
    }

    pub fn above(&self) -> Option<Self> {
        match self {
            Self::Here(path) => folder::above(path).map(Self::Here),
            Self::There(there) => there.above().map(Self::There),
        }
    }

    pub fn name(&self) -> String {
        match self {
            Self::Here(path) => folder::name_of(path),
            Self::There(there) => there.name().to_owned(),
        }
    }

    /// It and the folders above it, the topmost first.
    pub fn crumbs(&self) -> Vec<(String, Self)> {
        let mut parts: Vec<(String, Self)> = std::iter::successors(Some(self.clone()), Self::above)
            .map(|p| (p.name(), p))
            .collect();
        parts.reverse();
        parts
    }

    /// The folder right in `above` that leads here.
    pub fn below(&self, above: &Self) -> Option<String> {
        std::iter::successors(Some(self.clone()), Self::above)
            .find(|p| p.above().as_ref() == Some(above))
            .map(|p| p.name())
    }

    /// Whether it only holds others: a server's shares, a device's exports.
    pub fn is_list(&self) -> bool {
        match self {
            Self::Here(path) => folder::server_of(path).is_some(),
            Self::There(there) => there.root.is_empty(),
        }
    }

    /// All of it as text.
    pub fn text(&self) -> String {
        match self {
            Self::Here(path) => path.to_string_lossy().into_owned(),
            Self::There(_) => {
                let names: Vec<String> = self.crumbs().into_iter().map(|(name, _)| name).collect();
                names.join("/")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_export_is_walked_like_a_folder() {
        let device = Device {
            name: "Scanner room".into(),
            address: "10.0.0.5:7700".into(),
            fingerprint: "ab".repeat(32),
            exports: vec!["scans".into()],
        };
        let top = Place::There(There::exports_of(&device));
        assert!(top.is_list());
        assert_eq!(top.above(), None);
        let reel = top.join("scans").join("2026").join("reel_1");
        assert!(!reel.is_list());
        assert_eq!(reel.text(), "Scanner room/scans/2026/reel_1");
        let names: Vec<_> = reel.crumbs().into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["Scanner room", "scans", "2026", "reel_1"]);
        assert_eq!(reel.above(), Some(top.join("scans").join("2026")));
        assert_eq!(reel.below(&top.join("scans")).as_deref(), Some("2026"));
        assert_eq!(reel.below(&reel), None);
        let Place::There(there) = &reel else {
            unreachable!()
        };
        assert_eq!(
            (there.root.as_str(), there.path.as_str()),
            ("scans", "2026/reel_1")
        );
        assert_eq!(reel.typed("a\\b/"), Some(reel.join("a").join("b")));
        assert_eq!(reel.typed(&reel.text()), Some(reel.clone()));
        assert_eq!(reel.typed(" "), None);
        let here = std::env::temp_dir();
        assert!(
            reel.typed(&here.to_string_lossy())
                .unwrap()
                .here()
                .is_some()
        );
        assert_eq!(top.join("scans").above(), Some(top));
    }

    #[test]
    fn a_folder_of_this_pc_knows_where_one_came_from() {
        let dir = std::env::temp_dir();
        let deep = Place::Here(dir.join("a").join("b"));
        assert_eq!(deep.below(&Place::Here(dir)).as_deref(), Some("a"));
        assert_eq!(deep.name(), "b");
    }
}
