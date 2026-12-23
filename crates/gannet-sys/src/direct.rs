//! Unbuffered file I/O.
//!
//! - Windows: `FILE_FLAG_NO_BUFFERING`
//! - Linux: `O_DIRECT` (falls back to buffered I/O on filesystems that reject
//!   it, e.g. tmpfs)
//! - macOS: `F_NOCACHE`
//!
//! All reads and writes use [`ALIGN`]-aligned offsets, lengths and buffers.
//! A file whose size is not a multiple of [`ALIGN`] is written with a
//! zero-padded last block and then truncated to its exact size in
//! [`DirectFile::finish`].
//!
//! This is the synchronous building block; completion-based submission (IOCP,
//! io_uring) is layered on top later.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

use crate::aligned::{ALIGN, AlignedBuf};

/// Whether a file was opened with OS caching bypassed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoMode {
    /// Page cache bypassed.
    Unbuffered,
    /// The filesystem refused unbuffered I/O; normal buffered I/O is used.
    Buffered,
}

/// A file opened for unbuffered, aligned I/O.
#[derive(Debug)]
pub struct DirectFile {
    file: File,
    mode: IoMode,
}

/// Whether `path` is on a network filesystem (SMB/CIFS, NFS, a mapped
/// network drive or a UNC path). Errs on the side of `false`.
pub fn is_network_path(path: &Path) -> bool {
    sys::is_network_path(path)
}

/// Flushes everything written to one filesystem at once, so a group of
/// files needs one flush instead of one each (a flush costs about as much
/// for one small file as for many). Linux: `syncfs`. Windows: a flush of
/// the volume, which needs an administrator (a service has it). Not
/// available on macOS or for network shares: callers then flush each file.
#[derive(Debug)]
pub struct VolumeFlush {
    file: std::fs::File,
}

impl VolumeFlush {
    /// The flush for the filesystem holding `dir` (which must exist), if
    /// this process may do it; checked by flushing once.
    pub fn open(dir: &Path) -> io::Result<Self> {
        if is_network_path(dir) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let f = Self {
            file: sys::open_volume(dir)?,
        };
        f.flush()?;
        Ok(f)
    }

    /// Make everything written to the filesystem so far durable.
    pub fn flush(&self) -> io::Result<()> {
        sys::flush_volume(&self.file)
    }
}

/// The mount point of the volume holding `path` (Windows: `C:\`, or a
/// folder a volume is mounted in), to tell whether two paths share a disk.
/// `None` where it cannot be told (other platforms).
pub fn volume_of(path: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        sys::volume_of(path).ok()
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

/// Whether the disk holding `path` has heads that must move between files
/// (a hard disk). `None` where the system does not say.
pub fn has_seek_penalty(path: &Path) -> Option<bool> {
    #[cfg(windows)]
    {
        sys::has_seek_penalty(path)
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;
        let dev = std::fs::metadata(path).ok()?.dev();
        let disk = format!("/sys/dev/block/{}:{}", libc::major(dev), libc::minor(dev));
        // Of a partition, the disk it is on says it.
        ["queue/rotational", "../queue/rotational"]
            .iter()
            .find_map(|f| std::fs::read_to_string(Path::new(&disk).join(f)).ok())
            .map(|s| s.trim() == "1")
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = path;
        None
    }
}

/// Free and total bytes of the disk holding `path` (or, if it does not
/// exist yet, its nearest existing parent): free is what this account may
/// still write.
pub fn disk_space(path: &Path) -> io::Result<(u64, u64)> {
    let mut at = path;
    while !at.exists() {
        at = at
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such disk"))?;
    }
    space_of(at)
}

#[cfg(unix)]
fn space_of(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path has a NUL"))?;
    // SAFETY: statvfs is plain old data; all zeroes is a valid value.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is NUL-terminated and outlives the call; `st` is a valid,
    // writable statvfs.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)]
    let frag = st.f_frsize as u64;
    #[allow(clippy::unnecessary_cast)]
    Ok((st.f_bavail as u64 * frag, st.f_blocks as u64 * frag))
}

#[cfg(windows)]
fn space_of(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            dir: *const u16,
            free_to_caller: *mut u64,
            total: *mut u64,
            total_free: *mut u64,
        ) -> i32;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let (mut free, mut total, mut all_free) = (0u64, 0u64, 0u64);
    // SAFETY: `wide` is NUL-terminated; the three outputs are valid u64s.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut all_free) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((free, total))
}

/// What a Windows path string points at, as far as its spelling tells.
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
enum WinPath {
    /// `\\server\share` or `\\?\UNC\server\share`.
    Share,
    /// `C:\…` or `\\?\C:\…`: ask the OS what kind of drive it is.
    Drive(char),
    /// Device paths (`\\.\…`), relative paths and anything else.
    Other,
}

#[cfg_attr(not(windows), allow(dead_code))]
fn classify_windows_path(s: &str) -> WinPath {
    let s = s.replace('/', "\\");
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("\\\\?\\unc\\") {
        return WinPath::Share;
    }
    if let Some(rest) = s.strip_prefix("\\\\?\\") {
        return drive_of(rest);
    }
    if s.starts_with("\\\\.\\") {
        return WinPath::Other;
    }
    if s.starts_with("\\\\") {
        return WinPath::Share;
    }
    drive_of(&s)
}

fn drive_of(s: &str) -> WinPath {
    let mut c = s.chars();
    match (c.next(), c.next()) {
        (Some(d), Some(':')) if d.is_ascii_alphabetic() => WinPath::Drive(d.to_ascii_uppercase()),
        _ => WinPath::Other,
    }
}

fn check_aligned(offset: u64, len: usize) -> io::Result<()> {
    if !offset.is_multiple_of(ALIGN as u64) || !len.is_multiple_of(ALIGN) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unaligned I/O: offset {offset}, len {len}"),
        ));
    }
    Ok(())
}

impl DirectFile {
    /// Open an existing file for reading.
    pub fn open_read(path: &Path) -> io::Result<Self> {
        let mut opts = OpenOptions::new();
        opts.read(true);
        Self::open_with(path, opts)
    }

    /// Open an existing file for reading through the OS cache, hinting
    /// sequential access. Use this for sources on network shares, where
    /// unbuffered reads switch off the client's read-ahead and every read
    /// becomes a full round trip.
    pub fn open_read_buffered(path: &Path) -> io::Result<Self> {
        let file = sys::open_sequential(path)?;
        Ok(Self {
            file,
            mode: IoMode::Buffered,
        })
    }

    /// Create (or truncate) a file for writing and preallocate `len` bytes
    /// (rounded up to [`ALIGN`]). Preallocation never exposes old disk
    /// contents: no `SetFileValidData`.
    pub fn create(path: &Path, len: u64) -> io::Result<Self> {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(true);
        let f = Self::open_with(path, opts)?;
        sys::preallocate(&f.file, len.div_ceil(ALIGN as u64) * ALIGN as u64)?;
        Ok(f)
    }

    /// Open an existing file for writing, keeping its contents and size
    /// (to continue an interrupted copy).
    pub fn open_write(path: &Path) -> io::Result<Self> {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true);
        Self::open_with(path, opts)
    }

    fn open_with(path: &Path, opts: OpenOptions) -> io::Result<Self> {
        match sys::open_unbuffered(path, &opts) {
            Ok(file) => Ok(Self {
                file,
                mode: IoMode::Unbuffered,
            }),
            Err(e) if sys::is_unsupported(&e) => {
                let file = opts.open(path)?;
                Ok(Self {
                    file,
                    mode: IoMode::Buffered,
                })
            }
            Err(e) => Err(e),
        }
    }

    /// Whether caching is actually bypassed for this file.
    pub fn mode(&self) -> IoMode {
        self.mode
    }

    /// Read into `buf`'s full capacity at an aligned `offset`. Sets `buf.len()`
    /// to the number of bytes read; fewer than the capacity means end of file.
    pub fn read_at(&self, buf: &mut AlignedBuf, offset: u64) -> io::Result<usize> {
        let cap = buf.capacity();
        check_aligned(offset, cap)?;
        let mut done = 0;
        while done < cap {
            let n = sys::read_at(
                &self.file,
                &mut buf.full_mut()[done..],
                offset + done as u64,
            )?;
            if n == 0 {
                break;
            }
            done += n;
            if !done.is_multiple_of(ALIGN) {
                // A short, unaligned read only happens at end of file.
                break;
            }
        }
        buf.set_len(done);
        Ok(done)
    }

    /// Write `buf.len()` bytes at an aligned `offset`. If the length is not a
    /// multiple of [`ALIGN`] the block is zero-padded; call [`finish`] with the
    /// true file size afterwards.
    ///
    /// [`finish`]: DirectFile::finish
    pub fn write_at(&self, buf: &mut AlignedBuf, offset: u64) -> io::Result<()> {
        let padded = buf.pad_to_align();
        check_aligned(offset, padded)?;
        let data = &buf.full()[..padded];
        let mut done = 0;
        while done < padded {
            let n = sys::write_at(&self.file, &data[done..], offset + done as u64)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            done += n;
        }
        Ok(())
    }

    /// Flush the data written so far to stable storage.
    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    /// Set the exact final size (dropping tail padding and unused
    /// preallocation) without flushing: a [`VolumeFlush`] makes it durable
    /// later, together with other files.
    pub fn finish_unsynced(self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    /// Set the exact final size (dropping tail padding and unused
    /// preallocation) and flush data and metadata to stable storage.
    pub fn finish(self, len: u64) -> io::Result<()> {
        self.file.set_len(len)?;
        self.file.sync_all()
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::unix::fs::{FileExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    pub fn open_unbuffered(path: &Path, opts: &OpenOptions) -> io::Result<File> {
        let mut opts = opts.clone();
        opts.custom_flags(libc::O_DIRECT);
        opts.open(path)
    }

    pub fn is_unsupported(e: &io::Error) -> bool {
        e.raw_os_error() == Some(libc::EINVAL)
    }

    pub fn open_sequential(path: &Path) -> io::Result<File> {
        let f = File::open(path)?;
        // SAFETY: plain syscall on a valid, owned fd; no memory is passed.
        // The advice is only a hint, so its result is ignored.
        unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
        Ok(f)
    }

    pub fn is_network_path(path: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        // statfs f_type magic numbers (linux/magic.h).
        const NFS: i64 = 0x6969;
        const SMB: i64 = 0x517B;
        const CIFS: i64 = 0xFF53_4D42;
        const SMB2: i64 = 0xFE53_4D42;
        const FUSE: i64 = 0x6573_5546;
        let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: statfs is all-integer, so all-zero is a valid value.
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: `c` is a NUL-terminated path and `st` a live statfs.
        if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
            return false;
        }
        #[allow(clippy::unnecessary_cast)]
        let t = st.f_type as i64;
        matches!(t, NFS | SMB | CIFS | SMB2 | FUSE)
    }

    pub fn preallocate(f: &File, len: u64) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        let len = libc::off_t::try_from(len).map_err(|_| io::ErrorKind::InvalidInput)?;
        // SAFETY: plain syscall on a valid, owned fd; no memory is passed.
        let r = unsafe { libc::fallocate(f.as_raw_fd(), 0, 0, len) };
        if r == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            // Filesystem without fallocate: preallocation is only a hint.
            Some(libc::EOPNOTSUPP) | Some(libc::ENOSYS) => Ok(()),
            _ => Err(e),
        }
    }

    pub fn open_volume(dir: &Path) -> io::Result<File> {
        File::open(dir)
    }

    pub fn flush_volume(f: &File) -> io::Result<()> {
        // SAFETY: plain syscall on a valid, owned fd; no memory is passed.
        if unsafe { libc::syncfs(f.as_raw_fd()) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn read_at(f: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        f.read_at(buf, offset)
    }

    pub fn write_at(f: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
        f.write_at(buf, offset)
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::unix::fs::FileExt;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    pub fn open_unbuffered(path: &Path, opts: &OpenOptions) -> io::Result<File> {
        let f = opts.open(path)?;
        // SAFETY: fcntl with an int argument on a valid, owned fd.
        let r = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_NOCACHE, 1) };
        if r == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(f)
    }

    pub fn is_unsupported(_e: &io::Error) -> bool {
        false
    }

    pub fn open_sequential(path: &Path) -> io::Result<File> {
        File::open(path)
    }

    pub fn is_network_path(path: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: statfs is plain data, so all-zero is a valid value.
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: `c` is a NUL-terminated path and `st` a live statfs.
        if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
            return false;
        }
        st.f_flags & libc::MNT_LOCAL as u32 == 0
    }

    pub fn preallocate(f: &File, len: u64) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        let mut store = libc::fstore_t {
            fst_flags: libc::F_ALLOCATEALL,
            fst_posmode: libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: libc::off_t::try_from(len).map_err(|_| io::ErrorKind::InvalidInput)?,
            fst_bytesalloc: 0,
        };
        // SAFETY: F_PREALLOCATE takes a pointer to a live, initialised fstore_t.
        let r = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_PREALLOCATE, &mut store) };
        if r == -1 {
            // Preallocation is a hint; ignore failure (e.g. on network volumes).
            return Ok(());
        }
        Ok(())
    }

    pub fn open_volume(_dir: &Path) -> io::Result<File> {
        // No flush of a whole filesystem that reaches the media (F_FULLFSYNC
        // is per file): files are flushed one by one.
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn flush_volume(_f: &File) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn read_at(f: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        f.read_at(buf, offset)
    }

    pub fn write_at(f: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
        f.write_at(buf, offset)
    }
}

#[cfg(windows)]
mod sys {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::{FileExt, OpenOptionsExt};
    use std::path::Path;

    // winbase.h; stable ABI constant.
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    // winerror.h
    const ERROR_INVALID_PARAMETER: i32 = 87;

    pub fn open_unbuffered(path: &Path, opts: &OpenOptions) -> io::Result<File> {
        let mut opts = opts.clone();
        opts.custom_flags(FILE_FLAG_NO_BUFFERING);
        opts.open(path)
    }

    pub fn is_unsupported(e: &io::Error) -> bool {
        e.raw_os_error() == Some(ERROR_INVALID_PARAMETER)
    }

    // winbase.h
    const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
    const DRIVE_REMOTE: u32 = 4;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDriveTypeW(root: *const u16) -> u32;
    }

    pub fn open_sequential(path: &Path) -> io::Result<File> {
        let mut opts = OpenOptions::new();
        opts.read(true).custom_flags(FILE_FLAG_SEQUENTIAL_SCAN);
        opts.open(path)
    }

    pub fn is_network_path(path: &Path) -> bool {
        use super::WinPath;
        let drive = match super::classify_windows_path(&path.to_string_lossy()) {
            WinPath::Share => return true,
            WinPath::Other => return false,
            WinPath::Drive(d) => d,
        };
        let root: Vec<u16> = [drive as u16, u16::from(b':'), u16::from(b'\\'), 0].to_vec();
        // SAFETY: `root` is a NUL-terminated UTF-16 string like "Z:\\".
        unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
    }

    pub fn preallocate(f: &File, len: u64) -> io::Result<()> {
        // SetEndOfFile reserves clusters without exposing old data: NTFS keeps
        // the valid data length at 0 and zero-fills on demand. No
        // SetFileValidData (needs SE_MANAGE_VOLUME_NAME, leaks disk contents).
        if len > 0 { f.set_len(len) } else { Ok(()) }
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetVolumePathNameW(path: *const u16, out: *mut u16, len: u32) -> i32;
    }

    pub fn volume_of(path: &Path) -> io::Result<String> {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut out = vec![0u16; 1024];
        // SAFETY: `wide` is NUL-terminated; `out` holds `out.len()` u16s.
        let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), out.as_mut_ptr(), out.len() as u32) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let end = out.iter().position(|&c| c == 0).unwrap_or(out.len());
        Ok(String::from_utf16_lossy(&out[..end]))
    }

    pub fn has_seek_penalty(path: &Path) -> Option<bool> {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        use windows_sys::Win32::System::Ioctl::{
            DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
            STORAGE_PROPERTY_QUERY, StorageDeviceSeekPenaltyProperty,
        };
        let root = volume_of(path).ok()?;
        let letter = root.trim_start_matches(r"\\?\").trim_end_matches('\\');
        if letter.len() != 2 || !letter.ends_with(':') {
            return None;
        }
        // Asking needs no right to read the volume.
        let volume = OpenOptions::new()
            .access_mode(0)
            .open(format!(r"\\.\{letter}"))
            .ok()?;
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceSeekPenaltyProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut answer = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
        let size = std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32;
        let mut written = 0u32;
        // SAFETY: `volume` is open for the whole call; the pointers are to
        // `query` and `answer` with their sizes, and `written` is writable.
        let ok = unsafe {
            DeviceIoControl(
                volume.as_raw_handle(),
                IOCTL_STORAGE_QUERY_PROPERTY,
                std::ptr::from_ref(&query).cast(),
                std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
                std::ptr::from_mut(&mut answer).cast(),
                size,
                &mut written,
                std::ptr::null_mut(),
            )
        };
        (ok != 0 && written >= size).then_some(answer.IncursSeekPenalty)
    }

    pub fn open_volume(dir: &Path) -> io::Result<File> {
        let root = volume_of(dir)?;
        // "C:\" (or "\\?\C:\") -> "\\.\C:"; a volume mounted in a
        // folder has no drive letter: not handled, the caller flushes files.
        let letter = root.trim_start_matches(r"\\?\").trim_end_matches('\\');
        if letter.len() != 2 || !letter.ends_with(':') {
            return Err(io::ErrorKind::Unsupported.into());
        }
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!(r"\\.\{letter}"))
    }

    pub fn flush_volume(f: &File) -> io::Result<()> {
        f.sync_all()
    }

    pub fn read_at(f: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        f.seek_read(buf, offset)
    }

    pub fn write_at(f: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
        f.seek_write(buf, offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_volume_flush_works_where_it_is_allowed() {
        let dir = tempfile::tempdir().unwrap();
        match VolumeFlush::open(dir.path()) {
            // Linux always; Windows as an administrator.
            Ok(f) => f.flush().unwrap(),
            // macOS, or Windows without the right to flush a volume.
            Err(e) => assert!(
                matches!(
                    e.kind(),
                    io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
                ),
                "{e:?}"
            ),
        }
        if cfg!(target_os = "linux") {
            assert!(VolumeFlush::open(dir.path()).is_ok());
        }
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 + i / 4096) as u8).collect()
    }

    /// Write `data` in `block`-sized aligned chunks, then finish.
    fn write_file(path: &Path, data: &[u8], block: usize) -> IoMode {
        let f = DirectFile::create(path, data.len() as u64).unwrap();
        let mode = f.mode();
        let mut buf = AlignedBuf::new(block);
        for (i, chunk) in data.chunks(block).enumerate() {
            buf.set_len(0);
            buf.extend_from(chunk);
            f.write_at(&mut buf, (i * block) as u64).unwrap();
        }
        f.finish(data.len() as u64).unwrap();
        mode
    }

    fn read_file(path: &Path, block: usize) -> Vec<u8> {
        let f = DirectFile::open_read(path).unwrap();
        let mut buf = AlignedBuf::new(block);
        let mut out = vec![];
        let mut off = 0u64;
        loop {
            let n = f.read_at(&mut buf, off).unwrap();
            out.extend_from_slice(buf.as_slice());
            if n < buf.capacity() {
                return out;
            }
            off += n as u64;
        }
    }

    #[test]
    fn open_write_continues_a_file() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = dir.path().join("f.partial");
        let block = 8192;
        let data = pattern(5 * block + 100);
        {
            // An interrupted copy: two blocks, synced, then dropped.
            let f = DirectFile::create(&path, data.len() as u64).unwrap();
            let mut buf = AlignedBuf::new(block);
            for i in 0..2 {
                buf.set_len(0);
                buf.extend_from(&data[i * block..(i + 1) * block]);
                f.write_at(&mut buf, (i * block) as u64).unwrap();
            }
            f.sync().unwrap();
        }
        let f = DirectFile::open_write(&path).unwrap();
        let mut buf = AlignedBuf::new(block);
        for (i, chunk) in data.chunks(block).enumerate().skip(2) {
            buf.set_len(0);
            buf.extend_from(chunk);
            f.write_at(&mut buf, (i * block) as u64).unwrap();
        }
        f.finish(data.len() as u64).unwrap();
        assert!(read_file(&path, block) == data);
    }

    #[test]
    fn windows_path_kinds() {
        use super::{WinPath, classify_windows_path as c};
        assert_eq!(c(r"\\nas\scans\reel1"), WinPath::Share);
        assert_eq!(c(r"\\?\UNC\nas\scans"), WinPath::Share);
        assert_eq!(c(r"\\?\unc\nas\scans"), WinPath::Share);
        assert_eq!(c("//nas/scans"), WinPath::Share);
        assert_eq!(c(r"\\?\d:\scans"), WinPath::Drive('D'));
        assert_eq!(c(r"Z:\scans"), WinPath::Drive('Z'));
        assert_eq!(c(r"\\.\PhysicalDrive0"), WinPath::Other);
        assert_eq!(c("scans"), WinPath::Other);
        assert_eq!(c("é:"), WinPath::Other);
    }

    #[test]
    fn local_temp_dir_is_not_network() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        assert!(!is_network_path(dir.path()));
    }

    #[test]
    fn buffered_read_returns_the_bytes() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = dir.path().join("b");
        let data = pattern(100_003);
        std::fs::write(&path, &data).unwrap();
        let f = DirectFile::open_read_buffered(&path).unwrap();
        assert_eq!(f.mode(), IoMode::Buffered);
        let mut buf = AlignedBuf::new(64 * 1024);
        let mut out = vec![];
        let mut off = 0;
        loop {
            let n = f.read_at(&mut buf, off).unwrap();
            out.extend_from_slice(buf.as_slice());
            if n < buf.capacity() {
                break;
            }
            off += n as u64;
        }
        assert!(out == data);
    }

    const SIZES: &[usize] = &[
        0, 1, 511, 512, 4095, 4096, 4097, 65_535, 65_536, 65_537, 1_000_003,
    ];

    /// Every tail size round-trips exactly, both through std and through
    /// unbuffered reads.
    #[test]
    fn unaligned_tails_round_trip() {
        // Inside the source tree rather than /tmp, which is often tmpfs (no
        // O_DIRECT); this way the unbuffered path is what gets tested.
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        for &size in SIZES {
            for block in [ALIGN, 64 * 1024] {
                let path = dir.path().join(format!("f_{size}_{block}"));
                let data = pattern(size);
                let mode = write_file(&path, &data, block);
                eprintln!("size {size} block {block}: {mode:?}");
                assert_eq!(std::fs::metadata(&path).unwrap().len(), size as u64);
                assert_eq!(std::fs::read(&path).unwrap(), data, "std read, size {size}");
                assert_eq!(read_file(&path, block), data, "direct read, size {size}");
            }
        }
    }

    #[test]
    fn rejects_unaligned_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x");
        let f = DirectFile::create(&path, 8192).unwrap();
        let mut buf = AlignedBuf::new(4096);
        buf.extend_from(&[1; 10]);
        let err = f.write_at(&mut buf, 100).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn preallocation_does_not_leak_into_final_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p");
        let f = DirectFile::create(&path, 10 * 1024 * 1024).unwrap();
        let mut buf = AlignedBuf::new(4096);
        buf.extend_from(b"hello");
        f.write_at(&mut buf, 0).unwrap();
        f.finish(5).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
    }
}

#[cfg(test)]
mod space_tests {
    #[test]
    fn a_folder_that_does_not_exist_yet_reports_its_disk() {
        let tmp = std::env::temp_dir();
        let (free, total) = super::disk_space(&tmp.join("gannet-no-such").join("dir")).unwrap();
        assert!(total > 0 && free <= total);
    }
}
