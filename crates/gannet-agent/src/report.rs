//! The job report file: what a finished (or stopped) job did, written as
//! JSON next to the job's journal so tools and people can read it later.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Report format version, bumped on incompatible changes.
pub const REPORT_VERSION: u32 = 1;

/// One file that was not copied, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileNote {
    pub path: String,
    pub reason: String,
}

impl From<&gannet_core::issues::Issue> for FileNote {
    fn from(i: &gannet_core::issues::Issue) -> Self {
        Self {
            path: i.path.clone(),
            reason: i.reason.clone(),
        }
    }
}

impl From<FileNote> for gannet_api::v1::FailedFile {
    fn from(n: FileNote) -> Self {
        Self {
            path: n.path,
            reason: n.reason,
        }
    }
}

/// Most entries of the source that a job's status or a preview names. The
/// status of every job is sent often, so it holds few; the report has more.
pub const NAMED: usize = 100;

/// The first of `issues`, for a status or a preview.
pub fn named(issues: &[gannet_core::issues::Issue]) -> Vec<gannet_api::v1::FailedFile> {
    issues
        .iter()
        .take(NAMED)
        .map(|i| FileNote::from(i).into())
        .collect()
}

/// Both sides of a conflict: the sender's file and the one already there
/// (sizes in bytes, times in ns since the Unix epoch).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictNote {
    pub path: String,
    pub source_size: u64,
    pub source_mtime: i64,
    pub dest_size: u64,
    pub dest_mtime: i64,
}

impl From<&gannet_core::receiver::ConflictDetail> for ConflictNote {
    fn from(d: &gannet_core::receiver::ConflictDetail) -> Self {
        Self {
            path: d.path.clone(),
            source_size: d.source_size,
            source_mtime: d.source_mtime,
            dest_size: d.dest_size,
            dest_mtime: d.dest_mtime,
        }
    }
}

impl From<ConflictNote> for gannet_api::v1::ConflictFile {
    fn from(n: ConflictNote) -> Self {
        Self {
            path: n.path,
            source_size: n.source_size,
            source_mtime: n.source_mtime,
            dest_size: n.dest_size,
            dest_mtime: n.dest_mtime,
        }
    }
}

/// One line of a job's log.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogNote {
    /// When, ms since the Unix epoch.
    pub unix_ms: u64,
    /// `info`, `warn` or `error`.
    pub level: String,
    pub text: String,
}

impl From<LogNote> for gannet_api::v1::LogLine {
    fn from(n: LogNote) -> Self {
        Self {
            unix_ms: n.unix_ms,
            level: n.level,
            text: n.text,
        }
    }
}

/// Everything the report file holds.
#[derive(Debug, Clone, Serialize)]
pub struct JobReport {
    pub version: u32,
    pub job: u64,
    pub from: String,
    pub source: String,
    pub dest: String,
    /// `done`, `failed` or `cancelled`.
    pub state: &'static str,
    /// Why the job failed (state `failed`).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// Start time, seconds since the Unix epoch.
    pub started_unix: u64,
    pub elapsed_ms: u64,
    /// Files complete at the destination when the job ended (this run's
    /// and earlier runs'), for every state.
    pub files_done: u64,
    /// Files in the source listing (as far as it got).
    pub files_total: u64,
    /// Files verified and committed in this run (state `done`).
    pub verified: u64,
    /// Files already complete from an earlier run (state `done`).
    pub skipped: u64,
    /// Bytes transferred in this run.
    pub bytes: u64,
    /// Bytes in the source listing (as far as it got).
    pub bytes_total: u64,
    /// Bytes complete at the destination when the job ended.
    pub bytes_done: u64,
    /// Files that changed at the source during the copy (not copied).
    pub flagged: Vec<FileNote>,
    /// Files that failed (not copied).
    pub failed: Vec<FileNote>,
    /// Empty folders of the source that are at the destination now.
    pub empty_folders: u64,
    /// Entries the sender's scan left out (bad names, links, unreadable).
    pub sender_skipped: u64,
    /// The first of them by name, and why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<FileNote>,
    /// Files that were copied, but whose names differ only in case: the
    /// first ones, and how many.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub name_warnings: Vec<FileNote>,
    pub name_warnings_total: u64,
    /// Image sequences that lack frames at the source, with which: the first
    /// ones, how many, and how many frames.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_frames: Vec<FileNote>,
    pub incomplete_sequences: u64,
    pub missing_frames_total: u64,
    /// Files the job's filter left out.
    pub filtered: u64,
    /// The job's filter, as text (empty: every file).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub filter: String,
    /// Conflict policy name (`skip-identical`, `overwrite`, `skip`, `rename`).
    pub on_conflict: &'static str,
    /// Part of `skipped`: already at the destination, same size and time.
    pub identical: u64,
    /// Existing destination files left alone (policy `skip`).
    pub kept: Vec<String>,
    /// Existing destination files moved aside (policy `rename`).
    pub renamed: Vec<RenamedNote>,
    /// Existing destination files that differ and wait for a decision
    /// (policy `ask`; `gannet resolve`).
    pub conflicts: Vec<String>,
    /// Both sides of each conflict, in the same order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflict_files: Vec<ConflictNote>,
    /// What happened to the job, oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub log: Vec<LogNote>,
    /// How existing files were compared: `metadata` (size + time) or `hash`.
    pub compare: &'static str,
    /// Existing destination files compared by content hash.
    pub compared_by_hash: u64,
    /// Files that continued from a checkpoint of an interrupted attempt.
    pub resumed: u64,
    /// How files were verified: `stream` (hash of the bytes received) or
    /// `read-back` (also read back from disk before commit).
    pub verify: &'static str,
    /// Files read back from disk and checked.
    pub read_back: u64,
    /// Metadata copied with each file: `mtime`, plus `created` and
    /// `attributes` when asked for.
    pub metadata: Vec<&'static str>,
    /// A move: originals deleted after their copy was verified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moved: Option<u64>,
    /// A move: originals left in place, and why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_moved: Vec<FileNote>,
    /// The checksum list it saved at its end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum_list: Option<crate::checksums::ListNote>,
    /// A check of files: what came out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<crate::check::CheckNote>,
}

/// An existing destination file moved aside.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenamedNote {
    /// Path the copied file now has.
    pub path: String,
    /// Where the file that was there before went.
    pub new_path: String,
}

/// Seconds since the Unix epoch.
pub fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Write `report` to `path` atomically (temporary file, then rename), so a
/// reader never sees half a report.
pub fn write(path: &Path, report: &JobReport) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(report).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_readable_json_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.report.json");
        let mut r = JobReport {
            version: REPORT_VERSION,
            job: 7,
            from: "h:7700".into(),
            source: "scans/reel1".into(),
            dest: "/d".into(),
            state: "done",
            error: String::new(),
            started_unix: 1,
            elapsed_ms: 2,
            files_done: 7,
            files_total: 8,
            verified: 3,
            skipped: 4,
            bytes: 5,
            bytes_total: 9,
            bytes_done: 8,
            flagged: vec![FileNote {
                path: "a.dpx".into(),
                reason: "changed at source".into(),
            }],
            failed: vec![],
            empty_folders: 0,
            sender_skipped: 0,
            left_out: vec![],
            name_warnings: vec![],
            name_warnings_total: 0,
            missing_frames: vec![],
            incomplete_sequences: 0,
            missing_frames_total: 0,
            filtered: 2,
            filter: "include *.dpx".into(),
            on_conflict: "rename",
            identical: 1,
            kept: vec![],
            renamed: vec![RenamedNote {
                path: "b.dpx".into(),
                new_path: "b (old).dpx".into(),
            }],
            conflicts: vec!["c.dpx".into()],
            compare: "hash",
            compared_by_hash: 3,
            resumed: 1,
            verify: "read-back",
            read_back: 4,
            metadata: vec!["mtime", "attributes"],
            conflict_files: vec![],
            log: vec![],
            moved: None,
            not_moved: vec![],
            checksum_list: None,
            check: None,
        };
        write(&path, &r).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["state"], "done");
        assert_eq!(v["flagged"][0]["path"], "a.dpx");
        assert_eq!(v["renamed"][0]["new_path"], "b (old).dpx");
        assert_eq!(v["on_conflict"], "rename");
        assert_eq!(v["metadata"][1], "attributes");
        assert_eq!(v["verify"], "read-back");
        assert!(v.get("error").is_none(), "empty error is left out");
        // Overwritten by the next run; no temporary file left behind.
        r.state = "failed";
        r.error = "network".into();
        write(&path, &r).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["error"], "network");
        assert!(!path.with_extension("json.tmp").exists());
    }
}
