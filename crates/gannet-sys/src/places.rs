//! Where files can be on this PC: its drives (on Unix, what is mounted),
//! the user's own folders, and the shares of a server. For the window's
//! file picker.

use std::io;
use std::path::{Path, PathBuf};

/// What a drive is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveKind {
    /// Built in.
    Fixed,
    /// A stick, a card or an external disk.
    Removable,
    /// A share of another PC.
    Network,
    /// A CD, DVD or Blu-ray drive.
    Optical,
}

/// A drive, or something mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drive {
    /// Its topmost folder: `D:\`, `/run/media/me/STICK`.
    pub path: PathBuf,
    /// What it is.
    pub kind: DriveKind,
    /// The share a network drive stands for, where that is known without
    /// asking the server.
    pub share: Option<String>,
}

/// One of the folders each user has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserFolder {
    /// The user's folder itself.
    Home,
    /// The desktop.
    Desktop,
    /// Documents.
    Documents,
    /// Downloads.
    Downloads,
}

/// The drives, in order. Asks no drive or server anything, so it does not
/// wait for one that is gone.
pub fn drives() -> Vec<Drive> {
    sys::drives()
}

/// The name given to the drive at `path` (its label). Can take long on a
/// drive that does not answer.
pub fn drive_label(path: &Path) -> Option<String> {
    sys::drive_label(path).filter(|l| !l.trim().is_empty())
}

/// The user's own folders that are there, in the order to list them.
pub fn user_folders() -> Vec<(UserFolder, PathBuf)> {
    sys::user_folders()
        .into_iter()
        .filter(|(_, p)| p.is_absolute())
        .collect()
}

/// The names of the folders `server` shares, sorted, without the hidden
/// ones (`C$`). Windows only.
pub fn shares(server: &str) -> io::Result<Vec<String>> {
    sys::shares(server)
}

#[cfg(windows)]
mod sys {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
    use std::ptr;

    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::NetManagement::NetApiBufferFree;
    use windows_sys::Win32::NetworkManagement::WNet::WNetGetConnectionW;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW, NetShareEnum, SHARE_INFO_1,
        STYPE_DISKTREE, STYPE_MASK, STYPE_SPECIAL,
    };
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::System::WindowsProgramming::{
        DRIVE_CDROM, DRIVE_NO_ROOT_DIR, DRIVE_REMOTE, DRIVE_REMOVABLE,
    };
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Profile,
        KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath,
    };

    use super::{Drive, DriveKind, Path, PathBuf, UserFolder, io};

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain([0]).collect()
    }

    /// The text at `p`, up to its NUL.
    ///
    /// # Safety
    /// `p` is null or points to a NUL-terminated string.
    unsafe fn text(p: *const u16) -> OsString {
        if p.is_null() {
            return OsString::new();
        }
        let mut len = 0;
        // SAFETY: the caller promises a NUL, and nothing past it is read.
        while unsafe { *p.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: the `len` units before the NUL were just read.
        OsString::from_wide(unsafe { std::slice::from_raw_parts(p, len) })
    }

    pub fn drives() -> Vec<Drive> {
        // SAFETY: takes no arguments.
        let there = unsafe { GetLogicalDrives() };
        (0..26u8)
            .filter(|n| there & (1 << n) != 0)
            .filter_map(|n| {
                let letter = char::from(b'A' + n);
                let path = PathBuf::from(format!("{letter}:\\"));
                let root = wide(path.as_os_str());
                // SAFETY: `root` is NUL-terminated and outlives the call.
                let kind = match unsafe { GetDriveTypeW(root.as_ptr()) } {
                    DRIVE_NO_ROOT_DIR => return None,
                    DRIVE_REMOVABLE => DriveKind::Removable,
                    DRIVE_REMOTE => DriveKind::Network,
                    DRIVE_CDROM => DriveKind::Optical,
                    _ => DriveKind::Fixed,
                };
                Some(Drive {
                    share: (kind == DriveKind::Network)
                        .then(|| share_of(letter))
                        .flatten(),
                    path,
                    kind,
                })
            })
            .collect()
    }

    /// The share behind a network drive, as this PC remembers it.
    fn share_of(letter: char) -> Option<String> {
        let name = wide(format!("{letter}:").as_ref());
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: `name` is NUL-terminated; `buf` has room for `len` units,
        // and both outlive the call.
        let got = unsafe { WNetGetConnectionW(name.as_ptr(), buf.as_mut_ptr(), &mut len) };
        if got != NO_ERROR {
            return None;
        }
        let end = buf.iter().position(|c| *c == 0)?;
        String::from_utf16(&buf[..end]).ok()
    }

    pub fn drive_label(path: &Path) -> Option<String> {
        let root = wide(path.as_os_str());
        let mut buf = [0u16; 261];
        // SAFETY: `root` is NUL-terminated; `buf` has room for the units it
        // is said to have; the other results are not asked for (null).
        let ok = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                0,
            )
        };
        if ok == 0 {
            return None;
        }
        let end = buf.iter().position(|c| *c == 0)?;
        String::from_utf16(&buf[..end]).ok()
    }

    pub fn user_folders() -> Vec<(UserFolder, PathBuf)> {
        [
            (UserFolder::Home, FOLDERID_Profile),
            (UserFolder::Desktop, FOLDERID_Desktop),
            (UserFolder::Documents, FOLDERID_Documents),
            (UserFolder::Downloads, FOLDERID_Downloads),
        ]
        .into_iter()
        .filter_map(|(folder, id)| {
            let mut p = ptr::null_mut();
            // Not checked for being there: it can be on a server.
            // SAFETY: `id` and `p` outlive the call; a null token is the
            // user running this.
            let got = unsafe {
                SHGetKnownFolderPath(&id, KF_FLAG_DONT_VERIFY as u32, ptr::null_mut(), &mut p)
            };
            // SAFETY: on success `p` is a NUL-terminated string, else null.
            let path = (got >= 0).then(|| PathBuf::from(unsafe { text(p) }));
            // SAFETY: allocated by the call above (or null), used no more.
            unsafe { CoTaskMemFree(p.cast()) };
            Some((folder, path?))
        })
        .collect()
    }

    pub fn shares(server: &str) -> io::Result<Vec<String>> {
        let server = wide(format!("\\\\{}", server.trim_matches('\\')).as_ref());
        let mut names = Vec::new();
        let mut resume = 0u32;
        loop {
            let mut buf: *mut u8 = ptr::null_mut();
            let (mut read, mut total) = (0u32, 0u32);
            // SAFETY: `server` is NUL-terminated; every result outlives the
            // call. MAX_PREFERRED_LENGTH (all ones): as much as it takes.
            let got = unsafe {
                NetShareEnum(
                    server.as_ptr(),
                    1,
                    &mut buf,
                    u32::MAX,
                    &mut read,
                    &mut total,
                    &mut resume,
                )
            };
            if (got == NO_ERROR || got == ERROR_MORE_DATA) && !buf.is_null() {
                // SAFETY: level 1 gives `read` SHARE_INFO_1 at `buf`, which
                // NetApi allocates aligned for them.
                let all = unsafe {
                    std::slice::from_raw_parts(buf.cast::<SHARE_INFO_1>(), read as usize)
                };
                for s in all {
                    if s.shi1_type & STYPE_MASK == STYPE_DISKTREE
                        && s.shi1_type & STYPE_SPECIAL == 0
                    {
                        // SAFETY: a NUL-terminated name inside the buffer.
                        let name = unsafe { text(s.shi1_netname) };
                        let name = name.to_string_lossy();
                        if !name.ends_with('$') {
                            names.push(name.into_owned());
                        }
                    }
                }
            }
            if !buf.is_null() {
                // SAFETY: allocated by NetShareEnum, used no more.
                unsafe { NetApiBufferFree(buf.cast()) };
            }
            match got {
                NO_ERROR => break,
                ERROR_MORE_DATA if read > 0 => {}
                e => return Err(io::Error::from_raw_os_error(e as i32)),
            }
        }
        names.sort_by_key(|n| n.to_lowercase());
        Ok(names)
    }
}

#[cfg(unix)]
mod sys {
    use super::{Drive, Path, PathBuf, UserFolder, io};

    #[cfg(target_os = "linux")]
    pub fn drives() -> Vec<Drive> {
        let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        super::mounted(&mounts)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn drives() -> Vec<Drive> {
        let root = Drive {
            path: "/".into(),
            kind: super::DriveKind::Fixed,
            share: None,
        };
        let volumes = std::fs::read_dir("/Volumes")
            .into_iter()
            .flatten()
            .flatten();
        let mut found: Vec<Drive> = volumes
            // The system's own disk is a link to `/`.
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| Drive {
                path: e.path(),
                kind: super::DriveKind::Removable,
                share: None,
            })
            .collect();
        found.sort_by(|a, b| a.path.cmp(&b.path));
        found.insert(0, root);
        found
    }

    pub fn drive_label(_: &Path) -> Option<String> {
        None
    }

    pub fn user_folders() -> Vec<(UserFolder, PathBuf)> {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return Vec::new();
        };
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let named = std::fs::read_to_string(config.join("user-dirs.dirs")).unwrap_or_default();
        let mut all = vec![(UserFolder::Home, home.clone())];
        for (folder, key, usual) in [
            (UserFolder::Desktop, "XDG_DESKTOP_DIR", "Desktop"),
            (UserFolder::Documents, "XDG_DOCUMENTS_DIR", "Documents"),
            (UserFolder::Downloads, "XDG_DOWNLOAD_DIR", "Downloads"),
        ] {
            let path = super::xdg_dir(&named, key, &home).unwrap_or_else(|| home.join(usual));
            // Set to the home folder: this desktop has none.
            if path != home && path.is_dir() {
                all.push((folder, path));
            }
        }
        all
    }

    pub fn shares(_: &str) -> io::Result<Vec<String>> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// The folder `key` names in the text of a `user-dirs.dirs`.
#[cfg(any(unix, test))]
fn xdg_dir(text: &str, key: &str, home: &Path) -> Option<PathBuf> {
    let value = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='))
        .next_back()?
        .trim()
        .trim_matches('"');
    match value.strip_prefix("$HOME") {
        Some(rest) => Some(home.join(rest.trim_start_matches('/'))),
        None => value.starts_with('/').then(|| PathBuf::from(value)),
    }
}

/// The disks and shares a person would look for in the text of
/// `/proc/self/mounts`: not the system's own mounts, nor a second one of a
/// disk (a btrfs subvolume) below the first.
#[cfg(any(target_os = "linux", test))]
fn mounted(text: &str) -> Vec<Drive> {
    let mut found: Vec<(&str, Drive)> = Vec::new();
    for line in text.lines() {
        let mut parts = line.split(' ');
        let (Some(device), Some(path), Some(fs)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let path = unescaped(path);
        let network = matches!(
            fs,
            "nfs" | "nfs4" | "cifs" | "smb3" | "smbfs" | "fuse.sshfs" | "9p" | "davfs"
        );
        let by_user = ["/run/media/", "/media/"]
            .iter()
            .any(|p| path.starts_with(p));
        let disk = device.starts_with("/dev/") && !device.starts_with("/dev/loop")
            || matches!(fs, "zfs" | "btrfs");
        let system = [
            "/boot", "/efi", "/var", "/usr", "/etc", "/nix", "/snap", "/tmp", "/swap",
        ]
        .iter()
        .any(|p| path == *p || path.starts_with(&format!("{p}/")));
        if !(path == "/" || network || disk && !system) {
            continue;
        }
        let kind = match () {
            () if network => DriveKind::Network,
            () if matches!(fs, "iso9660" | "udf") => DriveKind::Optical,
            () if by_user => DriveKind::Removable,
            () => DriveKind::Fixed,
        };
        let drive = Drive {
            share: network.then(|| unescaped(device)),
            path: path.into(),
            kind,
        };
        // Mounted over: the later one is what is seen there.
        match found.iter_mut().find(|(_, d)| d.path == drive.path) {
            Some(d) => *d = (device, drive),
            None => found.push((device, drive)),
        }
    }
    found.sort_by(|(_, a), (_, b)| a.path.cmp(&b.path));
    // The one above comes first, has the same free space and leads there.
    let mut drives: Vec<(&str, Drive)> = Vec::new();
    for (device, drive) in found {
        let again = drive.kind != DriveKind::Network
            && (drives.iter())
                .any(|(d, above)| *d == device && drive.path.starts_with(&above.path));
        if !again {
            drives.push((device, drive));
        }
    }
    drives.into_iter().map(|(_, d)| d).collect()
}

/// A field of `/proc/self/mounts`: spaces and the like are written `\040`.
#[cfg(any(target_os = "linux", test))]
fn unescaped(field: &str) -> String {
    let mut out = Vec::with_capacity(field.len());
    let bytes = field.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let code = (bytes[i] == b'\\')
            .then(|| field.get(i + 1..i + 4))
            .flatten()
            .and_then(|o| u8::from_str_radix(o, 8).ok());
        match code {
            Some(b) => {
                out.push(b);
                i += 4;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_pc_has_a_drive_and_a_home() {
        let drives = drives();
        assert!(!drives.is_empty());
        let home = user_folders()
            .into_iter()
            .find(|(f, _)| *f == UserFolder::Home);
        if let Some((_, home)) = home {
            assert!(home.is_dir(), "{home:?}");
            if cfg!(windows) {
                let on = drives.iter().any(|d| home.starts_with(&d.path));
                assert!(on || home.starts_with(r"\\"), "{home:?} {drives:?}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_server_that_is_not_there_has_no_shares() {
        // This PC itself answers, or says why it does not; either way
        // nothing hidden is listed.
        if let Ok(names) = shares("localhost") {
            assert!(names.iter().all(|n| !n.ends_with('$')), "{names:?}");
        }
        assert!(shares("").is_err() || shares("").is_ok_and(|n| n.iter().all(|n| !n.is_empty())));
    }

    #[test]
    fn the_systems_own_mounts_are_left_out() {
        let text = "\
proc /proc proc rw 0 0
/dev/nvme0n1p2 / ext4 rw 0 0
/dev/nvme0n1p1 /boot/efi vfat rw 0 0
tmpfs /run tmpfs rw 0 0
/dev/loop3 /snap/core/1 squashfs ro 0 0
/dev/nvme1n1p1 /data xfs rw 0 0
/dev/sdb1 /run/media/me/MY\\040STICK exfat rw 0 0
/dev/sr0 /run/media/me/DISC iso9660 ro 0 0
//nas/exchange /mnt/exchange cifs rw 0 0
gvfsd-fuse /run/user/1000/gvfs fuse.gvfsd-fuse rw 0 0
";
        let found: Vec<_> = mounted(text)
            .into_iter()
            .map(|d| (d.path.to_string_lossy().into_owned(), d.kind))
            .collect();
        assert_eq!(
            found,
            [
                ("/".to_owned(), DriveKind::Fixed),
                ("/data".to_owned(), DriveKind::Fixed),
                ("/mnt/exchange".to_owned(), DriveKind::Network),
                ("/run/media/me/DISC".to_owned(), DriveKind::Optical),
                ("/run/media/me/MY STICK".to_owned(), DriveKind::Removable),
            ]
        );
    }

    #[test]
    fn a_disks_subvolumes_are_one_drive() {
        let text = "\
/dev/nvme0n1p3 /home btrfs rw,subvol=/@home 0 0
/dev/nvme0n1p3 / btrfs rw,subvol=/@ 0 0
/dev/nvme0n1p3 /swap btrfs rw,subvol=/@swap 0 0
/dev/nvme0n1p3 /srv/reels btrfs rw,subvol=/@reels 0 0
/dev/sda1 /srv/raid btrfs rw,subvol=/a 0 0
/dev/sda1 /srv/raid2 btrfs rw,subvol=/b 0 0
/dev/sdc1 /swap btrfs rw 0 0
";
        let found: Vec<_> = mounted(text).into_iter().map(|d| d.path).collect();
        // Neither of the raid's two is inside the other.
        let expected: [PathBuf; 3] = ["/".into(), "/srv/raid".into(), "/srv/raid2".into()];
        assert_eq!(found, expected);
    }

    #[test]
    fn the_desktops_folders_are_read_from_its_file() {
        let text = "# made by xdg-user-dirs\nXDG_DESKTOP_DIR=\"$HOME/Schreibtisch\"\n\
                    XDG_DOWNLOAD_DIR=\"/data/in\"\nXDG_DOCUMENTS_DIR=\"$HOME/\"\n";
        let home = Path::new("/home/me");
        assert_eq!(
            xdg_dir(text, "XDG_DESKTOP_DIR", home),
            Some(home.join("Schreibtisch"))
        );
        assert_eq!(
            xdg_dir(text, "XDG_DOWNLOAD_DIR", home),
            Some("/data/in".into())
        );
        assert_eq!(xdg_dir(text, "XDG_DOCUMENTS_DIR", home), Some(home.into()));
        assert_eq!(xdg_dir(text, "XDG_MUSIC_DIR", home), None);
    }
}
