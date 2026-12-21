//! Where the New copy form's source browser is on the sender, and what it
//! shows there. Pure data, no GPUI.

use gannet_api::v1::PeerDir;

/// A place on the sender.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// The list of exports.
    Exports,
    /// A folder: export `root`, then the folders in `path`.
    Dir {
        /// Export name.
        root: String,
        /// Folders inside the export, outermost first.
        path: Vec<String>,
    },
}

impl Place {
    /// The place inside this one called `name` (an export or a folder).
    pub fn child(&self, name: &str) -> Self {
        match self {
            Self::Exports => Self::Dir {
                root: name.to_owned(),
                path: Vec::new(),
            },
            Self::Dir { root, path } => {
                let mut path = path.clone();
                path.push(name.to_owned());
                Self::Dir {
                    root: root.clone(),
                    path,
                }
            }
        }
    }

    /// The breadcrumb trail to here: labels with the place each leads to.
    pub fn crumbs(&self) -> Vec<(String, Self)> {
        let mut out = vec![("Exports".to_owned(), Self::Exports)];
        if let Self::Dir { root, path } = self {
            let mut at = Self::Exports.child(root);
            out.push((root.clone(), at.clone()));
            for name in path {
                at = at.child(name);
                out.push((name.clone(), at.clone()));
            }
        }
        out
    }

    /// The form's Export and Folder in export for this place, if it is in
    /// an export.
    pub fn source(&self) -> Option<(String, String)> {
        match self {
            Self::Exports => None,
            Self::Dir { root, path } => Some((root.clone(), path.join("/"))),
        }
    }
}

/// What the browser shows.
#[derive(Debug, Clone, PartialEq)]
pub enum Contents {
    /// Waiting for the sender.
    Loading,
    /// The export names.
    Exports(Vec<String>),
    /// A folder's entries.
    Dir(PeerDir),
    /// Why the sender could not be asked or refused.
    Failed(String),
}

/// The browser's state; `generation` tells a stale answer from the current
/// one when the user moves on before the sender answered.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceBrowser {
    /// The sender browsed, `host:port`.
    pub peer: String,
    /// Where the browser is.
    pub place: Place,
    /// What it shows.
    pub contents: Contents,
    /// Bumped on every move.
    pub generation: u64,
}

impl SourceBrowser {
    /// A browser at `place` on `peer`, waiting for the sender. It starts
    /// at the export and folder the form names, if any.
    pub fn new(peer: String, export: &str, folder: &str) -> Self {
        let export = export.trim().trim_matches(['/', '\\']);
        let place = if export.is_empty() {
            Place::Exports
        } else {
            folder
                .split(['/', '\\'])
                .filter(|p| !p.is_empty())
                .fold(Place::Exports.child(export), |at, name| at.child(name))
        };
        Self {
            peer,
            place,
            contents: Contents::Loading,
            generation: 0,
        }
    }

    /// Move to `place`; returns the generation its answer must carry.
    pub fn go(&mut self, place: Place) -> u64 {
        self.place = place;
        self.contents = Contents::Loading;
        self.generation += 1;
        self.generation
    }

    /// Take an answer, unless the browser has moved on since.
    pub fn answer(&mut self, generation: u64, contents: Contents) -> bool {
        if generation != self.generation {
            return false;
        }
        self.contents = contents;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_crumbs_and_sources() {
        let at = Place::Exports.child("scans").child("reel1").child("a");
        assert_eq!(at.source(), Some(("scans".into(), "reel1/a".into())));
        let labels: Vec<String> = at.crumbs().into_iter().map(|(l, _)| l).collect();
        assert_eq!(labels, ["Exports", "scans", "reel1", "a"]);
        assert_eq!(
            at.crumbs()[2].1,
            Place::Exports.child("scans").child("reel1")
        );
        assert_eq!(Place::Exports.source(), None);
    }

    #[test]
    fn starts_where_the_form_points_and_ignores_stale_answers() {
        let b = SourceBrowser::new("h:1".into(), " scans/ ", r"reel1\a");
        assert_eq!(
            b.place,
            Place::Exports.child("scans").child("reel1").child("a")
        );
        let mut b = SourceBrowser::new("h:1".into(), "", "x");
        assert_eq!(b.place, Place::Exports);
        let first = b.go(Place::Exports.child("a"));
        let second = b.go(Place::Exports.child("b"));
        assert!(!b.answer(first, Contents::Exports(vec![])));
        assert_eq!(b.contents, Contents::Loading);
        assert!(b.answer(second, Contents::Failed("x".into())));
    }
}
