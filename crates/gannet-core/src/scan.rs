//! Source scanning: walk a directory tree and build the job manifest.
//!
//! The scanner produces a [`Manifest`]: every regular file under the root, in
//! a stable order (depth-first, names sorted within each directory), with sizes and mtimes taken at
//! scan time, and every directory with nothing in it. Entries whose names cannot be written safely on any destination
//! platform are not silently dropped; they are reported as [`ScanIssue`]s so
//! the caller can show them and decide whether to proceed.
//!
//! [`validate_rel_path`] is also what the receiver uses to reject paths coming
//! off the wire, so a malicious or buggy sender cannot escape the destination
//! root (`..`, absolute paths, drive letters, backslashes).

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::manifest::{FileId, FileMeta, ManifestEntry, PARTIAL_SUFFIX, UnixNanos};

/// Why a relative path cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathProblem {
    /// The path is empty.
    Empty,
    /// The path starts with `/` or has an empty component (`a//b`, `a/`).
    EmptyComponent,
    /// A component is `.` or `..`.
    DotComponent,
    /// A component contains a character not allowed on Windows (`<>:"\|?*`)
    /// or a control character. Covers backslashes and drive letters.
    BadChar(char),
    /// A component is a reserved Windows device name (`CON`, `NUL`, `COM1`...).
    ReservedName,
    /// A component ends with a space or a dot (Windows strips these).
    TrailingSpaceOrDot,
    /// The file name ends with the in-progress suffix, which the receiver
    /// reserves for incomplete files.
    PartialSuffix,
    /// The name is not valid UTF-8.
    NotUtf8,
}

impl fmt::Display for PathProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "empty path"),
            Self::EmptyComponent => write!(f, "empty path component"),
            Self::DotComponent => write!(f, "'.' or '..' component"),
            Self::BadChar(c) => write!(f, "character {c:?} is not allowed"),
            Self::ReservedName => write!(f, "reserved Windows device name"),
            Self::TrailingSpaceOrDot => write!(f, "name ends with a space or dot"),
            Self::PartialSuffix => write!(f, "name ends with {PARTIAL_SUFFIX}"),
            Self::NotUtf8 => write!(f, "name is not valid UTF-8"),
        }
    }
}

const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn check_component(c: &str) -> Result<(), PathProblem> {
    if c.is_empty() {
        return Err(PathProblem::EmptyComponent);
    }
    if c == "." || c == ".." {
        return Err(PathProblem::DotComponent);
    }
    if let Some(bad) = c
        .chars()
        .find(|&ch| ch.is_control() || "<>:\"\\|?*".contains(ch))
    {
        return Err(PathProblem::BadChar(bad));
    }
    if c.ends_with(' ') || c.ends_with('.') {
        return Err(PathProblem::TrailingSpaceOrDot);
    }
    // `NUL`, `nul.txt` and `Com1.tar.gz` are all reserved on Windows.
    let stem = c.split('.').next().unwrap_or(c).trim_end();
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        return Err(PathProblem::ReservedName);
    }
    Ok(())
}

/// Check that `rel` is a safe, portable, `/`-separated relative file path.
pub fn validate_rel_path(rel: &str) -> Result<(), PathProblem> {
    if rel.is_empty() {
        return Err(PathProblem::Empty);
    }
    rel.split('/').try_for_each(check_component)?;
    if rel.ends_with(PARTIAL_SUFFIX) {
        return Err(PathProblem::PartialSuffix);
    }
    Ok(())
}

/// Check that `rel` is a safe, portable, `/`-separated relative directory
/// path. Unlike a file, a directory may be called `x.partial`.
pub fn validate_rel_dir(rel: &str) -> Result<(), PathProblem> {
    if rel.is_empty() {
        return Err(PathProblem::Empty);
    }
    rel.split('/').try_for_each(check_component)
}

/// Join a validated relative path onto a platform root.
pub fn join_rel(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    p.extend(rel.split('/'));
    p
}

/// Something the scanner could not include in the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanIssue {
    /// The path cannot be transferred as named.
    BadPath {
        /// Path relative to the root, lossily converted for display. A
        /// folder ends with `/`.
        path: String,
        /// What is wrong with it.
        problem: PathProblem,
    },
    /// Two paths differ only in case, so they would overwrite each other on a
    /// case-insensitive destination (Windows, default macOS). Both are kept in
    /// the manifest; this is a warning.
    CaseCollision {
        /// First path (in manifest order).
        first: String,
        /// Second path.
        second: String,
    },
    /// A symbolic link (or other non-regular entry) was skipped.
    Skipped {
        /// Path relative to the root.
        path: String,
    },
    /// Reading a directory or metadata failed.
    Io {
        /// Path relative to the root.
        path: String,
        /// The error message.
        msg: String,
    },
}

/// What a scan hands on, as soon as it is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// A file to transfer.
    File(ManifestEntry),
    /// A directory below the root with nothing at all in it, by its path
    /// relative to the root. One whose content was left out (a link, a bad
    /// name) is not empty.
    EmptyDir(String),
}

/// Result of scanning a source tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    /// Files to transfer in manifest order (depth-first, names sorted within
    /// each directory), with IDs `0..len`.
    pub entries: Vec<ManifestEntry>,
    /// Directories below the root with nothing in them, in the same order.
    pub empty_dirs: Vec<String>,
    /// Everything that was left out or needs attention.
    pub issues: Vec<ScanIssue>,
}

impl Manifest {
    /// Total bytes of all entries.
    pub fn total_bytes(&self) -> u64 {
        self.entries.iter().map(|e| e.size).sum()
    }

    /// Whether any issue other than a case-collision warning was found.
    pub fn has_errors(&self) -> bool {
        self.issues
            .iter()
            .any(|i| !matches!(i, ScanIssue::CaseCollision { .. }))
    }
}

impl ScanIssue {
    /// The entry it is about (the first of two that collide).
    pub fn path(&self) -> &str {
        match self {
            Self::BadPath { path, .. } | Self::Skipped { path } | Self::Io { path, .. } => path,
            Self::CaseCollision { first, .. } => first,
        }
    }
}

/// Creation time and attributes of a scanned file. Only what the platform
/// has is filled in: Windows attributes on Windows, permission bits on Unix.
pub(crate) fn file_meta(meta: &fs::Metadata) -> FileMeta {
    FileMeta {
        created: meta.created().ok().map(to_unix_nanos),
        attrs: win_attrs(meta),
        mode: unix_mode(meta),
    }
}

#[cfg(windows)]
fn win_attrs(meta: &fs::Metadata) -> Option<u32> {
    use std::os::windows::fs::MetadataExt;
    Some(meta.file_attributes() & gannet_sys::meta::COPIED_ATTRS)
}

#[cfg(not(windows))]
fn win_attrs(_meta: &fs::Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
fn unix_mode(meta: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(meta.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn unix_mode(_meta: &fs::Metadata) -> Option<u32> {
    None
}

/// A file time as gannet keeps it: nanoseconds since the Unix epoch.
pub fn to_unix_nanos(t: SystemTime) -> UnixNanos {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => i64::try_from(e.duration().as_nanos()).map_or(i64::MIN, |n| -n),
    }
}

/// Scan `root` recursively. `root` may also be a single file, which then
/// becomes a one-entry manifest named after the file.
///
/// Only a failure to read `root` itself is an error; problems below it are
/// collected in [`Manifest::issues`]. Symlinks are not followed (they are
/// reported as skipped).
pub fn scan(root: &Path) -> io::Result<Manifest> {
    let mut found = Manifest::default();
    found.issues = scan_stream(root, |f| match f {
        Found::File(e) => found.entries.push(e),
        Found::EmptyDir(d) => found.empty_dirs.push(d),
    })?;
    Ok(found)
}

/// Like [`scan`], but hands each entry to `emit` as soon as it is known, so
/// a transfer can start before the scan ends. Files come in manifest order
/// (depth-first, names sorted within each directory) with IDs `0, 1, 2, …`.
/// Returns the issues, sorted by path.
pub fn scan_stream(root: &Path, emit: impl FnMut(Found)) -> io::Result<Vec<ScanIssue>> {
    scan_until(root, None, emit)
}

/// Like [`scan_stream`], but stops walking soon after `stop` is set (what
/// was found so far stays emitted).
pub fn scan_stream_stoppable(
    root: &Path,
    stop: &std::sync::atomic::AtomicBool,
    emit: impl FnMut(Found),
) -> io::Result<Vec<ScanIssue>> {
    scan_until(root, Some(stop), emit)
}

fn scan_until(
    root: &Path,
    stop: Option<&std::sync::atomic::AtomicBool>,
    mut emit: impl FnMut(Found),
) -> io::Result<Vec<ScanIssue>> {
    let meta = fs::symlink_metadata(root)?;
    let mut w = Walker {
        emit: &mut emit,
        next_id: 0,
        seen: HashMap::new(),
        issues: Vec::new(),
        stop,
    };
    if meta.is_file() {
        let name = root
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
        match name.to_str() {
            Some(n) => match validate_rel_path(n) {
                Ok(()) => w.file(n.to_owned(), &meta),
                Err(problem) => w.issues.push(ScanIssue::BadPath {
                    path: n.to_owned(),
                    problem,
                }),
            },
            None => w.issues.push(ScanIssue::BadPath {
                path: name.to_string_lossy().into_owned(),
                problem: PathProblem::NotUtf8,
            }),
        }
    } else if meta.is_dir() {
        fs::read_dir(root)?; // fail early if the root itself is unreadable
        w.walk(root, "");
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "scan root is neither a file nor a directory",
        ));
    }
    let mut issues = w.issues;
    // read_dir order is unspecified; keep reports stable.
    issues.sort_by(|a, b| a.path().cmp(b.path()));
    Ok(issues)
}

/// Several files and folders in one manifest, each under the name it comes
/// with. One that cannot be read is an issue, the others are listed.
pub(crate) fn scan_several<'a>(
    sources: impl IntoIterator<Item = (&'a str, &'a Path)>,
    mut emit: impl FnMut(Found),
) -> Vec<ScanIssue> {
    let mut w = Walker {
        emit: &mut emit,
        next_id: 0,
        seen: HashMap::new(),
        issues: Vec::new(),
        stop: None,
    };
    for (name, path) in sources {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => w.file(name.to_owned(), &meta),
            Ok(meta) if meta.is_dir() => w.walk(path, &format!("{name}/")),
            Ok(_) => w.issues.push(ScanIssue::Skipped {
                path: name.to_owned(),
            }),
            Err(e) => w.issues.push(ScanIssue::Io {
                path: name.to_owned(),
                msg: e.to_string(),
            }),
        }
    }
    let mut issues = w.issues;
    issues.sort_by(|a, b| a.path().cmp(b.path()));
    issues
}

struct Walker<'a> {
    emit: &'a mut dyn FnMut(Found),
    next_id: FileId,
    /// Lowercased path → first path seen with it (case collisions).
    seen: HashMap<String, String>,
    issues: Vec<ScanIssue>,
    stop: Option<&'a std::sync::atomic::AtomicBool>,
}

impl Walker<'_> {
    fn file(&mut self, rel_path: String, meta: &fs::Metadata) {
        match self.seen.entry(rel_path.to_lowercase()) {
            std::collections::hash_map::Entry::Occupied(o) => {
                self.issues.push(ScanIssue::CaseCollision {
                    first: o.get().clone(),
                    second: rel_path.clone(),
                });
            }
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(rel_path.clone());
            }
        }
        let id = self.next_id;
        self.next_id += 1;
        (self.emit)(Found::File(ManifestEntry {
            id,
            rel_path,
            size: meta.len(),
            mtime: meta.modified().map_or(0, to_unix_nanos),
            meta: file_meta(meta),
        }));
    }

    fn walk(&mut self, dir: &Path, prefix: &str) {
        let rd = match fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) => {
                self.issues.push(ScanIssue::Io {
                    path: prefix.to_owned(),
                    msg: e.to_string(),
                });
                return;
            }
        };
        // Listing a directory is cheap; the per-file metadata is what takes
        // time (on a share especially), so sort names first and emit each
        // file as soon as its metadata is in.
        let mut listed = Vec::new();
        let mut unread = false;
        for entry in rd {
            match entry {
                Ok(e) => listed.push(e),
                Err(e) => {
                    unread = true;
                    self.issues.push(ScanIssue::Io {
                        path: prefix.to_owned(),
                        msg: e.to_string(),
                    });
                }
            }
        }
        // The root itself is always there at the destination.
        let rel = prefix.trim_end_matches('/');
        if listed.is_empty() && !unread && !rel.is_empty() {
            (self.emit)(Found::EmptyDir(rel.to_owned()));
        }
        listed.sort_by_key(|e| e.file_name());
        for entry in listed {
            if self
                .stop
                .is_some_and(|s| s.load(std::sync::atomic::Ordering::Relaxed))
            {
                return;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                self.issues.push(ScanIssue::BadPath {
                    path: format!("{prefix}{}", name.to_string_lossy()),
                    problem: PathProblem::NotUtf8,
                });
                continue;
            };
            let rel = format!("{prefix}{name}");
            // `DirEntry::metadata` does not follow symlinks, so links are
            // reported, never followed.
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(e) => {
                    self.issues.push(ScanIssue::Io {
                        path: rel,
                        msg: e.to_string(),
                    });
                    continue;
                }
            };
            if meta.is_dir() {
                match check_component(name) {
                    Ok(()) => self.walk(&entry.path(), &format!("{rel}/")),
                    // All that is in it is left out too.
                    Err(problem) => self.issues.push(ScanIssue::BadPath {
                        path: format!("{rel}/"),
                        problem,
                    }),
                }
            } else if meta.is_file() {
                match validate_rel_path(&rel) {
                    Ok(()) => self.file(rel, &meta),
                    Err(problem) => self.issues.push(ScanIssue::BadPath { path: rel, problem }),
                }
            } else {
                self.issues.push(ScanIssue::Skipped { path: rel });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_paths() {
        for p in [
            "a",
            "reel1/f_0001.dpx",
            "deep/er/still/x.mov",
            ".hidden",
            "a..b",
            "f.partial.dpx",
        ] {
            assert_eq!(validate_rel_path(p), Ok(()), "{p}");
        }
    }

    #[test]
    fn invalid_paths() {
        use PathProblem::*;
        let cases = [
            ("", Empty),
            ("/abs", EmptyComponent),
            ("a//b", EmptyComponent),
            ("dir/", EmptyComponent),
            ("../x", DotComponent),
            ("a/./b", DotComponent),
            ("a/../../etc/passwd", DotComponent),
            ("C:/x", BadChar(':')),
            ("a\\b", BadChar('\\')),
            ("what?", BadChar('?')),
            ("tab\there", BadChar('\t')),
            ("NUL", ReservedName),
            ("dir/com1.txt", ReservedName),
            ("Lpt9.tar.gz", ReservedName),
            ("con.d/x", ReservedName),
            ("trailing.", TrailingSpaceOrDot),
            ("trailing /x", TrailingSpaceOrDot),
            ("f_0001.dpx.partial", PartialSuffix),
        ];
        for (p, want) in cases {
            assert_eq!(validate_rel_path(p), Err(want), "{p:?}");
        }
        // Not reserved: the stem only matches exactly.
        assert_eq!(validate_rel_path("console.log"), Ok(()));
        assert_eq!(validate_rel_path("COM10"), Ok(()));
    }

    #[test]
    fn join_uses_platform_separators() {
        let p = join_rel(Path::new("root"), "a/b/c.dpx");
        assert_eq!(p, Path::new("root").join("a").join("b").join("c.dpx"));
    }

    fn write(root: &Path, rel: &str, len: usize) {
        let p = join_rel(root, rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![7u8; len]).unwrap();
    }

    #[test]
    fn scans_tree_sorted_with_ids_sizes_and_mtimes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "reel2/f_0002.dpx", 20);
        write(root, "reel1/f_0001.dpx", 10);
        write(root, "reel1/f_0000.dpx", 5);
        write(root, "top.mov", 1);
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::create_dir_all(root.join("reel1/later/a.partial")).unwrap();

        let m = scan(root).unwrap();
        // Only those with nothing in them: the others come with these.
        assert_eq!(m.empty_dirs, ["empty", "reel1/later/a.partial"]);
        let paths: Vec<_> = m.entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "reel1/f_0000.dpx",
                "reel1/f_0001.dpx",
                "reel2/f_0002.dpx",
                "top.mov"
            ]
        );
        let ids: Vec<_> = m.entries.iter().map(|e| e.id).collect();
        assert_eq!(ids, [0, 1, 2, 3]);
        assert_eq!(m.total_bytes(), 36);
        assert!(m.issues.is_empty(), "{:?}", m.issues);

        let want = to_unix_nanos(
            fs::metadata(root.join("top.mov"))
                .unwrap()
                .modified()
                .unwrap(),
        );
        assert_eq!(m.entries[3].mtime, want);
        assert!(want > 0);
    }

    #[test]
    fn a_folder_with_only_things_left_out_is_not_empty() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "a/x.dpx.partial", 3);
        let m = scan(tmp.path()).unwrap();
        assert_eq!((m.empty_dirs.len(), m.issues.len()), (0, 1), "{m:?}");
        // An empty root has no name to tell.
        fs::remove_dir_all(tmp.path().join("a")).unwrap();
        assert_eq!(scan(tmp.path()).unwrap(), Manifest::default());
    }

    #[test]
    fn single_file_root() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "clip.mov", 3);
        let m = scan(&tmp.path().join("clip.mov")).unwrap();
        assert_eq!(m.entries.len(), 1);
        assert_eq!(m.entries[0].rel_path, "clip.mov");
        assert_eq!(m.entries[0].size, 3);
    }

    #[test]
    fn missing_root_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(scan(&tmp.path().join("nope")).is_err());
    }

    #[test]
    fn reports_partial_files_and_bad_names() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "ok.dpx", 1);
        write(tmp.path(), "left.dpx.partial", 1);
        let m = scan(tmp.path()).unwrap();
        assert_eq!(m.entries.len(), 1);
        assert!(m.has_errors());
        assert!(m.issues.contains(&ScanIssue::BadPath {
            path: "left.dpx.partial".into(),
            problem: PathProblem::PartialSuffix,
        }));
    }

    // Linux only: macOS is case-insensitive by default, Windows rejects ':'.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_names_and_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "a.dpx", 1);
        write(root, "A.dpx", 2);
        write(root, "bad:name", 1);
        write(root, "trailing.", 1);
        write(root, "sub/x", 1);
        std::os::unix::fs::symlink(root.join("a.dpx"), root.join("link")).unwrap();
        std::os::unix::fs::symlink(root.join("sub"), root.join("dirlink")).unwrap();

        let m = scan(root).unwrap();
        let paths: Vec<_> = m.entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert_eq!(paths, ["A.dpx", "a.dpx", "sub/x"]);
        assert!(m.issues.contains(&ScanIssue::CaseCollision {
            first: "A.dpx".into(),
            second: "a.dpx".into(),
        }));
        assert!(m.issues.contains(&ScanIssue::BadPath {
            path: "bad:name".into(),
            problem: PathProblem::BadChar(':'),
        }));
        assert!(m.issues.contains(&ScanIssue::BadPath {
            path: "trailing.".into(),
            problem: PathProblem::TrailingSpaceOrDot,
        }));
        assert!(m.issues.contains(&ScanIssue::Skipped {
            path: "link".into()
        }));
        assert!(m.issues.contains(&ScanIssue::Skipped {
            path: "dirlink".into()
        }));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn non_utf8_name_is_reported() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(OsStr::from_bytes(b"bad\xff")), b"x").unwrap();
        let m = scan(tmp.path()).unwrap();
        assert!(m.entries.is_empty());
        assert!(matches!(
            &m.issues[..],
            [ScanIssue::BadPath {
                problem: PathProblem::NotUtf8,
                ..
            }]
        ));
    }
}
