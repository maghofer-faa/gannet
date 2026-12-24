//! A draft's sources as rows: the frames of an image sequence that were
//! added file by file are one row, so 12,000 of them can be looked over and
//! taken out again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;

use crate::picker::frames::{frames_text, sequences};

/// One row in From.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceRow {
    /// The file's or folder's name, or the sequence's.
    pub name: String,
    /// The folder it is in.
    pub parent: String,
    /// "12,000 frames", for a sequence.
    pub frames: Option<String>,
    /// The sources it stands for.
    pub paths: Rc<HashSet<String>>,
}

/// The rows for `sources`, in their order; a sequence is where its first
/// file is.
pub fn source_rows(sources: &[String]) -> Vec<SourceRow> {
    let parts = |path: &String| {
        let whole = Path::new(path);
        let text = |s: &std::ffi::OsStr| s.to_string_lossy().into_owned();
        (
            whole.file_name().map_or_else(|| path.clone(), text),
            whole
                .parent()
                .map_or(String::new(), |p| text(p.as_os_str())),
        )
    };
    let named: Vec<(String, String)> = sources.iter().map(parts).collect();
    let mut folders: HashMap<&str, Vec<(usize, &str)>> = HashMap::new();
    for (ix, (name, parent)) in named.iter().enumerate() {
        folders.entry(parent).or_default().push((ix, name));
    }
    let mut rows: BTreeMap<usize, SourceRow> = BTreeMap::new();
    let mut folded: HashSet<usize> = HashSet::new();
    for (parent, files) in folders {
        for frames in sequences(files) {
            let Some(first) = frames.members.iter().min() else {
                continue;
            };
            rows.insert(
                *first,
                SourceRow {
                    frames: Some(frames_text(&frames)),
                    paths: Rc::new(frames.members.iter().map(|m| sources[*m].clone()).collect()),
                    parent: parent.to_owned(),
                    name: frames.label,
                },
            );
            folded.extend(frames.members);
        }
    }
    for (ix, (name, parent)) in named.iter().enumerate() {
        if !folded.contains(&ix) {
            rows.insert(
                ix,
                SourceRow {
                    name: name.clone(),
                    parent: parent.clone(),
                    frames: None,
                    paths: Rc::new(HashSet::from([sources[ix].clone()])),
                },
            );
        }
    }
    rows.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_added_one_by_one_are_one_row() {
        let mut sources = vec!["/scans/notes.txt".to_owned()];
        sources.extend((1..=12).map(|n| format!("/scans/r1/a.{n:04}.dpx")));
        sources.push("/scans/r2".into());
        // Of another folder: not the same sequence.
        sources.extend((13..=24).map(|n| format!("/scans/r2/a.{n:04}.dpx")));
        let rows = source_rows(&sources);
        let shown: Vec<_> = (rows.iter())
            .map(|r| (r.name.as_str(), r.parent.as_str(), r.paths.len()))
            .collect();
        assert_eq!(
            shown,
            [
                ("notes.txt", "/scans", 1),
                ("a.[0001-0012].dpx", "/scans/r1", 12),
                ("r2", "/scans", 1),
                ("a.[0013-0024].dpx", "/scans/r2", 12),
            ]
        );
        assert_eq!(rows[1].frames.as_deref(), Some("12 frames"));
        assert_eq!(rows[0].frames, None);
        assert!(rows[1].paths.contains("/scans/r1/a.0003.dpx"));
    }
}
