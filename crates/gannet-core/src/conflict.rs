//! What the receiver does when a file it is about to copy already exists at
//! the destination (and this job's journal has not committed that version).

use std::fmt;
use std::str::FromStr;

use crate::manifest::UnixNanos;

/// Modification times this close count as equal: FAT, exFAT and some SMB
/// servers store 2-second steps, NTFS 100 ns, Linux 1 ns.
pub const MTIME_TOLERANCE_NS: i64 = 2_000_000_000;

/// How the receiver decides that an existing destination file is the same
/// as the source file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Compare {
    /// Same size and modification time (within [`MTIME_TOLERANCE_NS`]).
    #[default]
    Metadata,
    /// Same size and the same XXH3-128 of the contents: both sides read
    /// the whole file (the sender needs protocol 3). Times are ignored.
    Hash,
}

/// Conflict policy of a job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// Skip a file with the same size and modification time (it counts as
    /// copied); replace one that differs.
    #[default]
    SkipIdentical,
    /// Always replace the existing file.
    Overwrite,
    /// Never touch an existing file; it is listed in the report as kept.
    Skip,
    /// Copy, and keep a differing existing file under a new name
    /// (`f_0001 (old).dpx`, `f_0001 (old 2).dpx`, …). Identical files are
    /// skipped.
    Rename,
    /// Skip identical files; leave a differing one untouched and list it as
    /// a conflict for the user to decide (`gannet resolve`), file by file.
    Ask,
}

impl ConflictPolicy {
    /// Names accepted by [`FromStr`], in order.
    pub const NAMES: [&str; 5] = ["skip-identical", "overwrite", "skip", "rename", "ask"];

    /// The policy's name, as accepted by [`FromStr`].
    pub fn name(self) -> &'static str {
        match self {
            Self::SkipIdentical => Self::NAMES[0],
            Self::Overwrite => Self::NAMES[1],
            Self::Skip => Self::NAMES[2],
            Self::Rename => Self::NAMES[3],
            Self::Ask => Self::NAMES[4],
        }
    }
}

impl fmt::Display for ConflictPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for ConflictPolicy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "skip-identical" => Ok(Self::SkipIdentical),
            "overwrite" => Ok(Self::Overwrite),
            "skip" => Ok(Self::Skip),
            "rename" => Ok(Self::Rename),
            "ask" => Ok(Self::Ask),
            _ => Err(format!(
                "unknown conflict policy {s:?} (use {})",
                Self::NAMES.join(", ")
            )),
        }
    }
}

/// Whether an existing file looks like the same version: equal size and
/// modification times within [`MTIME_TOLERANCE_NS`].
pub fn same_version(a: (u64, UnixNanos), b: (u64, UnixNanos)) -> bool {
    a.0 == b.0 && a.1.abs_diff(b.1) <= MTIME_TOLERANCE_NS.unsigned_abs()
}

/// The `n`-th name for an existing file moved aside: `reel/f_0001.dpx` →
/// `reel/f_0001 (old).dpx` (n = 1), `reel/f_0001 (old 2).dpx`, …
pub fn aside_name(rel_path: &str, n: u32) -> String {
    let (dir, name) = match rel_path.rsplit_once('/') {
        Some((d, f)) => (Some(d), f),
        None => (None, rel_path),
    };
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, Some(e)),
        _ => (name, None),
    };
    let tag = if n <= 1 {
        " (old)".to_string()
    } else {
        format!(" (old {n})")
    };
    let file = match ext {
        Some(e) => format!("{stem}{tag}.{e}"),
        None => format!("{stem}{tag}"),
    };
    match dir {
        Some(d) => format!("{d}/{file}"),
        None => file,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for n in ConflictPolicy::NAMES {
            assert_eq!(n.parse::<ConflictPolicy>().unwrap().name(), n);
        }
        assert_eq!("Overwrite".parse(), Ok(ConflictPolicy::Overwrite));
        assert!("maybe".parse::<ConflictPolicy>().is_err());
        assert_eq!(ConflictPolicy::default(), ConflictPolicy::SkipIdentical);
    }

    #[test]
    fn versions() {
        let s = 1_000_000_000;
        assert!(same_version((5, 10 * s), (5, 10 * s)));
        assert!(same_version((5, 10 * s), (5, 12 * s)));
        assert!(same_version((5, 10 * s + 123), (5, 10 * s + 100)));
        assert!(!same_version((5, 10 * s), (5, 12 * s + 1)));
        assert!(!same_version((5, 10 * s), (6, 10 * s)));
    }

    #[test]
    fn aside_names() {
        assert_eq!(aside_name("reel/f_0001.dpx", 1), "reel/f_0001 (old).dpx");
        assert_eq!(aside_name("reel/f_0001.dpx", 3), "reel/f_0001 (old 3).dpx");
        assert_eq!(aside_name("notes", 1), "notes (old)");
        assert_eq!(aside_name(".hidden", 2), ".hidden (old 2)");
        assert_eq!(aside_name("a.b/c.tar.gz", 1), "a.b/c.tar (old).gz");
    }
}
