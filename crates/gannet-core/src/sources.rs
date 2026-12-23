//! What one job copies: a file or folder, or several of them together.
//!
//! The manifest of a single folder names its files from inside the folder.
//! With several sources each one appears under its own name at the top, as
//! if they were in one folder: `reel1/f_0001.dpx`, `take2.mov`.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use crate::scan::{self, Found, PathProblem, ScanIssue, join_rel, validate_rel_path};

/// Several files and folders copied as one job, by the names they get.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Several(Vec<(String, PathBuf)>);

/// Why sources cannot be copied as one job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourcesError {
    /// A name that cannot be used at the destination.
    BadName(String, PathProblem),
    /// Two of them have this name (upper and lower case count as the same).
    SameName(String),
}

impl fmt::Display for SourcesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadName(name, why) => write!(f, "{name:?} cannot be copied: {why}"),
            Self::SameName(name) => write!(f, "two of the sources are called {name:?}"),
        }
    }
}

impl std::error::Error for SourcesError {}

impl Several {
    /// Each source with the name it gets.
    pub fn new(
        sources: impl IntoIterator<Item = (String, PathBuf)>,
    ) -> std::result::Result<Self, SourcesError> {
        let mut seen = std::collections::HashSet::new();
        let mut list = Vec::new();
        for (name, path) in sources {
            // One component: a separator is refused as a bad character.
            let checked = match name.contains('/') {
                true => Err(PathProblem::BadChar('/')),
                false => validate_rel_path(&name),
            };
            if let Err(why) = checked {
                return Err(SourcesError::BadName(name, why));
            }
            if !seen.insert(name.to_lowercase()) {
                return Err(SourcesError::SameName(name));
            }
            list.push((name, path));
        }
        Ok(Self(list))
    }

    /// The sources with their names, as given.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.0.iter().map(|(n, p)| (n.as_str(), p.as_path()))
    }

    /// The file or folder the manifest calls `rel`.
    fn file(&self, rel: &str) -> Option<PathBuf> {
        let (name, inside) = match rel.split_once('/') {
            Some((name, inside)) => (name, Some(inside)),
            None => (rel, None),
        };
        let (_, path) = self.0.iter().find(|(n, _)| n == name)?;
        Some(match inside {
            Some(inside) => join_rel(path, inside),
            None => path.clone(),
        })
    }
}

/// What one job copies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A folder, whose files are named from inside it, or a single file.
    One(PathBuf),
    /// Several, each under its own name.
    Several(Several),
}

impl From<PathBuf> for Source {
    fn from(path: PathBuf) -> Self {
        Self::One(path)
    }
}

impl Source {
    /// The files and folders themselves.
    pub fn paths(&self) -> Vec<&Path> {
        match self {
            Self::One(p) => vec![p],
            Self::Several(s) => s.iter().map(|(_, p)| p).collect(),
        }
    }

    /// Where the file or folder called `rel` in the manifest is.
    pub fn file(&self, rel: &str) -> Option<PathBuf> {
        match self {
            Self::One(p) if p.is_file() => Some(p.clone()),
            Self::One(p) => Some(join_rel(p, rel)),
            Self::Several(s) => s.file(rel),
        }
    }

    /// List what is in it, like [`scan::scan_stream`].
    pub(crate) fn scan(&self, emit: impl FnMut(Found)) -> io::Result<Vec<ScanIssue>> {
        match self {
            Self::One(p) => scan::scan_stream(p, emit),
            Self::Several(s) => Ok(scan::scan_several(s.iter(), emit)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(names: &[&str]) -> std::result::Result<Several, SourcesError> {
        Several::new(names.iter().map(|n| ((*n).to_owned(), PathBuf::from(n))))
    }

    #[test]
    fn names_are_checked() {
        assert!(named(&["reel1", "take2.mov"]).is_ok());
        assert_eq!(
            named(&["reel1", "Reel1"]),
            Err(SourcesError::SameName("Reel1".into()))
        );
        for bad in ["", "..", "a/b", "a\\b", "C:", "nul"] {
            assert!(
                matches!(named(&[bad]), Err(SourcesError::BadName(..))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn each_source_is_listed_under_its_name_and_found_again() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        std::fs::create_dir_all(a.join("reel1/sub")).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::create_dir_all(a.join("later/empty")).unwrap();
        std::fs::create_dir_all(a.join("bare")).unwrap();
        std::fs::write(a.join("reel1/1.dpx"), b"1").unwrap();
        std::fs::write(a.join("reel1/sub/2.dpx"), b"22").unwrap();
        std::fs::write(b.join("take.mov"), b"333").unwrap();
        let source = Source::Several(
            Several::new([
                ("take.mov".to_owned(), b.join("take.mov")),
                ("reel1".to_owned(), a.join("reel1")),
                ("gone".to_owned(), a.join("gone")),
                ("later".to_owned(), a.join("later")),
                ("bare".to_owned(), a.join("bare")),
            ])
            .unwrap(),
        );
        let (mut entries, mut empty) = (Vec::new(), Vec::new());
        let issues = source
            .scan(|f| match f {
                Found::File(e) => entries.push(e),
                Found::EmptyDir(d) => empty.push(d),
            })
            .unwrap();
        assert_eq!(empty, ["later/empty", "bare"]);
        for d in &empty {
            assert!(source.file(d).unwrap().is_dir(), "{d}");
        }
        let listed: Vec<_> = entries
            .iter()
            .map(|e| (e.id, e.rel_path.as_str()))
            .collect();
        assert_eq!(
            listed,
            [(0, "take.mov"), (1, "reel1/1.dpx"), (2, "reel1/sub/2.dpx")]
        );
        assert!(matches!(&issues[..], [ScanIssue::Io { path, .. }] if path == "gone"));
        for e in &entries {
            let found = source.file(&e.rel_path).unwrap();
            assert_eq!(std::fs::metadata(found).unwrap().len(), e.size);
        }
        assert_eq!(source.file("other/x"), None);
    }
}
