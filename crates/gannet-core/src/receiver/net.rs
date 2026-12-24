//! Receiver engine: pulls a job from a sender over N parallel TCP streams and
//! commits every file through the journaled lifecycle.
//!
//! One coordinator thread owns the journal and the destination's commit
//! operations; worker threads own one stream each and only write `.partial`
//! files. A worker fetches a whole file, writes and fsyncs its `.partial`,
//! and hands the result to the coordinator, which records `Written` (with
//! the sender's hash), checks size and hash, and commits: `Verified`,
//! `Committing`, rename, directory sync, mtime, `Committed`. So the crash
//! guarantees proven for [`recover`] hold unchanged: a `.partial` of a
//! `Pending` row is just discarded on resume, and nothing gets its final name
//! before it is verified and synced.
//!
//! Resume: the journal has its own stable file IDs. The sender's manifest is
//! matched to journal rows by path, so files added or removed at the source
//! (which renumber the sender's IDs) do not confuse resume. A row whose
//! size or mtime changed at the source, and every `Failed` row, is reset and
//! fetched again; unchanged `Committed` rows are skipped.

use std::collections::{HashMap, VecDeque};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::conflict::{self, Compare, ConflictPolicy};
use crate::destfs::DestFs;
use crate::filter::Filter;
use crate::frames::{GapFinder, MissingFrames};
use crate::hash::{Digest, Hasher};
use crate::issues::Issues;
use crate::journal::Journal;
use crate::lifecycle::FileState;
use crate::manifest::{FileId, FileMeta, ManifestEntry};
use crate::proto::{self, Frame, FrameReader, Msg, ProtoError, WireIssue, write_msg};
use crate::receiver::commit::recover;
use crate::receiver::sink::{PartialSink, PartialWriter};
use crate::receiver::tune::{Action, Tuner};
use crate::{Error, Result};

/// Live counters of a running job, readable from any thread, plus a cancel
/// flag. Share one with [`ReceiveConfig::progress`].
#[derive(Debug, Default)]
pub struct Progress {
    /// Streams currently fetching.
    pub streams: AtomicU64,
    /// Files in the manifest.
    pub files_total: AtomicU64,
    /// Bytes in the manifest.
    pub bytes_total: AtomicU64,
    /// Files committed or skipped so far.
    pub files_done: AtomicU64,
    /// Bytes committed, skipped or received so far.
    pub bytes_done: AtomicU64,
    /// Part of `bytes_done` that was already complete when the job started
    /// (resume). Subtract it to get the transfer rate.
    pub bytes_skipped: AtomicU64,
    /// Files that failed so far.
    pub files_failed: AtomicU64,
    /// With [`ReceiveConfig::read_back`]: bytes of the files that arrived in
    /// this run, all to be read back, and how many of those were.
    pub bytes_to_read_back: AtomicU64,
    /// See [`bytes_to_read_back`](Self::bytes_to_read_back).
    pub bytes_read_back: AtomicU64,
    /// The job's ID at the sender, if that wants to hear how it ended (see
    /// [`Msg::CopyEnded`]); 0 if not.
    pub sender_job: AtomicU64,
    cancel: AtomicBool,
    /// The file each stream is receiving now, by stream.
    current: Mutex<Vec<(u64, String)>>,
    next_stream: AtomicU64,
    activity: Mutex<Activity>,
    /// Apart from `activity`, whose lists can be long to copy: this one
    /// changes with every block.
    amounts: Mutex<HashMap<FileId, Amount>>,
    /// When each file not yet in place was first received in this run.
    starts: Mutex<HashMap<FileId, Instant>>,
}

/// A file that is in place now.
#[derive(Debug, Clone, Copy)]
pub struct FinishedFile<'a> {
    /// Its path inside the job.
    pub path: &'a str,
    pub size: u64,
    /// How much of it this run copied (the rest was there from an earlier
    /// one).
    pub bytes: u64,
    /// From its first byte in this run until it was in place.
    pub took: Duration,
}

/// Called for each file once it is in place, in that order.
#[derive(Clone)]
pub struct OnFinished(pub Arc<dyn Fn(&FinishedFile<'_>) + Send + Sync>);

impl std::fmt::Debug for OnFinished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnFinished")
    }
}

/// How far one file is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Amount {
    /// Bytes of it that arrived, with those an earlier run left.
    pub received: u64,
    /// Bytes of it read back from disk, once that began.
    pub read_back: Option<u64>,
}

/// What a running job did with its files so far, by journal ID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Activity {
    /// Being received (one per busy stream), the one started first first.
    pub receiving: Vec<FileId>,
    /// All of it arrived; about to be put in place, in that order.
    pub arrived: Vec<FileId>,
    /// Put in place or failed in this run, in the order they ended.
    pub ended: Vec<FileId>,
    /// How far the files in `receiving` and `arrived` are.
    pub amounts: HashMap<FileId, Amount>,
}

impl Progress {
    /// Ask the job to stop. Files in flight are abandoned (they stay
    /// `Pending` and are fetched by the next run); committed files stay.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Whether [`cancel`](Self::cancel) was called.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn add(counter: &AtomicU64, n: u64) {
        counter.fetch_add(n, Ordering::Relaxed);
    }

    /// The files being received right now (one per busy stream), by path
    /// relative to the job root, in path order.
    pub fn current_files(&self) -> Vec<String> {
        let mut files: Vec<String> = self
            .current
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(_, p)| p.clone())
            .collect();
        files.sort();
        files
    }

    /// The files this run is copying and the ones it is through with.
    pub fn activity(&self) -> Activity {
        let mut a = lock(&self.activity).clone();
        a.amounts.clone_from(&lock(&self.amounts));
        a
    }

    /// `file` is being received; `at` bytes of it were there before.
    fn began(&self, file: FileId, at: u64) {
        lock(&self.activity).receiving.push(file);
        // One that went back to the queue takes from its first try on.
        lock(&self.starts).entry(file).or_insert_with(Instant::now);
        self.received(file, at);
    }

    /// `bytes` of `file` arrived so far.
    fn received(&self, file: FileId, bytes: u64) {
        lock(&self.amounts).entry(file).or_default().received = bytes;
    }

    /// `bytes` of `file` were read back so far.
    fn read_back(&self, file: FileId, bytes: u64) {
        let before = {
            let mut amounts = lock(&self.amounts);
            let amount = amounts.entry(file).or_default();
            amount.read_back.replace(bytes).unwrap_or(0)
        };
        Self::add(&self.bytes_read_back, bytes.saturating_sub(before));
    }

    fn arrived(&self, file: FileId) {
        let mut a = lock(&self.activity);
        a.receiving.retain(|f| *f != file);
        a.arrived.push(file);
    }

    /// `file` is in place, or failed; returns how long that took.
    fn ended(&self, file: FileId) -> Duration {
        let mut a = lock(&self.activity);
        a.arrived.retain(|f| *f != file);
        a.ended.push(file);
        lock(&self.amounts).remove(&file);
        lock(&self.starts)
            .remove(&file)
            .map_or(Duration::ZERO, |at| at.elapsed())
    }

    /// `file` goes back to the queue.
    fn gave_back(&self, file: FileId) {
        let mut a = lock(&self.activity);
        a.receiving.retain(|f| *f != file);
        a.arrived.retain(|f| *f != file);
        lock(&self.amounts).remove(&file);
    }

    fn set_current(&self, stream: u64, path: Option<&str>) {
        let mut current = self.current.lock().unwrap_or_else(|p| p.into_inner());
        current.retain(|(s, _)| *s != stream);
        if let Some(p) = path {
            current.push((stream, p.to_owned()));
        }
    }
}

/// Receiver settings.
#[derive(Debug, Clone)]
pub struct ReceiveConfig {
    /// The sender is this program's own and offers all of the source, though
    /// as a drop: this side can tell by itself what is missing there.
    pub whole_drop: bool,
    /// Live progress and cancellation; a private one is used if `None`.
    pub progress: Option<Arc<Progress>>,
    /// Parallel TCP streams. 0 = pick automatically while the job runs
    /// (see [`Tuner`](super::tune::Tuner)), up to `max_streams`.
    pub streams: usize,
    /// Upper bound for automatic stream selection.
    pub max_streams: usize,
    /// Streams automatic selection starts with (it adds or drops streams
    /// from there as the rate tells). More suits a destination on a
    /// network share, where each file writes one block at a time.
    pub start_streams: usize,
    /// Measurement window for automatic stream selection.
    pub tune_window: Duration,
    /// Credit window per stream in bytes.
    pub window: u64,
    /// Name sent in [`Msg::Hello`].
    pub agent: String,
    /// Connect timeout.
    pub connect_timeout: Duration,
    /// A stream on which nothing arrives for this long is treated as broken
    /// (its files go back to the queue). Without it a sender that stops
    /// answering would hang the job forever.
    pub idle_timeout: Duration,
    /// Which files of the manifest to copy (all by default).
    pub filter: Filter,
    /// What to do with a file that already exists at the destination.
    pub on_conflict: ConflictPolicy,
    /// How an existing destination file is found identical.
    pub compare: Compare,
    /// Per-file decisions (path inside the job → policy) that override
    /// `on_conflict`, as recorded by `gannet resolve`.
    pub decisions: HashMap<String, ConflictPolicy>,
    /// Which metadata to copy besides the modification time.
    pub metadata: MetaOptions,
    /// Interrupted files at least this large continue where they stopped
    /// instead of starting over (needs a protocol 5 sender).
    pub resume_min: u64,
    /// For those files, make the `.partial` durable and record the point
    /// to continue from every this many bytes.
    pub checkpoint_every: u64,
    /// Before committing a file, read it back from disk and check its hash
    /// again, to catch a disk or controller that corrupts data on the way
    /// down. Costs one extra read of every file on the destination.
    pub read_back: bool,
    /// This agent's key, proved to protocol 7 senders so they can show it
    /// exports for trusted devices. Without one the receiver is anonymous.
    pub key: Option<Arc<crate::auth::LocalKey>>,
    /// Which sender to accept: a device picked by its fingerprint is
    /// checked on every stream.
    pub expect: crate::auth::Expect,
    /// Told of each file once it is in place.
    pub on_finished: Option<OnFinished>,
}

/// Metadata copied besides the modification time, which is always copied.
/// Access times are never copied.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetaOptions {
    /// Copy creation times (applied on Windows destinations only).
    pub created: bool,
    /// Copy attributes: Windows attributes between Windows machines,
    /// permission bits between Unix machines, read-only across.
    pub attributes: bool,
}

impl MetaOptions {
    /// Whether anything needs protocol 4.
    pub fn any(self) -> bool {
        self.created || self.attributes
    }

    /// Drop what was not asked for, so the journal keeps only what commit
    /// applies.
    fn strip(self, meta: &mut FileMeta) {
        if !self.created {
            meta.created = None;
        }
        if !self.attributes {
            meta.attrs = None;
            meta.mode = None;
        }
    }
}

impl ReceiveConfig {
    /// The conflict policy for `rel_path`.
    pub fn policy_for(&self, rel_path: &str) -> ConflictPolicy {
        self.decisions
            .get(rel_path)
            .copied()
            .unwrap_or(self.on_conflict)
    }
}

impl Default for ReceiveConfig {
    fn default() -> Self {
        Self {
            whole_drop: false,
            progress: None,
            streams: 0,
            max_streams: 16,
            start_streams: 2,
            tune_window: Duration::from_secs(5),
            window: 64 << 20,
            agent: format!("gannet {}", crate::VERSION),
            connect_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(60),
            filter: Filter::default(),
            on_conflict: ConflictPolicy::default(),
            decisions: HashMap::new(),
            compare: Compare::default(),
            metadata: MetaOptions::default(),
            resume_min: 1 << 30,
            checkpoint_every: 256 << 20,
            read_back: false,
            key: None,
            expect: crate::auth::Expect::Anyone,
            on_finished: None,
        }
    }
}

/// Both sides of a conflict: the file the sender has and the one already
/// at the destination.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConflictDetail {
    /// Path inside the job.
    pub path: String,
    /// The sender's file: size and modification time.
    pub source_size: u64,
    pub source_mtime: crate::manifest::UnixNanos,
    /// The file already there.
    pub dest_size: u64,
    pub dest_mtime: crate::manifest::UnixNanos,
}

/// Outcome of a receive run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReceiveReport {
    /// Files verified and committed in this run.
    pub verified: u64,
    /// Files already committed and unchanged.
    pub skipped: u64,
    /// Files not committed, with the reason.
    pub failed: Vec<(String, String)>,
    /// Files not committed because they changed at the source during the
    /// copy, with what changed. Left for the user to decide.
    pub flagged: Vec<(String, String)>,
    /// Payload bytes received.
    pub bytes: u64,
    /// Entries the sender's scan left out (bad names, links, unreadable).
    pub sender_skipped: u64,
    /// Those entries by name, and what the scan warns about; empty from a
    /// sender that is too old to name them.
    pub issues: Issues,
    /// Frames that sequences lack at the source, whatever this copy leaves
    /// out. Empty for a drop of a sender too old to tell.
    pub missing_frames: MissingFrames,
    /// Folders with nothing in them at the source that are at the
    /// destination now, made by this run or there before.
    pub empty_dirs: Vec<String>,
    /// The sender is too old to say which of its folders are empty.
    pub empty_dirs_untold: bool,
    /// Files the job's [`Filter`] left out.
    pub filtered: u64,
    /// Part of `skipped`: files not copied because the destination already
    /// had them with the same size and modification time.
    pub identical: u64,
    /// Existing destination files left as they were by
    /// [`ConflictPolicy::Skip`] (the source file was not copied).
    pub kept: Vec<String>,
    /// Existing destination files moved aside by [`ConflictPolicy::Rename`]:
    /// (path, new name).
    pub renamed: Vec<(String, String)>,
    /// Existing destination files that differ from the source and wait for
    /// a decision ([`ConflictPolicy::Ask`]); not copied.
    pub conflicts: Vec<String>,
    /// For each of `conflicts`, in the same order: what each side holds,
    /// so a person can decide.
    pub conflict_details: Vec<ConflictDetail>,
    /// Existing destination files compared by content hash
    /// ([`Compare::Hash`]).
    pub compared_by_hash: u64,
    /// Files that continued from a checkpoint of an interrupted attempt
    /// instead of starting over.
    pub resumed: u64,
    /// Files read back from disk and checked before commit
    /// ([`ReceiveConfig::read_back`]).
    pub read_back: u64,
}

/// What to pull: a sender address and an exported root.
#[derive(Debug, Clone)]
pub struct Remote {
    /// Sender agent address.
    pub addr: SocketAddr,
    /// Exported root name.
    pub root: String,
    /// Optional sub-path inside the root.
    pub sub_path: Option<String>,
}

/// A file to fetch: journal ID, sender ID and entry (journal numbering).
#[derive(Debug, Clone)]
struct Work {
    local: FileId,
    remote: FileId,
    entry: ManifestEntry,
    /// Continue the `.partial` from here (0: start over).
    resume_at: u64,
    /// It was not as listed, and is being fetched as it is now.
    again: bool,
}

/// Worker → coordinator.
enum Event {
    /// The `.partial` is complete, and synced unless the sink flushes in
    /// groups ([`PartialSink::flush_group`]).
    Written {
        work: Work,
        expected: Digest,
        got: Digest,
        len: u64,
        /// With read-back verification: the hash of the bytes read back
        /// from disk, or why reading failed.
        on_disk: Option<std::result::Result<Digest, String>>,
    },
    /// The sender refused or the source changed; the file is not committed.
    /// `flag`: the source changed during the copy (shown as flagged, not
    /// failed: the user decides what to do).
    Refused {
        work: Work,
        reason: String,
        flag: bool,
    },
    /// The source is not as listed; the stream fetches it as it is now,
    /// with this size and time.
    Relisted(ManifestEntry),
    /// The stream broke while fetching; another worker should retry.
    Retry { work: Work },
    /// The first `offset` bytes of the file's `.partial` are durable.
    Checkpoint { local: FileId, offset: u64 },
    /// A worker finished (queue empty or stream lost).
    WorkerDone { error: Option<Stop> },
    /// More of the manifest arrived.
    Batch(Vec<ManifestEntry>),
    /// Folders of the source with nothing in them.
    EmptyDirs(Vec<String>),
    /// What the sender leaves out, by name.
    Issues {
        named: Vec<WireIssue>,
        left_out: u64,
        warnings: u64,
    },
    /// The frames that the sequences of a drop lack.
    MissingFrames(MissingFrames),
    /// The manifest is complete; its stream can now fetch files too.
    ManifestEnd { conn: Box<Conn>, skipped: u64 },
    /// The manifest stream failed; files already listed are still fetched.
    ManifestFailed(Stop),
}

/// Why a stream stopped early.
#[derive(Debug, Clone, Default)]
struct Stop {
    why: String,
    /// The connection could not be made, broke or went silent (rather than
    /// a refusal or a local failure).
    lost: bool,
}

impl From<String> for Stop {
    fn from(why: String) -> Self {
        Self { why, lost: false }
    }
}

impl From<&str> for Stop {
    fn from(why: &str) -> Self {
        why.to_owned().into()
    }
}

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        Self {
            why: e.to_string(),
            lost: matches!(e, Error::ConnectionLost(_)),
        }
    }
}

impl Stop {
    /// The error of a job that ended because of this.
    fn into_error(self, why: String) -> Error {
        if self.lost {
            Error::ConnectionLost(why)
        } else {
            Error::Network(why)
        }
    }
}

/// Streams an automatic job starts with when its files are small: they wait
/// for answers and for the disk, not for the link (5000 files of 24 KB over
/// Wi-Fi: 26 s with 1 stream, 9 s with 8). The tuner drops them again where
/// they do not help.
const SMALL_FILE_STREAMS: usize = 8;
/// Files are small below this average size.
const SMALL_FILE: u64 = 1 << 20;

/// Most finished files committed in one group.
const COMMIT_GROUP: usize = 256;
/// How long a finished file may wait for others to join its group.
const COMMIT_WAIT: Duration = Duration::from_millis(25);

/// A finished `.partial` waiting to be committed.
struct Written {
    work: Work,
    expected: Digest,
    got: Digest,
    len: u64,
    on_disk: Option<std::result::Result<Digest, String>>,
}

/// Commit a group of finished files: those that verified are renamed to
/// their final names, the rest are dropped and listed as failed.
///
/// The order is the one [`commit`] keeps per file, done for the group at
/// once: every state up to `Committing` is recorded in one transaction
/// (after the `.partial` files are synced: by each writer, or by one
/// flush of the sink for the group), then the renames, one sync
/// per folder, the metadata, and `Committed` for all in one more
/// transaction. A crash in between leaves files `Committing`, which
/// recovery finishes.
#[allow(clippy::too_many_arguments)]
fn commit_written<J: Journal, F: DestFs, P: PartialSink>(
    batch: Vec<Written>,
    sink: &P,
    journal: &mut J,
    fs: &mut F,
    cfg: &ReceiveConfig,
    progress: &Progress,
    report: &mut ReceiveReport,
    checkpoints: &mut HashMap<FileId, u64>,
) -> Result<()> {
    let mut changes = Vec::with_capacity(batch.len() * 4);
    let mut good = Vec::new();
    for w in batch {
        let Written {
            work,
            expected,
            got,
            len,
            on_disk,
        } = w;
        checkpoints.remove(&work.local);
        report.bytes += len - work.resume_at.min(len);
        let read_back = match &on_disk {
            None => Ok(()),
            Some(Ok(d)) if *d == expected => Ok(()),
            Some(Ok(_)) => Err("read back from disk, the file differs".to_string()),
            Some(Err(e)) => Err(format!("cannot read the file back: {e}")),
        };
        if len == work.entry.size && got == expected && read_back.is_ok() {
            if on_disk.is_some() {
                report.read_back += 1;
            }
            if work.resume_at > 0 {
                report.resumed += 1;
            }
            if cfg.policy_for(&work.entry.rel_path) == ConflictPolicy::Rename {
                // Before the journal says Written: recovery may commit a
                // Written file over whatever is there.
                if let Some(aside) = move_aside(fs, work.entry.final_path())? {
                    report.renamed.push((work.entry.rel_path.clone(), aside));
                }
            }
            changes.push((work.local, FileState::Sending, None));
            changes.push((work.local, FileState::Written, Some(expected)));
            changes.push((work.local, FileState::Verified, Some(expected)));
            changes.push((work.local, FileState::Committing, None));
            good.push(work);
        } else {
            fs.remove(&work.entry.partial_path())?;
            changes.push((work.local, FileState::Sending, None));
            changes.push((work.local, FileState::Written, Some(expected)));
            changes.push((work.local, FileState::Failed, None));
            let why = if let Err(why) = read_back {
                why
            } else if len == work.entry.size {
                "hash mismatch".to_string()
            } else {
                format!("got {len} bytes, expected {}", work.entry.size)
            };
            Progress::add(&progress.files_failed, 1);
            progress.ended(work.local);
            report.failed.push((work.entry.rel_path, why));
        }
    }
    // A sink that leaves flushing to the group: the `.partial` files must
    // be durable before the journal says Written.
    if let Some(w) = good.last() {
        sink.flush_group(&w.entry.partial_path())?;
    }
    journal.set_states(&changes)?;
    let pairs: Vec<(String, String)> = good
        .iter()
        .map(|w| (w.entry.partial_path(), w.entry.final_path().to_owned()))
        .collect();
    fs.rename_all(&pairs)?;
    let dirs: std::collections::BTreeSet<&str> =
        good.iter().map(|w| w.entry.parent_dir()).collect();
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
        .map(|w| (w.entry.final_path().to_owned(), w.entry.mtime, w.entry.meta))
        .collect();
    fs.set_meta_all(&metas)?;
    let done: Vec<_> = good
        .iter()
        .map(|w| (w.local, FileState::Committed, None))
        .collect();
    journal.set_states(&done)?;
    for w in &good {
        let took = progress.ended(w.local);
        if let Some(OnFinished(tell)) = &cfg.on_finished {
            tell(&FinishedFile {
                path: w.entry.final_path(),
                size: w.entry.size,
                bytes: w.entry.size.saturating_sub(w.resume_at),
                took,
            });
        }
    }
    report.verified += good.len() as u64;
    Progress::add(&progress.files_done, good.len() as u64);
    Ok(())
}

/// Pull a job from `remote` into the destination, resuming from `journal`.
///
/// Returns an error only if the job could not run at all (cannot connect,
/// journal failure) or every stream was lost with files left; files left
/// `Pending` are fetched by the next run.
pub fn receive<J: Journal, F: DestFs, P: PartialSink>(
    remote: &Remote,
    journal: &mut J,
    fs: &mut F,
    sink: &P,
    cfg: &ReceiveConfig,
) -> Result<ReceiveReport> {
    let mut first = Conn::connect(remote.addr, cfg)?;
    first.send(&Msg::OpenJob {
        root: remote.root.clone(),
        sub_path: remote.sub_path.clone(),
    })?;
    let job = match first.recv_msg()? {
        Msg::JobOpened { job, .. } => job,
        Msg::Error { msg, .. } => return Err(Error::Network(format!("sender refused job: {msg}"))),
        other => return Err(Error::Network(format!("expected JobOpened, got {other:?}"))),
    };
    if let Some(p) = cfg.progress.as_ref()
        && first.version >= proto::ENDED_VERSION
    {
        p.sender_job.store(job, Ordering::Relaxed);
    }
    // Older senders cannot continue a file part way.
    let can_resume = first.version >= 5;
    // The sender of a drop says what is missing: this side can't tell that
    // from what the drop leaves out.
    let mut gaps = (cfg.whole_drop || proto::drop_token(&remote.root).is_none())
        .then(|| GapFinder::new(cfg.filter.frames, cfg.filter.several));
    let empty_dirs_untold = first.version < proto::EMPTY_DIRS_VERSION;
    if cfg.metadata.any() && first.version < 4 {
        return Err(Error::Network(
            "the sender's agent is too old to copy creation times or attributes \
             (it needs protocol 4); update it, or copy without those options"
                .into(),
        ));
    }

    // Settle anything a crash left in flight; the manifest is matched
    // against the journal batch by batch as it streams in.
    recover(journal, fs)?;
    let mut planner = Planner::new(journal)?;
    let progress = cfg.progress.clone().unwrap_or_default();
    let mut report = ReceiveReport {
        empty_dirs_untold,
        ..Default::default()
    };

    let auto = cfg.streams == 0;
    let mut tuner = Tuner::new(
        if auto {
            cfg.start_streams.clamp(1, cfg.max_streams.max(1))
        } else {
            cfg.streams
        },
        if auto { cfg.max_streams } else { cfg.streams }.max(1),
    );
    let queue = Mutex::new(VecDeque::<Work>::new());
    // Set while manifest batches may still arrive; idle streams wait.
    let listing = AtomicBool::new(true);
    let mut manifest_error = None;
    let (tx, rx) = mpsc::channel::<Event>();
    let mut last_error = None::<Stop>;
    // Whether any stream was lost to the connection: what the others say
    // afterwards (such as a restarted sender not knowing the job) is only a
    // consequence.
    let mut lost = false;
    // Whether a stream ended because nothing was left to fetch.
    let mut ended_well = false;
    let done = AtomicBool::new(false);
    let pool = StreamCount::default();
    let sockets = Mutex::new(Vec::<Arc<TcpStream>>::new());
    // Latest durable point of files being fetched, for retries in this run.
    let mut checkpoints = HashMap::<FileId, u64>::new();
    let ckpt = Checkpoints {
        min: cfg.resume_min,
        every: cfg.checkpoint_every.max(1),
        read_back: cfg.read_back,
    };
    register(&first.stream, &sockets, &progress);

    std::thread::scope(|s| -> Result<()> {
        let queue = &queue;
        let progress = &progress;
        let pool = &pool;
        let sockets = &sockets;
        let done = &done;
        let listing = &listing;
        // Cancel must not wait for a stalled read: shut the sockets down.
        s.spawn(move || {
            while !done.load(Ordering::Relaxed) {
                if progress.is_cancelled() {
                    for sock in lock(sockets).iter() {
                        let _ = sock.shutdown(std::net::Shutdown::Both);
                    }
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        // Stops the watcher however this closure exits (journal errors too).
        let _stop_watcher = SetOnDrop(done);
        // An error here (the journal, the destination) must not leave the
        // streams waiting for a listing nobody reads any more.
        let mut abandon = Abandon {
            listing,
            queue,
            sockets,
            armed: true,
        };
        // Read the manifest on the first stream while the others fetch.
        {
            let tx = tx.clone();
            s.spawn(move || read_manifest(first, &tx));
        }

        // Asks the sender for file hashes (Compare::Hash), opened on demand.
        let mut hash_conn: Option<Conn> = None;
        let mut workers = 0usize;
        let start = |conn: Conn, workers: &mut usize| {
            register(&conn.stream, sockets, progress);
            pool.target.fetch_add(1, Ordering::Relaxed);
            pool.running.fetch_add(1, Ordering::Relaxed);
            progress.streams.fetch_add(1, Ordering::Relaxed);
            *workers += 1;
            let tx = tx.clone();
            s.spawn(move || {
                worker(
                    conn, queue, listing, sink, cfg.window, ckpt, progress, pool, &tx,
                )
            });
        };
        // The manifest stream joins as a fetcher once the listing is done;
        // until then at least one other stream fetches.
        for _ in 0..tuner.streams().saturating_sub(1).max(1) {
            match Conn::attach(remote.addr, job, cfg, sockets, progress) {
                Ok(c) => start(c, &mut workers),
                // Fewer streams is not fatal.
                Err(e) => {
                    let e = Stop::from(e);
                    lost |= e.lost;
                    last_error = Some(e);
                }
            }
        }
        // The manifest stream counts: it fetches too once the listing ends.
        tuner.set_actual(workers + 1);
        // The first files to fetch, until there are enough to tell whether
        // they are small: how many, and their bytes.
        let mut sample = auto.then_some((0u64, 0u64));
        let mut window_start = Instant::now();
        let mut window_bytes = progress.bytes_done.load(Ordering::Relaxed);
        // An event read while gathering a commit group, handled next.
        let mut held: Option<Event> = None;
        // Files and bytes of the manifest that are fetched, for the sender.
        let mut wanted = (0u64, 0u64);

        while workers > 0 || listing.load(Ordering::Relaxed) {
            if auto && window_start.elapsed() >= cfg.tune_window {
                let now = progress.bytes_done.load(Ordering::Relaxed);
                let rate =
                    now.saturating_sub(window_bytes) as f64 / window_start.elapsed().as_secs_f64();
                let queued = lock(queue).len();
                let action = if queued == 0 || progress.is_cancelled() {
                    Action::Hold
                } else {
                    tuner.observe(rate)
                };
                match action {
                    Action::Hold => {}
                    Action::Add => match Conn::attach(remote.addr, job, cfg, sockets, progress) {
                        Ok(c) => start(c, &mut workers),
                        Err(e) => {
                            let e = Stop::from(e);
                            lost |= e.lost;
                            last_error = Some(e);
                            tuner.set_actual(pool.running.load(Ordering::Relaxed));
                        }
                    },
                    Action::Remove => {
                        // Never retire the last stream.
                        let _ = pool
                            .target
                            .try_update(Ordering::Relaxed, Ordering::Relaxed, |t| {
                                (t > 1).then(|| t - 1)
                            });
                    }
                }
                window_start = Instant::now();
                window_bytes = progress.bytes_done.load(Ordering::Relaxed);
            }
            let ev = match held.take() {
                Some(ev) => ev,
                None => match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(ev) => ev,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                },
            };
            match ev {
                Event::Written {
                    work,
                    expected,
                    got,
                    len,
                    on_disk,
                } => {
                    // Files finished meanwhile are committed together: one
                    // journal transaction and one folder sync for the
                    // group instead of several of each per file.
                    let mut batch = vec![Written {
                        work,
                        expected,
                        got,
                        len,
                        on_disk,
                    }];
                    // Wait a moment for more: each group costs two flushes
                    // and two journal syncs, whatever its size.
                    let until = Instant::now() + COMMIT_WAIT;
                    while batch.len() < COMMIT_GROUP {
                        let left = until.saturating_duration_since(Instant::now());
                        match rx.recv_timeout(left) {
                            Ok(Event::Written {
                                work,
                                expected,
                                got,
                                len,
                                on_disk,
                            }) => batch.push(Written {
                                work,
                                expected,
                                got,
                                len,
                                on_disk,
                            }),
                            Ok(other) => {
                                held = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    commit_written(
                        batch,
                        sink,
                        journal,
                        fs,
                        cfg,
                        progress,
                        &mut report,
                        &mut checkpoints,
                    )?;
                }
                Event::Refused { work, reason, flag } => {
                    checkpoints.remove(&work.local);
                    fs.remove(&work.entry.partial_path())?;
                    journal.set_state(work.local, FileState::Sending, None)?;
                    journal.set_state(work.local, FileState::Failed, None)?;
                    Progress::add(&progress.files_failed, 1);
                    progress.ended(work.local);
                    if flag {
                        report.flagged.push((work.entry.rel_path, reason));
                    } else {
                        report.failed.push((work.entry.rel_path, reason));
                    }
                }
                Event::Relisted(entry) => {
                    checkpoints.remove(&entry.id);
                    journal.reset_entry(&entry)?;
                }
                Event::Retry { mut work } => {
                    progress.gave_back(work.local);
                    // Keep what is durable; the next attempt continues there.
                    let at = checkpoints.remove(&work.local).unwrap_or(0);
                    work.resume_at = work.resume_at.max(at);
                    if work.resume_at == 0 {
                        fs.remove(&work.entry.partial_path())?;
                    }
                    queue
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push_front(work);
                }
                Event::Checkpoint { local, offset } => {
                    journal.set_checkpoint(local, offset)?;
                    checkpoints.insert(local, offset);
                }
                Event::WorkerDone { error } => {
                    workers -= 1;
                    ended_well |= error.is_none();
                    if let Some(e) = error {
                        lost |= e.lost;
                        last_error = Some(e);
                        tuner.set_actual(pool.running.load(Ordering::Relaxed));
                    }
                    // A stream that breaks off gives its files back. If the
                    // others ran out of work and ended just before that, one
                    // more stream fetches them.
                    if workers == 0
                        && ended_well
                        && !listing.load(Ordering::Relaxed)
                        && !progress.is_cancelled()
                        && !lock(queue).is_empty()
                    {
                        ended_well = false;
                        match Conn::attach(remote.addr, job, cfg, sockets, progress) {
                            Ok(c) => start(c, &mut workers),
                            Err(e) => {
                                let e = Stop::from(e);
                                lost |= e.lost;
                                last_error = Some(e);
                            }
                        }
                    }
                }
                Event::Batch(mut entries) => {
                    for e in &mut entries {
                        cfg.metadata.strip(&mut e.meta);
                    }
                    let before = entries.len();
                    entries.retain(|e| {
                        let keep = cfg.filter.is_empty() || cfg.filter.keeps(e);
                        if let Some(gaps) = &mut gaps {
                            gaps.add(&e.rel_path, keep);
                        }
                        keep
                    });
                    report.filtered += (before - entries.len()) as u64;
                    let (work, mut skipped, clashes) = planner.batch(journal, &entries)?;
                    Progress::add(&progress.files_failed, clashes.len() as u64);
                    report.failed.extend(clashes);
                    let held_before = report.kept.len() + report.conflicts.len();
                    let mut source_hash = |w: &Work| -> Result<Option<Digest>> {
                        let c = match &mut hash_conn {
                            Some(c) => c,
                            None => hash_conn.insert(Conn::attach(
                                remote.addr,
                                job,
                                cfg,
                                sockets,
                                progress,
                            )?),
                        };
                        c.hash_of(w.remote)
                    };
                    let work =
                        existing_files(fs, cfg, work, &mut skipped, &mut report, &mut source_hash)?;
                    let kept = (report.kept.len() + report.conflicts.len() - held_before) as u64;
                    let mut work = work;
                    if !can_resume {
                        work.iter_mut().for_each(|w| w.resume_at = 0);
                    }
                    let total: u64 = entries.iter().map(|e| e.size).sum();
                    let pending: u64 = work.iter().map(|w| w.entry.size - w.resume_at).sum();
                    wanted.0 += work.len() as u64;
                    wanted.1 += pending;
                    Progress::add(&progress.files_total, entries.len() as u64);
                    Progress::add(&progress.bytes_total, total);
                    Progress::add(&progress.files_done, skipped + kept);
                    Progress::add(&progress.bytes_done, total - pending);
                    Progress::add(&progress.bytes_skipped, total - pending);
                    report.skipped += skipped;
                    if let Some((files, bytes)) = &mut sample {
                        *files += work.len() as u64;
                        *bytes += pending;
                    }
                    lock(queue).extend(work);
                    if let Some((files, bytes)) = sample
                        && files >= 2 * SMALL_FILE_STREAMS as u64
                    {
                        sample = None;
                        let want = SMALL_FILE_STREAMS.min(cfg.max_streams.max(1));
                        if bytes / files < SMALL_FILE && tuner.streams() < want {
                            tuner.restart_at(want);
                            // One is the manifest stream, as above.
                            while workers + 1 < want && !progress.is_cancelled() {
                                match Conn::attach(remote.addr, job, cfg, sockets, progress) {
                                    Ok(c) => start(c, &mut workers),
                                    Err(e) => {
                                        let e = Stop::from(e);
                                        lost |= e.lost;
                                        last_error = Some(e);
                                        tuner.set_actual(workers + 1);
                                        break;
                                    }
                                }
                            }
                            window_start = Instant::now();
                            window_bytes = progress.bytes_done.load(Ordering::Relaxed);
                        }
                    }
                }
                Event::EmptyDirs(paths) => {
                    for path in paths {
                        if !cfg.filter.keeps_empty_dir(&path) {
                            continue;
                        }
                        match fs.create_dir(&path) {
                            Ok(()) => report.empty_dirs.push(path),
                            Err(e) => {
                                Progress::add(&progress.files_failed, 1);
                                report
                                    .failed
                                    .push((path, format!("cannot create the folder: {e}")));
                            }
                        }
                    }
                }
                Event::Issues {
                    named,
                    left_out,
                    warnings,
                } => {
                    report.issues =
                        Issues::told(named, left_out, warnings, |path| cfg.filter.wants(path));
                }
                Event::MissingFrames(told) => report.missing_frames = told,
                Event::ManifestEnd { mut conn, skipped } => {
                    if let Some(gaps) = gaps.take() {
                        report.missing_frames = gaps.finish();
                    }
                    report.sender_skipped = if conn.version >= proto::ISSUES_VERSION {
                        report.issues.left_out_total
                    } else {
                        skipped
                    };
                    listing.store(false, Ordering::Relaxed);
                    if conn.version >= proto::WANTED_VERSION {
                        let (files, bytes) = wanted;
                        let _ = conn.send(&Msg::Wanted { files, bytes });
                    }
                    if workers < tuner.streams() && !progress.is_cancelled() {
                        start(*conn, &mut workers);
                        tuner.set_actual(pool.running.load(Ordering::Relaxed));
                    } else {
                        let _ = conn.send(&Msg::Bye);
                    }
                }
                Event::ManifestFailed(e) => {
                    listing.store(false, Ordering::Relaxed);
                    manifest_error = Some(e);
                }
            }
        }
        if let Some(mut c) = hash_conn {
            let _ = c.send(&Msg::Bye);
        }
        abandon.armed = false;
        Ok(())
    })?;

    let left = queue.lock().unwrap_or_else(|p| p.into_inner()).len();
    if (left > 0 || manifest_error.is_some()) && progress.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if let Some(e) = manifest_error {
        let why = format!(
            "the file list from the sender broke off; files listed so far were \
             copied, resume to continue: {}",
            e.why
        );
        return Err(e.into_error(why));
    }
    if left > 0 {
        let mut last = last_error.unwrap_or_default();
        last.lost |= lost;
        let why = format!(
            "all streams lost with {left} files left (resume to continue): {}",
            last.why
        );
        return Err(last.into_error(why));
    }
    Ok(report)
}

/// Read manifest batches from the job's first stream and pass them on.
fn read_manifest(mut conn: Conn, tx: &mpsc::Sender<Event>) {
    loop {
        match conn.recv_msg() {
            Ok(Msg::ManifestBatch {
                entries,
                last,
                skipped,
            }) => {
                let mut entries: Vec<ManifestEntry> =
                    entries.into_iter().map(ManifestEntry::from).collect();
                if conn.version >= 4 {
                    match conn.recv_msg() {
                        Ok(Msg::ManifestMeta { metas }) if metas.len() == entries.len() => {
                            for (e, m) in entries.iter_mut().zip(metas) {
                                e.meta = m.into();
                            }
                        }
                        Ok(other) => {
                            let _ = tx.send(Event::ManifestFailed(
                                format!(
                                    "expected ManifestMeta for {} entries, got {other:?}",
                                    entries.len()
                                )
                                .into(),
                            ));
                            return;
                        }
                        Err(e) => {
                            let _ = tx.send(Event::ManifestFailed(e.into()));
                            return;
                        }
                    }
                }
                let _ = tx.send(Event::Batch(entries));
                if last {
                    let _ = tx.send(Event::ManifestEnd {
                        conn: Box::new(conn),
                        skipped,
                    });
                    return;
                }
            }
            Ok(Msg::EmptyDirs { paths }) => {
                let _ = tx.send(Event::EmptyDirs(paths));
            }
            Ok(Msg::Issues {
                named,
                left_out,
                warnings,
            }) => {
                let _ = tx.send(Event::Issues {
                    named,
                    left_out,
                    warnings,
                });
            }
            Ok(Msg::MissingFrames {
                named,
                sequences,
                frames,
            }) => {
                let told = MissingFrames::told(named, sequences, frames);
                let _ = tx.send(Event::MissingFrames(told));
            }
            Ok(Msg::Error { msg, .. }) => {
                let _ = tx.send(Event::ManifestFailed(format!("sender: {msg}").into()));
                return;
            }
            Ok(other) => {
                let _ = tx.send(Event::ManifestFailed(
                    format!("expected ManifestBatch, got {other:?}").into(),
                ));
                return;
            }
            Err(e) => {
                let _ = tx.send(Event::ManifestFailed(e.into()));
                return;
            }
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// How many streams should run, and how many do. A stream retires (after
/// its requested files) while more run than the target.
#[derive(Debug, Default)]
struct StreamCount {
    target: AtomicUsize,
    running: AtomicUsize,
}

impl StreamCount {
    /// Claim a retirement slot if there are too many streams.
    fn try_retire(&self) -> bool {
        let mut r = self.running.load(Ordering::Relaxed);
        loop {
            if r <= self.target.load(Ordering::Relaxed) {
                return false;
            }
            match self
                .running
                .compare_exchange(r, r - 1, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(now) => r = now,
            }
        }
    }
}

/// Lets a cancel shut `stream` down while a read waits on it.
///
/// The list shares the socket instead of holding a duplicate (`try_clone`):
/// Windows can refuse to shut a duplicate down that was made right after
/// connecting ("not connected"), for as long as it exists, and the read then
/// waited until it timed out.
fn register(stream: &Arc<TcpStream>, sockets: &Mutex<Vec<Arc<TcpStream>>>, progress: &Progress) {
    // Looked at with the list locked: a cancel is either seen here or finds
    // the stream in the list.
    let mut sockets = lock(sockets);
    if progress.is_cancelled() {
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }
    sockets.push(Arc::clone(stream));
}

/// Stops the streams when dropped while armed: nothing more is listed or
/// queued, and reads in progress end.
struct Abandon<'a> {
    listing: &'a AtomicBool,
    queue: &'a Mutex<VecDeque<Work>>,
    sockets: &'a Mutex<Vec<Arc<TcpStream>>>,
    armed: bool,
}

impl Drop for Abandon<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.listing.store(false, Ordering::Relaxed);
            lock(self.queue).clear();
            for sock in lock(self.sockets).iter() {
                let _ = sock.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

/// Sets the flag when dropped.
struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Match the sender's manifest to journal rows by path. Returns the files to
/// fetch (in manifest order) and how many are already committed.
struct Planner {
    rows: Vec<crate::journal::FileRecord>,
    by_path: HashMap<String, usize>,
    next_id: FileId,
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
    fn new<J: Journal>(journal: &mut J) -> Result<Self> {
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
            seen: HashMap::new(),
        })
    }

    /// Plan a manifest batch. Returns the work, the files already done,
    /// and the files left out because their name differs from an earlier
    /// one only in case, which this destination cannot keep apart (with
    /// why). A path listed twice is a protocol error.
    #[allow(clippy::type_complexity)]
    fn batch<J: Journal>(
        &mut self,
        journal: &mut J,
        manifest: &[ManifestEntry],
    ) -> Result<(Vec<Work>, u64, Vec<(String, String)>)> {
        let mut clashes = Vec::new();
        let mut keep = Vec::with_capacity(manifest.len());
        for m in manifest {
            match self.seen.entry(name_key(&m.rel_path)) {
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(m.rel_path.clone());
                    keep.push(m.clone());
                }
                std::collections::hash_map::Entry::Occupied(o) if *o.get() == m.rel_path => {
                    return Err(Error::Network(format!(
                        "the sender listed {:?} twice",
                        m.rel_path
                    )));
                }
                std::collections::hash_map::Entry::Occupied(o) => clashes.push((
                    m.rel_path.clone(),
                    format!(
                        "its name differs from {:?} only in case, which this destination \
                         cannot keep apart",
                        o.get()
                    ),
                )),
            }
        }
        let (work, skipped) =
            plan_batch(journal, &keep, &self.rows, &self.by_path, &mut self.next_id)?;
        Ok((work, skipped, clashes))
    }
}

/// Apply the conflict policy to files about to be fetched whose final path
/// already exists. Identical files (and, with [`ConflictPolicy::Skip`],
/// every existing one) are dropped from `work`; identical ones are counted
/// in `skipped`, kept ones in [`ReceiveReport::kept`] or, under [`ConflictPolicy::Ask`],
/// [`ReceiveReport::conflicts`]. All of them stay `Pending` in the journal, which only ever commits files this
/// job wrote and verified.
fn existing_files<F: DestFs>(
    fs: &mut F,
    cfg: &ReceiveConfig,
    work: Vec<Work>,
    skipped: &mut u64,
    report: &mut ReceiveReport,
    source_hash: &mut dyn FnMut(&Work) -> Result<Option<Digest>>,
) -> Result<Vec<Work>> {
    if cfg.on_conflict == ConflictPolicy::Overwrite && cfg.decisions.is_empty() {
        return Ok(work);
    }
    let mut keep = Vec::with_capacity(work.len());
    for w in work {
        let policy = cfg.policy_for(&w.entry.rel_path);
        if policy == ConflictPolicy::Overwrite {
            keep.push(w);
            continue;
        }
        let Some(found) = fs.stat(w.entry.final_path())? else {
            keep.push(w);
            continue;
        };
        let same = match cfg.compare {
            Compare::Metadata => conflict::same_version(found, (w.entry.size, w.entry.mtime)),
            Compare::Hash if found.0 != w.entry.size => false,
            Compare::Hash => {
                report.compared_by_hash += 1;
                let (_, here) = fs.hash_file(w.entry.final_path())?;
                source_hash(&w)? == Some(here)
            }
        };
        if same {
            *skipped += 1;
            report.identical += 1;
        } else if policy == ConflictPolicy::Skip {
            report.kept.push(w.entry.rel_path);
        } else if policy == ConflictPolicy::Ask {
            report.conflict_details.push(ConflictDetail {
                path: w.entry.rel_path.clone(),
                source_size: w.entry.size,
                source_mtime: w.entry.mtime,
                dest_size: found.0,
                dest_mtime: found.1,
            });
            report.conflicts.push(w.entry.rel_path);
        } else {
            keep.push(w);
        }
    }
    Ok(keep)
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

fn plan_batch<J: Journal>(
    journal: &mut J,
    manifest: &[ManifestEntry],
    rows: &[crate::journal::FileRecord],
    by_path: &HashMap<String, usize>,
    next_id: &mut FileId,
) -> Result<(Vec<Work>, u64)> {
    let mut work = Vec::new();
    let mut fresh = Vec::new();
    let mut skipped = 0;
    for m in manifest {
        let (local, state, resume_at) = match by_path.get(m.rel_path.as_str()) {
            Some(&i) => {
                let row = &rows[i];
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
                let local = *next_id;
                *next_id += 1;
                fresh.push(ManifestEntry {
                    id: local,
                    ..m.clone()
                });
                (local, FileState::Pending, 0)
            }
        };
        match state {
            FileState::Committed => skipped += 1,
            FileState::Pending => work.push(Work {
                local,
                remote: m.id,
                entry: ManifestEntry {
                    id: local,
                    ..m.clone()
                },
                resume_at,
                again: false,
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
    Ok((work, skipped))
}

/// One protocol stream to the sender.
struct Conn {
    stream: Arc<TcpStream>,
    fr: FrameReader,
    idle: Duration,
    /// File data has arrived on this connection (so large packets pass).
    got_data: bool,
    /// Negotiated protocol version.
    version: u32,
}

impl Conn {
    fn connect(addr: SocketAddr, cfg: &ReceiveConfig) -> Result<Self> {
        Self::handshake(Self::dial(addr, cfg)?, cfg)
    }

    /// Open the TCP connection with the job's timeouts.
    fn dial(addr: SocketAddr, cfg: &ReceiveConfig) -> Result<Arc<TcpStream>> {
        let stream = TcpStream::connect_timeout(&addr, cfg.connect_timeout).map_err(|e| {
            let hint = match e.kind() {
                std::io::ErrorKind::TimedOut => {
                    " (no answer: a firewall on that PC may block the port, or it is off)"
                }
                std::io::ErrorKind::ConnectionRefused => {
                    " (nothing listens there: is that PC visible?)"
                }
                _ => "",
            };
            let why = format!("cannot connect to {addr}: {e}{hint}");
            if is_lost(e.kind()) {
                Error::ConnectionLost(why)
            } else {
                Error::Network(why)
            }
        })?;
        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(Some(cfg.idle_timeout.max(Duration::from_millis(1))))?;
        Ok(Arc::new(stream))
    }

    /// Exchange `Hello` on a fresh connection.
    fn handshake(stream: Arc<TcpStream>, cfg: &ReceiveConfig) -> Result<Self> {
        let mut c = Self {
            stream,
            fr: FrameReader::new(),
            idle: cfg.idle_timeout,
            got_data: false,
            version: 0,
        };
        c.send(&proto::hello(cfg.agent.clone()))?;
        match c.recv_msg()? {
            Msg::Hello {
                min_version,
                max_version,
                ..
            } => {
                c.version = proto::negotiate(min_version, max_version).map_err(net)?;
            }
            Msg::Error { msg, .. } => return Err(Error::Network(format!("sender refused: {msg}"))),
            other => return Err(Error::Network(format!("expected Hello, got {other:?}"))),
        }
        if crate::auth::authenticates(c.version) {
            crate::auth::prove_as_receiver(
                &mut &*c.stream,
                &mut c.fr,
                cfg.key.as_deref(),
                cfg.expect,
            )
            .map_err(net)?;
        } else if cfg.expect != crate::auth::Expect::Anyone {
            return Err(Error::Network(format!(
                "the sender speaks protocol {}, too old to prove which device it is \
                 (update gannet there, or copy from its address)",
                c.version
            )));
        }
        Ok(c)
    }

    /// Join `job` on a new stream. The socket is registered in `sockets`
    /// before the handshake, so a cancel can interrupt a sender that stalls.
    fn attach(
        addr: SocketAddr,
        job: u64,
        cfg: &ReceiveConfig,
        sockets: &Mutex<Vec<Arc<TcpStream>>>,
        progress: &Progress,
    ) -> Result<Self> {
        let stream = Self::dial(addr, cfg)?;
        register(&stream, sockets, progress);
        let mut c = Self::handshake(stream, cfg)?;
        c.send(&Msg::AttachJob { job })?;
        match c.recv_msg()? {
            Msg::JobOpened { .. } => Ok(c),
            other => Err(Error::Network(format!("attach failed: {other:?}"))),
        }
    }

    fn send(&mut self, m: &Msg) -> Result<()> {
        write_msg(&mut &*self.stream, m).map_err(net)
    }

    /// The sender's hash of file `file` (sender numbering), or `None` if
    /// it changed or cannot be read there (then it is not identical).
    fn hash_of(&mut self, file: FileId) -> Result<Option<Digest>> {
        if self.version < 3 {
            return Err(Error::Network(
                "the sender's agent is too old to compare files by hash (it needs \
                 protocol 3); update it, or copy without hash comparison"
                    .into(),
            ));
        }
        self.send(&Msg::HashFile { req: file, file })?;
        match self.recv_msg()? {
            Msg::FileHash { req, hash } if req == file => Ok(Some(Digest(hash))),
            Msg::Changed { req, .. } | Msg::Error { req: Some(req), .. } if req == file => Ok(None),
            other => Err(Error::Network(format!("expected FileHash, got {other:?}"))),
        }
    }

    fn recv_msg(&mut self) -> Result<Msg> {
        let (idle, got_data) = (self.idle, self.got_data);
        match self
            .fr
            .read(&mut &*self.stream)
            .map_err(|e| read_error(&e, idle, got_data))?
        {
            Frame::Control(m) => Ok(m),
            Frame::Data(..) => Err(Error::Network("unexpected data frame".into())),
        }
    }
}

/// Error text for a failed read. A read that timed out gets a hint. If file
/// data had already arrived on this connection, the sender or the network
/// between went away (a link drop, the sender stopped). If none ever did, the
/// typical cause is a path that drops large packets (a jumbo frame/MTU
/// mismatch), where the connection opens and small messages arrive but bulk
/// data never does.
fn describe_read_error(e: &ProtoError, idle: Duration, got_data: bool) -> String {
    if let ProtoError::Io(io) = e
        && matches!(
            io.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        )
    {
        let secs = idle.as_secs();
        return if got_data {
            format!(
                "no data from the sender for {secs} s after data had been flowing: \
                 the sender stopped or the network between dropped (check the link \
                 on both machines). Run the same copy again to resume"
            )
        } else {
            format!(
                "no data from the sender for {secs} s. If the connection opens but large \
                 transfers never arrive, the network drops large packets: check that \
                 jumbo frames (MTU) match on both machines and every switch between \
                 them, or set MTU 1500"
            )
        };
    }
    e.to_string()
}

/// A failed read as an [`Error`], with the text of [`describe_read_error`].
fn read_error(e: &ProtoError, idle: Duration, got_data: bool) -> Error {
    let why = describe_read_error(e, idle, got_data);
    if connection_lost(e) {
        Error::ConnectionLost(why)
    } else {
        Error::Network(why)
    }
}

fn net(e: ProtoError) -> Error {
    if connection_lost(&e) {
        Error::ConnectionLost(e.to_string())
    } else {
        Error::Network(e.to_string())
    }
}

/// Whether `e` means the connection went away, by its kind: the text
/// differs between systems and says "failed to fill whole buffer" when the
/// other PC just closes.
fn connection_lost(e: &ProtoError) -> bool {
    match e {
        ProtoError::Closed => true,
        ProtoError::Io(io) => is_lost(io.kind()),
        _ => false,
    }
}

/// Whether an I/O error of this kind on a socket means the other PC cannot
/// be reached or the connection broke. A read that timed out is
/// `WouldBlock` on Linux and `TimedOut` on Windows.
fn is_lost(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind as K;
    matches!(
        kind,
        K::ConnectionRefused
            | K::ConnectionReset
            | K::ConnectionAborted
            | K::NotConnected
            | K::BrokenPipe
            | K::UnexpectedEof
            | K::TimedOut
            | K::WouldBlock
            | K::HostUnreachable
            | K::NetworkUnreachable
            | K::NetworkDown
    )
}

/// Files requested ahead on each stream, so the sender goes straight from
/// one file to the next instead of waiting for the receiver.
const PREFETCH: usize = 2;

/// Data frames queued between a stream's network and writer threads.
const WRITE_QUEUE: usize = 8;

/// Network thread → writer thread of one stream.
enum WriteCmd {
    /// Start the `.partial` for this file.
    Open(Work),
    /// Next bytes of the open file.
    Data(Vec<u8>),
    /// The sender finished the file with this hash.
    End(Digest),
    /// The sender refused the file; `true` if the source changed.
    Refuse(String, bool),
    /// The open file starts over later: drop it, without a report.
    Drop,
    /// The stream broke: give the file back to the queue.
    Retry,
}

/// One stream: a network thread that requests files and receives data, and
/// a writer thread that hashes and writes it, so network and disk overlap.
#[allow(clippy::too_many_arguments)]
fn worker<P: PartialSink>(
    mut conn: Conn,
    queue: &Mutex<VecDeque<Work>>,
    listing: &AtomicBool,
    sink: &P,
    window: u64,
    ckpt: Checkpoints,
    progress: &Progress,
    count: &StreamCount,
    tx: &mpsc::Sender<Event>,
) {
    let broken = Mutex::new(None::<String>);
    let (wtx, wrx) = mpsc::sync_channel::<WriteCmd>(WRITE_QUEUE);
    let (pool_tx, pool_rx) = mpsc::channel::<Vec<u8>>();
    let error = std::thread::scope(|s| {
        let broken = &broken;
        s.spawn(move || write_loop(sink, ckpt, wrx, &pool_tx, tx, broken, progress));
        let mut net = NetLoop {
            conn: &mut conn,
            window: window.max(1),
            progress,
            tx,
            wtx: &wtx,
            pool: &pool_rx,
            broken,
            inflight: VecDeque::new(),
            active: false,
            count,
            retiring: false,
            listing,
            stream: progress.next_stream.fetch_add(1, Ordering::Relaxed),
            read_back: ckpt.read_back,
        };
        let error = net.run(queue);
        let retired = net.retiring;
        drop(wtx);
        (error, retired)
    });
    let (error, retired) = error;
    if !retired {
        // Gone for another reason: it no longer counts either way.
        count.running.fetch_sub(1, Ordering::Relaxed);
        count.target.fetch_sub(1, Ordering::Relaxed);
    }
    progress.streams.fetch_sub(1, Ordering::Relaxed);
    // The writer may have failed after the network side finished.
    let error = error.or_else(|| {
        let broken = broken.into_inner().unwrap_or_else(|p| p.into_inner());
        broken.map(Stop::from)
    });
    let _ = tx.send(Event::WorkerDone { error });
}

struct NetLoop<'a> {
    conn: &'a mut Conn,
    window: u64,
    progress: &'a Progress,
    tx: &'a mpsc::Sender<Event>,
    wtx: &'a mpsc::SyncSender<WriteCmd>,
    /// Emptied buffers coming back from the writer.
    pool: &'a mpsc::Receiver<Vec<u8>>,
    /// Set by the writer when a local write fails.
    broken: &'a Mutex<Option<String>>,
    /// Requested files in the order the sender serves them.
    inflight: VecDeque<(u64, Work)>,
    /// Whether the front of `inflight` was opened at the writer.
    active: bool,
    /// Shared stream count, for retiring when the tuner wants fewer.
    count: &'a StreamCount,
    /// Requests no new files; ends once the requested ones are done.
    retiring: bool,
    /// More files may still be listed: wait instead of ending when idle.
    listing: &'a AtomicBool,
    /// This stream, for [`Progress::current_files`].
    stream: u64,
    /// Finished files are read back from disk.
    read_back: bool,
}

impl NetLoop<'_> {
    /// Returns the reason the stream stopped early, if it did.
    fn run(&mut self, queue: &Mutex<VecDeque<Work>>) -> Option<Stop> {
        let mut req = 0u64;
        // Credit the sender holds and has not used. Data arrives in order,
        // so this is exact even when a file is refused halfway.
        let mut outstanding = self.window;
        if let Err(e) = self.conn.send(&Msg::Credit { bytes: self.window }) {
            return self.abort(e);
        }
        let mut got = 0u64;
        loop {
            if !self.retiring && self.count.try_retire() {
                self.retiring = true;
            }
            while !self.retiring && self.inflight.len() < PREFETCH && !self.progress.is_cancelled()
            {
                let Some(work) = queue.lock().unwrap_or_else(|p| p.into_inner()).pop_front() else {
                    break;
                };
                req += 1;
                let read = if work.resume_at > 0 {
                    Msg::ReadResume {
                        req,
                        file: work.remote,
                        offset: work.resume_at,
                    }
                } else {
                    Msg::Read {
                        req,
                        file: work.remote,
                        offset: 0,
                        len: work.entry.size,
                    }
                };
                self.inflight.push_back((req, work));
                if let Err(e) = self.conn.send(&read) {
                    return self.abort(e);
                }
            }
            let Some((front_req, front)) = self.inflight.front() else {
                if !self.retiring
                    && self.listing.load(Ordering::Relaxed)
                    && !self.progress.is_cancelled()
                {
                    // The sender is still scanning; more files may come.
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                let _ = self.conn.send(&Msg::Bye);
                return None;
            };
            let (front_req, remote, local, size) =
                (*front_req, front.remote, front.local, front.entry.size);
            if !self.active {
                if self.wtx.send(WriteCmd::Open(front.clone())).is_err() {
                    return self.abort("writer stopped");
                }
                self.progress
                    .set_current(self.stream, Some(&front.entry.rel_path));
                self.progress.began(front.local, front.resume_at);
                self.active = true;
                got = front.resume_at;
            }
            match self.conn.fr.read(&mut &*self.conn.stream) {
                Ok(Frame::Data(h, d)) => {
                    if h.req != front_req || h.file != remote || h.offset != got {
                        let why = format!(
                            "out-of-order data: req {} file {} offset {} (expected {front_req}/{remote}/{got})",
                            h.req, h.file, h.offset
                        );
                        return self.abort(why);
                    }
                    let n = d.len() as u64;
                    if n > size - got || n > outstanding {
                        // A sender must never exceed the file size or its credit.
                        return self.abort("sender exceeded size or credit");
                    }
                    // Hand the payload buffer itself to the writer.
                    let buf = self
                        .conn
                        .fr
                        .take_buf(self.pool.try_recv().unwrap_or_default());
                    if self.wtx.send(WriteCmd::Data(buf)).is_err() {
                        return self.abort("writer stopped");
                    }
                    got += n;
                    self.progress.received(local, got);
                    outstanding -= n;
                    self.conn.got_data = true;
                    Progress::add(&self.progress.bytes_done, n);
                    if self.progress.is_cancelled() {
                        return self.abort("cancelled");
                    }
                    if let Some(why) = self.broken() {
                        return self.abort(why);
                    }
                    // Top up once half the window is used.
                    if outstanding < self.window / 2 {
                        let more = self.window - outstanding;
                        if let Err(e) = self.conn.send(&Msg::Credit { bytes: more }) {
                            return self.abort(e);
                        }
                        outstanding = self.window;
                    }
                }
                // The sender is hashing the part we already have.
                Ok(Frame::Control(Msg::Hashing { req: r })) if r == front_req => {}
                Ok(Frame::Control(Msg::FileEnd { req: r, hash })) if r == front_req => {
                    let Some(hash) = hash else {
                        return self.abort("whole-file read ended without hash");
                    };
                    if self.read_back {
                        Progress::add(&self.progress.bytes_to_read_back, size);
                    }
                    self.finish_front(WriteCmd::End(Digest(hash)));
                }
                // It changed since it was listed, or the listing was out of
                // date (Windows does not update a hard link's folder entry
                // when the file is changed through another of its names):
                // fetch it as it is now. On this stream, because the sender
                // forgets the job once every stream has ended.
                Ok(Frame::Control(Msg::Changed {
                    req: r,
                    size: s,
                    mtime,
                })) if r == front_req && !front.again => {
                    let (at, _) = (front.resume_at, self.wtx.send(WriteCmd::Drop));
                    let Some((_, mut work)) = self.inflight.pop_front() else {
                        unreachable!("it has a front")
                    };
                    self.active = false;
                    self.progress.set_current(self.stream, None);
                    self.progress.gave_back(work.local);
                    // What was there or arrived of it no longer counts.
                    let less = |n: &AtomicU64, by| n.fetch_sub(by, Ordering::Relaxed);
                    less(&self.progress.bytes_done, got);
                    less(&self.progress.bytes_skipped, at);
                    Progress::add(&self.progress.bytes_total, s);
                    less(&self.progress.bytes_total, size);
                    work.entry.size = s;
                    work.entry.mtime = mtime;
                    work.resume_at = 0;
                    work.again = true;
                    let _ = self.tx.send(Event::Relisted(work.entry.clone()));
                    req += 1;
                    let read = Msg::Read {
                        req,
                        file: work.remote,
                        offset: 0,
                        len: s,
                    };
                    self.inflight.push_back((req, work));
                    if let Err(e) = self.conn.send(&read) {
                        return self.abort(e);
                    }
                }
                Ok(Frame::Control(Msg::Changed {
                    req: r, size: s, ..
                })) if r == front_req => {
                    let why = format!("changed at source during copy (now {s} bytes)");
                    self.finish_front(WriteCmd::Refuse(why, true));
                }
                Ok(Frame::Control(Msg::Error {
                    req: Some(r), msg, ..
                })) if r == front_req => {
                    self.finish_front(WriteCmd::Refuse(format!("sender error: {msg}"), false));
                }
                Ok(Frame::Control(other)) => {
                    return self.abort(format!("unexpected message {other:?}"));
                }
                Err(e) => {
                    return self.abort(read_error(&e, self.conn.idle, self.conn.got_data));
                }
            }
        }
    }

    fn broken(&self) -> Option<String> {
        self.broken
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Hand the front file's outcome to the writer and move on.
    fn finish_front(&mut self, cmd: WriteCmd) {
        if let Some((_, work)) = self.inflight.pop_front() {
            self.progress.arrived(work.local);
        }
        self.active = false;
        self.progress.set_current(self.stream, None);
        // If the writer is gone, the next Open notices.
        let _ = self.wtx.send(cmd);
    }

    /// Give every requested file back to the queue and stop the stream.
    fn abort(&mut self, why: impl Into<Stop>) -> Option<Stop> {
        let mut first = true;
        for (_, work) in self.inflight.drain(..) {
            if first && self.active {
                // Opened at the writer: it reports the file once closed.
                let _ = self.wtx.send(WriteCmd::Retry);
            } else {
                let _ = self.tx.send(Event::Retry { work });
            }
            first = false;
        }
        self.active = false;
        self.progress.set_current(self.stream, None);
        Some(self.broken().map_or_else(|| why.into(), Stop::from))
    }
}

/// How the file open at the writer is doing.
enum FileErr {
    None,
    /// Writing it failed; it is reported refused.
    Failed(String),
    /// Opened after an earlier failure; it is given back to the queue.
    Skip,
}

/// The file open at the writer: work, writer (if created), hash so far.
type OpenFile = (Work, Option<Box<dyn PartialWriter>>, Hasher, FileErr);

/// When the writer makes a large file's `.partial` durable, and whether it
/// reads finished files back.
#[derive(Debug, Clone, Copy)]
struct Checkpoints {
    /// Only for files at least this large.
    min: u64,
    /// Every this many bytes.
    every: u64,
    /// Read each finished file back from disk (see [`ReceiveConfig::read_back`]).
    read_back: bool,
}

/// Writer thread: one `.partial` at a time, in the order the network thread
/// opens them. Reports each file to the coordinator once it is closed.
fn write_loop<P: PartialSink>(
    sink: &P,
    ckpt: Checkpoints,
    cmds: mpsc::Receiver<WriteCmd>,
    pool: &mpsc::Sender<Vec<u8>>,
    tx: &mpsc::Sender<Event>,
    broken: &Mutex<Option<String>>,
    progress: &Progress,
) {
    let fail = |why: String| {
        let mut b = broken.lock().unwrap_or_else(|p| p.into_inner());
        b.get_or_insert(why.clone());
        FileErr::Failed(why)
    };
    let mut cur: Option<OpenFile> = None;
    // Bytes of the open file written, and where the next checkpoint is.
    let (mut written, mut next_ckpt) = (0u64, u64::MAX);
    for cmd in cmds {
        match cmd {
            WriteCmd::Open(work) => {
                let is_broken = broken.lock().unwrap_or_else(|p| p.into_inner()).is_some();
                let mut hasher = Hasher::default();
                let partial = work.entry.partial_path();
                let (writer, err) = if is_broken {
                    (None, FileErr::Skip)
                } else if work.resume_at > 0 {
                    match sink.resume(&partial, work.entry.size, work.resume_at, &mut hasher) {
                        Ok(w) => (Some(w), FileErr::None),
                        Err(e) => (None, fail(format!("cannot continue partial: {e}"))),
                    }
                } else {
                    match sink.create(&partial, work.entry.size) {
                        Ok(w) => (Some(w), FileErr::None),
                        Err(e) => (None, fail(format!("cannot create partial: {e}"))),
                    }
                };
                written = work.resume_at;
                next_ckpt = if work.entry.size >= ckpt.min {
                    (written / ckpt.every + 1).saturating_mul(ckpt.every)
                } else {
                    u64::MAX
                };
                cur = Some((work, writer, hasher, err));
            }
            WriteCmd::Data(buf) => {
                if let Some((work, writer, hasher, err)) = cur.as_mut()
                    && let (Some(w), FileErr::None) = (writer.as_mut(), &*err)
                {
                    hasher.update(&buf);
                    written += buf.len() as u64;
                    if let Err(e) = w.write(&buf) {
                        *err = fail(format!("write failed: {e}"));
                    } else if written >= next_ckpt && written < work.entry.size {
                        next_ckpt = (written / ckpt.every + 1).saturating_mul(ckpt.every);
                        match w.checkpoint() {
                            Ok(offset) if offset > work.resume_at => {
                                let _ = tx.send(Event::Checkpoint {
                                    local: work.local,
                                    offset,
                                });
                            }
                            Ok(_) => {}
                            Err(e) => *err = fail(format!("sync failed: {e}")),
                        }
                    }
                }
                let _ = pool.send(buf);
            }
            WriteCmd::End(expected) => {
                let Some((work, writer, hasher, err)) = cur.take() else {
                    continue;
                };
                let (local, size) = (work.local, work.entry.size);
                let ev = match (err, writer) {
                    (FileErr::None, Some(w)) => match w.finish() {
                        Ok(len) => {
                            let got = hasher.finish();
                            // Only worth reading back what arrived intact.
                            let on_disk = (ckpt.read_back && got == expected).then(|| {
                                let mut read = |n| progress.read_back(work.local, n);
                                sink.read_back(&work.entry.partial_path(), &mut read)
                                    .map(|(_, d)| d)
                                    .map_err(|e| e.to_string())
                            });
                            Event::Written {
                                work,
                                expected,
                                got,
                                len,
                                on_disk,
                            }
                        }
                        Err(e) => {
                            let FileErr::Failed(reason) = fail(format!("sync failed: {e}")) else {
                                unreachable!()
                            };
                            Event::Refused {
                                work,
                                reason,
                                flag: false,
                            }
                        }
                    },
                    (FileErr::Failed(reason), _) => Event::Refused {
                        work,
                        reason,
                        flag: false,
                    },
                    _ => Event::Retry { work },
                };
                // Also when it was not worth reading or could not be read:
                // nothing of it is left to read back.
                if ckpt.read_back {
                    progress.read_back(local, size);
                }
                let _ = tx.send(ev);
            }
            WriteCmd::Refuse(why, flag) => {
                let Some((work, writer, _, err)) = cur.take() else {
                    continue;
                };
                drop(writer);
                let ev = match err {
                    FileErr::None => Event::Refused {
                        work,
                        reason: why,
                        flag,
                    },
                    FileErr::Failed(reason) => Event::Refused {
                        work,
                        reason,
                        flag: false,
                    },
                    FileErr::Skip => Event::Retry { work },
                };
                let _ = tx.send(ev);
            }
            WriteCmd::Drop => cur = None,
            WriteCmd::Retry => {
                let Some((work, writer, _, err)) = cur.take() else {
                    continue;
                };
                drop(writer);
                let ev = match err {
                    FileErr::Failed(reason) => Event::Refused {
                        work,
                        reason,
                        flag: false,
                    },
                    FileErr::None | FileErr::Skip => Event::Retry { work },
                };
                let _ = tx.send(ev);
            }
        }
    }
}

#[cfg(test)]
#[path = "net_tests.rs"]
mod tests;
