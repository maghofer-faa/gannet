//! Receiver engine: pulls a job from a sender over N parallel TCP streams
//! and hands what arrives to every target of the job.
//!
//! One coordinator thread reads the manifest and runs the streams. Each
//! target has a keeper ([`keep`](super::keep)), which owns its journal and
//! commits its files, and per stream a writer ([`write`](super::write)),
//! which only writes `.partial` files. A stream fetches a whole file; every
//! writer hashes, writes and fsyncs it and hands the result to its keeper.
//! So the crash guarantees proven for [`recover`](super::recover) hold for
//! each target by itself: a `.partial` of a `Pending` row is just discarded
//! on resume, and nothing gets its final name before it is verified and
//! synced. A copy to one target is the same with one of each.
//!
//! Resume: the journal has its own stable file IDs. The sender's manifest is
//! matched to journal rows by path, so files added or removed at the source
//! (which renumber the sender's IDs) do not confuse resume. A row whose
//! size or mtime changed at the source, and every `Failed` row, is reset and
//! fetched again; unchanged `Committed` rows are skipped, unless
//! the file at the destination is no longer the one copied.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::conflict::{Compare, ConflictPolicy};
use crate::destfs::DestFs;
use crate::filter::Filter;
use crate::frames::{GapFinder, MissingFrames};
use crate::hash::Digest;
use crate::issues::Issues;
use crate::journal::Journal;
use crate::manifest::{FileId, FileMeta, ManifestEntry};
use crate::proto::{self, Frame, FrameReader, Msg, ProtoError, WireIssue, write_msg};
use crate::receiver::keep::{Ending, FileWork, Keeper, Kept, Part, Parts, Plan, Returning, Work};
use crate::receiver::sink::PartialSink;
use crate::receiver::tune::{Action, Tuner};
use crate::receiver::write::{Block, Checkpoints, Lane, Pool, Shared, WriteCmd, write_loop};
use crate::secure::Wire;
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
    /// The other targets of the job wait for this one now.
    pub sets_pace: AtomicBool,
    cancel: AtomicBool,
    /// The file each stream is receiving now, by stream.
    current: Mutex<Vec<(u64, String)>>,
    pub(super) next_stream: AtomicU64,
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

/// Called once with how the job ended for one target, on a thread of the
/// job, while the others may go on.
#[derive(Clone)]
pub struct OnEnded(pub Arc<TellEnd>);

/// Called when the first connection to the sender is up: whether it is
/// encrypted.
#[derive(Clone)]
pub struct OnConnected(pub Arc<dyn Fn(bool) + Send + Sync>);

impl std::fmt::Debug for OnConnected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnConnected")
    }
}

type TellEnd = dyn Fn(&Result<ReceiveReport>) + Send + Sync;

impl std::fmt::Debug for OnEnded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnEnded")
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

    pub(super) fn add(counter: &AtomicU64, n: u64) {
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
    pub(super) fn began(&self, file: FileId, at: u64) {
        lock(&self.activity).receiving.push(file);
        // One that went back to the queue takes from its first try on.
        lock(&self.starts).entry(file).or_insert_with(Instant::now);
        lock(&self.amounts).entry(file).or_default().received = at;
    }

    /// `bytes` of `file` arrived so far.
    pub(super) fn received(&self, file: FileId, bytes: u64) {
        // It may have failed meanwhile.
        if let Some(amount) = lock(&self.amounts).get_mut(&file) {
            amount.received = bytes;
        }
    }

    /// `bytes` of `file` were read back so far.
    pub(super) fn read_back(&self, file: FileId, bytes: u64) {
        let before = {
            let mut amounts = lock(&self.amounts);
            let amount = amounts.entry(file).or_default();
            amount.read_back.replace(bytes).unwrap_or(0)
        };
        Self::add(&self.bytes_read_back, bytes.saturating_sub(before));
    }

    pub(super) fn arrived(&self, file: FileId) {
        let mut a = lock(&self.activity);
        // It may have failed meanwhile.
        let before = a.receiving.len();
        a.receiving.retain(|f| *f != file);
        if a.receiving.len() < before {
            a.arrived.push(file);
        }
    }

    /// `file` is in place, or failed; returns how long that took.
    pub(super) fn ended(&self, file: FileId) -> Duration {
        let mut a = lock(&self.activity);
        a.receiving.retain(|f| *f != file);
        a.arrived.retain(|f| *f != file);
        a.ended.push(file);
        lock(&self.amounts).remove(&file);
        lock(&self.starts)
            .remove(&file)
            .map_or(Duration::ZERO, |at| at.elapsed())
    }

    /// `file` goes back to the queue.
    pub(super) fn gave_back(&self, file: FileId) {
        let mut a = lock(&self.activity);
        a.receiving.retain(|f| *f != file);
        a.arrived.retain(|f| *f != file);
        lock(&self.amounts).remove(&file);
    }

    pub(super) fn set_current(&self, stream: u64, path: Option<&str>) {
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
    /// With several targets: one that gets nowhere for this long while the
    /// others wait leaves the job.
    pub target_timeout: Duration,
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
    /// Files at least this large get a point to continue from every
    /// [`checkpoint_every`](Self::checkpoint_every) bytes. An interrupted
    /// file continues from its last point instead of starting over (needs a
    /// protocol 5 sender).
    pub resume_min: u64,
    /// For those files, make the `.partial` durable and record the point
    /// to continue from every this many bytes.
    pub checkpoint_every: u64,
    /// Files of any size also get one once this long has passed since the
    /// last: on a slow link a smaller file takes minutes too. Where files
    /// arrive faster than this, it costs nothing.
    pub checkpoint_after: Duration,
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
    /// Encrypt every connection, or don't copy at all. Without it they are
    /// encrypted if the sender wants that.
    pub encrypt: bool,
    /// Told once, when the first connection is up, whether it is encrypted.
    pub on_connected: Option<OnConnected>,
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
            target_timeout: Duration::from_secs(30),
            filter: Filter::default(),
            on_conflict: ConflictPolicy::default(),
            decisions: HashMap::new(),
            compare: Compare::default(),
            metadata: MetaOptions::default(),
            resume_min: 1 << 30,
            checkpoint_every: 256 << 20,
            checkpoint_after: Duration::from_secs(10),
            read_back: false,
            key: None,
            expect: crate::auth::Expect::Anyone,
            encrypt: false,
            on_connected: None,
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

/// What the coordinator hears about.
pub(super) enum Event {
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
    /// What a target lacks of the next batch it was told.
    Planned { target: usize, plans: Vec<Plan> },
    /// A file whose stream broke, with the targets that still want it.
    Returned(Option<Work>),
    /// A stream ended.
    WorkerDone { end: StreamEnd },
}

/// Why a stream stopped early.
#[derive(Debug, Clone, Default)]
pub(super) struct Stop {
    pub why: String,
    /// The connection could not be made, broke or went silent (rather than
    /// a refusal or a local failure).
    pub lost: bool,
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
    pub fn error(&self, why: String) -> Error {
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

/// One place a job copies to.
#[derive(Debug)]
pub struct Target<'a, J, F, P> {
    /// Its own journal: the one a copy to it alone would leave.
    pub journal: &'a mut J,
    pub fs: &'a mut F,
    pub sink: &'a P,
    pub options: TargetOptions,
}

/// Settings of one target.
#[derive(Debug, Clone, Default)]
pub struct TargetOptions {
    /// Live progress. Cancelling it takes this target out of the job, the
    /// others go on; the job ends once all are cancelled. A private one is
    /// used if `None`.
    pub progress: Option<Arc<Progress>>,
    /// See [`ReceiveConfig::on_conflict`].
    pub on_conflict: ConflictPolicy,
    /// See [`ReceiveConfig::decisions`].
    pub decisions: HashMap<String, ConflictPolicy>,
    /// See [`ReceiveConfig::checkpoint_every`]; that one if `None`.
    pub checkpoint_every: Option<u64>,
    /// Told of each file once it is in place.
    pub on_finished: Option<OnFinished>,
    /// Told how it ended for this target as soon as it did.
    pub on_ended: Option<OnEnded>,
}

impl TargetOptions {
    /// The conflict policy for `rel_path`.
    pub(super) fn policy_for(&self, rel_path: &str) -> ConflictPolicy {
        self.decisions
            .get(rel_path)
            .copied()
            .unwrap_or(self.on_conflict)
    }
}

/// Pull a job from `remote` into the destination, resuming from `journal`.
///
/// Returns an error only if the job could not run at all (cannot connect,
/// journal failure), the destination can take no more (full, gone), or
/// every stream was lost with files left; files left `Pending` are fetched
/// by the next run.
pub fn receive<J: Journal + Send, F: DestFs + Send, P: PartialSink>(
    remote: &Remote,
    journal: &mut J,
    fs: &mut F,
    sink: &P,
    cfg: &ReceiveConfig,
) -> Result<ReceiveReport> {
    let options = TargetOptions {
        progress: cfg.progress.clone(),
        on_conflict: cfg.on_conflict,
        decisions: cfg.decisions.clone(),
        checkpoint_every: None,
        on_finished: cfg.on_finished.clone(),
        on_ended: None,
    };
    let target = Target {
        journal,
        fs,
        sink,
        options,
    };
    receive_all(remote, vec![target], cfg)?
        .pop()
        .unwrap_or_else(|| Err(Error::Network("the job had no target".into())))
}

/// Like [`receive`], into several targets at once: what more than one of
/// them lacks is read once. Every target keeps the rules of a copy of its
/// own (its journal, `.partial` files, verification and resume), and how it
/// ended is told for each by itself, in the order given. The error is one
/// that kept the job from running at all.
///
/// The slowest target sets the pace. One that can take no more, or takes
/// nothing for [`ReceiveConfig::target_timeout`], leaves the job and the others go on; so does one whose
/// [`Progress`] is cancelled. A later run continues where it left off.
///
/// Of `cfg`, what is in [`TargetOptions`] is not used.
pub fn receive_all<J: Journal + Send, F: DestFs + Send, P: PartialSink>(
    remote: &Remote,
    targets: Vec<Target<'_, J, F, P>>,
    cfg: &ReceiveConfig,
) -> Result<Vec<Result<ReceiveReport>>> {
    let mut first = Conn::connect(remote.addr, cfg)?;
    if let Some(told) = &cfg.on_connected {
        told.0(first.stream.is_encrypted());
    }
    first.send(&Msg::OpenJob {
        root: remote.root.clone(),
        sub_path: remote.sub_path.clone(),
    })?;
    let job = match first.recv_msg()? {
        Msg::JobOpened { job, .. } => job,
        Msg::Error { msg, .. } => return Err(Error::Network(format!("sender refused job: {msg}"))),
        other => return Err(Error::Network(format!("expected JobOpened, got {other:?}"))),
    };
    if cfg.metadata.any() && first.version < 4 {
        return Err(Error::Network(
            "the sender's agent is too old to copy creation times or attributes \
             (it needs protocol 4); update it, or copy without those options"
                .into(),
        ));
    }
    let shared: Vec<Shared<'_>> = targets
        .iter()
        .map(|t| {
            let ckpt = Checkpoints {
                min: cfg.resume_min,
                every: t
                    .options
                    .checkpoint_every
                    .unwrap_or(cfg.checkpoint_every)
                    .max(1),
                after: cfg.checkpoint_after,
                read_back: cfg.read_back,
            };
            let progress = t.options.progress.clone().unwrap_or_default();
            if first.version >= proto::ENDED_VERSION {
                progress.sender_job.store(job, Ordering::Relaxed);
            }
            Shared::new(t.sink, progress, ckpt)
        })
        .collect();
    let shared = &shared[..];
    let sockets = Sockets {
        open: Mutex::default(),
        targets: shared,
    };
    if let Some(Socket(first)) = first.stream.socket() {
        sockets.register(first);
    }
    let dial = Dial {
        addr: remote.addr,
        job,
        cfg,
        sockets: &sockets,
    };
    let hashes = SourceHashes {
        dial: &dial,
        several: shared.len() > 1,
        state: Mutex::default(),
    };
    let feed = Feed::default();
    let done = AtomicBool::new(false);

    let results = std::thread::scope(|s| {
        // Neither a cancel nor targets that left must wait for a stalled
        // read: shut the sockets down.
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                if !any_live(shared) {
                    return sockets.shut_down();
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        // However this closure exits: a panic must not leave the others
        // waiting.
        let _stop_watcher = SetOnDrop(&done);
        let mut abandon = Abandon {
            feed: &feed,
            sockets: &sockets,
            armed: true,
        };
        let (tx, rx) = mpsc::channel::<Event>();
        let mut keepers = Vec::with_capacity(shared.len());
        let mut running = Vec::with_capacity(shared.len());
        for (index, (t, target)) in targets.into_iter().zip(shared).enumerate() {
            let (keep, kept) = mpsc::channel();
            keepers.push(Some(keep));
            let (tx, hashes) = (tx.clone(), &hashes);
            // Older senders cannot continue a file part way.
            let can_resume = first.version >= 5;
            running.push(s.spawn(move || {
                let Target {
                    journal,
                    fs,
                    options,
                    ..
                } = t;
                let ended = Keeper {
                    index,
                    target,
                    journal,
                    fs,
                    options: &options,
                    cfg,
                    hashes,
                    can_resume,
                    tx,
                }
                .run(kept);
                if let Some(OnEnded(tell)) = &options.on_ended {
                    tell(&ended);
                }
                ended
            }));
        }
        let ending = Arc::new(
            Run {
                scope: s,
                dial: &dial,
                feed: &feed,
                targets: shared,
                keepers: &mut keepers,
                tx,
                workers: 0,
                ended_well: false,
                trouble: None,
                lost: false,
            }
            .run(first, remote, &rx),
        );
        abandon.armed = false;
        for keep in keepers.into_iter().flatten() {
            let _ = keep.send(Kept::End(Arc::clone(&ending)));
        }
        running
            .into_iter()
            .map(|k| {
                k.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });
    hashes.close();
    Ok(results)
}

/// Whether anybody still wants files.
fn any_live(targets: &[Shared<'_>]) -> bool {
    targets.iter().any(Shared::live)
}

/// What the streams of a job work from.
#[derive(Default)]
struct Feed {
    queue: Mutex<VecDeque<Work>>,
    /// Set once no more manifest batches arrive; until then idle streams
    /// wait.
    listed: AtomicBool,
    streams: StreamCount,
    /// Files on their way back from a stream that broke.
    returning: AtomicUsize,
    /// Bytes that arrived in this run.
    arrived: AtomicU64,
    /// Bytes that arrived and are not written yet.
    held: Arc<AtomicU64>,
}

/// A manifest batch, until every target said what it lacks of it.
struct Planning {
    entries: Arc<Vec<ManifestEntry>>,
    plans: Vec<Option<Vec<Plan>>>,
}

impl Planning {
    /// The files to fetch, each with the targets that want it.
    fn into_work(self, targets: &[Shared<'_>]) -> Vec<Work> {
        let mut plans: Vec<_> = self
            .plans
            .into_iter()
            .zip(targets)
            .enumerate()
            .filter(|(_, (_, t))| t.live())
            .map(|(i, (plans, _))| (i, plans.unwrap_or_default().into_iter().peekable()))
            .collect();
        let entries = Arc::try_unwrap(self.entries).unwrap_or_else(|e| (*e).clone());
        let wanted = entries.into_iter().enumerate().filter_map(|(at, entry)| {
            let parts = plans
                .iter_mut()
                .filter_map(|(target, plans)| {
                    let plan = plans.next_if(|p| p.at == at)?;
                    Some(Part {
                        target: *target,
                        local: plan.local,
                        resume_at: plan.resume_at,
                    })
                })
                .collect();
            Some(Work {
                entry,
                parts: Parts::new(parts)?,
                again: false,
            })
        });
        wanted.collect()
    }
}

/// The coordinator: reads the manifest, has every target say what it lacks,
/// and runs the streams that fetch it.
struct Run<'r, 'scope, 'env> {
    scope: &'scope std::thread::Scope<'scope, 'env>,
    dial: &'scope Dial<'scope>,
    feed: &'scope Feed,
    targets: &'scope [Shared<'scope>],
    /// By target; `None` once it left the job.
    keepers: &'r mut Vec<Option<mpsc::Sender<Kept>>>,
    tx: mpsc::Sender<Event>,
    /// Streams that fetch.
    workers: usize,
    /// Whether a stream ended because nothing was left to fetch.
    ended_well: bool,
    /// The last trouble with a stream, and whether any was lost to the
    /// connection: what the others say afterwards (such as a restarted
    /// sender not knowing the job) is only a consequence.
    trouble: Option<Stop>,
    lost: bool,
}

impl<'scope> Run<'_, 'scope, '_> {
    /// Fetch on `conn` as well: one thread reads, one per target writes.
    fn start(&mut self, conn: Conn) {
        let feed = self.feed;
        feed.streams.target.fetch_add(1, Ordering::Relaxed);
        feed.streams.running.fetch_add(1, Ordering::Relaxed);
        self.workers += 1;
        let mut lanes = Vec::with_capacity(self.targets.len());
        for (index, (target, keep)) in self.targets.iter().zip(&*self.keepers).enumerate() {
            let Some(keep) = keep.clone() else {
                continue;
            };
            let lane = target.lane();
            lanes.push(StreamLane {
                index,
                target,
                lane: Arc::clone(&lane),
                stream: target.progress.next_stream.fetch_add(1, Ordering::Relaxed),
                file: None,
            });
            target.progress.streams.fetch_add(1, Ordering::Relaxed);
            self.scope.spawn(move || write_loop(target, &lane, &keep));
        }
        let (window, tx) = (self.dial.cfg.window.max(1), self.tx.clone());
        self.scope
            .spawn(move || worker(conn, lanes, feed, window, &tx));
    }

    /// Open one more stream; fewer than wanted is not fatal.
    fn attach(&mut self) -> bool {
        match self.dial.attach() {
            Ok(c) => {
                self.start(c);
                true
            }
            Err(e) => {
                self.failed(e.into());
                false
            }
        }
    }

    fn failed(&mut self, why: Stop) {
        self.lost |= why.lost;
        self.trouble = Some(why);
    }

    fn run(mut self, first: Conn, remote: &Remote, rx: &mpsc::Receiver<Event>) -> Ending {
        let (cfg, feed, targets) = (self.dial.cfg, self.feed, self.targets);
        // The sender of a drop says what is missing: this side can't tell
        // that from what the drop leaves out.
        let mut gaps = (cfg.whole_drop || proto::drop_token(&remote.root).is_none())
            .then(|| GapFinder::new(cfg.filter.frames, cfg.filter.several));
        let mut ending = Ending {
            empty_dirs_untold: first.version < proto::EMPTY_DIRS_VERSION,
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
        // Read the manifest on the first stream while the others fetch. It
        // joins as a fetcher once the listing is done; until then at least
        // one other stream fetches.
        {
            let tx = self.tx.clone();
            self.scope.spawn(move || read_manifest(first, &tx));
        }
        for _ in 0..tuner.streams().saturating_sub(1).max(1) {
            self.attach();
        }
        // The manifest stream counts: it fetches too once the listing ends.
        tuner.set_actual(self.workers + 1);
        // The first files to fetch, until there are enough to tell whether
        // they are small: how many, and their bytes.
        let mut sample = auto.then_some((0u64, 0u64));
        let mut window_start = Instant::now();
        let mut window_bytes = 0;
        // Files and bytes that are fetched, for the sender.
        let mut wanted = (0u64, 0u64);
        let mut planning = VecDeque::<Planning>::new();
        // Whether the manifest ended or broke off, and its stream if it
        // was read to its end.
        let mut read = false;
        // Whether every target heard of all that was read.
        let mut listed = false;
        let mut read_to_end: Option<(Box<Conn>, u64)> = None;
        let mut looked = Instant::now();

        loop {
            let live = any_live(targets);
            if live {
                for (keep, t) in self.keepers.iter_mut().zip(targets) {
                    if !t.live() {
                        *keep = None;
                    }
                }
            } else {
                feed.listed.store(true, Ordering::Relaxed);
                lock(&feed.queue).clear();
                planning.clear();
                read_to_end = None;
            }
            if looked.elapsed() >= cfg.target_timeout.min(Duration::from_secs(1)) {
                looked = Instant::now();
                drop_stalled(targets, cfg.target_timeout);
                super::write::judge_pace(targets);
            }
            while planning.front().is_some_and(|p| {
                let mut all = p.plans.iter().zip(targets);
                all.all(|(plan, t)| plan.is_some() || !t.live())
            }) && let Some(batch) = planning.pop_front()
            {
                let work = batch.into_work(targets);
                let files = work.len() as u64;
                let bytes: u64 = work.iter().map(|w| w.entry.size - w.from()).sum();
                wanted.0 += files;
                wanted.1 += bytes;
                lock(&feed.queue).extend(work);
                let Some(so_far) = &mut sample else {
                    continue;
                };
                so_far.0 += files;
                so_far.1 += bytes;
                let (files, bytes) = *so_far;
                if files < 2 * SMALL_FILE_STREAMS as u64 {
                    continue;
                }
                sample = None;
                let want = SMALL_FILE_STREAMS.min(cfg.max_streams.max(1));
                if bytes / files < SMALL_FILE && tuner.streams() < want {
                    tuner.restart_at(want);
                    // One is the manifest stream, as above.
                    while self.workers + 1 < want && any_live(targets) {
                        if !self.attach() {
                            tuner.set_actual(self.workers + 1);
                            break;
                        }
                    }
                    window_start = Instant::now();
                    window_bytes = feed.arrived.load(Ordering::Relaxed);
                }
            }
            if read && live && planning.is_empty() {
                feed.listed.store(true, Ordering::Relaxed);
                listed = true;
            }
            if planning.is_empty()
                && let Some((mut conn, skipped)) = read_to_end.take()
            {
                if let Some(gaps) = gaps.take() {
                    ending.missing_frames = gaps.finish();
                }
                ending.sender_skipped = if conn.version >= proto::ISSUES_VERSION {
                    ending.issues.left_out_total
                } else {
                    skipped
                };
                if conn.version >= proto::WANTED_VERSION {
                    let (files, bytes) = wanted;
                    let _ = conn.send(&Msg::Wanted { files, bytes });
                }
                if self.workers < tuner.streams() && live {
                    self.start(*conn);
                    tuner.set_actual(feed.streams.running.load(Ordering::Relaxed));
                } else {
                    let _ = conn.send(&Msg::Bye);
                }
            }
            if self.workers == 0
                && feed.listed.load(Ordering::Relaxed)
                && feed.returning.load(Ordering::Relaxed) == 0
            {
                // A stream that breaks off gives its files back. If the
                // others ran out of work and ended just before that, one
                // more stream fetches them.
                let left = !lock(&feed.queue).is_empty();
                if !(left && live && std::mem::take(&mut self.ended_well) && self.attach()) {
                    break;
                }
            }
            if auto && window_start.elapsed() >= cfg.tune_window {
                let now = feed.arrived.load(Ordering::Relaxed);
                let rate =
                    now.saturating_sub(window_bytes) as f64 / window_start.elapsed().as_secs_f64();
                let action = if lock(&feed.queue).is_empty() || !live {
                    Action::Hold
                } else {
                    tuner.observe(rate)
                };
                match action {
                    Action::Hold => {}
                    Action::Add => {
                        if !self.attach() {
                            tuner.set_actual(feed.streams.running.load(Ordering::Relaxed));
                        }
                    }
                    Action::Remove => {
                        // Never retire the last stream.
                        let _ = feed.streams.target.try_update(
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                            |t| (t > 1).then(|| t - 1),
                        );
                    }
                }
                window_start = Instant::now();
                window_bytes = feed.arrived.load(Ordering::Relaxed);
            }
            let Ok(ev) = rx.recv_timeout(Duration::from_millis(100)) else {
                continue;
            };
            match ev {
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
                    ending.filtered += (before - entries.len()) as u64;
                    let entries = Arc::new(entries);
                    self.tell_all(|| Kept::Batch(Arc::clone(&entries)));
                    planning.push_back(Planning {
                        entries,
                        plans: targets.iter().map(|_| None).collect(),
                    });
                }
                Event::Planned { target, plans } => {
                    // Each target answers batch by batch, in order.
                    if let Some(batch) = planning.iter_mut().find(|b| b.plans[target].is_none()) {
                        batch.plans[target] = Some(plans);
                    }
                }
                Event::EmptyDirs(paths) => self.tell_all(|| Kept::EmptyDirs(paths.clone())),
                Event::Issues {
                    named,
                    left_out,
                    warnings,
                } => {
                    ending.issues =
                        Issues::told(named, left_out, warnings, |path| cfg.filter.wants(path));
                }
                Event::MissingFrames(told) => ending.missing_frames = told,
                Event::ManifestEnd { conn, skipped } => {
                    read = true;
                    read_to_end = Some((conn, skipped));
                }
                Event::ManifestFailed(e) => {
                    read = true;
                    ending.broke_off = Some(e);
                }
                Event::Returned(work) => {
                    if let Some(work) = work {
                        lock(&feed.queue).push_front(work);
                    }
                    feed.returning.fetch_sub(1, Ordering::Relaxed);
                }
                Event::WorkerDone { end } => {
                    self.workers -= 1;
                    match end {
                        StreamEnd::Idle => self.ended_well = true,
                        StreamEnd::Unwanted => {
                            if live {
                                self.attach();
                            }
                        }
                        StreamEnd::Stopped(e) => {
                            self.failed(e);
                            tuner.set_actual(feed.streams.running.load(Ordering::Relaxed));
                        }
                    }
                }
            }
        }
        if !listed {
            // Everybody left before: there may be more to copy.
            ending
                .broke_off
                .get_or_insert_with(|| "nobody wanted the rest".into());
        }
        ending.trouble = self.trouble.unwrap_or_default();
        ending.trouble.lost |= self.lost;
        ending
    }

    fn tell_all(&self, what: impl Fn() -> Kept) {
        for keep in self.keepers.iter().flatten() {
            let _ = keep.send(what());
        }
    }
}

/// Take a target out that got nowhere for `limit` while its writers were at
/// work: the others would wait for it. The last one stays: the system will
/// say sooner or later what is wrong.
fn drop_stalled(targets: &[Shared<'_>], limit: Duration) {
    for t in targets {
        if t.live() && t.stalled(limit) && targets.iter().filter(|t| t.live()).count() > 1 {
            t.leave(Error::TargetLost(format!(
                "it took no data for {} s while the others waited",
                limit.as_secs()
            )));
        }
    }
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

pub(super) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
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

/// The connections of a job, so that a cancel can shut them down while
/// reads wait on them.
///
/// They are shared instead of held as duplicates (`try_clone`): Windows can
/// refuse to shut a duplicate down that was made right after connecting
/// ("not connected"), for as long as it exists, and the read then waited
/// until it timed out.
struct Sockets<'a> {
    open: Mutex<Vec<Arc<TcpStream>>>,
    targets: &'a [Shared<'a>],
}

impl Sockets<'_> {
    fn register(&self, stream: &Arc<TcpStream>) {
        // Looked at with the list locked: a cancel is either seen here or
        // finds the stream in the list.
        let mut open = lock(&self.open);
        if !any_live(self.targets) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        open.push(Arc::clone(stream));
    }

    fn shut_down(&self) {
        for sock in lock(&self.open).iter() {
            let _ = sock.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// How to open one more connection for a job.
struct Dial<'a> {
    addr: SocketAddr,
    job: u64,
    cfg: &'a ReceiveConfig,
    sockets: &'a Sockets<'a>,
}

impl Dial<'_> {
    /// Join the job on a new stream. The socket is registered before the
    /// handshake, so a cancel can interrupt a sender that stalls.
    fn attach(&self) -> Result<Conn> {
        let stream = Conn::dial(self.addr, self.cfg)?;
        self.sockets.register(&stream);
        let mut c = Conn::handshake(stream, self.cfg)?;
        c.send(&Msg::AttachJob { job: self.job })?;
        match c.recv_msg()? {
            Msg::JobOpened { .. } => Ok(c),
            other => Err(Error::Network(format!("attach failed: {other:?}"))),
        }
    }
}

/// Asks the sender for file hashes ([`Compare::Hash`]), on a connection
/// opened on demand.
pub(super) struct SourceHashes<'a> {
    dial: &'a Dial<'a>,
    /// Several targets may ask for the same file; the sender reads it once.
    several: bool,
    #[allow(clippy::type_complexity)]
    state: Mutex<(Option<Conn>, HashMap<FileId, Option<Digest>>)>,
}

impl SourceHashes<'_> {
    /// The hash of a file, by its ID at the sender; `None` if it changed or
    /// cannot be read there.
    pub fn of(&self, file: FileId) -> Result<Option<Digest>> {
        let (conn, known) = &mut *lock(&self.state);
        if let Some(hash) = known.get(&file) {
            return Ok(*hash);
        }
        let conn = match conn {
            Some(c) => c,
            None => conn.insert(self.dial.attach()?),
        };
        let hash = conn.hash_of(file)?;
        if self.several {
            known.insert(file, hash);
        }
        Ok(hash)
    }

    fn close(&self) {
        if let Some(mut c) = lock(&self.state).0.take() {
            let _ = c.send(&Msg::Bye);
        }
    }
}

/// Stops the streams when dropped while armed: nothing more is listed or
/// queued, and reads in progress end.
struct Abandon<'a> {
    feed: &'a Feed,
    sockets: &'a Sockets<'a>,
    armed: bool,
}

impl Drop for Abandon<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.feed.listed.store(true, Ordering::Relaxed);
            lock(&self.feed.queue).clear();
            self.sockets.shut_down();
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

/// The connection's socket, shared with [`Sockets`].
pub(super) struct Socket(Arc<TcpStream>);

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        (&*self.0).read(buf)
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        (&*self.0).write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        (&*self.0).flush()
    }
}

/// One protocol stream to the sender.
pub(super) struct Conn {
    stream: Wire<Socket>,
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
            stream: Wire::new(Socket(stream)),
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
        crate::secure::agree_as_receiver(&mut c.stream, &mut c.fr, c.version, cfg.encrypt)
            .map_err(net)?;
        if crate::auth::authenticates(c.version) {
            let binding = c.stream.binding()?;
            crate::auth::prove_as_receiver(
                &mut c.stream,
                &mut c.fr,
                cfg.key.as_deref(),
                cfg.expect,
                binding.as_ref(),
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

    fn send(&mut self, m: &Msg) -> Result<()> {
        write_msg(&mut self.stream, m).map_err(net)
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
            .read(&mut self.stream)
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

/// Most bytes that arrived and wait to be written, for the whole job: the
/// streams stop reading above that.
const MOST_HELD: u64 = 512 << 20;

/// Why a stream ended.
#[derive(Debug)]
pub(super) enum StreamEnd {
    /// Nothing was left to fetch.
    Idle,
    /// No target wanted the rest of a large file (it can't be written
    /// there, say): another stream takes over instead of reading that.
    Unwanted,
    Stopped(Stop),
}

/// One stream: this thread requests files and receives data; the writers of
/// the targets hash and write it, so network and disks overlap.
fn worker(
    mut conn: Conn,
    lanes: Vec<StreamLane<'_>>,
    feed: &Feed,
    window: u64,
    tx: &mpsc::Sender<Event>,
) {
    let mut net = NetLoop {
        conn: &mut conn,
        window,
        feed,
        tx,
        pool: Pool::new(Arc::clone(&feed.held)),
        lanes,
        inflight: VecDeque::new(),
        active: false,
        retiring: false,
    };
    let end = net.run();
    if !net.retiring {
        // Gone for another reason: it no longer counts either way.
        feed.streams.running.fetch_sub(1, Ordering::Relaxed);
        feed.streams.target.fetch_sub(1, Ordering::Relaxed);
    }
    for l in &net.lanes {
        l.target.progress.streams.fetch_sub(1, Ordering::Relaxed);
        l.lane.close();
    }
    let _ = tx.send(Event::WorkerDone { end });
}

/// A stream's way to one target.
struct StreamLane<'a> {
    index: usize,
    target: &'a Shared<'a>,
    lane: Arc<Lane>,
    /// This stream, for [`Progress::current_files`].
    stream: u64,
    /// The target gets the file being received: its ID in the target's
    /// journal and where it continues.
    file: Option<(FileId, u64)>,
}

impl StreamLane<'_> {
    /// The target gets no more of the open file.
    fn let_go(&mut self) -> Option<(FileId, u64)> {
        self.target.progress.set_current(self.stream, None);
        self.file.take()
    }

    /// Start `work` there, if the target wants it.
    fn open(&mut self, work: &Work) {
        let mut parts = work.parts.as_slice().iter();
        let Some(part) = parts.find(|p| p.target == self.index) else {
            return;
        };
        let file = FileWork {
            entry: ManifestEntry {
                id: part.local,
                ..work.entry.clone()
            },
            resume_at: part.resume_at,
        };
        // Before the writer can say anything about it.
        let progress = &self.target.progress;
        progress.set_current(self.stream, Some(&work.entry.rel_path));
        progress.began(part.local, part.resume_at);
        self.file = Some((part.local, part.resume_at));
        if !self
            .lane
            .push(self.target, part.local, WriteCmd::Open(file))
        {
            progress.gave_back(part.local);
            self.let_go();
        }
    }

    /// Hand over the bytes from `at` on, of which the target may have some.
    fn data(&mut self, block: &Arc<Block>, at: u64, len: u64) {
        let Some((local, from)) = self.file else {
            self.leave_if_out();
            return;
        };
        let end = at + len;
        if end <= from && self.target.live() {
            return;
        }
        let skip = from.saturating_sub(at).min(len);
        let cmd = WriteCmd::Data(Arc::clone(block), skip as usize);
        if self.lane.push(self.target, local, cmd) {
            self.target.progress.received(local, end);
            Progress::add(&self.target.progress.bytes_done, len - skip);
        } else {
            // It failed there, or the target leaves: then the writer keeps
            // what is durable.
            self.lane.push_now(WriteCmd::GiveBack(None));
            self.let_go();
            self.leave_if_out();
        }
    }

    /// Let the writer end once the target takes no more part, so that its
    /// keeper can end too while the others go on.
    fn leave_if_out(&self) {
        if !self.target.live() {
            self.lane.close();
        }
    }
}

struct NetLoop<'a> {
    conn: &'a mut Conn,
    window: u64,
    feed: &'a Feed,
    tx: &'a mpsc::Sender<Event>,
    pool: Arc<Pool>,
    lanes: Vec<StreamLane<'a>>,
    /// Requested files in the order the sender serves them.
    inflight: VecDeque<(u64, Work)>,
    /// Whether the front of `inflight` was opened at the writers.
    active: bool,
    /// Requests no new files; ends once the requested ones are done.
    retiring: bool,
}

impl NetLoop<'_> {
    fn any_live(&self) -> bool {
        self.lanes.iter().any(|l| l.target.live())
    }

    /// The next file that somebody still wants.
    fn next(&self) -> Option<Work> {
        let mut queue = lock(&self.feed.queue);
        loop {
            let work = queue.pop_front()?;
            let live = |p: &&Part| {
                let mut lanes = self.lanes.iter();
                lanes.any(|l| l.index == p.target && l.target.live())
            };
            let parts = work.parts.as_slice().iter().filter(live).copied().collect();
            if let Some(parts) = Parts::new(parts) {
                return Some(Work { parts, ..work });
            }
        }
    }

    fn run(&mut self) -> StreamEnd {
        let mut req = 0u64;
        // Credit the sender holds and has not used. Data arrives in order,
        // so this is exact even when a file is refused halfway.
        let mut outstanding = self.window;
        if let Err(e) = self.conn.send(&Msg::Credit { bytes: self.window }) {
            return self.abort(e);
        }
        let mut got = 0u64;
        loop {
            if !self.retiring && self.feed.streams.try_retire() {
                self.retiring = true;
            }
            while !self.retiring && self.inflight.len() < PREFETCH {
                let Some(work) = self.next() else {
                    break;
                };
                req += 1;
                let read = match work.from() {
                    0 => Msg::Read {
                        req,
                        file: work.entry.id,
                        offset: 0,
                        len: work.entry.size,
                    },
                    offset => Msg::ReadResume {
                        req,
                        file: work.entry.id,
                        offset,
                    },
                };
                self.inflight.push_back((req, work));
                if let Err(e) = self.conn.send(&read) {
                    return self.abort(e);
                }
            }
            let Some((front_req, front)) = self.inflight.front() else {
                self.lanes.iter().for_each(StreamLane::leave_if_out);
                if !self.retiring && !self.feed.listed.load(Ordering::Relaxed) && self.any_live() {
                    // The sender is still scanning; more files may come.
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                let _ = self.conn.send(&Msg::Bye);
                return StreamEnd::Idle;
            };
            let (front_req, remote, size) = (*front_req, front.entry.id, front.entry.size);
            if !self.active {
                got = front.from();
                self.lanes.iter_mut().for_each(|l| l.open(front));
                self.active = true;
            }
            if self.lanes.iter().all(|l| l.file.is_none()) && size - got > self.window {
                // Not worth reading only to throw it away.
                self.give_back();
                return StreamEnd::Unwanted;
            }
            while self.feed.held.load(Ordering::Relaxed) > MOST_HELD && self.any_live() {
                std::thread::sleep(Duration::from_millis(1));
            }
            match self.conn.fr.read(&mut self.conn.stream) {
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
                    // Hand the payload buffer itself to the writers.
                    let buf = self.conn.fr.take_buf(self.pool.buffer());
                    let block = self.pool.block(buf);
                    self.lanes.iter_mut().for_each(|l| l.data(&block, got, n));
                    drop(block);
                    got += n;
                    outstanding -= n;
                    self.conn.got_data = true;
                    Progress::add(&self.feed.arrived, n);
                    if !self.any_live() {
                        return self.abort("cancelled");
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
                    self.finish_front(|| WriteCmd::End(Digest(hash)));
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
                    let Some((_, mut work)) = self.inflight.pop_front() else {
                        unreachable!("it has a front")
                    };
                    self.active = false;
                    work.entry.size = s;
                    work.entry.mtime = mtime;
                    work.again = true;
                    let mut parts = Vec::new();
                    for l in &mut self.lanes {
                        let Some((local, at)) = l.let_go() else {
                            continue;
                        };
                        l.lane.push_now(WriteCmd::Relist(work.entry.clone()));
                        // What was there or arrived of it no longer counts.
                        let progress = &l.target.progress;
                        let less = |n: &AtomicU64, by| n.fetch_sub(by, Ordering::Relaxed);
                        progress.gave_back(local);
                        less(&progress.bytes_done, got.max(at));
                        less(&progress.bytes_skipped, at);
                        Progress::add(&progress.bytes_total, s);
                        less(&progress.bytes_total, size);
                        parts.push(Part {
                            target: l.index,
                            local,
                            resume_at: 0,
                        });
                    }
                    let Some(parts) = Parts::new(parts) else {
                        continue;
                    };
                    work.parts = parts;
                    req += 1;
                    let read = Msg::Read {
                        req,
                        file: remote,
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
                    self.finish_front(|| WriteCmd::Refuse(why.clone(), true));
                }
                Ok(Frame::Control(Msg::Error {
                    req: Some(r), msg, ..
                })) if r == front_req => {
                    self.finish_front(|| WriteCmd::Refuse(format!("sender error: {msg}"), false));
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

    /// Hand the front file's outcome to the writers and move on.
    fn finish_front(&mut self, cmd: impl Fn() -> WriteCmd) {
        self.inflight.pop_front();
        self.active = false;
        for l in &mut self.lanes {
            if let Some((local, _)) = l.let_go() {
                l.target.progress.arrived(local);
                l.lane.push_now(cmd());
            }
        }
    }

    /// Give every requested file back to the queue.
    fn give_back(&mut self) {
        if std::mem::take(&mut self.active)
            && let Some((_, work)) = self.inflight.pop_front()
        {
            // Opened at the writers: they say where it can continue.
            self.feed.returning.fetch_add(1, Ordering::Relaxed);
            let back = Returning::new(work, self.tx.clone());
            for l in &mut self.lanes {
                if l.let_go().is_some() {
                    l.lane.push_now(WriteCmd::GiveBack(Some(Arc::clone(&back))));
                }
            }
        }
        let mut queue = lock(&self.feed.queue);
        for (_, work) in self.inflight.drain(..).rev() {
            queue.push_front(work);
        }
    }

    /// Give every requested file back and stop the stream.
    fn abort(&mut self, why: impl Into<Stop>) -> StreamEnd {
        self.give_back();
        StreamEnd::Stopped(why.into())
    }
}

#[cfg(test)]
#[path = "net_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "targets_tests.rs"]
mod targets_tests;
