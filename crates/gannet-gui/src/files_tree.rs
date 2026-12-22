//! The folder tree of Files & Filters: which folders are open, and the
//! rows the agent's last answer makes of them.

use std::collections::{BTreeSet, HashMap};

use gannet_api::v1::{PreviewPage, TreeEntry, TreeFolder};
use gpui_kit::SharedString;
use gpui_kit::component::tree::TreeItem;

/// Entries of a folder shown at first, and added by Show more.
const FOLDER_PAGE: u32 = 200;

/// A file or folder: which of the sources it is in, and its path there
/// (empty: the source itself).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Place {
    pub source: u32,
    pub path: String,
}

impl Place {
    /// The place called `name` in this one.
    fn child(&self, name: &str) -> Self {
        Self {
            source: self.source,
            path: if self.path.is_empty() {
                name.to_owned()
            } else {
                format!("{}/{name}", self.path)
            },
        }
    }

    /// Its row's id.
    pub fn id(&self) -> SharedString {
        format!("{}:{}", self.source, self.path).into()
    }

    /// The place with the row id `id`.
    fn of(id: &str) -> Option<Self> {
        let (source, path) = id.split_once(':')?;
        Some(Self {
            source: source.parse().ok()?,
            path: path.to_owned(),
        })
    }
}

/// One row of the tree.
#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Entry(Place, TreeEntry),
    /// Show more of a folder: entries not listed yet.
    More(Place, u64),
}

/// The rows by id.
pub type Rows = HashMap<SharedString, Row>;

/// Which folders are open.
#[derive(Debug, Clone, Default)]
pub struct OpenFolders {
    open: BTreeSet<Place>,
    limits: HashMap<Place, u32>,
}

impl OpenFolders {
    /// All closed, but a single source open.
    pub fn new(sources: usize) -> Self {
        let mut this = Self::default();
        if sources == 1 {
            this.open.insert(Place {
                source: 0,
                path: String::new(),
            });
        }
        this
    }

    /// Open or close the folder with the row id `id`.
    pub fn set(&mut self, id: &str, open: bool) {
        if let Some(place) = Place::of(id) {
            if open {
                self.open.insert(place);
            } else {
                self.open.remove(&place);
            }
        }
    }

    /// List more of `folder`.
    pub fn show_more(&mut self, folder: &Place) {
        *self.limits.entry(folder.clone()).or_insert(FOLDER_PAGE) += FOLDER_PAGE;
    }

    /// The folders whose entries show: open, in open folders only.
    pub fn wanted(&self) -> Vec<TreeFolder> {
        self.open
            .iter()
            .filter(|p| {
                let mut path = p.path.as_str();
                while !path.is_empty() {
                    path = path.rfind('/').map_or("", |i| &path[..i]);
                    let above = Place {
                        source: p.source,
                        path: path.to_owned(),
                    };
                    if !self.open.contains(&above) {
                        return false;
                    }
                }
                true
            })
            .map(|p| TreeFolder {
                source: p.source,
                path: p.path.clone(),
                limit: self.limits.get(p).copied().unwrap_or(FOLDER_PAGE),
            })
            .collect()
    }

    /// The tree `page` shows, and its rows by id.
    pub fn build(&self, page: &PreviewPage) -> (Vec<TreeItem>, Rows) {
        let mut rows = Rows::new();
        let items = page
            .sources
            .iter()
            .enumerate()
            .map(|(ix, entry)| {
                let place = Place {
                    source: u32::try_from(ix).unwrap_or(u32::MAX),
                    path: String::new(),
                };
                self.item(place, entry, page, &mut rows)
            })
            .collect();
        (items, rows)
    }

    fn item(
        &self,
        place: Place,
        entry: &TreeEntry,
        page: &PreviewPage,
        rows: &mut Rows,
    ) -> TreeItem {
        let id = place.id();
        let open = entry.dir && self.open.contains(&place);
        let mut item = TreeItem::new(id.clone(), entry.name.clone())
            .folder(entry.dir)
            .expanded(open);
        if open
            && let Some(folder) = page
                .folders
                .iter()
                .find(|f| f.source == place.source && f.path == place.path)
        {
            for e in &folder.entries {
                item = item.child(self.item(place.child(&e.name), e, page, rows));
            }
            let left = folder.total.saturating_sub(folder.entries.len() as u64);
            if left > 0 {
                let more = SharedString::from(format!("more {id}"));
                item = item.child(TreeItem::new(more.clone(), "Show more"));
                rows.insert(more, Row::More(place.clone(), left));
            }
        }
        rows.insert(id, Row::Entry(place, entry.clone()));
        item
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gannet_api::v1::TreeFolderPage;

    fn entry(name: &str, dir: bool) -> TreeEntry {
        TreeEntry {
            name: name.into(),
            dir,
            files: 1,
            ..Default::default()
        }
    }

    #[test]
    fn only_folders_in_open_folders_are_asked_for_and_shown() {
        let mut open = OpenFolders::new(1);
        open.set("0:reel1", true);
        open.set("0:reel1/old: a", true);
        let wanted = |o: &OpenFolders| -> Vec<String> {
            o.wanted().iter().map(|f| f.path.clone()).collect()
        };
        assert_eq!(wanted(&open), ["", "reel1", "reel1/old: a"]);
        let page = PreviewPage {
            sources: vec![entry("Scans", true)],
            folders: vec![
                TreeFolderPage {
                    entries: vec![entry("reel1", true), entry("x.mov", false)],
                    total: 5,
                    ..Default::default()
                },
                TreeFolderPage {
                    path: "reel1".into(),
                    entries: vec![entry("old: a", true)],
                    total: 1,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let (items, rows) = open.build(&page);
        assert_eq!(items.len(), 1);
        let names: Vec<_> = items[0].children.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(names, ["0:reel1", "0:x.mov", "more 0:"]);
        assert!(items[0].children[0].is_expanded());
        assert!(matches!(&rows["more 0:"], Row::More(p, 3) if p.path.is_empty()));
        assert!(matches!(
            &rows["0:reel1/old: a"],
            Row::Entry(p, e) if p.path == "reel1/old: a" && e.dir
        ));
        // Closing the folder above keeps the one inside for later.
        open.set("0:reel1", false);
        assert_eq!(wanted(&open), [""]);
        open.set("0:reel1", true);
        assert_eq!(wanted(&open).len(), 3);
        // Several sources start closed.
        assert!(OpenFolders::new(2).wanted().is_empty());
    }
}
