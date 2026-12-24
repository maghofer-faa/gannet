//! Save checksums: a list of what a finished copy put into its target
//! folder, for this or another tool to check the files with later.
//!
//! The hashes are those the copy was verified with, from its journal, so
//! nothing is read again. Only files that were at the target before (same
//! size and time as the source) have none; those are read there. A file
//! that is gone or has changed since is left out and named, and so is one
//! the copy did not put there: a hash in the list always belongs to the
//! file as it is now, as far as its size and time tell.

use std::collections::HashMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gannet_core::checksums::list;
use gannet_core::conflict::same_version;
use gannet_core::filter::Filter;
use gannet_core::hash::{Digest, Hasher, read_from_disk};
use gannet_core::journal::{FileRecord, Journal, SqliteJournal};
use gannet_core::lifecycle::FileState;
use gannet_core::manifest::UnixNanos;
use gannet_core::scan::{join_rel, to_unix_nanos};

/// Read this much at a time.
const BLOCK: usize = 4 * 1024 * 1024;

/// Files looked up at the same time: on a share each takes a round trip.
const LOOKUPS: usize = 8;

/// A finished copy.
#[derive(Debug, Clone)]
pub struct Copied {
    /// The folder its files landed in.
    pub dest: PathBuf,
    /// Its journal.
    pub journal: PathBuf,
    /// Files it did not put there, and why.
    pub not_copied: HashMap<String, String>,
    /// What it was asked to copy; the journal can have files of earlier
    /// runs with another filter.
    pub filter: Filter,
    /// It compared files that were there already by their contents, so
    /// their times may differ from the source's.
    pub by_hash: bool,
    /// When it began.
    pub started: UnixNanos,
}

/// Where a list goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The file.
    pub path: PathBuf,
    /// The folder the paths in it start from.
    pub base: PathBuf,
}

/// How far saving is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    /// Files looked at, of all the copy knows.
    pub files_done: u64,
    /// See `files_done`.
    pub files_total: u64,
    /// Bytes read of the files without a hash.
    pub bytes_read: u64,
    /// See `bytes_read`.
    pub bytes_to_read: u64,
}

/// What was saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    /// The file and its base.
    pub plan: Plan,
    /// Files in it.
    pub files: u64,
    /// Those that were read for it.
    pub files_read: u64,
    /// Files of the copy that are not in it, and why.
    pub left_out: Vec<(String, String)>,
}

/// The list a copy saves by itself at its end: how far it is, or what became
/// of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ListNote {
    /// Set while it is made.
    #[serde(skip)]
    pub saving: Option<Progress>,
    /// Where it is.
    pub path: String,
    /// See [`Saved`].
    pub files: u64,
    /// See [`Saved`].
    pub files_read: u64,
    /// How many of the copy's files are not in it.
    pub left_out: u64,
    /// The same list was there before.
    pub was_there: bool,
    /// Why there is none.
    pub error: String,
    /// Milliseconds it took.
    pub took_ms: u64,
}

impl From<ListNote> for gannet_api::v1::ChecksumList {
    fn from(n: ListNote) -> Self {
        let p = n.saving.unwrap_or_default();
        Self {
            saving: n.saving.is_some(),
            files_done: p.files_done,
            files_total: p.files_total,
            bytes_read: p.bytes_read,
            bytes_to_read: p.bytes_to_read,
            path: n.path,
            files: n.files,
            files_read: n.files_read,
            left_out: n.left_out,
            was_there: n.was_there,
            error: n.error,
            took_ms: n.took_ms,
        }
    }
}

/// Files a copy did not put in place, and why: those that failed, changed
/// meanwhile, wait for a decision, or were kept as they were.
pub fn not_copied(
    failed: impl IntoIterator<Item = (String, String)>,
    flagged: impl IntoIterator<Item = (String, String)>,
    conflicts: impl IntoIterator<Item = String>,
    kept: impl IntoIterator<Item = String>,
) -> HashMap<String, String> {
    let failed = failed
        .into_iter()
        .map(|(path, why)| (path, format!("failed: {why}")));
    let flagged = flagged
        .into_iter()
        .map(|(path, why)| (path, format!("changed during the copy: {why}")));
    let conflicts = conflicts.into_iter().map(|path| {
        let why = "differs from the source and waits for a decision";
        (path, why.to_owned())
    });
    let kept = kept.into_iter().map(|path| {
        let why = "was there before, differs from the source and was kept";
        (path, why.to_owned())
    });
    failed.chain(flagged).chain(conflicts).chain(kept).collect()
}

/// Why nothing was saved.
#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    /// The caller did not want it any more.
    #[error("stopped")]
    Stopped,
    /// There is a file of that name.
    #[error("{} is there already; choose another name", .0.display())]
    Exists(PathBuf),
    /// Nothing the copy put there is there unchanged.
    #[error("there is no file to list: {0}")]
    Nothing(String),
    /// The journal can't be read.
    #[error("cannot read the job's journal: {0}")]
    Journal(String),
    /// The list can't be written.
    #[error("cannot write {}: {why}", .path.display())]
    Write {
        /// Where.
        path: PathBuf,
        /// Why.
        why: String,
    },
}

impl Copied {
    fn records(&self) -> Result<Vec<FileRecord>, SaveError> {
        if !self.journal.is_file() {
            return Err(SaveError::Journal("it is no longer there".into()));
        }
        let mut records = SqliteJournal::open(&self.journal)
            .and_then(|mut j| j.records())
            .map_err(|e| SaveError::Journal(e.to_string()))?;
        records.retain(|r| {
            r.state != FileState::Pending
                || self.not_copied.contains_key(&r.entry.rel_path)
                || self.filter.keeps(&r.entry)
        });
        Ok(records)
    }

    /// Where to write the list: into `folder`, or else the target folder,
    /// under a name that is free.
    pub fn plan(&self, folder: Option<&Path>) -> Result<Plan, SaveError> {
        let records = self.records()?;
        let folder = folder.unwrap_or(&self.dest);
        let path = self
            .names(folder, &records)
            .find(|p| std::fs::symlink_metadata(p).is_err())
            .ok_or_else(|| self.no_name(folder, &records))?;
        Ok(Plan {
            base: base_of(&self.dest, folder).0,
            path,
        })
    }

    /// The names a list in `folder` can have, the best one first.
    fn names(&self, folder: &Path, records: &[FileRecord]) -> impl Iterator<Item = PathBuf> {
        let name = list_name(&self.dest, self.filter.several, records);
        let folder = folder.to_owned();
        (1..1000).map(move |n: u32| {
            let n = if n == 1 {
                String::new()
            } else {
                format!(" ({n})")
            };
            folder.join(format!("{name}{n}.{}", list::EXTENSION))
        })
    }

    /// All of [`names`](Self::names) are taken.
    fn no_name(&self, folder: &Path, records: &[FileRecord]) -> SaveError {
        SaveError::Exists(self.names(folder, records).next().unwrap_or_default())
    }

    /// Write the list into the target folder, under the first free name. If a
    /// list there says the same already, that one stays as it is, and `true`
    /// comes with it. `tell` as for [`save`](Self::save).
    pub fn save_beside(
        &self,
        tell: &mut dyn FnMut(Progress) -> bool,
    ) -> Result<(Saved, bool), SaveError> {
        let records = self.records()?;
        let (lines, mut saved) = self.make(&records, &self.dest, tell)?;
        for path in self.names(&self.dest, &records) {
            saved.plan.path.clone_from(&path);
            match std::fs::symlink_metadata(&path) {
                Ok(m) if m.is_file() && m.len() == lines.len() as u64 => {
                    if std::fs::read(&path).is_ok_and(|there| same_lines(&there, &lines)) {
                        return Ok((saved, true));
                    }
                }
                Ok(_) => {}
                Err(_) => match write_new(&path, &lines) {
                    Ok(()) => return Ok((saved, false)),
                    // Another copy was faster.
                    Err(SaveError::Exists(_)) => {}
                    Err(e) => return Err(e),
                },
            }
        }
        Err(self.no_name(&self.dest, &records))
    }

    /// Write the list to `path`. `tell` hears how far it is and says
    /// whether to go on.
    pub fn save(
        &self,
        path: &Path,
        tell: &mut dyn FnMut(Progress) -> bool,
    ) -> Result<Saved, SaveError> {
        let folder = path.parent().unwrap_or(path);
        let cannot_write = |e: io::Error| SaveError::Write {
            path: path.to_owned(),
            why: e.to_string(),
        };
        // Told before anything is read, which can take long.
        if std::fs::symlink_metadata(path).is_ok() {
            return Err(SaveError::Exists(path.to_owned()));
        }
        if !std::fs::metadata(folder).map_err(cannot_write)?.is_dir() {
            return Err(cannot_write(io::ErrorKind::NotADirectory.into()));
        }

        let (lines, mut saved) = self.make(&self.records()?, folder, tell)?;
        path.clone_into(&mut saved.plan.path);
        write_new(path, &lines)?;
        Ok(saved)
    }

    /// The text of a list in `folder`, and what is in it (with no path yet).
    fn make(
        &self,
        records: &[FileRecord],
        folder: &Path,
        tell: &mut dyn FnMut(Progress) -> bool,
    ) -> Result<(Vec<u8>, Saved), SaveError> {
        let mut progress = Progress {
            files_total: records.len() as u64,
            ..Default::default()
        };
        let found = self.look_up(records, &mut progress, tell)?;
        progress.bytes_to_read = found
            .iter()
            .zip(records)
            .filter(|(f, _)| matches!(f, Found::ToRead))
            .map(|(_, r)| r.entry.size)
            .sum();

        let (base, prefix) = base_of(&self.dest, folder);
        let mut lines = Vec::new();
        let mut saved = Saved {
            plan: Plan {
                path: PathBuf::new(),
                base,
            },
            files: 0,
            files_read: 0,
            left_out: Vec::new(),
        };
        for (found, r) in found.into_iter().zip(records) {
            let rel = &r.entry.rel_path;
            let found = match found {
                Found::ToRead => {
                    let before = progress.bytes_read;
                    match self.hash(r, &mut progress, tell) {
                        Ok(hash) => {
                            saved.files_read += 1;
                            Found::Listed(hash)
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                            return Err(SaveError::Stopped);
                        }
                        Err(e) => {
                            progress.bytes_read = before + r.entry.size;
                            Found::LeftOut(format!("could not be read: {e}"))
                        }
                    }
                }
                found => found,
            };
            match found {
                Found::Listed(hash) => {
                    list::write_line(&mut lines, &format!("{prefix}{rel}"), &hash)
                        .expect("memory takes it");
                    saved.files += 1;
                }
                Found::LeftOut(why) => saved.left_out.push((rel.clone(), why)),
                Found::ToRead => unreachable!("read above"),
            }
        }
        if saved.files == 0 {
            return Err(SaveError::Nothing(match saved.left_out.first() {
                Some((rel, why)) => format!("{rel} {why}"),
                None => "the transfer has none".into(),
            }));
        }
        if !tell(progress) {
            return Err(SaveError::Stopped);
        }
        Ok((lines, saved))
    }

    /// What there is of each file at the target now.
    fn look_up(
        &self,
        records: &[FileRecord],
        progress: &mut Progress,
        tell: &mut dyn FnMut(Progress) -> bool,
    ) -> Result<Vec<Found>, SaveError> {
        let mut found = Vec::with_capacity(records.len());
        for some in records.chunks(LOOKUPS * 64) {
            if !tell(*progress) {
                return Err(SaveError::Stopped);
            }
            let next = AtomicUsize::new(0);
            let mut here: Vec<(usize, Found)> = std::thread::scope(|s| {
                let look = || {
                    let mut mine = Vec::new();
                    while let i = next.fetch_add(1, Ordering::Relaxed)
                        && let Some(r) = some.get(i)
                    {
                        mine.push((i, self.look(r)));
                    }
                    mine
                };
                let threads: Vec<_> = (0..LOOKUPS.min(some.len()))
                    .map(|_| s.spawn(look))
                    .collect();
                threads
                    .into_iter()
                    .flat_map(|t| t.join().expect("looking up does not panic"))
                    .collect()
            });
            here.sort_unstable_by_key(|(i, _)| *i);
            found.extend(here.into_iter().map(|(_, f)| f));
            progress.files_done += some.len() as u64;
        }
        Ok(found)
    }

    fn look(&self, r: &FileRecord) -> Found {
        let left_out = |why: &str| Found::LeftOut(why.into());
        if let Some(why) = self.not_copied.get(&r.entry.rel_path) {
            return left_out(why);
        }
        let there = match std::fs::symlink_metadata(join_rel(&self.dest, &r.entry.rel_path)) {
            Ok(m) if m.is_file() => (m.len(), m.modified().map_or(UnixNanos::MIN, to_unix_nanos)),
            Ok(_) => return left_out("is no longer a file"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return left_out("is not in the target folder");
            }
            Err(e) => return Found::LeftOut(format!("could not be read: {e}")),
        };
        let same = same_version(there, (r.entry.size, r.entry.mtime));
        match (r.state, r.expected) {
            (FileState::Committed, Some(hash)) if same => Found::Listed(hash),
            (FileState::Committed, _) => left_out("has changed since the transfer"),
            (FileState::Pending, _) if same => Found::ToRead,
            (FileState::Pending, _)
                if self.by_hash && there.0 == r.entry.size && there.1 <= self.started =>
            {
                Found::ToRead
            }
            (FileState::Pending, _) => left_out("differs from the source"),
            _ => left_out("was not copied"),
        }
    }

    fn hash(
        &self,
        r: &FileRecord,
        progress: &mut Progress,
        tell: &mut dyn FnMut(Progress) -> bool,
    ) -> io::Result<Digest> {
        let mut h = Hasher::default();
        let path = join_rel(&self.dest, &r.entry.rel_path);
        let len = read_from_disk(&path, BLOCK, |block| {
            h.update(block);
            progress.bytes_read += block.len() as u64;
            if tell(*progress) {
                Ok(())
            } else {
                Err(io::ErrorKind::Interrupted.into())
            }
        })?;
        if len != r.entry.size {
            return Err(io::Error::other("it changed meanwhile"));
        }
        Ok(h.finish())
    }
}

/// A file of the copy at its target.
enum Found {
    /// As it was copied, with this hash.
    Listed(Digest),
    /// There before the copy: to be read.
    ToRead,
    /// Not for the list, and why.
    LeftOut(String),
}

/// What to call the list: like the one folder or file that was put into the
/// target folder, or else like the target folder. The files of a folder
/// copied alone (not `several`) are directly in the target folder.
fn list_name(dest: &Path, several: bool, records: &[FileRecord]) -> String {
    let top = |r: &FileRecord| {
        let rel = r.entry.rel_path.as_str();
        rel.split_once('/').map_or(rel, |(top, _)| top).to_owned()
    };
    let only = match records {
        [one] if !one.entry.rel_path.contains('/') => Some(top(one)),
        [first, rest @ ..] if several => {
            let first = top(first);
            rest.iter().all(|r| top(r) == first).then_some(first)
        }
        _ => None,
    };
    only.or_else(|| Some(dest.file_name()?.to_string_lossy().into_owned()))
        // A whole drive.
        .unwrap_or_else(|| "checksums".into())
}

/// The folder the paths of a list in `folder` start from, and what goes in
/// front of a path inside `dest`: `folder` if `dest` is in it, so that
/// other tools find the files from where the list is; else `dest`.
fn base_of(dest: &Path, folder: &Path) -> (PathBuf, String) {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_owned());
    let inside = real(dest).strip_prefix(real(folder)).ok().and_then(|rest| {
        rest.iter()
            .map(|name| Some(format!("{}/", name.to_str()?)))
            .collect::<Option<String>>()
    });
    match inside {
        Some(prefix) => (folder.to_owned(), prefix),
        None => (dest.to_owned(), String::new()),
    }
}

/// Whether two lists have the same lines, in whatever order.
fn same_lines(a: &[u8], b: &[u8]) -> bool {
    let sorted = |text: &[u8]| {
        let mut lines: Vec<_> = text.split(|b| *b == b'\n').map(<[u8]>::to_vec).collect();
        lines.sort_unstable();
        lines
    };
    a == b || sorted(a) == sorted(b)
}

/// Write a file that is there completely or not at all, and never in the
/// place of another.
fn write_new(path: &Path, data: &[u8]) -> Result<(), SaveError> {
    let cannot_write = |e: io::Error| SaveError::Write {
        path: path.to_owned(),
        why: e.to_string(),
    };
    // Apart from what another job writes at the same time.
    static WRITTEN: AtomicUsize = AtomicUsize::new(0);
    let n = WRITTEN.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".{}-{n}.tmp", std::process::id()));
    let tmp = path.with_file_name(name);
    let written = std::fs::File::create(&tmp).and_then(|mut f| {
        f.write_all(data)?;
        f.sync_all()
    });
    let placed = written.and_then(|()| match std::fs::hard_link(&tmp, path) {
        Ok(()) => std::fs::remove_file(&tmp),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        // No links there (FAT, some shares).
        Err(_) if std::fs::symlink_metadata(path).is_err() => std::fs::rename(&tmp, path),
        Err(_) => Err(io::ErrorKind::AlreadyExists.into()),
    });
    placed.map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        match e.kind() {
            io::ErrorKind::AlreadyExists => SaveError::Exists(path.to_owned()),
            _ => cannot_write(e),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gannet_core::manifest::{FileMeta, ManifestEntry};
    use std::time::{Duration, SystemTime};

    /// A copy whose target has `files` (path, contents, state in the
    /// journal), all with the time the journal says.
    fn copied(dir: &Path, files: &[(&str, &[u8], FileState)]) -> Copied {
        let dest = dir.join("Archive");
        let journal = dir.join("j.db");
        let mut j = SqliteJournal::open(&journal).unwrap();
        for (id, (rel, data, state)) in files.iter().enumerate() {
            let path = join_rel(&dest, rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, data).unwrap();
            let mtime = to_unix_nanos(std::fs::metadata(&path).unwrap().modified().unwrap());
            let id = id as u64;
            j.add_entries(&[ManifestEntry {
                id,
                rel_path: (*rel).into(),
                size: data.len() as u64,
                mtime,
                meta: FileMeta::default(),
            }])
            .unwrap();
            let hash = Hasher::digest(data);
            if *state == FileState::Committed {
                use FileState as S;
                for s in [S::Sending, S::Written, S::Verified, S::Committing] {
                    j.set_state(id, s, Some(hash)).unwrap();
                }
                j.set_state(id, S::Committed, None).unwrap();
            }
        }
        Copied {
            dest,
            journal,
            not_copied: HashMap::new(),
            filter: Filter::default(),
            by_hash: false,
            started: to_unix_nanos(SystemTime::now()),
        }
    }

    const DONE: FileState = FileState::Committed;
    const THERE: FileState = FileState::Pending;

    fn save(c: &Copied) -> (Saved, String) {
        let plan = c.plan(None).unwrap();
        let saved = c.save(&plan.path, &mut |_| true).unwrap();
        assert_eq!(saved.plan, plan);
        let text = std::fs::read_to_string(&plan.path).unwrap();
        (saved, text)
    }

    #[test]
    fn copied_files_are_listed_with_the_hash_of_the_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let c = copied(
            tmp.path(),
            &[
                ("Karte 1/b.mov", b"second", DONE),
                ("Karte 1/Köln Straße.mov", b"first clip\n", DONE),
                ("Karte 1/leer.txt", b"", THERE),
            ],
        );
        // Several sources: each has its name in the target folder.
        let mut c = c;
        c.filter.several = true;
        let (saved, text) = save(&c);
        assert_eq!(
            text,
            "885b08846244feb4e13dcb4be2a53071  Karte 1/b.mov\n\
             0402eb3474012b7a6d8cd9e3dbf76df2  Karte 1/Köln Straße.mov\n\
             99aa06d3014798d86001c324468d497f  Karte 1/leer.txt\n"
        );
        assert_eq!((saved.files, saved.files_read), (3, 1));
        assert_eq!(saved.left_out, []);
        assert_eq!(saved.plan.path, c.dest.join("Karte 1.xxh128"));
        // Only the list was added; the next one gets another name.
        assert_eq!(std::fs::read_dir(&c.dest).unwrap().count(), 2);
        assert_eq!(
            c.plan(None).unwrap().path,
            c.dest.join("Karte 1 (2).xxh128")
        );
        let again = c.save(&saved.plan.path, &mut |_| true);
        assert!(matches!(again, Err(SaveError::Exists(_))), "{again:?}");
        assert_eq!(std::fs::read_to_string(&saved.plan.path).unwrap(), text);
    }

    /// The journal's hash is not looked at again: only size and time tell.
    #[test]
    fn what_is_not_as_copied_is_left_out_and_named() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = copied(
            tmp.path(),
            &[
                ("ok", b"1", DONE),
                ("grown", b"1", DONE),
                ("later", b"1", DONE),
                ("gone", b"1", DONE),
                ("folder", b"1", DONE),
                ("kept", b"1", THERE),
                ("other", b"1", THERE),
                ("filtered.txt", b"1", THERE),
                ("failed", b"1", THERE),
            ],
        );
        c.filter = Filter {
            exclude: vec![gannet_core::filter::Glob::new("*.txt").unwrap()],
            ..Default::default()
        };
        c.not_copied = [("kept", "was there"), ("failed", "failed: no")]
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
            .into();
        let at = |n: &str| c.dest.join(n);
        std::fs::write(at("grown"), b"12").unwrap();
        for n in ["later", "other"] {
            std::fs::File::options()
                .write(true)
                .open(at(n))
                .unwrap()
                .set_modified(SystemTime::now() + Duration::from_secs(5))
                .unwrap();
        }
        for n in ["gone", "folder"] {
            std::fs::remove_file(at(n)).unwrap();
        }
        std::fs::create_dir(at("folder")).unwrap();
        let (saved, text) = save(&c);
        assert_eq!(text.lines().count(), 1, "{text}");
        assert_eq!(saved.plan.path, at("Archive.xxh128"));
        let left: Vec<_> = saved
            .left_out
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        assert_eq!(
            left,
            [
                ("grown", "has changed since the transfer"),
                ("later", "has changed since the transfer"),
                ("gone", "is not in the target folder"),
                ("folder", "is no longer a file"),
                ("kept", "was there"),
                ("other", "differs from the source"),
                ("failed", "failed: no"),
            ]
        );
    }

    /// The copy compared the contents: an older file with another time is
    /// the same, one written after the copy began is not known to be.
    #[test]
    fn files_found_identical_by_hash_may_have_another_time() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = copied(tmp.path(), &[("old", b"1", THERE), ("new", b"1", THERE)]);
        let time = |n: &str, t: SystemTime| {
            let f = std::fs::File::options().write(true).open(c.dest.join(n));
            f.unwrap().set_modified(t).unwrap();
        };
        time("old", SystemTime::now() - Duration::from_secs(1000));
        time("new", SystemTime::now() + Duration::from_secs(1000));
        c.by_hash = true;
        let (saved, _) = save(&c);
        assert_eq!((saved.files_read, saved.left_out.len()), (1, 1));
        assert_eq!(saved.left_out[0].0, "new");
    }

    #[test]
    fn paths_start_where_the_list_is_if_the_files_are_below_it() {
        let tmp = tempfile::tempdir().unwrap();
        let c = copied(tmp.path(), &[("a/b", b"1", DONE), ("c", b"1", DONE)]);
        let line = |folder: &Path| {
            let plan = c.plan(Some(folder)).unwrap();
            let saved = c.save(&plan.path, &mut |_| true).unwrap();
            let text = std::fs::read_to_string(&plan.path).unwrap();
            let first = text.lines().next().unwrap().split_once("  ").unwrap().1;
            (saved.plan.base, first.to_owned())
        };
        assert_eq!(line(tmp.path()), (tmp.path().into(), "Archive/a/b".into()));
        assert_eq!(line(&c.dest), (c.dest.clone(), "a/b".into()));
        // From elsewhere, or from inside: from the target folder.
        let elsewhere = tmp.path().join("Lists");
        std::fs::create_dir(&elsewhere).unwrap();
        assert_eq!(line(&elsewhere), (c.dest.clone(), "a/b".into()));
        assert_eq!(line(&c.dest.join("a")), (c.dest.clone(), "a/b".into()));
    }

    #[test]
    fn stopped_or_failed_saving_leaves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let c = copied(tmp.path(), &[("a", b"1", DONE), ("b", &[7; 9000], THERE)]);
        let path = c.plan(None).unwrap().path;
        // At the start, while reading, and before writing.
        for stop_at in 0..3 {
            let mut calls = 0;
            let r = c.save(&path, &mut |_| {
                calls += 1;
                calls <= stop_at
            });
            assert!(matches!(r, Err(SaveError::Stopped)), "{stop_at}: {r:?}");
        }
        // The name was taken while it was written.
        std::fs::write(tmp.path().join("taken"), b"mine").unwrap();
        let r = write_new(&tmp.path().join("taken"), b"x");
        assert!(matches!(r, Err(SaveError::Exists(_))), "{r:?}");
        assert_eq!(std::fs::read(tmp.path().join("taken")).unwrap(), b"mine");
        let r = c.save(&tmp.path().join("no/such.xxh128"), &mut |_| true);
        assert!(matches!(r, Err(SaveError::Write { .. })), "{r:?}");
        assert_eq!(std::fs::read_dir(&c.dest).unwrap().count(), 2);
        // Archive, the journal and "taken".
        let left: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert_eq!(left, [""; 0]);
    }

    #[test]
    fn a_copy_with_nothing_left_writes_no_list() {
        let tmp = tempfile::tempdir().unwrap();
        let c = copied(tmp.path(), &[("a", b"1", DONE)]);
        std::fs::remove_file(c.dest.join("a")).unwrap();
        let path = c.plan(None).unwrap().path;
        let r = c.save(&path, &mut |_| true);
        assert!(matches!(r, Err(SaveError::Nothing(_))), "{r:?}");
        assert!(!path.exists());
    }

    #[test]
    fn a_list_beside_the_files_is_saved_once() {
        let tmp = tempfile::tempdir().unwrap();
        let c = copied(tmp.path(), &[("a.mov", b"aa", DONE), ("b.mov", b"b", DONE)]);
        let lists = || {
            let files = std::fs::read_dir(&c.dest).unwrap();
            files
                .filter(|f| {
                    let name = f.as_ref().unwrap().file_name();
                    name.to_string_lossy().contains("xxh128")
                })
                .count()
        };
        // Whoever stops it gets no list, and no part of one.
        assert!(matches!(
            c.save_beside(&mut |_| false),
            Err(SaveError::Stopped)
        ));
        assert_eq!(lists(), 0);
        let (first, was_there) = c.save_beside(&mut |_| true).unwrap();
        assert!(!was_there && first.plan.path.ends_with("Archive.xxh128"));
        // The same lines in another order are the same list.
        let text = std::fs::read_to_string(&first.plan.path).unwrap();
        let turned: String = text.lines().rev().map(|l| format!("{l}\n")).collect();
        assert_ne!(text, turned);
        std::fs::write(&first.plan.path, turned).unwrap();
        let (again, was_there) = c.save_beside(&mut |_| true).unwrap();
        assert!(was_there && again.plan.path == first.plan.path);
        // Another list stays, and so does whatever else has the name.
        std::fs::write(&first.plan.path, "mine").unwrap();
        std::fs::create_dir(c.dest.join("Archive (2).xxh128")).unwrap();
        let (third, was_there) = c.save_beside(&mut |_| true).unwrap();
        assert!(!was_there && third.plan.path.ends_with("Archive (3).xxh128"));
        assert_eq!(std::fs::read(&first.plan.path).unwrap(), b"mine");
        assert_eq!(lists(), 3);
    }

    #[test]
    fn a_list_is_named_after_what_was_copied() {
        let r = |rel: &str| FileRecord {
            entry: ManifestEntry {
                id: 0,
                rel_path: rel.into(),
                size: 0,
                mtime: 0,
                meta: FileMeta::default(),
            },
            state: DONE,
            expected: None,
            resume_at: 0,
        };
        let dest = Path::new("x").join("Archive");
        assert_eq!(list_name(&dest, false, &[r("take.mov")]), "take.mov");
        let reel = [r("reel/1"), r("reel/2")];
        assert_eq!(list_name(&dest, true, &reel), "reel");
        assert_eq!(list_name(&dest, false, &reel), "Archive");
        assert_eq!(list_name(&dest, true, &[r("reel/1"), r("2")]), "Archive");
        let root = if cfg!(windows) { r"D:\" } else { "/" };
        assert_eq!(
            list_name(Path::new(root), false, &[r("a"), r("b")]),
            "checksums"
        );
    }
}
