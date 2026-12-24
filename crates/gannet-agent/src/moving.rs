//! Move: after a local copy, delete the originals whose copies (at every
//! target) are known good, then the folders that are left empty, and those that were empty
//! before and are at the destination too.
//!
//! An original is deleted only if its journal record is committed (its
//! copy was hashed against what was read from the original and has its
//! final name), the copy is still there with the same size, and the
//! original has not changed since it was listed (same size and
//! modification time). Anything else stays where it is, with the reason.

use std::collections::HashMap;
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

/// A finished local copy of a source.
#[derive(Debug, Clone, Copy)]
pub struct Copied<'a> {
    /// The folder the files landed in: for a single folder, it already ends
    /// in its name.
    pub dest: &'a Path,
    /// Its journal.
    pub journal: &'a Path,
    /// The folders that were empty at the source and that it has.
    pub empty_dirs: &'a [String],
}

/// Delete the originals of `source` that every one of `copies` has, going by
/// their journals.
pub fn delete_originals(source: &Source, copies: &[Copied<'_>]) -> Moved {
    if copies.is_empty() {
        return Moved::kept_all(source, "there is no copy");
    }
    if copies.iter().any(|c| onto_itself(source, c.dest)) {
        return Moved::kept_all(source, "the target is the same place");
    }
    // What each has of a file: its size and time when it was copied.
    let mut has = Vec::with_capacity(copies.len());
    let mut files = Vec::new();
    let mut listed = std::collections::HashSet::new();
    for c in copies {
        let records = match SqliteJournal::open(c.journal).and_then(|mut j| j.records()) {
            Ok(r) => r,
            Err(e) => {
                return Moved::kept_all(source, &format!("cannot read the copy's journal: {e}"));
            }
        };
        let mut committed = HashMap::new();
        for r in records {
            if r.state == FileState::Committed {
                committed.insert(r.entry.rel_path.clone(), (r.entry.size, r.entry.mtime));
            }
            if listed.insert(r.entry.rel_path.clone()) {
                files.push(r.entry.rel_path);
            }
        }
        has.push(committed);
    }
    // Which copy is meant, if there are several.
    let at = |c: &Copied<'_>| match copies {
        [_] => String::new(),
        _ => format!(" ({})", c.dest.display()),
    };
    let mut moved = Moved::default();
    let mut keep = |rel: &str, why: String| moved.left.push((rel.to_owned(), why));
    let mut deleted = 0;
    // Folders that held a deleted original: removed if that left them empty.
    let mut emptied = std::collections::BTreeSet::new();
    for rel in files.iter().map(String::as_str) {
        if let Some((c, _)) = copies.iter().zip(&has).find(|(_, h)| !h.contains_key(rel)) {
            keep(
                rel,
                format!(
                    "not copied by this job (skipped, kept or waiting for a decision){}",
                    at(c)
                ),
            );
            continue;
        }
        let Some(original) = source.file(rel) else {
            keep(rel, "it is in none of the sources".into());
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(&original) else {
            // Gone already (an earlier move, or removed meanwhile).
            continue;
        };
        if !meta.is_file() {
            keep(rel, "no longer a file".into());
            continue;
        }
        let now = (
            meta.len(),
            meta.modified().map(unix_nanos).unwrap_or(i64::MIN),
        );
        if has.iter().any(|h| h.get(rel) != Some(&now)) {
            keep(rel, "changed since it was copied".into());
            continue;
        }
        let there = |c: &&Copied<'_>| {
            std::fs::metadata(join_rel(c.dest, rel)).is_ok_and(|m| m.len() == meta.len())
        };
        if let Some(c) = copies.iter().find(|c| !there(c)) {
            keep(rel, format!("its copy is missing or differs{}", at(c)));
            continue;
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
    // Also those that only one of them knows as empty: a move that was
    // interrupted while it deleted leaves folders that were not before.
    let empty_dirs: std::collections::BTreeSet<&String> =
        copies.iter().flat_map(|c| c.empty_dirs).collect();
    for rel in empty_dirs {
        let Some(original) = source.file(rel).filter(|p| is_folder(p)) else {
            continue;
        };
        let there = |c: &&Copied<'_>| join_rel(c.dest, rel).is_dir();
        if let Some(c) = copies.iter().find(|c| !there(c)) {
            keep(rel, format!("its copy is missing{}", at(c)));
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
        && copies.iter().all(|c| c.dest.is_dir())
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

    fn delete(source: &Source, dest: &Path, journal: &Path, empty_dirs: &[String]) -> Moved {
        let copy = Copied {
            dest,
            journal,
            empty_dirs,
        };
        delete_originals(source, &[copy])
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

        let moved = delete(&src.clone().into(), &dest, &journal, &[]);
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
        let moved = delete(&src.clone().into(), &dest, &journal, &empty);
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
        let moved = delete(&src.clone().into(), &dest, &journal, &empty);
        assert_eq!(moved, Moved::default());
        assert!(!src.exists() && src.parent().unwrap().exists());

        // One that has nothing in it at all, picked by itself.
        std::fs::create_dir_all(&src).unwrap();
        delete(&src.clone().into(), &dest, &journal, &[]);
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
        let moved = delete(&src.clone().into(), &src, &journal, &empty);
        assert_eq!((moved.deleted, moved.left.len()), (0, 1), "{moved:?}");
        assert!(file.exists() && src.join("later").exists());
        // Also as one of several.
        let several = Source::Several(
            gannet_core::sources::Several::new([("reel".to_owned(), src.clone())]).unwrap(),
        );
        let empty = ["reel/later".to_owned()];
        let moved = delete(&several, tmp.path(), &journal, &empty);
        assert_eq!((moved.deleted, moved.left.len()), (0, 1), "{moved:?}");
        assert!(file.exists() && src.join("later").exists());
    }

    /// With two targets, an original goes only if both have it.
    #[test]
    fn an_original_goes_only_if_every_target_has_it() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("reel");
        let dests = [tmp.path().join("a"), tmp.path().join("b")];
        for d in [&src, &dests[0], &dests[1]] {
            std::fs::create_dir_all(d.join("empty")).unwrap();
        }
        let names = ["1", "2", "3", "4", "5"];
        for name in names {
            for dir in [&src, &dests[0], &dests[1]] {
                std::fs::write(dir.join(name), b"data").unwrap();
            }
        }
        let time = |name: &str| mtime(&src.join(name));
        let journals = [tmp.path().join("a.db"), tmp.path().join("b.db")];
        // The second target did not copy 2, copied another 3, and lost its 4.
        committed(&journals[0], &names.map(|n| (n, 4, time(n))));
        committed(
            &journals[1],
            &[
                ("1", 4, time("1")),
                ("3", 4, 7),
                ("4", 4, time("4")),
                ("5", 4, time("5")),
            ],
        );
        std::fs::remove_file(dests[1].join("4")).unwrap();
        std::fs::remove_dir(dests[1].join("empty")).unwrap();
        let empty = ["empty".to_owned()];
        let copies = [0, 1].map(|i| Copied {
            dest: &dests[i],
            journal: &journals[i],
            empty_dirs: &empty,
        });
        let moved = delete_originals(&src.clone().into(), &copies);
        assert_eq!(moved.deleted, 2);
        let left: Vec<&str> = moved.left.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(left, ["2", "3", "4", "empty"]);
        assert!(moved.left[2].1.contains(&dests[1].display().to_string()));
        assert!(!src.join("1").exists() && !src.join("5").exists());
        assert!(
            ["2", "3", "4", "empty"]
                .iter()
                .all(|n| src.join(n).exists())
        );

        // A journal that can't be read says nothing about its files.
        std::fs::write(&journals[1], b"no journal, but long enough to look").unwrap();
        assert_eq!(delete_originals(&src.clone().into(), &copies).deleted, 0);
        assert_eq!(delete_originals(&src.into(), &[]).deleted, 0);
    }
}
