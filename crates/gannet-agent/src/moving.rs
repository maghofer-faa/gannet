//! Move: after a local copy, delete the originals whose copies are known
//! good, then the folders that are left empty, and those that were empty
//! before and are at the destination too.
//!
//! An original is deleted only if its journal record is committed (its
//! copy was hashed against what was read from the original and has its
//! final name), the copy is still there with the same size, and the
//! original has not changed since it was listed (same size and
//! modification time). Anything else stays where it is, with the reason.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use gannet_core::journal::{Journal, SqliteJournal};
use gannet_core::lifecycle::FileState;
use gannet_core::scan::join_rel;
use gannet_core::sources::Source;

/// What a move did with the originals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Moved {
    /// Originals deleted.
    pub deleted: u64,
    /// Originals left in place: (path, why).
    pub left: Vec<(String, String)>,
}

impl Moved {
    /// Nothing deleted under `source`, for one reason.
    pub fn kept_all(source: &Source, why: &str) -> Self {
        Self {
            deleted: 0,
            left: source
                .paths()
                .iter()
                .map(|p| (p.display().to_string(), why.to_owned()))
                .collect(),
        }
    }
}

/// Delete the originals of a finished local copy of `source` into `dest`
/// (the folder the files landed in: for a single folder, `dest` already
/// ends in its name), going by the copy's journal at `journal`.
/// `empty_dirs` are the folders that were empty at the source and that the
/// copy has at `dest`.
pub fn delete_originals(
    source: &Source,
    dest: &Path,
    journal: &Path,
    empty_dirs: &[String],
) -> Moved {
    if onto_itself(source, dest) {
        return Moved::kept_all(source, "the target is the same place");
    }
    let records = match SqliteJournal::open(journal).and_then(|mut j| j.records()) {
        Ok(r) => r,
        Err(e) => {
            return Moved::kept_all(source, &format!("cannot read the copy's journal: {e}"));
        }
    };
    let mut moved = Moved::default();
    let mut keep = |rel: &str, why: String| moved.left.push((rel.to_owned(), why));
    let mut deleted = 0;
    // Folders that held a deleted original: removed if that left them empty.
    let mut emptied = std::collections::BTreeSet::new();
    for r in &records {
        let rel = r.entry.rel_path.as_str();
        if r.state != FileState::Committed {
            keep(
                rel,
                "not copied by this job (skipped, kept or waiting for a decision)".into(),
            );
            continue;
        }
        let Some(original) = source.file(rel) else {
            keep(rel, "it is in none of the sources".into());
            continue;
        };
        let copy = join_rel(dest, rel);
        let Ok(meta) = std::fs::symlink_metadata(&original) else {
            // Gone already (an earlier move, or removed meanwhile).
            continue;
        };
        if !meta.is_file() {
            keep(rel, "no longer a file".into());
            continue;
        }
        let mtime = meta.modified().map(unix_nanos).unwrap_or(i64::MIN);
        if meta.len() != r.entry.size || mtime != r.entry.mtime {
            keep(rel, "changed since it was copied".into());
            continue;
        }
        match std::fs::metadata(&copy) {
            Ok(c) if c.len() == r.entry.size => {}
            _ => {
                keep(rel, "its copy is missing or differs".into());
                continue;
            }
        }
        match remove_file(&original) {
            Ok(()) => {
                deleted += 1;
                if let Some(parent) = original.parent() {
                    emptied.insert(parent.to_path_buf());
                }
            }
            Err(e) => keep(rel, format!("cannot delete: {e}")),
        }
    }
    for rel in empty_dirs {
        let Some(original) = source.file(rel).filter(|p| is_folder(p)) else {
            continue;
        };
        if !join_rel(dest, rel).is_dir() {
            keep(rel, "its copy is missing".into());
            continue;
        }
        // Fails if something was put into it meanwhile.
        match std::fs::remove_dir(&original) {
            Ok(()) => {
                if let Some(parent) = original.parent() {
                    emptied.insert(parent.to_path_buf());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                keep(rel, "no longer empty".into());
            }
            Err(e) => keep(rel, format!("cannot delete: {e}")),
        }
    }
    // A folder that has nothing in it at all is in neither list.
    if let Source::One(folder) = source
        && is_folder(folder)
        && dest.is_dir()
    {
        emptied.insert(folder.clone());
    }
    moved.deleted = deleted;
    remove_emptied(&source.paths(), emptied);
    moved
}

/// Whether something in `source` was copied onto itself: deleting the
/// original would delete the copy.
fn onto_itself(source: &Source, dest: &Path) -> bool {
    let same = |a: &Path, b: &Path| same_file::is_same_file(a, b).unwrap_or(false);
    match source {
        Source::One(p) if p.is_dir() => same(p, dest),
        Source::One(p) => p.file_name().is_some_and(|n| same(p, &dest.join(n))),
        Source::Several(s) => s.iter().any(|(name, p)| same(p, &dest.join(name))),
    }
}

/// A folder, and not a link to one.
fn is_folder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Delete a file, clearing a read-only flag first (Explorer's move does).
fn remove_file(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let mut perms = std::fs::metadata(path)?.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            std::fs::set_permissions(path, perms)?;
            std::fs::remove_file(path)
        }
        r => r,
    }
}

/// Remove the folders in `emptied` that are empty now, deepest first, and
/// their parents up to the source they are in (included) as they become
/// empty. Folders that hold anything stay, and so does the folder a single
/// file was in.
fn remove_emptied(sources: &[&Path], emptied: std::collections::BTreeSet<std::path::PathBuf>) {
    let mut dirs: Vec<_> = emptied.into_iter().collect();
    // Deepest first, so a parent is tried after its children.
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for dir in dirs {
        let mut d = dir.as_path();
        let Some(source) = sources.iter().find(|s| d.starts_with(s)) else {
            continue;
        };
        while std::fs::remove_dir(d).is_ok() {
            if d == *source {
                break;
            }
            match d.parent() {
                Some(p) => d = p,
                None => break,
            }
        }
    }
}

fn unix_nanos(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => i64::try_from(e.duration().as_nanos()).map_or(i64::MIN, |n| -n),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gannet_core::manifest::{FileMeta, ManifestEntry};

    /// A journal where each of `files` (rel path, size, mtime) is committed.
    fn committed(path: &Path, files: &[(&str, u64, i64)]) {
        let mut j = SqliteJournal::open(path).unwrap();
        for (id, (rel, size, mtime)) in files.iter().enumerate() {
            let id = id as u64;
            j.add_entry(&ManifestEntry {
                id,
                rel_path: (*rel).into(),
                size: *size,
                mtime: *mtime,
                meta: FileMeta::default(),
            })
            .unwrap();
            let digest = Some(gannet_core::hash::Digest([0; 16]));
            for state in [
                FileState::Sending,
                FileState::Written,
                FileState::Verified,
                FileState::Committing,
                FileState::Committed,
            ] {
                j.set_state(id, state, digest).unwrap();
            }
        }
    }

    fn mtime(p: &Path) -> i64 {
        unix_nanos(std::fs::metadata(p).unwrap().modified().unwrap())
    }

    /// Only originals that are unchanged and whose copy is there go; their
    /// folders go once empty, folders with something left stay.
    #[test]
    fn only_unchanged_originals_with_a_copy_are_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("reel");
        let dest = tmp.path().join("out").join("reel");
        for d in [src.join("a"), src.join("b"), dest.join("a"), dest.join("b")] {
            std::fs::create_dir_all(d).unwrap();
        }
        for rel in ["a/1.dpx", "b/2.dpx", "b/3.dpx"] {
            std::fs::write(join_rel(&src, rel), b"data").unwrap();
            std::fs::write(join_rel(&dest, rel), b"data").unwrap();
        }
        std::fs::remove_file(join_rel(&dest, "b/3.dpx")).unwrap();
        let journal = tmp.path().join("j.db");
        let files: Vec<(&str, u64, i64)> = ["a/1.dpx", "b/2.dpx", "b/3.dpx"]
            .iter()
            .map(|r| (*r, 4, mtime(&join_rel(&src, r))))
            .collect();
        committed(&journal, &files);
        // 2.dpx changes after it was copied.
        std::fs::write(join_rel(&src, "b/2.dpx"), b"DATA").unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(join_rel(&src, "b/2.dpx"))
            .unwrap()
            .set_modified(later)
            .unwrap();

        let moved = delete_originals(&src.clone().into(), &dest, &journal, &[]);
        assert_eq!(moved.deleted, 1);
        let reasons: Vec<(&str, &str)> = moved
            .left
            .iter()
            .map(|(p, w)| (p.as_str(), w.as_str()))
            .collect();
        assert_eq!(
            reasons,
            [
                ("b/2.dpx", "changed since it was copied"),
                ("b/3.dpx", "its copy is missing or differs")
            ]
        );
        assert!(!src.join("a").exists(), "an emptied folder goes");
        assert!(src.join("b").join("2.dpx").exists() && src.join("b").join("3.dpx").exists());
    }

    /// Empty originals go once they are at the target, and never with
    /// something in them; then nothing is left of the folder.
    #[test]
    fn empty_folders_go_once_they_are_at_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dest) = (tmp.path().join("reel"), tmp.path().join("out/reel"));
        let journal = tmp.path().join("j.db");
        let empty = ["a/b/c", "d", "e"].map(str::to_owned);
        for d in &empty {
            std::fs::create_dir_all(join_rel(&src, d)).unwrap();
        }
        std::fs::create_dir_all(join_rel(&dest, "a/b/c")).unwrap();
        std::fs::create_dir_all(dest.join("e")).unwrap();
        std::fs::write(src.join("e/new.txt"), b"new").unwrap();
        let moved = delete_originals(&src.clone().into(), &dest, &journal, &empty);
        assert_eq!(
            moved.left,
            [
                ("d".to_owned(), "its copy is missing".to_owned()),
                ("e".to_owned(), "no longer empty".to_owned())
            ]
        );
        assert!(!src.join("a").exists() && src.join("d").exists());
        assert!(src.join("e/new.txt").exists());

        std::fs::create_dir_all(dest.join("d")).unwrap();
        std::fs::remove_file(src.join("e/new.txt")).unwrap();
        let moved = delete_originals(&src.clone().into(), &dest, &journal, &empty);
        assert_eq!(moved, Moved::default());
        assert!(!src.exists() && src.parent().unwrap().exists());

        // One that has nothing in it at all, picked by itself.
        std::fs::create_dir_all(&src).unwrap();
        delete_originals(&src.clone().into(), &dest, &journal, &[]);
        assert!(!src.exists() && dest.exists());
    }

    /// Moved onto itself, the originals are the copies.
    #[test]
    fn a_move_onto_itself_deletes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("reel");
        std::fs::create_dir_all(src.join("later")).unwrap();
        let file = src.join("1.dpx");
        std::fs::write(&file, b"data").unwrap();
        let journal = tmp.path().join("j.db");
        committed(&journal, &[("1.dpx", 4, mtime(&file))]);
        let empty = ["later".to_owned()];
        let moved = delete_originals(&src.clone().into(), &src, &journal, &empty);
        assert_eq!((moved.deleted, moved.left.len()), (0, 1), "{moved:?}");
        assert!(file.exists() && src.join("later").exists());
        // Also as one of several.
        let several = Source::Several(
            gannet_core::sources::Several::new([("reel".to_owned(), src.clone())]).unwrap(),
        );
        let empty = ["reel/later".to_owned()];
        let moved = delete_originals(&several, tmp.path(), &journal, &empty);
        assert_eq!((moved.deleted, moved.left.len()), (0, 1), "{moved:?}");
        assert!(file.exists() && src.join("later").exists());
    }
}
