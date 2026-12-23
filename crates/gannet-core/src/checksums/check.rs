//! Check the files of a folder against a checksum list.
//!
//! Every file the list names is read from the disk, past this PC's cache
//! where the platform allows it, and hashed. Nothing is ever written. The
//! list is not trusted: links in the folder are not followed, so nothing
//! outside of it is read.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use unicode_normalization::UnicodeNormalization as _;

use super::list::{Expected, List};
use super::{HashKind, hex};
use crate::hash::read_ahead;
use crate::receiver::Progress;
use crate::scan::join_rel;

/// Read this much at a time.
const BLOCK: usize = 4 * 1024 * 1024;

/// Files looked up at the same time: on a share each takes a round trip.
const LOOKUPS: usize = 8;

/// Files read at the same time from a share or an SSD. A hard disk reads
/// one: several would make its heads jump between them.
const READERS: usize = 4;

/// What came out for one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verdict {
    /// It has the hash the list says.
    Ok,
    /// It has another.
    Changed,
    /// It is not there.
    Missing,
    /// It could not be read.
    Unreadable,
    /// The list does not say it in a way that can be checked.
    NotChecked,
    /// It is in the folder, but not in the list. Says nothing against the
    /// files that are.
    Unlisted,
}

impl Verdict {
    /// Every verdict, in the order they are told.
    pub const ALL: [Self; 6] = [
        Self::Changed,
        Self::Missing,
        Self::Unreadable,
        Self::NotChecked,
        Self::Unlisted,
        Self::Ok,
    ];

    /// Whether the files can't be called good with one of these.
    pub fn is_problem(self) -> bool {
        !matches!(self, Self::Ok | Self::Unlisted)
    }
}

/// A file and what came out for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Its path in the list, or below the folder.
    pub path: String,
    /// Its size, where it is there.
    pub size: u64,
    /// `None` while it waits or is read.
    pub verdict: Option<Verdict>,
    /// Bytes of it read so far, while it is.
    pub reading: Option<u64>,
    /// Why, for all that are not OK.
    pub note: String,
    /// The hash it has now, once read.
    pub hash: String,
}

/// How many files came out how.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub ok: u64,
    pub changed: u64,
    pub missing: u64,
    pub unreadable: u64,
    pub not_checked: u64,
    pub unlisted: u64,
    /// The folder holds far more files than the list; not all were counted.
    pub unlisted_more: bool,
}

impl Counts {
    /// Files that keep the check from being good.
    pub fn problems(&self) -> u64 {
        self.changed + self.missing + self.unreadable + self.not_checked
    }

    fn slot(&mut self, v: Verdict) -> &mut u64 {
        match v {
            Verdict::Ok => &mut self.ok,
            Verdict::Changed => &mut self.changed,
            Verdict::Missing => &mut self.missing,
            Verdict::Unreadable => &mut self.unreadable,
            Verdict::NotChecked => &mut self.not_checked,
            Verdict::Unlisted => &mut self.unlisted,
        }
    }
}

/// Why a check did not get to its end.
#[derive(Debug)]
pub enum CheckError {
    /// It was cancelled.
    Stopped,
    /// The folder can't be read, or went away meanwhile.
    Folder(PathBuf, io::Error),
}

impl std::fmt::Display for CheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped => f.write_str("stopped"),
            Self::Folder(path, e) => write!(f, "cannot read {}: {e}", path.display()),
        }
    }
}

impl std::error::Error for CheckError {}

/// A file of the list.
#[derive(Debug)]
struct Item {
    path: String,
    expected: Vec<Expected>,
}

#[derive(Debug)]
struct Found {
    verdict: Verdict,
    note: String,
    hash: String,
}

/// What is known so far.
#[derive(Debug, Default)]
struct State {
    /// By item.
    sizes: Vec<u64>,
    found: Vec<Option<Found>>,
    /// Items being read, and how much of each was.
    reading: Vec<(usize, u64)>,
    /// Items that came out bad, and those that came out good.
    bad: Vec<usize>,
    good: Vec<usize>,
    unlisted: Vec<Row>,
    counts: Counts,
}

/// A check, before, while and after it runs.
#[derive(Debug)]
pub struct Check {
    folder: PathBuf,
    /// The list's own file, which does not count as unlisted.
    list: PathBuf,
    items: Vec<Item>,
    state: Mutex<State>,
}

impl Check {
    /// A check of the files below `folder` against `list`, which was read
    /// from the file `own`.
    pub fn new(folder: PathBuf, list: List, own: PathBuf) -> Self {
        let mut items: Vec<Item> = Vec::with_capacity(list.entries.len() + list.bad.len());
        let mut found: Vec<Option<Found>> = Vec::with_capacity(items.capacity());
        for e in list.entries {
            items.push(Item {
                path: e.path,
                expected: e.expected,
            });
            found.push(None);
        }
        let first_bad = items.len();
        for b in list.bad {
            items.push(Item {
                path: b.text,
                expected: Vec::new(),
            });
            found.push(Some(Found {
                verdict: Verdict::NotChecked,
                note: format!("line {} of the list: {}", b.line, b.why),
                hash: String::new(),
            }));
        }
        let state = State {
            sizes: vec![0; items.len()],
            bad: (first_bad..items.len()).collect(),
            counts: Counts {
                not_checked: (items.len() - first_bad) as u64,
                ..Counts::default()
            },
            found,
            ..State::default()
        };
        Self {
            folder,
            list: own,
            items,
            state: Mutex::new(state),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// How many files came out how so far.
    pub fn counts(&self) -> Counts {
        self.state().counts
    }

    /// The files being read now.
    pub fn current_files(&self) -> Vec<String> {
        let state = self.state();
        let mut files: Vec<String> = (state.reading.iter())
            .map(|(i, _)| self.items[*i].path.clone())
            .collect();
        files.sort();
        files
    }

    /// Some of the files, and how many there are. Those being read come
    /// first, then the ones with a problem, the ones that are not in the
    /// list, the good ones (the latest first while `running`), and those
    /// that wait.
    pub fn page(&self, offset: usize, limit: usize, problems: bool) -> (Vec<Row>, usize) {
        let state = self.state();
        let row = |i: &usize| self.row(&state, *i);
        if problems {
            let rows = state.bad.iter().skip(offset).take(limit).map(row);
            return (rows.collect(), state.bad.len());
        }
        let reading: HashSet<usize> = state.reading.iter().map(|(i, _)| *i).collect();
        let waiting = (0..self.items.len())
            .filter(|i| state.found[*i].is_none() && !reading.contains(i))
            .map(|i| self.row(&state, i));
        let rows = (state.reading.iter().map(|(i, _)| i))
            .chain(&state.bad)
            .map(row)
            .chain(state.unlisted.iter().cloned())
            .chain(state.good.iter().rev().map(row))
            .chain(waiting)
            .skip(offset)
            .take(limit)
            .collect();
        (rows, self.items.len() + state.unlisted.len())
    }

    /// Every file that came out somehow: the problems first, then those
    /// that are not in the list, then the good ones; each in the list's
    /// order. `each` can end it with an error.
    pub fn results(&self, mut each: impl FnMut(&Row) -> io::Result<()>) -> io::Result<()> {
        let state = self.state();
        for verdict in Verdict::ALL {
            if verdict == Verdict::Unlisted {
                for row in &state.unlisted {
                    each(row)?;
                }
                continue;
            }
            for i in 0..self.items.len() {
                if state.found[i]
                    .as_ref()
                    .is_some_and(|f| f.verdict == verdict)
                {
                    each(&self.row(&state, i))?;
                }
            }
        }
        Ok(())
    }

    fn row(&self, state: &State, i: usize) -> Row {
        let found = state.found[i].as_ref();
        Row {
            path: self.items[i].path.clone(),
            size: state.sizes[i],
            verdict: found.map(|f| f.verdict),
            reading: (state.reading.iter()).find_map(|(r, at)| (*r == i).then_some(*at)),
            note: found.map(|f| f.note.clone()).unwrap_or_default(),
            hash: found.map(|f| f.hash.clone()).unwrap_or_default(),
        }
    }

    /// Item `i` came out as `found`.
    fn tell(&self, progress: &Progress, i: usize, found: Found) {
        let verdict = found.verdict;
        {
            let mut state = self.state();
            state.reading.retain(|(r, _)| *r != i);
            state.found[i] = Some(found);
            *state.counts.slot(verdict) += 1;
            if verdict.is_problem() {
                state.bad.push(i);
            } else {
                state.good.push(i);
            }
        }
        progress.files_done.fetch_add(1, Ordering::Relaxed);
        if verdict.is_problem() {
            progress.files_failed.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Do it. How far it is shows in `progress`, which can also cancel it.
    pub fn run(&self, progress: &Arc<Progress>) -> Result<Counts, CheckError> {
        let gone = |e| CheckError::Folder(self.folder.clone(), e);
        std::fs::read_dir(&self.folder).map_err(gone)?;
        let unusable = self.state().bad.len() as u64;
        let set = |c: &std::sync::atomic::AtomicU64, n| c.store(n, Ordering::Relaxed);
        set(&progress.files_total, self.items.len() as u64);
        set(&progress.files_done, unusable);
        set(&progress.files_failed, unusable);

        let there = self.look_up(progress);
        if !progress.is_cancelled() {
            self.look_for_others(progress);
        }
        self.read(&there, progress);
        if progress.is_cancelled() {
            self.state().reading.clear();
            return Err(CheckError::Stopped);
        }
        // A drive that was pulled out has not lost its files.
        std::fs::read_dir(&self.folder).map_err(gone)?;
        Ok(self.counts())
    }

    /// Find each file, all of them before the first is read: the sizes tell
    /// how much there is to do. Returns where those to read are.
    fn look_up(&self, progress: &Progress) -> Vec<(usize, PathBuf)> {
        let next = AtomicUsize::new(0);
        let folders = Mutex::new(HashMap::new());
        let there = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for _ in 0..LOOKUPS.min(self.items.len()) {
                s.spawn(|| {
                    while !progress.is_cancelled() {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = self.items.get(i) else {
                            break;
                        };
                        if self.state().found[i].is_some() {
                            continue;
                        }
                        let bad = |verdict, note: String| Found {
                            verdict,
                            note,
                            hash: String::new(),
                        };
                        match self.find(&item.path, &folders) {
                            Look::File(path, size) => {
                                self.state().sizes[i] = size;
                                if item.expected.iter().all(|e| e.kinds.is_empty()) {
                                    let why = "gannet can't compute this kind of checksum";
                                    self.tell(
                                        progress,
                                        i,
                                        bad(Verdict::NotChecked, why.to_owned()),
                                    );
                                    continue;
                                }
                                progress.bytes_total.fetch_add(size, Ordering::Relaxed);
                                (there.lock().unwrap_or_else(|p| p.into_inner())).push((i, path));
                            }
                            Look::Missing => {
                                let why = "is not in the folder";
                                self.tell(progress, i, bad(Verdict::Missing, why.to_owned()));
                            }
                            Look::Other(why) => {
                                self.tell(progress, i, bad(Verdict::Unreadable, why));
                            }
                        }
                    }
                });
            }
        });
        let mut there = there.into_inner().unwrap_or_else(|p| p.into_inner());
        // The list's order, mostly the order they lie on the disk in.
        there.sort_unstable_by_key(|(i, _)| *i);
        there
    }

    fn find(&self, rel: &str, folders: &Mutex<HashMap<String, bool>>) -> Look {
        match self.find_as(rel, folders) {
            // macOS can write an umlaut as a letter and its dots, others
            // write one character; copying can turn one into the other.
            Look::Missing => {
                for other in [rel.nfc().collect::<String>(), rel.nfd().collect()] {
                    if other != rel {
                        match self.find_as(&other, folders) {
                            Look::Missing => {}
                            found => return found,
                        }
                    }
                }
                Look::Missing
            }
            found => found,
        }
    }

    /// Look at `rel`, which must not lead through a link.
    fn find_as(&self, rel: &str, folders: &Mutex<HashMap<String, bool>>) -> Look {
        let link = |rel: &str| Look::Other(format!("{rel} is a link, which gannet doesn't follow"));
        for (at, _) in rel.match_indices('/') {
            let folder = &rel[..at];
            let known = (folders.lock().unwrap_or_else(|p| p.into_inner()))
                .get(folder)
                .copied();
            let is_link = match known {
                Some(l) => l,
                None => {
                    let l = std::fs::symlink_metadata(join_rel(&self.folder, folder))
                        .is_ok_and(|m| m.file_type().is_symlink());
                    (folders.lock().unwrap_or_else(|p| p.into_inner()))
                        .insert(folder.to_owned(), l);
                    l
                }
            };
            if is_link {
                return link(folder);
            }
        }
        let path = join_rel(&self.folder, rel);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => Look::File(path, m.len()),
            Ok(m) if m.file_type().is_symlink() => link(rel),
            Ok(m) if m.is_dir() => Look::Other("is a folder, not a file".into()),
            Ok(_) => Look::Other("is not a regular file".into()),
            Err(e) if is_absent(&e) => Look::Missing,
            Err(e) => Look::Other(e.to_string()),
        }
    }

    /// Note the files the list does not name. A folder with far more files
    /// than the list (a whole drive, say) is not gone through to its end.
    fn look_for_others(&self, progress: &Progress) {
        let known: HashSet<String> = self.items.iter().map(|i| same_name(&i.path)).collect();
        let most = 100_000 + self.items.len() * 10;
        let mut seen = 0;
        let mut open = vec![(self.folder.clone(), String::new())];
        while let Some((folder, rel)) = open.pop() {
            let Ok(entries) = std::fs::read_dir(&folder) else {
                continue;
            };
            let mut files = Vec::new();
            let mut below = Vec::new();
            for e in entries.filter_map(Result::ok) {
                if progress.is_cancelled() {
                    return;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                let path = if rel.is_empty() {
                    name.clone()
                } else {
                    format!("{rel}/{name}")
                };
                // Of a link, the kind is "link": it is not followed.
                match e.file_type() {
                    Ok(t) if t.is_dir() && !SYSTEM_FOLDERS.contains(&name.as_str()) => {
                        below.push((e.path(), path));
                    }
                    Ok(t) if t.is_file() && !SYSTEM_FILES.contains(&name.as_str()) => {
                        seen += 1;
                        if !known.contains(&same_name(&path)) && e.path() != self.list {
                            files.push(Row {
                                path,
                                size: e.metadata().map_or(0, |m| m.len()),
                                verdict: Some(Verdict::Unlisted),
                                reading: None,
                                note: "is not in the list".into(),
                                hash: String::new(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            files.sort_by(|a, b| a.path.cmp(&b.path));
            below.sort_by(|a, b| b.1.cmp(&a.1));
            open.extend(below);
            let mut state = self.state();
            state.counts.unlisted += files.len() as u64;
            state.unlisted.append(&mut files);
            if seen > most {
                state.counts.unlisted_more = true;
                return;
            }
        }
    }

    /// Read and hash the files in `there`.
    fn read(&self, there: &[(usize, PathBuf)], progress: &Progress) {
        let readers = if gannet_sys::direct::is_network_path(&self.folder)
            || gannet_sys::direct::has_seek_penalty(&self.folder) == Some(false)
        {
            READERS
        } else {
            1
        };
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..readers.min(there.len()) {
                s.spawn(|| {
                    progress.streams.fetch_add(1, Ordering::Relaxed);
                    while !progress.is_cancelled() {
                        let Some((i, path)) = there.get(next.fetch_add(1, Ordering::Relaxed))
                        else {
                            break;
                        };
                        if let Some(found) = self.read_one(*i, path, progress) {
                            self.tell(progress, *i, found);
                        }
                    }
                    progress.streams.fetch_sub(1, Ordering::Relaxed);
                });
            }
        });
    }

    /// `None` if it was cancelled meanwhile.
    fn read_one(&self, i: usize, path: &Path, progress: &Progress) -> Option<Found> {
        self.state().reading.push((i, 0));
        let expected = &self.items[i].expected;
        let mut hashers = Hashers::new(expected);
        let mut at = 0u64;
        let read = read_ahead(path, BLOCK, |block| {
            if progress.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            hashers.update(block);
            at += block.len() as u64;
            (progress.bytes_done).fetch_add(block.len() as u64, Ordering::Relaxed);
            if let Some(r) = self.state().reading.iter_mut().find(|(r, _)| *r == i) {
                r.1 = at;
            }
            Ok(())
        });
        if progress.is_cancelled() {
            return None;
        }
        // The amount to do was told by the sizes: put right what differs.
        let size = std::mem::replace(&mut self.state().sizes[i], at);
        if at >= size {
            progress.bytes_total.fetch_add(at - size, Ordering::Relaxed);
        } else {
            progress.bytes_total.fetch_sub(size - at, Ordering::Relaxed);
        }
        Some(match read {
            Ok(_) => hashers.compare(expected),
            Err(e) if is_absent(&e) => Found {
                verdict: Verdict::Missing,
                note: "is not in the folder any more".into(),
                hash: String::new(),
            },
            Err(e) => {
                self.state().sizes[i] = size;
                Found {
                    verdict: Verdict::Unreadable,
                    note: e.to_string(),
                    hash: String::new(),
                }
            }
        })
    }
}

/// Files and folders the system puts everywhere, and the folder ASC MHL
/// lists are in.
const SYSTEM_FILES: [&str; 3] = [".DS_Store", "Thumbs.db", "desktop.ini"];
const SYSTEM_FOLDERS: [&str; 3] = ["System Volume Information", "$RECYCLE.BIN", "ascmhl"];

/// Two paths with the same of these are the same file.
fn same_name(path: &str) -> String {
    let path: String = path.nfc().collect();
    if cfg!(any(windows, target_os = "macos")) {
        path.to_lowercase()
    } else {
        path
    }
}

fn is_absent(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// What is at a path.
enum Look {
    File(PathBuf, u64),
    Missing,
    /// Something that can't be read as a file, and why.
    Other(String),
}

/// One running hash.
enum Hasher {
    Md5(md5::Md5),
    Sha(ring::digest::Context),
    Xxh32(xxhash_rust::xxh32::Xxh32),
    Xxh64(xxhash_rust::xxh64::Xxh64),
    /// Its short or its long result.
    Xxh3(Box<xxhash_rust::xxh3::Xxh3>, bool),
}

impl Hasher {
    fn new(kind: HashKind) -> Self {
        use md5::Digest as _;
        use ring::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY, SHA256, SHA512};
        match kind {
            HashKind::Md5 => Self::Md5(md5::Md5::new()),
            HashKind::Sha1 => Self::Sha(Context::new(&SHA1_FOR_LEGACY_USE_ONLY)),
            HashKind::Sha256 => Self::Sha(Context::new(&SHA256)),
            HashKind::Sha512 => Self::Sha(Context::new(&SHA512)),
            HashKind::Xxh32 => Self::Xxh32(xxhash_rust::xxh32::Xxh32::new(0)),
            HashKind::Xxh64 => Self::Xxh64(xxhash_rust::xxh64::Xxh64::new(0)),
            HashKind::Xxh3 => Self::Xxh3(Box::default(), false),
            HashKind::Xxh128 => Self::Xxh3(Box::default(), true),
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Md5(h) => md5::Digest::update(h, data),
            Self::Sha(h) => h.update(data),
            Self::Xxh32(h) => h.update(data),
            Self::Xxh64(h) => h.update(data),
            Self::Xxh3(h, _) => h.update(data),
        }
    }

    fn finish(self) -> Vec<u8> {
        match self {
            Self::Md5(h) => md5::Digest::finalize(h).to_vec(),
            Self::Sha(h) => h.finish().as_ref().to_vec(),
            Self::Xxh32(h) => h.digest().to_be_bytes().to_vec(),
            Self::Xxh64(h) => h.digest().to_be_bytes().to_vec(),
            Self::Xxh3(h, false) => h.digest().to_be_bytes().to_vec(),
            Self::Xxh3(h, true) => h.digest128().to_be_bytes().to_vec(),
        }
    }
}

/// Every hash that is needed for one file.
struct Hashers(Vec<(HashKind, Hasher)>);

impl Hashers {
    fn new(expected: &[Expected]) -> Self {
        let mut kinds: Vec<HashKind> = Vec::new();
        for kind in expected.iter().flat_map(|e| &e.kinds) {
            if !kinds.contains(kind) {
                kinds.push(*kind);
            }
        }
        Self(kinds.into_iter().map(|k| (k, Hasher::new(k))).collect())
    }

    fn update(&mut self, data: &[u8]) {
        for (_, h) in &mut self.0 {
            h.update(data);
        }
    }

    /// Whether the file is what the list says: each hash that gannet can
    /// compute has to fit.
    fn compare(self, expected: &[Expected]) -> Found {
        let got: Vec<(HashKind, Vec<u8>)> =
            (self.0.into_iter()).map(|(k, h)| (k, h.finish())).collect();
        let of = |k: &HashKind| got.iter().find(|(kind, _)| kind == k).map(|(_, v)| v);
        let mut shown = String::new();
        for e in expected.iter().filter(|e| !e.kinds.is_empty()) {
            let fits = e.kinds.iter().find(|k| of(k) == Some(&e.value));
            let kind = fits.unwrap_or(&e.kinds[0]);
            let hash = of(kind).map(|v| hex(v)).unwrap_or_default();
            if fits.is_none() {
                return Found {
                    verdict: Verdict::Changed,
                    note: format!("the list has {}", hex(&e.value)),
                    hash,
                };
            }
            if shown.is_empty() {
                shown = hash;
            }
        }
        Found {
            verdict: Verdict::Ok,
            note: String::new(),
            hash: shown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::list;
    use super::*;

    fn write(dir: &Path, rel: &str, data: &[u8]) {
        let path = join_rel(dir, rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }

    /// Check `dir` against a list with this text.
    fn check(dir: &Path, name: &str, text: &str) -> (Check, Counts) {
        let own = dir.join(name);
        std::fs::write(&own, text).unwrap();
        let list = list::parse(text.as_bytes(), name).unwrap();
        let check = Check::new(dir.to_owned(), list, own);
        let progress = Arc::new(Progress::default());
        let counts = check.run(&progress).unwrap();
        let get = |c: &std::sync::atomic::AtomicU64| c.load(Ordering::Relaxed);
        assert_eq!(get(&progress.files_done), get(&progress.files_total));
        assert_eq!(get(&progress.bytes_done), get(&progress.bytes_total));
        assert_eq!(get(&progress.files_failed), counts.problems());
        assert_eq!(get(&progress.streams), 0);
        (check, counts)
    }

    fn rows(check: &Check) -> Vec<(String, Verdict, String)> {
        let mut rows = Vec::new();
        check
            .results(|r| {
                rows.push((r.path.clone(), r.verdict.unwrap(), r.note.clone()));
                Ok(())
            })
            .unwrap();
        rows
    }

    /// Of "hello", as the usual tools print it.
    const HELLO: [(HashKind, &str); 8] = [
        (HashKind::Md5, "5d41402abc4b2a76b9719d911017c592"),
        (HashKind::Sha1, "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d"),
        (
            HashKind::Sha256,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
        ),
        (
            HashKind::Sha512,
            "9b71d224bd62f3785d96d46ad3ea3d73319bfbc2890caadae2dff72519673ca7\
             2323c3d99ba5c11d7c7acc6e14b8c5da0c4663475c2e5c3adef46f73bcdec043",
        ),
        (HashKind::Xxh32, "fb0077f9"),
        (HashKind::Xxh64, "26c7827d889f6da3"),
        (HashKind::Xxh3, "9555e8555c62dcfd"),
        (HashKind::Xxh128, "b5e9c1ad071b3e7fc779cfaa5e523818"),
    ];

    #[test]
    fn every_kind_is_computed_as_the_usual_tools_do() {
        for (kind, hash) in HELLO {
            let mut h = Hasher::new(kind);
            h.update(b"he");
            h.update(b"llo");
            assert_eq!(hex(&h.finish()), hash, "{kind:?}");
        }
    }

    #[test]
    fn each_file_gets_its_verdict() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        write(d, "a/good.txt", b"hello");
        write(d, "Köln.txt", b"hello");
        write(d, "changed.txt", b"hellO");
        write(d, "folder/x", b"extra");
        write(d, "odd.txt", b"hello");
        write(d, ".DS_Store", b"x");
        let md5 = HELLO[0].1;
        let (check, counts) = check(
            d,
            "list.md5",
            &format!(
                "{md5}  a/good.txt\n{md5} *Köln.txt\n{md5}  changed.txt\n{md5}  gone.txt\n\
                 {md5}  folder\n{md5}  ../outside.txt\nBLAKE2b (odd.txt) = {}\n",
                "ab".repeat(64)
            ),
        );
        assert_eq!(
            counts,
            Counts {
                ok: 2,
                changed: 1,
                missing: 1,
                unreadable: 1,
                not_checked: 2,
                unlisted: 1,
                unlisted_more: false
            }
        );
        let rows = rows(&check);
        let told: Vec<_> = rows.iter().map(|(p, v, _)| (p.as_str(), *v)).collect();
        assert_eq!(
            told,
            [
                ("changed.txt", Verdict::Changed),
                ("gone.txt", Verdict::Missing),
                ("folder", Verdict::Unreadable),
                ("odd.txt", Verdict::NotChecked),
                ("../outside.txt", Verdict::NotChecked),
                ("folder/x", Verdict::Unlisted),
                ("a/good.txt", Verdict::Ok),
                ("Köln.txt", Verdict::Ok),
            ]
        );
        assert_eq!(rows[0].2, format!("the list has {md5}"));
        assert!(rows[4].2.starts_with("line 6 of the list: "), "{rows:?}");
        let (page, total) = check.page(1, 2, true);
        assert_eq!((page.len(), total), (2, 5));
        assert_eq!(check.page(0, 100, false).1, 8);
    }

    #[test]
    fn several_hashes_for_a_file_all_have_to_fit() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "f", b"hello");
        let (md5, xxh) = (HELLO[0].1, HELLO[7].1);
        // 32 digits, and the list does not say of what.
        let (_, counts) = check(tmp.path(), "sums.txt", &format!("{md5}  f\n{xxh}  f\n"));
        assert_eq!((counts.ok, counts.problems()), (1, 0));
        let wrong = "0".repeat(32);
        let (_, counts) = check(tmp.path(), "sums.txt", &format!("{md5}  f\n{wrong}  f\n"));
        assert_eq!((counts.ok, counts.changed), (0, 1));
    }

    #[test]
    fn an_umlaut_may_be_written_in_two_ways() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "Bu\u{308}hne/f", b"hello");
        write(tmp.path(), "T\u{fc}r", b"hello");
        let text = format!("{0}  B\u{fc}hne/f\n{0}  Tu\u{308}r\n", HELLO[0].1);
        let (_, counts) = check(tmp.path(), "l.md5", &text);
        assert_eq!((counts.ok, counts.unlisted), (2, 0), "{counts:?}");
    }

    #[test]
    fn a_large_file_and_an_empty_one() {
        let tmp = tempfile::tempdir().unwrap();
        let data: Vec<u8> = (0..BLOCK * 2 + 77).map(|i| (i % 253) as u8).collect();
        write(tmp.path(), "large", &data);
        write(tmp.path(), "empty", b"");
        let xxh = |d: &[u8]| hex(&crate::hash::Hasher::digest(d).0);
        let text = format!("{}  large\n{}  empty\n", xxh(&data), xxh(b""));
        let (_, counts) = check(tmp.path(), "l.xxh128", &text);
        assert_eq!((counts.ok, counts.problems()), (2, 0));
    }

    #[test]
    fn links_are_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("in");
        write(tmp.path(), "out/secret", b"hello");
        std::fs::create_dir_all(&d).unwrap();
        let out = tmp.path().join("out");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&out, d.join("link")).unwrap();
        #[cfg(windows)]
        {
            // A junction needs no rights, unlike a symbolic link.
            let done = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(d.join("link"))
                .arg(&out)
                .output()
                .unwrap();
            assert!(done.status.success(), "{done:?}");
        }
        let (check, counts) = check(&d, "l.md5", &format!("{}  link/secret\n", HELLO[0].1));
        assert_eq!((counts.unreadable, counts.unlisted), (1, 0), "{counts:?}");
        assert_eq!(
            rows(&check)[0].2,
            "link is a link, which gannet doesn't follow"
        );
    }

    #[test]
    fn cancelled_or_without_a_folder_it_has_no_result() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "f", b"hello");
        let list = || list::parse(format!("{}  f\n", HELLO[0].1).as_bytes(), "l.md5").unwrap();
        let progress = Arc::new(Progress::default());
        progress.cancel();
        let c = Check::new(tmp.path().to_owned(), list(), PathBuf::new());
        assert!(matches!(c.run(&progress), Err(CheckError::Stopped)));
        assert_eq!(c.counts(), Counts::default());
        assert_eq!(c.page(0, 10, false).0[0].verdict, None);
        let c = Check::new(tmp.path().join("gone"), list(), PathBuf::new());
        let e = c.run(&Arc::new(Progress::default())).unwrap_err();
        assert!(matches!(e, CheckError::Folder(..)), "{e}");
    }
}
