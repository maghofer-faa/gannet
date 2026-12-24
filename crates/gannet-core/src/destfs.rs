//! Destination filesystem interface used by the receiver's commit logic.
//!
//! Paths are relative to the destination root and `/`-separated. The real
//! implementation (unbuffered, preallocated I/O) lives behind this trait so the
//! lifecycle can be tested against a simulated filesystem with crash injection.

use std::io;

use crate::hash::Digest;
use crate::manifest::{FileMeta, UnixNanos};

/// Operations the receiver needs on the destination.
pub trait DestFs {
    /// Create `path` empty, truncating it if it exists. Creates parent dirs.
    fn create(&mut self, path: &str) -> io::Result<()>;
    /// Make sure there is a folder at `path`, creating it and its parents.
    /// Anything else at `path` is an error. Durable when it returns, where
    /// [`sync_dir`](Self::sync_dir) can make it so.
    fn create_dir(&mut self, path: &str) -> io::Result<()>;
    /// Write `data` at `offset` into an existing file.
    fn write_at(&mut self, path: &str, offset: u64, data: &[u8]) -> io::Result<()>;
    /// Flush file data and size to stable storage.
    fn sync_file(&mut self, path: &str) -> io::Result<()>;
    /// Make renames/creates/removes in `dir` durable (no-op where not needed).
    fn sync_dir(&mut self, dir: &str) -> io::Result<()>;
    /// Atomically rename `from` to `to`, replacing `to` if it exists.
    fn rename(&mut self, from: &str, to: &str) -> io::Result<()>;
    /// Remove a file. Removing a missing file is not an error.
    fn remove(&mut self, path: &str) -> io::Result<()>;
    /// Whether `path` exists.
    fn exists(&mut self, path: &str) -> io::Result<bool>;
    /// Size and modification time of the file at `path`, `None` if there is
    /// none. Anything else at `path` (a folder) is an error.
    fn stat(&mut self, path: &str) -> io::Result<Option<(u64, UnixNanos)>>;
    /// Read the file back and return its length and hash.
    fn hash_file(&mut self, path: &str) -> io::Result<(u64, Digest)>;
    /// Apply the modification time and whatever `meta` carries (creation
    /// time, attributes) to a committed file. Must work again on a file it
    /// already ran on (made read-only, say), because crash recovery repeats
    /// it.
    fn set_meta(&mut self, path: &str, mtime: UnixNanos, meta: &FileMeta) -> io::Result<()>;
    /// [`rename`](Self::rename) each `(from, to)`, in any order or side by
    /// side; stops at an error (some may be done).
    fn rename_all(&mut self, pairs: &[(String, String)]) -> io::Result<()> {
        pairs
            .iter()
            .try_for_each(|(from, to)| self.rename(from, to))
    }
    /// [`set_meta`](Self::set_meta) for each `(path, mtime, meta)`, in any
    /// order or side by side.
    fn set_meta_all(&mut self, items: &[(String, UnixNanos, FileMeta)]) -> io::Result<()> {
        items
            .iter()
            .try_for_each(|(path, mtime, meta)| self.set_meta(path, *mtime, meta))
    }
}

/// Whether `e` says that the disk (or the user's share of it) is full.
pub fn is_full(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

/// Whether `e` says that the disk or share itself went away, not that one
/// file is in trouble.
pub fn is_gone(e: &io::Error) -> bool {
    use io::ErrorKind as K;
    let kind = matches!(
        e.kind(),
        K::ConnectionReset
            | K::ConnectionAborted
            | K::NotConnected
            | K::HostUnreachable
            | K::NetworkUnreachable
            | K::NetworkDown
            | K::TimedOut
            | K::StaleNetworkFileHandle
            | K::ReadOnlyFilesystem
    );
    let Some(code) = e.raw_os_error() else {
        return kind;
    };
    kind || if cfg!(windows) {
        // Write protected; no such unit, not ready; the network path, name
        // or session is gone (51 to 67); the semaphore timed out, which is
        // how a server that stopped answering shows; no such device, not
        // connected; the network cannot be reached; removed.
        matches!(
            code,
            19 | 20
                | 21
                | 51
                | 53
                | 55
                | 59
                | 64
                | 67
                | 121
                | 433
                | 1167
                | 1231
                | 1232
                | 1236
                | 1617
        )
    } else {
        // EIO, ENXIO, ENODEV; EHOSTDOWN is 112 on Linux and 64 on macOS.
        matches!(code, 5 | 6 | 19) || code == if cfg!(target_os = "macos") { 64 } else { 112 }
    }
}

/// Run `f` on every item, spread over a few threads: renames and
/// metadata changes of small files spend their time waiting (an
/// on-access scanner, the file system's locks), not working.
fn side_by_side<T: Sync>(items: &[T], f: impl Fn(&T) -> io::Result<()> + Sync) -> io::Result<()> {
    const THREADS: usize = 8;
    if items.len() < 16 {
        return items.iter().try_for_each(&f);
    }
    let chunk = items.len().div_ceil(THREADS);
    std::thread::scope(|s| {
        let handles: Vec<_> = items
            .chunks(chunk)
            .map(|part| {
                let f = &f;
                s.spawn(move || part.iter().try_for_each(f))
            })
            .collect();
        handles.into_iter().try_for_each(|h| {
            h.join()
                .unwrap_or_else(|_| Err(io::Error::other("a thread panicked")))
        })
    })
}

fn to_system_time(t: UnixNanos) -> std::time::SystemTime {
    use std::time::{Duration, UNIX_EPOCH};
    if t >= 0 {
        UNIX_EPOCH + Duration::from_nanos(t as u64)
    } else {
        UNIX_EPOCH - Duration::from_nanos(t.unsigned_abs())
    }
}

#[cfg(windows)]
fn open_for_times(p: &std::path::Path) -> io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    // winnt.h
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    std::fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .open(p)
}

#[cfg(not(windows))]
fn open_for_times(p: &std::path::Path) -> io::Result<std::fs::File> {
    // futimens needs ownership, not write access.
    std::fs::File::open(p)
}

/// Set attributes last: a read-only file refuses later changes.
/// Windows attributes go to Windows as they are; Unix permission bits go
/// to Unix. Across platforms only "read-only" carries over: no write bit
/// for anyone on Unix is the read-only attribute on Windows and the other
/// way round.
fn apply_attributes(p: &std::path::Path, meta: &FileMeta) -> io::Result<()> {
    #[cfg(windows)]
    {
        if let Some(a) = meta.attrs {
            return gannet_sys::meta::set_windows_attributes(p, a);
        }
        if let Some(m) = meta.mode {
            return set_readonly(p, m & 0o222 == 0);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(m) = meta.mode {
            // No set-user/group-ID: a copied file must not gain privileges.
            let perms = std::fs::Permissions::from_mode(m & 0o1777);
            return std::fs::set_permissions(p, perms);
        }
        if let Some(a) = meta.attrs {
            return set_readonly(p, a & gannet_sys::meta::ATTR_READONLY != 0);
        }
    }
    let _ = (p, meta);
    Ok(())
}

#[allow(dead_code)]
fn set_readonly(p: &std::path::Path, readonly: bool) -> io::Result<()> {
    let mut perms = std::fs::metadata(p)?.permissions();
    if perms.readonly() != readonly {
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(readonly);
        std::fs::set_permissions(p, perms)?;
    }
    Ok(())
}

/// Reference [`DestFs`] on top of `std::fs` (buffered I/O). Correct but not
/// fast; the unbuffered implementation comes from `gannet-sys`.
#[derive(Debug, Clone)]
pub struct StdFs {
    root: std::path::PathBuf,
}

impl StdFs {
    /// Destination rooted at `root`.
    pub fn new(root: impl Into<std::path::PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        let mut p = self.root.clone();
        p.extend(rel.split('/').filter(|c| !c.is_empty()));
        p
    }

    fn open_rw(&self, rel: &str) -> io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.path(rel))
    }
}

impl DestFs for StdFs {
    fn create(&mut self, path: &str) -> io::Result<()> {
        let p = self.path(path);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::File::create(p).map(drop)
    }

    fn create_dir(&mut self, path: &str) -> io::Result<()> {
        let p = self.path(path);
        if p.is_dir() {
            return Ok(());
        }
        std::fs::create_dir_all(p)?;
        // Each folder on the way may be new.
        let mut at = path;
        loop {
            at = at.rsplit_once('/').map_or("", |(dir, _)| dir);
            self.sync_dir(at)?;
            if at.is_empty() {
                return Ok(());
            }
        }
    }

    fn write_at(&mut self, path: &str, offset: u64, data: &[u8]) -> io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = self.open_rw(path)?;
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(data)
    }

    fn sync_file(&mut self, path: &str) -> io::Result<()> {
        self.open_rw(path)?.sync_all()
    }

    fn sync_dir(&mut self, dir: &str) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::fs::File::open(self.path(dir))?.sync_all()
        }
        #[cfg(not(unix))]
        {
            // NTFS journals renames itself; flushing a directory handle needs
            // FILE_FLAG_BACKUP_SEMANTICS, which the gannet-sys backend handles.
            let _ = dir;
            Ok(())
        }
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        std::fs::rename(self.path(from), self.path(to))
    }

    fn remove(&mut self, path: &str) -> io::Result<()> {
        match std::fs::remove_file(self.path(path)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }

    fn exists(&mut self, path: &str) -> io::Result<bool> {
        self.path(path).try_exists()
    }

    fn stat(&mut self, path: &str) -> io::Result<Option<(u64, UnixNanos)>> {
        match std::fs::metadata(self.path(path)) {
            Ok(m) if m.is_file() => Ok(Some((
                m.len(),
                m.modified().map_or(0, crate::scan::to_unix_nanos),
            ))),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{path} exists at the destination and is not a file"),
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn hash_file(&mut self, path: &str) -> io::Result<(u64, Digest)> {
        use std::io::Read;
        let mut f = std::fs::File::open(self.path(path))?;
        let mut h = crate::hash::Hasher::default();
        let mut buf = vec![0u8; 1 << 20];
        let mut len = 0u64;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                return Ok((len, h.finish()));
            }
            h.update(&buf[..n]);
            len += n as u64;
        }
    }

    fn set_meta(&mut self, path: &str, mtime: UnixNanos, meta: &FileMeta) -> io::Result<()> {
        self.meta_at(path, mtime, meta)
    }

    fn rename_all(&mut self, pairs: &[(String, String)]) -> io::Result<()> {
        let me = &*self;
        side_by_side(pairs, |(from, to)| {
            std::fs::rename(me.path(from), me.path(to))
        })
    }

    fn set_meta_all(&mut self, items: &[(String, UnixNanos, FileMeta)]) -> io::Result<()> {
        let me = &*self;
        side_by_side(items, |(path, mtime, meta)| me.meta_at(path, *mtime, meta))
    }
}

impl StdFs {
    fn meta_at(&self, path: &str, mtime: UnixNanos, meta: &FileMeta) -> io::Result<()> {
        let p = self.path(path);
        let times = std::fs::FileTimes::new().set_modified(to_system_time(mtime));
        // Only Windows can set a creation time; elsewhere it is dropped.
        #[cfg(windows)]
        let times = match meta.created {
            Some(c) => {
                use std::os::windows::fs::FileTimesExt;
                times.set_created(to_system_time(c))
            }
            None => times,
        };
        // Opened only to change times, so it works on a file an earlier
        // attempt already made read-only.
        open_for_times(&p)?.set_times(times)?;
        apply_attributes(&p, meta)
    }
}
