//! Manifest entries describe the files a sender offers for a job.

/// Identifier of a file within one job's manifest. Data is always requested by
/// ID, never by path.
pub type FileId = u64;

/// Modification time as nanoseconds since the Unix epoch (UTC).
pub type UnixNanos = i64;

/// Suffix appended to a destination path while the file is incomplete.
pub const PARTIAL_SUFFIX: &str = ".partial";

/// Metadata beyond size and mtime that the receiver may copy
/// (protocol 4 on). Each field is `None` when the source platform has no
/// such thing or the receiver was not asked to copy it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileMeta {
    /// Creation time.
    pub created: Option<UnixNanos>,
    /// Windows attribute bits (`FILE_ATTRIBUTE_*`), from a Windows source.
    pub attrs: Option<u32>,
    /// Unix permission bits (`st_mode & 0o7777`), from a Unix source.
    pub mode: Option<u32>,
}

/// One file offered by the sender.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManifestEntry {
    /// Manifest-scoped ID.
    pub id: FileId,
    /// Path relative to the job root, `/`-separated, already validated.
    pub rel_path: String,
    /// Size in bytes at scan time.
    pub size: u64,
    /// Modification time at scan time.
    pub mtime: UnixNanos,
    /// Creation time and attributes at scan time.
    pub meta: FileMeta,
}

impl ManifestEntry {
    /// Final destination path (relative to the destination root).
    pub fn final_path(&self) -> &str {
        &self.rel_path
    }

    /// Path of the in-progress `.partial` file.
    pub fn partial_path(&self) -> String {
        format!("{}{PARTIAL_SUFFIX}", self.rel_path)
    }

    /// Parent directory of the destination path (`""` for the root).
    pub fn parent_dir(&self) -> &str {
        self.rel_path.rsplit_once('/').map_or("", |(dir, _)| dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        let e = ManifestEntry {
            id: 1,
            rel_path: "reel1/f_0001.dpx".into(),
            size: 0,
            mtime: 0,
            meta: FileMeta::default(),
        };
        assert_eq!(e.final_path(), "reel1/f_0001.dpx");
        assert_eq!(e.partial_path(), "reel1/f_0001.dpx.partial");
        assert_eq!(e.parent_dir(), "reel1");
        let root = ManifestEntry {
            rel_path: "a.mov".into(),
            ..e
        };
        assert_eq!(root.parent_dir(), "");
    }
}
