//! The keeper of a target: the one thread that owns its journal and gives
//! files their final names there. Each target of a job has its own, so none
//! waits for another's disk, and each journal is the one a copy to that
//! target alone would leave.
//!
//! The streams and writers tell it what became of each file ([`Kept`]); it
//! records `Written` (with the sender's hash), checks size and hash, and
//! commits: `Verified`, `Committing`, rename, directory sync, mtime,
//! `Committed`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use super::commit::{as_copied, recover};
use super::net::{
    ConflictDetail, Event, FinishedFile, OnFinished, Progress, ReceiveConfig, ReceiveReport,
    SourceHashes, Stop, TargetOptions, lock,
};
use super::write::Shared;
use crate::conflict::{self, Compare, ConflictPolicy};
use crate::destfs::DestFs;
use crate::frames::MissingFrames;
use crate::hash::Digest;
use crate::issues::Issues;
use crate::journal::{FileRecord, Journal};
use crate::lifecycle::FileState;
use crate::manifest::{FileId, ManifestEntry};
use crate::{Error, Result};

/// Most finished files committed in one group.
const COMMIT_GROUP: usize = 256;
/// How long a finished file may wait for others to join its group.
const COMMIT_WAIT: Duration = Duration::from_millis(25);

/// One target's share of a file to fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Part {
    /// Which target.
    pub target: usize,
    /// The file's ID in its journal.
    pub local: FileId,
    /// Continue its `.partial` from here (0: start over).
    pub resume_at: u64,
}

/// The targets that want a file. Nearly always one: kept in place then, as
/// a job can have millions of files.
#[derive(Debug, Clone)]
pub(super) enum Parts {
    One(Part),
    Several(Vec<Part>),
}

impl Parts {
    /// `None` if there are none.
    pub fn new(mut parts: Vec<Part>) -> Option<Self> {
        match parts.len() {
            0 => None,
            1 => parts.pop().map(Self::One),
            _ => Some(Self::Several(parts)),
        }
    }

    pub fn as_slice(&self) -> &[Part] {
        match self {
            Self::One(p) => std::slice::from_ref(p),
            Self::Several(p) => p,
        }
    }
}

/// A file to fetch, for every target that lacks it.
#[derive(Debug, Clone)]
pub(super) struct Work {
    /// As the sender listed it, with its ID there.
    pub entry: ManifestEntry,
    pub parts: Parts,
    /// It was not as listed, and is being fetched as it is now.
    pub again: bool,
}

impl Work {
    /// Where the sender starts: at the earliest point of the targets.
    pub fn from(&self) -> u64 {
        let starts = self.parts.as_slice().iter().map(|p| p.resume_at);
        starts.min().unwrap_or(0)
    }
}

/// A file on its way to one target; the entry has the ID in its journal.
#[derive(Debug, Clone)]
pub(super) struct FileWork {
    pub entry: ManifestEntry,
    pub resume_at: u64,
}

/// A finished `.partial` waiting to be committed. It is synced unless the
/// sink flushes in groups ([`PartialSink::flush_group`]).
///
/// [`PartialSink::flush_group`]: super::sink::PartialSink::flush_group
pub(super) struct Written {
    pub file: FileWork,
    pub expected: Digest,
    pub got: Digest,
    pub len: u64,
    /// With read-back verification: the hash of the bytes read back from
    /// disk, or why reading failed.
    pub on_disk: Option<std::result::Result<Digest, String>>,
}

/// A file whose stream broke, until every target that was getting it said
/// where it can continue; then it goes back to the queue. That happens when
/// the last one lets go of this, so a target that left is not waited for.
pub(super) struct Returning {
    work: Option<Work>,
    parts: Mutex<Vec<Part>>,
    tx: mpsc::Sender<Event>,
}

impl Returning {
    pub fn new(work: Work, tx: mpsc::Sender<Event>) -> Arc<Self> {
        Arc::new(Self {
            work: Some(work),
            parts: Mutex::default(),
            tx,
        })
    }
}

impl Drop for Returning {
    fn drop(&mut self) {
        let mut parts = std::mem::take(&mut *lock(&self.parts));
        parts.sort_by_key(|p| p.target);
        let work = self
            .work
            .take()
            .zip(Parts::new(parts))
            .map(|(work, parts)| Work { parts, ..work });
        let _ = self.tx.send(Event::Returned(work));
    }
}

/// Everything a target's keeper hears about.
pub(super) enum Kept {
    /// More of the manifest arrived; answered with [`Event::Planned`].
    Batch(Arc<Vec<ManifestEntry>>),
    /// Folders of the source with nothing in them.
    EmptyDirs(Vec<String>),
    /// All of the file arrived and is written.
    Written(Written),
    /// The sender refused it, the source changed or it can't be written
    /// here; it is not committed. `flag`: the source changed during the
    /// copy (shown as flagged, not failed: the user decides what to do).
    Refused {
        file: FileWork,
        reason: String,
        flag: bool,
    },
    /// The source is not as listed; it is fetched as it is now, with this
    /// size and time.
    Relisted(ManifestEntry),
    /// It was not finished, and stays to be copied: in this run if there
    /// is somebody to tell.
    Back {
        file: FileWork,
        to: Option<Arc<Returning>>,
    },
    /// The first `offset` bytes of the file's `.partial` are durable.
    Checkpoint { file: FileId, offset: u64 },
    /// Nothing more is fetched.
    End(Arc<Ending>),
}

/// What is known of the source once a job ended, the same for all targets.
#[derive(Debug, Default)]
pub(super) struct Ending {
    /// The manifest broke off.
    pub broke_off: Option<Stop>,
    /// The last trouble with a stream.
    pub trouble: Stop,
    pub filtered: u64,
    pub sender_skipped: u64,
    pub issues: Issues,
    pub missing_frames: MissingFrames,
    pub empty_dirs_untold: bool,
}

/// A file of a batch that a target lacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Plan {
    /// Where in the batch it is.
    pub at: usize,
    pub local: FileId,
    pub resume_at: u64,
}

pub(super) struct Keeper<'a, J, F> {
    /// Which target.
    pub index: usize,
    pub target: &'a Shared<'a>,
    pub journal: &'a mut J,
    pub fs: &'a mut F,
    pub options: &'a TargetOptions,
    pub cfg: &'a ReceiveConfig,
    pub hashes: &'a SourceHashes<'a>,
    /// The sender can continue a file part way.
    pub can_resume: bool,
    pub tx: mpsc::Sender<Event>,
}

impl<J: Journal, F: DestFs> Keeper<'_, J, F> {
    /// Keep the target until nobody has anything more to tell.
    pub fn run(self, rx: mpsc::Receiver<Kept>) -> Result<ReceiveReport> {
        let target = self.target;
        let _guard = target.out_on_panic();
        let mut run = Run {
            keeper: self,
            report: ReceiveReport::default(),
            checkpoints: HashMap::new(),
            open: 0,
            ending: None,
        };
        if let Err(e) = run.keep(&rx) {
            target.leave(e);
        }
        drop(rx);
        run.finish()
    }
}

/// A keeper at work.
struct Run<'a, J, F> {
    keeper: Keeper<'a, J, F>,
    report: ReceiveReport,
    /// Latest durable point of files being fetched, for retries in this
    /// run.
    checkpoints: HashMap<FileId, u64>,
    /// Files this run is to copy and has not settled yet.
    open: u64,
    ending: Option<Arc<Ending>>,
}

impl<J: Journal, F: DestFs> Run<'_, J, F> {
    fn keep(&mut self, rx: &mpsc::Receiver<Kept>) -> Result<()> {
        // Settle anything a crash left in flight; the manifest is matched
        // against the journal batch by batch as it streams in.
        let in_doubt = recover(self.keeper.journal, self.keeper.fs)?;
        let mut planner = Planner::new(self.keeper.journal)?;
        planner.in_doubt = in_doubt;
        // Read while gathering a commit group, handled next.
        let mut held = None;
        while let Some(kept) = held.take().or_else(|| rx.recv().ok()) {
            match kept {
                Kept::Written(first) => {
                    // Files finished meanwhile are committed together: one
                    // journal transaction and one folder sync for the
                    // group instead of several of each per file. Wait a
                    // moment for more: each group costs two flushes and
                    // two journal syncs, whatever its size.
                    let mut group = vec![first];
                    let until = Instant::now() + COMMIT_WAIT;
                    while group.len() < COMMIT_GROUP {
                        let left = until.saturating_duration_since(Instant::now());
                        match rx.recv_timeout(left) {
                            Ok(Kept::Written(w)) => group.push(w),
                            Ok(other) => {
                                held = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    self.commit(group)?;
                }
                Kept::Batch(entries) => {
                    if !self.keeper.target.live() {
                        // Not looked at: not all of it is here.
                        self.open += entries.len() as u64;
                        continue;
                    }
                    let plans = self.plan(&mut planner, &entries)?;
                    self.open += plans.len() as u64;
                    let _ = self.keeper.tx.send(Event::Planned {
                        target: self.keeper.index,
                        plans,
                    });
                }
                Kept::EmptyDirs(paths) => self.make_dirs(paths),
                Kept::Refused { file, reason, flag } => self.refused(file, reason, flag)?,
                Kept::Relisted(entry) => {
                    self.checkpoints.remove(&entry.id);
                    self.keeper.journal.reset_entry(&entry)?;
                }
                Kept::Back { file, to } => self.given_back(&file, to.as_deref())?,
                Kept::Checkpoint { file, offset } => {
                    self.keeper.journal.set_checkpoint(file, offset)?;
                    self.checkpoints.insert(file, offset);
                }
                Kept::End(ending) => self.ending = Some(ending),
            }
        }
        Ok(())
    }

    /// How it ended for this target.
    fn finish(self) -> Result<ReceiveReport> {
        let Self {
            keeper,
            mut report,
            open,
            ending,
            ..
        } = self;
        if let Some(why) = keeper.target.take_why() {
            return Err(why);
        }
        let cancelled = keeper.target.progress.is_cancelled();
        let Some(end) = ending else {
            return Err(if cancelled {
                Error::Cancelled
            } else {
                Error::Network("the copy stopped early (resume to continue)".into())
            });
        };
        if (open > 0 || end.broke_off.is_some()) && cancelled {
            return Err(Error::Cancelled);
        }
        if let Some(stop) = &end.broke_off {
            return Err(stop.error(format!(
                "the file list from the sender broke off; files listed so far were \
                 copied, resume to continue: {}",
                stop.why
            )));
        }
        if open > 0 {
            return Err(end.trouble.error(format!(
                "all streams lost with {open} files left (resume to continue): {}",
                end.trouble.why
            )));
        }
        report.filtered = end.filtered;
        report.sender_skipped = end.sender_skipped;
        report.issues = end.issues.clone();
        report.missing_frames = end.missing_frames.clone();
        report.empty_dirs_untold = end.empty_dirs_untold;
        Ok(report)
    }

    /// What of `entries` this target lacks.
    fn plan(&mut self, planner: &mut Planner, entries: &[ManifestEntry]) -> Result<Vec<Plan>> {
        self.changed_since(planner, entries)?;
        let progress = &*self.keeper.target.progress;
        let (plans, mut skipped, clashes) = planner.batch(self.keeper.journal, entries)?;
        Progress::add(&progress.files_failed, clashes.len() as u64);
        self.report.failed.extend(clashes);
        let held_before = self.report.kept.len() + self.report.conflicts.len();
        let mut plans = self.existing_files(entries, plans, &mut skipped)?;
        let kept = (self.report.kept.len() + self.report.conflicts.len() - held_before) as u64;
        if !self.keeper.can_resume {
            plans.iter_mut().for_each(|p| p.resume_at = 0);
        }
        let total: u64 = entries.iter().map(|e| e.size).sum();
        let pending: u64 = plans.iter().map(|p| entries[p.at].size - p.resume_at).sum();
        Progress::add(&progress.files_total, entries.len() as u64);
        Progress::add(&progress.bytes_total, total);
        Progress::add(&progress.files_done, skipped + kept);
        Progress::add(&progress.bytes_done, total - pending);
        Progress::add(&progress.bytes_skipped, total - pending);
        self.report.skipped += skipped;
        Ok(plans)
    }

    /// Files of `entries` that an earlier run copied and somebody changed at
    /// the destination since are to be copied again: the conflict policy then
    /// decides, as for any other file there.
    fn changed_since(&mut self, planner: &mut Planner, entries: &[ManifestEntry]) -> Result<()> {
        let mut changed = Vec::new();
        for entry in entries {
            let Some(row) = planner.in_doubt(entry) else {
                continue;
            };
            // Each is read as a whole.
            if self.keeper.target.progress.is_cancelled() {
                return Err(Error::Cancelled);
            }
            if !as_copied(self.keeper.fs, row)? {
                row.state = FileState::Pending;
                changed.push((row.entry.id, FileState::Pending, None));
            }
        }
        self.keeper.journal.set_states(&changed)
    }

    /// Apply the conflict policy to files about to be fetched whose final
    /// path already exists. Identical files (and, with
    /// [`ConflictPolicy::Skip`], every existing one) are dropped from
    /// `plans`; identical ones are counted in `skipped`, kept ones in
    /// [`ReceiveReport::kept`] or, under [`ConflictPolicy::Ask`],
    /// [`ReceiveReport::conflicts`]. All of them stay `Pending` in the
    /// journal, which only ever commits files this job wrote and verified.
    fn existing_files(
        &mut self,
        entries: &[ManifestEntry],
        plans: Vec<Plan>,
        skipped: &mut u64,
    ) -> Result<Vec<Plan>> {
        let Keeper {
            options,
            cfg,
            fs,
            hashes,
            ..
        } = &mut self.keeper;
        let report = &mut self.report;
        if options.on_conflict == ConflictPolicy::Overwrite && options.decisions.is_empty() {
            return Ok(plans);
        }
        let mut keep = Vec::with_capacity(plans.len());
        for plan in plans {
            let entry = &entries[plan.at];
            let policy = options.policy_for(&entry.rel_path);
            if policy == ConflictPolicy::Overwrite {
                keep.push(plan);
                continue;
            }
            let Some(found) = fs.stat(entry.final_path())? else {
                keep.push(plan);
                continue;
            };
            let same = match cfg.compare {
                Compare::Metadata => conflict::same_version(found, (entry.size, entry.mtime)),
                Compare::Hash if found.0 != entry.size => false,
                Compare::Hash => {
                    report.compared_by_hash += 1;
                    let (_, here) = fs.hash_file(entry.final_path())?;
                    hashes.of(entry.id)? == Some(here)
                }
            };
            if same {
                *skipped += 1;
                report.identical += 1;
            } else if policy == ConflictPolicy::Skip {
                report.kept.push(entry.rel_path.clone());
            } else if policy == ConflictPolicy::Ask {
                report.conflict_details.push(ConflictDetail {
                    path: entry.rel_path.clone(),
                    source_size: entry.size,
                    source_mtime: entry.mtime,
                    dest_size: found.0,
                    dest_mtime: found.1,
                });
                report.conflicts.push(entry.rel_path.clone());
            } else {
                keep.push(plan);
            }
        }
        Ok(keep)
    }

    fn make_dirs(&mut self, paths: Vec<String>) {
        for path in paths {
            if !self.keeper.cfg.filter.keeps_empty_dir(&path) {
                continue;
            }
            match self.keeper.fs.create_dir(&path) {
                Ok(()) => self.report.empty_dirs.push(path),
                Err(e) => {
                    Progress::add(&self.keeper.target.progress.files_failed, 1);
                    self.report
                        .failed
                        .push((path, format!("cannot create the folder: {e}")));
                }
            }
        }
    }

    fn refused(&mut self, file: FileWork, reason: String, flag: bool) -> Result<()> {
        let id = file.entry.id;
        let journal = &mut *self.keeper.journal;
        self.open -= 1;
        self.checkpoints.remove(&id);
        self.keeper.fs.remove(&file.entry.partial_path())?;
        journal.set_state(id, FileState::Sending, None)?;
        journal.set_state(id, FileState::Failed, None)?;
        let progress = &self.keeper.target.progress;
        Progress::add(&progress.files_failed, 1);
        progress.ended(id);
        let list = if flag {
            &mut self.report.flagged
        } else {
            &mut self.report.failed
        };
        list.push((file.entry.rel_path, reason));
        Ok(())
    }

    /// Keep what is durable of `file`: the next attempt continues there.
    fn given_back(&mut self, file: &FileWork, to: Option<&Returning>) -> Result<()> {
        let id = file.entry.id;
        self.keeper.target.progress.gave_back(id);
        let at = self.checkpoints.remove(&id).unwrap_or(0);
        let resume_at = file.resume_at.max(at);
        if resume_at == 0 {
            self.keeper.fs.remove(&file.entry.partial_path())?;
        }
        if let Some(to) = to {
            lock(&to.parts).push(Part {
                target: self.keeper.index,
                local: id,
                resume_at,
            });
        }
        Ok(())
    }

    /// Commit a group of finished files: those that verified are renamed
    /// to their final names, the rest are dropped and listed as failed.
    ///
    /// The order is the one [`transfer_file`](super::transfer_file) keeps
    /// per file, done for the group at once: every state up to `Committing`
    /// is recorded in one transaction (after the `.partial` files are
    /// synced: by each writer, or by one flush of the sink for the group),
    /// then the renames, one sync per folder, the metadata, and `Committed`
    /// for all in one more transaction. A crash in between leaves files
    /// `Committing`, which recovery finishes.
    fn commit(&mut self, group: Vec<Written>) -> Result<()> {
        let Keeper {
            target,
            journal,
            fs,
            options,
            ..
        } = &mut self.keeper;
        let (report, progress) = (&mut self.report, &*target.progress);
        let settled = group.len() as u64;
        let mut changes = Vec::with_capacity(group.len() * 4);
        let mut good = Vec::new();
        for w in group {
            let Written {
                file,
                expected,
                got,
                len,
                on_disk,
            } = w;
            let id = file.entry.id;
            self.checkpoints.remove(&id);
            report.bytes += len - file.resume_at.min(len);
            let read_back = match &on_disk {
                None => Ok(()),
                Some(Ok(d)) if *d == expected => Ok(()),
                Some(Ok(_)) => Err("read back from disk, the file differs".to_string()),
                Some(Err(e)) => Err(format!("cannot read the file back: {e}")),
            };
            if len == file.entry.size && got == expected && read_back.is_ok() {
                if on_disk.is_some() {
                    report.read_back += 1;
                }
                if file.resume_at > 0 {
                    report.resumed += 1;
                }
                if options.policy_for(&file.entry.rel_path) == ConflictPolicy::Rename {
                    // Before the journal says Written: recovery may commit a
                    // Written file over whatever is there.
                    if let Some(aside) = move_aside(*fs, file.entry.final_path())? {
                        report.renamed.push((file.entry.rel_path.clone(), aside));
                    }
                }
                changes.push((id, FileState::Sending, None));
                changes.push((id, FileState::Written, Some(expected)));
                changes.push((id, FileState::Verified, Some(expected)));
                changes.push((id, FileState::Committing, None));
                good.push(file);
            } else {
                fs.remove(&file.entry.partial_path())?;
                changes.push((id, FileState::Sending, None));
                changes.push((id, FileState::Written, Some(expected)));
                changes.push((id, FileState::Failed, None));
                let why = if let Err(why) = read_back {
                    why
                } else if len == file.entry.size {
                    "hash mismatch".to_string()
                } else {
                    format!("got {len} bytes, expected {}", file.entry.size)
                };
                Progress::add(&progress.files_failed, 1);
                progress.ended(id);
                report.failed.push((file.entry.rel_path, why));
            }
        }
        // A sink that leaves flushing to the group: the `.partial` files must
        // be durable before the journal says Written.
        if let Some(f) = good.last() {
            target.sink.flush_group(&f.entry.partial_path())?;
        }
        journal.set_states(&changes)?;
        let pairs: Vec<(String, String)> = good
            .iter()
            .map(|f| (f.entry.partial_path(), f.entry.final_path().to_owned()))
            .collect();
        fs.rename_all(&pairs)?;
        let dirs: std::collections::BTreeSet<&str> =
            good.iter().map(|f| f.entry.parent_dir()).collect();
        for dir in dirs {
            fs.sync_dir(dir)?;
        }
        // Sizes and names durable before the journal says Committed: flushing
        // one file of the group flushes the file system's log up to it, and
        // with it every change made before (NTFS and ext4 keep one ordered
        // log; elsewhere the folder syncs above already did). One flush per
        // group, not per file; before the metadata, which may make the file
        // read-only.
        if let Some(last) = good.last() {
            fs.sync_file(last.entry.final_path())?;
        }
        let metas: Vec<_> = good
            .iter()
            .map(|f| (f.entry.final_path().to_owned(), f.entry.mtime, f.entry.meta))
            .collect();
        fs.set_meta_all(&metas)?;
        let done: Vec<_> = good
            .iter()
            .map(|f| (f.entry.id, FileState::Committed, None))
            .collect();
        journal.set_states(&done)?;
        for f in &good {
            let took = progress.ended(f.entry.id);
            if let Some(OnFinished(tell)) = &options.on_finished {
                tell(&FinishedFile {
                    path: f.entry.final_path(),
                    size: f.entry.size,
                    bytes: f.entry.size.saturating_sub(f.resume_at),
                    took,
                });
            }
        }
        report.verified += good.len() as u64;
        progress
            .files_done
            .fetch_add(good.len() as u64, Ordering::Relaxed);
        self.open -= settled;
        Ok(())
    }
}

/// Move an existing file at `path` to the first free
/// [`aside_name`](conflict::aside_name); returns that name.
fn move_aside<F: DestFs>(fs: &mut F, path: &str) -> Result<Option<String>> {
    if !fs.exists(path)? {
        return Ok(None);
    }
    for n in 1.. {
        let aside = conflict::aside_name(path, n);
        if !fs.exists(&aside)? {
            fs.rename(path, &aside)?;
            fs.sync_dir(path.rsplit_once('/').map_or("", |(d, _)| d))?;
            return Ok(Some(aside));
        }
    }
    unreachable!("u32 names run out")
}

/// Matches the sender's manifest to journal rows by path.
pub(super) struct Planner {
    rows: Vec<FileRecord>,
    by_path: HashMap<String, usize>,
    next_id: FileId,
    /// What [`recover`] says may have changed at the destination.
    in_doubt: HashSet<FileId>,
    /// Every path of this run's manifest, by how the destination compares
    /// names (case-insensitively on Windows and macOS), with the path as
    /// listed: a second file under the same name would share the first
    /// one's `.partial`.
    seen: HashMap<String, String>,
}

/// How the destination tells names apart.
fn name_key(path: &str) -> String {
    if cfg!(any(windows, target_os = "macos")) {
        path.to_lowercase()
    } else {
        path.to_owned()
    }
}

impl Planner {
    /// Load the journal once; [`batch`](Self::batch) then matches the
    /// manifest piece by piece as it streams in.
    pub fn new<J: Journal>(journal: &mut J) -> Result<Self> {
        let rows = journal.records()?;
        let next_id = rows.iter().map(|r| r.entry.id + 1).max().unwrap_or(0);
        let by_path = rows
            .iter()
            .enumerate()
            .map(|(i, r)| (r.entry.rel_path.clone(), i))
            .collect();
        Ok(Self {
            rows,
            by_path,
            next_id,
            in_doubt: HashSet::new(),
            seen: HashMap::new(),
        })
    }

    /// The row of `entry`, if that file was copied as it is now at the source,
    /// but may have changed at the destination.
    fn in_doubt(&mut self, entry: &ManifestEntry) -> Option<&mut FileRecord> {
        let row = &mut self.rows[*self.by_path.get(&entry.rel_path)?];
        let same = row.entry.size == entry.size && row.entry.mtime == entry.mtime;
        (same && self.in_doubt.contains(&row.entry.id)).then_some(row)
    }

    /// Plan a manifest batch. Returns the files to fetch (in manifest
    /// order), how many are already done, and the files left out because
    /// their name differs from an earlier one only in case, which this
    /// destination cannot keep apart (with why). A path listed twice is a
    /// protocol error.
    #[allow(clippy::type_complexity)]
    pub fn batch<J: Journal>(
        &mut self,
        journal: &mut J,
        manifest: &[ManifestEntry],
    ) -> Result<(Vec<Plan>, u64, Vec<(String, String)>)> {
        use std::collections::hash_map::Entry;
        let mut clashes = Vec::new();
        let mut keep = Vec::with_capacity(manifest.len());
        for (at, m) in manifest.iter().enumerate() {
            match self.seen.entry(name_key(&m.rel_path)) {
                Entry::Vacant(v) => {
                    v.insert(m.rel_path.clone());
                    keep.push((at, m));
                }
                Entry::Occupied(o) if *o.get() == m.rel_path => {
                    return Err(Error::Network(format!(
                        "the sender listed {:?} twice",
                        m.rel_path
                    )));
                }
                Entry::Occupied(o) => clashes.push((
                    m.rel_path.clone(),
                    format!(
                        "its name differs from {:?} only in case, which this destination \
                         cannot keep apart",
                        o.get()
                    ),
                )),
            }
        }
        let (plans, skipped) = self.match_rows(journal, &keep)?;
        Ok((plans, skipped, clashes))
    }

    fn match_rows<J: Journal>(
        &mut self,
        journal: &mut J,
        manifest: &[(usize, &ManifestEntry)],
    ) -> Result<(Vec<Plan>, u64)> {
        let mut plans = Vec::new();
        let mut fresh = Vec::new();
        let mut skipped = 0;
        for &(at, m) in manifest {
            let (local, state, resume_at) = match self.by_path.get(m.rel_path.as_str()) {
                Some(&i) => {
                    let row = &self.rows[i];
                    let local = row.entry.id;
                    let same = row.entry.size == m.size && row.entry.mtime == m.mtime;
                    if same && row.state != FileState::Failed {
                        (local, row.state, row.resume_at.min(m.size))
                    } else {
                        // Changed at the source, or failed before: fetch again.
                        journal.reset_entry(&ManifestEntry {
                            id: local,
                            ..m.clone()
                        })?;
                        (local, FileState::Pending, 0)
                    }
                }
                None => {
                    let local = self.next_id;
                    self.next_id += 1;
                    fresh.push(ManifestEntry {
                        id: local,
                        ..m.clone()
                    });
                    (local, FileState::Pending, 0)
                }
            };
            match state {
                FileState::Committed => skipped += 1,
                FileState::Pending => plans.push(Plan {
                    at,
                    local,
                    resume_at,
                }),
                // recover() leaves only Pending, Committed or Failed.
                other => {
                    return Err(Error::Journal(format!(
                        "file {local} is {other:?} after recovery"
                    )));
                }
            }
        }
        // New rows become durable together before any of them is fetched.
        journal.add_entries(&fresh)?;
        Ok((plans, skipped))
    }
}
