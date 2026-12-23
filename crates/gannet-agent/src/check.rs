//! Checks as jobs: reading the list, and what a check leaves behind.
//!
//! A check leaves three files in `state/jobs`, as a copy does: what was
//! asked (`.job.json`), the report with the counts (`.report.json`), and
//! what came out for each file (`.check.jsonl`, a line per file, those with
//! a problem first).

use std::io::{self, BufRead as _, BufWriter, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gannet_api::v1::{CheckResult, JobFile, JobFiles, JobFilesRequest};
use gannet_core::checksums::HashKind;
use gannet_core::checksums::check::{Check, Counts, Row, Verdict};
use gannet_core::checksums::list::{self, List};
use serde::{Deserialize, Serialize};

/// Suffix of the file with what came out for each file.
pub const RESULTS_SUFFIX: &str = ".check.jsonl";

/// What a check was asked to do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSpec {
    /// The checksum list.
    pub manifest: String,
    /// The folder its files are looked for in.
    pub folder: String,
}

/// What came out, as the report has it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckNote {
    pub manifest: String,
    pub folder: String,
    /// The kind of checksum: "XXH128".
    pub checksum: String,
    pub ok: u64,
    pub changed: u64,
    pub missing: u64,
    pub unreadable: u64,
    pub not_checked: u64,
    pub unlisted: u64,
    pub unlisted_more: bool,
}

impl CheckNote {
    /// Files that keep the check from being good.
    pub fn problems(&self) -> u64 {
        self.changed + self.missing + self.unreadable + self.not_checked
    }
}

impl From<CheckNote> for CheckResult {
    fn from(n: CheckNote) -> Self {
        Self {
            manifest: n.manifest,
            folder: n.folder,
            checksum: n.checksum,
            ok: n.ok,
            changed: n.changed,
            missing: n.missing,
            unreadable: n.unreadable,
            not_checked: n.not_checked,
            unlisted: n.unlisted,
            unlisted_more: n.unlisted_more,
        }
    }
}

impl From<CheckResult> for CheckNote {
    fn from(r: CheckResult) -> Self {
        Self {
            manifest: r.manifest,
            folder: r.folder,
            checksum: r.checksum,
            ok: r.ok,
            changed: r.changed,
            missing: r.missing,
            unreadable: r.unreadable,
            not_checked: r.not_checked,
            unlisted: r.unlisted,
            unlisted_more: r.unlisted_more,
        }
    }
}

/// A list that was read, ready to check files with.
#[derive(Debug)]
pub struct Manifest {
    pub path: PathBuf,
    pub list: List,
}

impl Manifest {
    /// Read the list at `path`; the error says why not.
    pub fn read(path: &Path) -> Result<Self, String> {
        let shown = path.display();
        let file = std::fs::File::open(path).map_err(|e| format!("cannot open {shown}: {e}"))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("cannot open {shown}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{shown} is not a file"));
        }
        let mut data = Vec::new();
        file.take(list::MAX_SIZE + 1)
            .read_to_end(&mut data)
            .map_err(|e| format!("cannot read {shown}: {e}"))?;
        if data.len() as u64 > list::MAX_SIZE {
            return Err(format!("{shown} is too large for a checksum list"));
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let list = list::parse(&data, &name).map_err(|e| format!("{shown}: {e}"))?;
        Ok(Self {
            path: path.to_owned(),
            list,
        })
    }

    /// Where its files are, unless one says otherwise.
    pub fn default_folder(&self) -> PathBuf {
        self.path.parent().map(Path::to_owned).unwrap_or_default()
    }

    /// The kinds of checksum in it, in words: "MD5", "MD5 or XXH128".
    pub fn checksum(&self) -> String {
        let mut names: Vec<&str> = Vec::new();
        let expected = self.list.entries.iter().flat_map(|e| &e.expected);
        for kinds in expected.map(|e| e.kinds.as_slice()) {
            for name in kinds.iter().map(|k: &HashKind| k.name()) {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        if names.is_empty() {
            "unknown".into()
        } else {
            names.join(" or ")
        }
    }
}

/// The check a job does.
#[derive(Debug)]
pub struct Checking {
    pub spec: CheckSpec,
    checksum: String,
    /// The check with all its files, until they are stored.
    live: Mutex<Option<Arc<Check>>>,
    counts: Mutex<Counts>,
}

impl Checking {
    pub fn new(manifest: Manifest, folder: &Path) -> Self {
        Self {
            spec: CheckSpec {
                manifest: manifest.path.display().to_string(),
                folder: folder.display().to_string(),
            },
            checksum: manifest.checksum(),
            live: Mutex::new(Some(Arc::new(Check::new(
                folder.to_owned(),
                manifest.list,
                manifest.path,
            )))),
            counts: Mutex::default(),
        }
    }

    pub fn live(&self) -> Option<Arc<Check>> {
        lock(&self.live).clone()
    }

    pub fn note(&self) -> CheckNote {
        let c = match self.live() {
            Some(check) => check.counts(),
            None => *lock(&self.counts),
        };
        CheckNote {
            manifest: self.spec.manifest.clone(),
            folder: self.spec.folder.clone(),
            checksum: self.checksum.clone(),
            ok: c.ok,
            changed: c.changed,
            missing: c.missing,
            unreadable: c.unreadable,
            not_checked: c.not_checked,
            unlisted: c.unlisted,
            unlisted_more: c.unlisted_more,
        }
    }

    /// Keep what came out in the file at `path`, and no longer in memory.
    /// If that fails it stays there, until the agent ends.
    pub fn store(&self, path: &Path) -> io::Result<()> {
        let Some(check) = self.live() else {
            return Ok(());
        };
        let tmp = path.with_extension("jsonl.tmp");
        let written = (|| {
            let mut out = BufWriter::new(std::fs::File::create(&tmp)?);
            check.results(|row| {
                serde_json::to_writer(&mut out, &Line::from(row))?;
                out.write_all(b"\n")
            })?;
            out.into_inner()?.sync_all()?;
            std::fs::rename(&tmp, path)
        })();
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        *lock(&self.counts) = check.counts();
        *lock(&self.live) = None;
        Ok(())
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A file's line in the results.
#[derive(Debug, Serialize, Deserialize)]
struct Line {
    path: String,
    #[serde(default)]
    size: u64,
    result: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    note: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    hash: String,
}

impl From<&Row> for Line {
    fn from(r: &Row) -> Self {
        Self {
            path: r.path.clone(),
            size: r.size,
            result: state_name(r).to_owned(),
            note: r.note.clone(),
            hash: r.hash.clone(),
        }
    }
}

/// How the API calls it.
fn state_name(r: &Row) -> &'static str {
    match r.verdict {
        Some(Verdict::Ok) => "ok",
        Some(Verdict::Changed) => "different",
        Some(Verdict::Missing) => "missing",
        Some(Verdict::Unreadable) => "unreadable",
        Some(Verdict::NotChecked) => "unchecked",
        Some(Verdict::Unlisted) => "unlisted",
        None if r.reading.is_some() => "checking",
        None => "pending",
    }
}

/// The page `r` asks for of a check that is not stored yet.
pub fn live_page(check: &Check, r: &JobFilesRequest) -> JobFiles {
    let (rows, total) = check.page(r.offset as usize, limit(r), r.problems_only);
    JobFiles {
        files: rows
            .into_iter()
            .map(|row| JobFile {
                state: state_name(&row).to_owned(),
                bytes: row.reading,
                path: row.path,
                size: row.size,
                note: row.note,
                hash: row.hash,
                ..Default::default()
            })
            .collect(),
        total: u32::try_from(total).unwrap_or(u32::MAX),
    }
}

/// The page `r` asks for of a stored check with these counts.
pub fn stored_page(path: &Path, counts: &CheckNote, r: &JobFilesRequest) -> io::Result<JobFiles> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        // It was interrupted, or cancelled while it waited.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(JobFiles::default()),
        Err(e) => return Err(e),
    };
    // The problems are the first lines.
    let mut total = counts.problems();
    if !r.problems_only {
        total += counts.ok + counts.unlisted;
    }
    let offset = r.offset as usize;
    let left = usize::try_from(total)
        .unwrap_or(usize::MAX)
        .saturating_sub(offset);
    let mut files = Vec::new();
    let lines = io::BufReader::new(file).split(b'\n');
    for line in lines.skip(offset).take(limit(r).min(left)) {
        let line: Line = serde_json::from_slice(&line?)?;
        files.push(JobFile {
            path: line.path,
            size: line.size,
            state: line.result,
            note: line.note,
            hash: line.hash,
            ..Default::default()
        });
    }
    Ok(JobFiles {
        files,
        total: u32::try_from(total).unwrap_or(u32::MAX),
    })
}

fn limit(r: &JobFilesRequest) -> usize {
    if r.limit == 0 {
        500
    } else {
        r.limit.min(5000) as usize
    }
}
