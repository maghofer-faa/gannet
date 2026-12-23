//! Checksum lists: what other tools write and read to tell later whether
//! files are still the same.
//!
//! [`list`] is the plain text list of `xxhsum`, `md5sum` and the like. This
//! module holds what the formats share: the kinds of hash, and which paths
//! from a list (which can come from anywhere) may be looked up.

use std::fmt;

pub mod check;
pub mod list;

/// A kind of hash a list can hold and gannet can compute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HashKind {
    /// MD5, 128 bits.
    Md5,
    /// SHA-1, 160 bits.
    Sha1,
    /// SHA-256.
    Sha256,
    /// SHA-512.
    Sha512,
    /// XXH32.
    Xxh32,
    /// XXH64.
    Xxh64,
    /// XXH3 with 64 bits.
    Xxh3,
    /// XXH3 with 128 bits: the hash gannet copies with.
    Xxh128,
}

impl HashKind {
    /// Every kind.
    pub const ALL: [Self; 8] = [
        Self::Md5,
        Self::Sha1,
        Self::Sha256,
        Self::Sha512,
        Self::Xxh32,
        Self::Xxh64,
        Self::Xxh3,
        Self::Xxh128,
    ];

    /// Its length in bytes.
    pub fn size(self) -> usize {
        match self {
            Self::Xxh32 => 4,
            Self::Xxh64 | Self::Xxh3 => 8,
            Self::Md5 | Self::Xxh128 => 16,
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha512 => 64,
        }
    }

    /// Its usual name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Sha1 => "SHA-1",
            Self::Sha256 => "SHA-256",
            Self::Sha512 => "SHA-512",
            Self::Xxh32 => "XXH32",
            Self::Xxh64 => "XXH64",
            Self::Xxh3 => "XXH3-64",
            Self::Xxh128 => "XXH128",
        }
    }
}

impl fmt::Display for HashKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Lowercase hexadecimal digits.
pub fn hex(bytes: &[u8]) -> String {
    use fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// The bytes of hexadecimal digits in either case.
pub fn unhex(digits: &str) -> Option<Vec<u8>> {
    let d = digits.as_bytes();
    if d.is_empty() || !d.len().is_multiple_of(2) {
        return None;
    }
    let nibble = |b: u8| char::from(b).to_digit(16);
    d.as_chunks()
        .0
        .iter()
        .map(|&[high, low]| u8::try_from(nibble(high)? * 16 + nibble(low)?).ok())
        .collect()
}

/// Why a path from a list is not looked up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsafePath {
    /// There is no name in it.
    Empty,
    /// It starts at the root or names a drive.
    Absolute,
    /// It has `..` in it.
    Parent,
    /// A name Windows takes for a device, a stream of another file or a
    /// different name, or a character no name can have.
    BadName,
    /// Longer than any file's.
    TooLong,
}

impl fmt::Display for UnsafePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "the path is empty",
            Self::Absolute => "the path is not relative to the list's folder",
            Self::Parent => "the path leads out of the folder",
            Self::BadName => "the path has a name that can't be a file's here",
            Self::TooLong => "the path is too long",
        })
    }
}

/// The longest path taken from a list, in bytes.
const MAX_PATH: usize = 32 * 1024;

/// A path from a list, as `/`-separated names below the folder that is
/// checked. A list is not to be trusted: what leads out of the folder or
/// names something other than a file in it is refused.
pub fn rel_path(raw: &str) -> Result<String, UnsafePath> {
    rel_path_on(raw, cfg!(windows))
}

fn rel_path_on(raw: &str, windows: bool) -> Result<String, UnsafePath> {
    if raw.len() > MAX_PATH {
        return Err(UnsafePath::TooLong);
    }
    let mut chars = raw.chars();
    let first = chars.next().ok_or(UnsafePath::Empty)?;
    if matches!(first, '/' | '\\') || (first.is_ascii_alphabetic() && chars.next() == Some(':')) {
        return Err(UnsafePath::Absolute);
    }
    // Lists made on Windows have backslashes between the names.
    let mut names = Vec::new();
    for name in raw.split(['/', '\\']) {
        match name {
            "" | "." => continue,
            ".." => return Err(UnsafePath::Parent),
            _ => {}
        }
        // Elsewhere all but NUL can be in a name; on Windows the rules for
        // names that are copied tell also what would open something else.
        let bad = if windows {
            crate::scan::validate_rel_dir(name).is_err()
        } else {
            name.contains('\0')
        };
        if bad {
            return Err(UnsafePath::BadName);
        }
        names.push(name);
    }
    if names.is_empty() {
        return Err(UnsafePath::Empty);
    }
    Ok(names.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_goes_both_ways() {
        assert_eq!(hex(&[0, 0xab, 0x7f]), "00ab7f");
        assert_eq!(unhex("00aB7f"), Some(vec![0, 0xab, 0x7f]));
        for bad in ["", "0", "0g", "+1", "ää"] {
            assert_eq!(unhex(bad), None, "{bad}");
        }
    }

    #[test]
    fn paths_stay_in_the_folder() {
        for windows in [true, false] {
            let p = |raw| rel_path_on(raw, windows);
            assert_eq!(p("a/b.mov").unwrap(), "a/b.mov");
            assert_eq!(p(r".\a\b.mov").unwrap(), "a/b.mov");
            assert_eq!(p("./Köln/Straße 1.dpx").unwrap(), "Köln/Straße 1.dpx");
            assert_eq!(p("a//b/").unwrap(), "a/b");
            for (raw, why) in [
                ("", UnsafePath::Empty),
                ("./", UnsafePath::Empty),
                ("/etc/passwd", UnsafePath::Absolute),
                (r"\\server\share\x", UnsafePath::Absolute),
                (r"\\?\C:\x", UnsafePath::Absolute),
                (r"C:\x", UnsafePath::Absolute),
                ("c:x", UnsafePath::Absolute),
                ("../x", UnsafePath::Parent),
                (r"a\..\..\x", UnsafePath::Parent),
                ("a/..", UnsafePath::Parent),
                ("a\0b", UnsafePath::BadName),
            ] {
                assert_eq!(p(raw), Err(why), "{raw:?}");
            }
            assert_eq!(p(&"x/".repeat(MAX_PATH)), Err(UnsafePath::TooLong));
        }
        for raw in ["a/NUL", "com1.txt", "a.mov:stream", "a/b. ", "x?"] {
            assert_eq!(rel_path_on(raw, true), Err(UnsafePath::BadName), "{raw}");
            assert!(rel_path_on(raw, false).is_ok(), "{raw}");
        }
    }
}
