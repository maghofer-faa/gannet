//! Jobs of earlier agent runs, read back from the state directory.
//!
//! Each copy (one journal key) leaves two files in `state/jobs`:
//! `<key>.job.json`, written when a run starts, and `<key>.report.json`,
//! written when it ends. A run that started after the last report was
//! written never ended: the agent stopped or crashed during it, and the copy
//! shows as interrupted.

use std::path::{Path, PathBuf};

use gannet_api::v1::{FailedFile, JobState, JobStatus, RenamedFile, SubmitJobRequest};
use serde::{Deserialize, Serialize};

use crate::check::{CheckNote, CheckSpec, RESULTS_SUFFIX};
use crate::report::{FileNote, RenamedNote};

/// Suffix of the file written when a run starts.
pub const JOB_SUFFIX: &str = ".job.json";
/// Suffix of the report written when a run ends.
pub const REPORT_SUFFIX: &str = ".report.json";

/// What a run was asked to do, written when it starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobStart {
    /// Sender, `host:port`.
    pub from: String,
    /// Export on the sender.
    pub root: String,
    /// Path inside the export, or empty.
    #[serde(default)]
    pub sub_path: String,
    /// Destination folder.
    pub dest: String,
    /// Start time, seconds since the Unix epoch.
    pub started_unix: u64,
    /// The whole request (protobuf, hex), so an interrupted run can be
    /// started again. Missing in files of older agents.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub request: String,
    /// Start the run again when the agent next starts, if it is interrupted.
    #[serde(default = "yes")]
    pub auto_resume: bool,
    /// The run is a check of files, not a copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<CheckSpec>,
}

fn yes() -> bool {
    true
}

impl JobStart {
    /// `root` or `root/sub`, as the job list shows it.
    pub fn source(&self) -> String {
        if self.sub_path.is_empty() {
            self.root.clone()
        } else {
            format!("{}/{}", self.root, self.sub_path)
        }
    }

    /// The request it was started with, if it was recorded.
    pub fn request(&self) -> Option<SubmitJobRequest> {
        let bytes = (0..self.request.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(self.request.get(i..i + 2)?, 16).ok())
            .collect::<Option<Vec<u8>>>()?;
        if bytes.is_empty() {
            return None;
        }
        let mut r: SubmitJobRequest = prost::Message::decode(bytes.as_slice()).ok()?;
        r.r#move |= std::mem::take(&mut r.move_from_all);
        Some(r)
    }

    /// Write next to the journal (temporary file, then rename).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let json = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, path)
    }
}

/// The parts of a report file the job list needs. Older reports lack some
/// fields; they read as zero.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct StoredReport {
    from: String,
    source: String,
    dest: String,
    state: String,
    error: String,
    started_unix: u64,
    elapsed_ms: u64,
    files_done: u64,
    files_total: u64,
    verified: u64,
    skipped: u64,
    bytes: u64,
    bytes_total: u64,
    bytes_done: u64,
    flagged: Vec<FileNote>,
    failed: Vec<FileNote>,
    empty_folders: u64,
    sender_skipped: u64,
    left_out: Vec<FileNote>,
    name_warnings: Vec<FileNote>,
    name_warnings_total: u64,
    missing_frames: Vec<FileNote>,
    incomplete_sequences: u64,
    missing_frames_total: u64,
    filtered: u64,
    identical: u64,
    kept: Vec<String>,
    renamed: Vec<RenamedNote>,
    conflicts: Vec<String>,
    conflict_files: Vec<crate::report::ConflictNote>,
    log: Vec<crate::report::LogNote>,
    compared_by_hash: u64,
    moved: Option<u64>,
    not_moved: Vec<FileNote>,
    checksum_list: Option<crate::checksums::ListNote>,
    check: Option<CheckNote>,
}

/// One job from an earlier run.
#[derive(Debug, Clone)]
pub struct PastJob {
    /// What the run was asked to do, if this agent version recorded it and
    /// the run was interrupted (so it may be started again).
    pub resume: Option<JobStart>,
    /// Journal key of the copy.
    pub key: String,
    /// Status to list; its `id` is assigned by the caller.
    pub status: JobStatus,
    /// The report file, if the last run ended.
    pub report: Option<PathBuf>,
    /// What the last run was asked to do, ended or not, as recorded.
    pub start: Option<JobStart>,
}

impl PastJob {
    /// The request of the last run, to run the copy again (Resume,
    /// Resolve); `None` for runs of agents that did not record it.
    pub fn request(&self) -> Option<SubmitJobRequest> {
        self.start.as_ref().filter(|s| s.check.is_none())?.request()
    }
}

/// `r` as it is kept on disk. One target of a move to several is told apart
/// from a plain move, so that an older agent that finds it only copies.
pub fn stored(r: &SubmitJobRequest) -> String {
    let mut r = r.clone();
    if r.r#move && !r.group.is_empty() {
        r.r#move = false;
        r.move_from_all = true;
    }
    let bytes = prost::Message::encode_to_vec(&r);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Read the jobs of earlier runs from `jobs_dir`, oldest first, keeping the
/// newest `keep`. Unreadable files are skipped.
pub fn load(jobs_dir: &Path, keep: usize) -> Vec<PastJob> {
    let Ok(dir) = std::fs::read_dir(jobs_dir) else {
        return Vec::new();
    };
    let mut keys: Vec<String> = dir
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            name.strip_suffix(REPORT_SUFFIX)
                .or_else(|| name.strip_suffix(JOB_SUFFIX))
                .map(str::to_string)
        })
        .collect();
    keys.sort();
    keys.dedup();
    let mut jobs: Vec<PastJob> = keys
        .into_iter()
        .filter_map(|key| past_job(jobs_dir, key))
        .map(|mut job| {
            job.status.request = job.request();
            job
        })
        .collect();
    jobs.sort_by_key(|j| (j.status.started_unix, j.key.clone()));
    let skip = jobs.len().saturating_sub(keep);
    for old in jobs.drain(..skip) {
        // Each check has files of its own; a copy's are one set, however
        // often it runs, and let it resume.
        if old.status.check.is_some() {
            for suffix in [RESULTS_SUFFIX, REPORT_SUFFIX, JOB_SUFFIX] {
                let _ = std::fs::remove_file(jobs_dir.join(format!("{}{suffix}", old.key)));
            }
        }
    }
    jobs
}

fn past_job(jobs_dir: &Path, key: String) -> Option<PastJob> {
    let report_path = jobs_dir.join(format!("{key}{REPORT_SUFFIX}"));
    let report: Option<StoredReport> = std::fs::read(&report_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let start: Option<JobStart> = std::fs::read(jobs_dir.join(format!("{key}{JOB_SUFFIX}")))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let interrupted = match (&report, &start) {
        (None, Some(_)) => true,
        (Some(r), Some(s)) => r.started_unix < s.started_unix,
        _ => false,
    };
    let recorded = start.clone();
    match (report, start) {
        // A run started after the last report and never wrote its own.
        (_, Some(start)) if interrupted => Some(PastJob {
            key,
            start: recorded,
            resume: Some(start.clone()),
            status: JobStatus {
                state: JobState::Interrupted as i32,
                from: start.from.clone(),
                source: start.source(),
                dest: start.dest,
                started_unix: start.started_unix,
                error: match start.check {
                    None => "the agent stopped during this copy; run it again to resume",
                    Some(_) => "the agent stopped during this check; check again from the start",
                }
                .into(),
                check: start.check.map(|c| {
                    let (manifest, folder) = (c.manifest, c.folder);
                    CheckNote {
                        manifest,
                        folder,
                        ..Default::default()
                    }
                    .into()
                }),
                ..Default::default()
            },
            report: None,
        }),
        (Some(r), _) => Some(PastJob {
            key,
            start: recorded,
            resume: None,
            status: status_from_report(r, &report_path),
            report: Some(report_path),
        }),
        (None, _) => None,
    }
}

fn status_from_report(r: StoredReport, path: &Path) -> JobStatus {
    let state = match r.state.as_str() {
        "done" => JobState::Done,
        "failed" => JobState::Failed,
        "cancelled" => JobState::Cancelled,
        "paused" => JobState::Paused,
        _ => JobState::Unspecified,
    };
    let notes = |v: Vec<FileNote>| v.into_iter().map(FailedFile::from).collect();
    let first = |v: Vec<FileNote>| {
        let named = v.into_iter().take(crate::report::NAMED);
        named.map(FailedFile::from).collect()
    };
    JobStatus {
        state: state as i32,
        from: r.from,
        source: r.source,
        dest: r.dest,
        files_total: r.files_total,
        files_done: r.files_done,
        bytes_total: r.bytes_total,
        bytes_done: r.bytes_done,
        // So the rate covers only what this run transferred.
        bytes_skipped: r.bytes_done.saturating_sub(r.bytes),
        files_failed: r.failed.len() as u64,
        verified: r.verified,
        skipped: r.skipped,
        failed: notes(r.failed),
        flagged: notes(r.flagged),
        empty_folders: r.empty_folders,
        sender_skipped: r.sender_skipped,
        left_out: first(r.left_out),
        name_warnings: first(r.name_warnings),
        name_warnings_total: r.name_warnings_total,
        missing_frames: first(r.missing_frames),
        incomplete_sequences: r.incomplete_sequences,
        missing_frames_total: r.missing_frames_total,
        error: r.error,
        elapsed_ms: r.elapsed_ms,
        report_path: path.display().to_string(),
        filtered: r.filtered,
        identical: r.identical,
        kept: r.kept,
        renamed: r
            .renamed
            .into_iter()
            .map(|n| RenamedFile {
                path: n.path,
                new_path: n.new_path,
            })
            .collect(),
        conflicts: r.conflicts,
        conflict_files: r.conflict_files.into_iter().map(Into::into).collect(),
        log: r.log.into_iter().map(Into::into).collect(),
        compared_by_hash: r.compared_by_hash,
        moved: r.moved.unwrap_or(0),
        not_moved: notes(r.not_moved),
        checksum_list: r.checksum_list.map(Into::into),
        started_unix: r.started_unix,
        check: r.check.map(Into::into),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(at: u64) -> JobStart {
        JobStart {
            from: "h:7700".into(),
            root: "scans".into(),
            sub_path: "reel1".into(),
            dest: "/d".into(),
            started_unix: at,
            request: String::new(),
            auto_resume: true,
            check: None,
        }
    }

    fn report(dir: &Path, key: &str, state: &str, at: u64) {
        let json = serde_json::json!({
            "version": 1, "job": 3, "from": "h:7700", "source": "scans/reel1",
            "dest": "/d", "state": state, "started_unix": at, "elapsed_ms": 2000,
            "files_done": 10, "files_total": 10, "verified": 4, "skipped": 6,
            "bytes": 400, "bytes_total": 1000, "bytes_done": 1000,
            "sender_skipped": 2, "left_out": [{"path": "l", "reason": "a link"}],
            "failed": [], "flagged": [], "kept": [], "renamed": [], "conflicts": []
        });
        std::fs::write(
            dir.join(format!("{key}{REPORT_SUFFIX}")),
            serde_json::to_vec(&json).unwrap(),
        )
        .unwrap();
    }

    /// An older agent, which looks at `move` only, copies when it continues
    /// one target of a move to several.
    #[test]
    fn a_stored_move_to_several_is_no_plain_move() {
        let read = |r: &SubmitJobRequest| {
            let mut s = start(1);
            s.request = stored(r);
            let bytes: Vec<u8> = (0..s.request.len() / 2)
                .map(|i| u8::from_str_radix(&s.request[2 * i..2 * i + 2], 16).unwrap())
                .collect();
            let raw: SubmitJobRequest = prost::Message::decode(&bytes[..]).unwrap();
            let past = PastJob {
                resume: None,
                key: String::new(),
                status: JobStatus::default(),
                report: None,
                start: Some(s),
            };
            (raw.r#move, past.request().unwrap())
        };
        let mut r = SubmitJobRequest {
            r#move: true,
            ..Default::default()
        };
        assert_eq!(read(&r), (true, r.clone()));
        r.group = "g".into();
        assert_eq!(read(&r), (false, r.clone()));
    }

    #[test]
    fn ended_interrupted_and_old_reports() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        // Ended: started at 10, report of that run.
        start(10).save(&d.join(format!("a{JOB_SUFFIX}"))).unwrap();
        report(d, "a", "done", 10);
        // Interrupted: a run at 30 after a report from a run at 20.
        report(d, "b", "cancelled", 20);
        start(30).save(&d.join(format!("b{JOB_SUFFIX}"))).unwrap();
        // Interrupted with no report at all.
        start(40).save(&d.join(format!("c{JOB_SUFFIX}"))).unwrap();
        // A report from before job files existed.
        report(d, "e", "failed", 5);
        // Noise.
        std::fs::write(d.join("x.db"), b"").unwrap();
        std::fs::write(d.join(format!("z{REPORT_SUFFIX}")), b"not json").unwrap();

        let jobs = load(d, 200);
        let got: Vec<(&str, i32)> = jobs
            .iter()
            .map(|j| (j.key.as_str(), j.status.state))
            .collect();
        assert_eq!(
            got,
            [
                ("e", JobState::Failed as i32),
                ("a", JobState::Done as i32),
                ("b", JobState::Interrupted as i32),
                ("c", JobState::Interrupted as i32),
            ]
        );
        let a = &jobs[1].status;
        assert_eq!(
            (a.source.as_str(), a.bytes_done, a.bytes_skipped),
            ("scans/reel1", 1000, 600)
        );
        assert!(jobs[1].report.is_some());
        assert!(jobs[2].report.is_none());
        let ended = &jobs[1].status;
        assert_eq!((ended.sender_skipped, ended.left_out.len()), (2, 1));
        assert_eq!(ended.left_out[0].reason, "a link");
        assert_eq!(jobs[3].status.source, "scans/reel1");
        // Only the newest are kept.
        let newest: Vec<String> = load(d, 2).into_iter().map(|j| j.key).collect();
        assert_eq!(newest, ["b", "c"]);
    }
}
