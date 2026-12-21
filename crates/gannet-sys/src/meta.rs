//! File attributes that `std` cannot set.
//!
//! Windows attributes (read-only, hidden, system, archive, not indexed) are
//! read with `std` but can only be set through `SetFileAttributesW`.

use std::io;
use std::path::Path;

/// `FILE_ATTRIBUTE_READONLY`.
pub const ATTR_READONLY: u32 = 0x1;
/// `FILE_ATTRIBUTE_HIDDEN`.
pub const ATTR_HIDDEN: u32 = 0x2;
/// `FILE_ATTRIBUTE_SYSTEM`.
pub const ATTR_SYSTEM: u32 = 0x4;
/// `FILE_ATTRIBUTE_ARCHIVE`.
pub const ATTR_ARCHIVE: u32 = 0x20;
/// `FILE_ATTRIBUTE_NOT_CONTENT_INDEXED`.
pub const ATTR_NOT_CONTENT_INDEXED: u32 = 0x2000;
/// The attributes gannet copies. Others (compressed, encrypted, sparse,
/// reparse point, offline …) describe how a file is stored, not the file,
/// and cannot be set this way.
pub const COPIED_ATTRS: u32 =
    ATTR_READONLY | ATTR_HIDDEN | ATTR_SYSTEM | ATTR_ARCHIVE | ATTR_NOT_CONTENT_INDEXED;

/// Set the Windows attributes of `path` to `attrs & COPIED_ATTRS`.
/// Fails with [`io::ErrorKind::Unsupported`] on other platforms.
pub fn set_windows_attributes(path: &Path, attrs: u32) -> io::Result<()> {
    sys::set_windows_attributes(path, attrs & COPIED_ATTRS)
}

#[cfg(windows)]
mod sys {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    // winnt.h; valid only on its own.
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileAttributesW(name: *const u16, attrs: u32) -> i32;
    }

    pub fn set_windows_attributes(path: &Path, attrs: u32) -> io::Result<()> {
        let attrs = if attrs == 0 {
            FILE_ATTRIBUTE_NORMAL
        } else {
            attrs
        };
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call.
        if unsafe { SetFileAttributesW(wide.as_ptr(), attrs) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(not(windows))]
mod sys {
    use std::io;
    use std::path::Path;

    pub fn set_windows_attributes(_path: &Path, _attrs: u32) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Windows file attributes can only be set on Windows",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn sets_and_clears_attributes() {
        use std::os::windows::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("f.dpx");
        std::fs::write(&p, b"x").unwrap();
        set_windows_attributes(&p, ATTR_HIDDEN | ATTR_READONLY | 0x100).unwrap();
        let a = std::fs::metadata(&p).unwrap().file_attributes();
        assert_eq!(a & COPIED_ATTRS, ATTR_HIDDEN | ATTR_READONLY);
        set_windows_attributes(&p, 0).unwrap();
        let a = std::fs::metadata(&p).unwrap().file_attributes();
        assert_eq!(a & COPIED_ATTRS, 0);
    }

    #[cfg(not(windows))]
    #[test]
    fn unsupported_elsewhere() {
        let e = set_windows_attributes(Path::new("x"), ATTR_HIDDEN).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
    }
}
