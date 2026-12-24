//! The writing side of a job: each block that arrives on a stream goes to
//! every target that wants it, and each target hashes and writes it on a
//! thread of its own (one per stream and target).
//!
//! The block itself is shared, not copied. The queues between a stream and
//! its writers are short, so the slowest target sets the pace. A target
//! that can take no more (full, unplugged, out of reach, or stuck while the
//! others wait) leaves the job; the others go on.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

use super::keep::{FileWork, Kept, Returning, Written};
use super::net::{Progress, lock};
use super::sink::{PartialSink, PartialWriter};
use crate::hash::{Digest, Hasher};
use crate::manifest::{FileId, ManifestEntry};
use crate::{Error, destfs};

/// Blocks queued between a stream and each of its writers.
const WRITE_QUEUE: usize = 8;

/// Flushing may take this many times as long as other steps: it writes out
/// what a disk or server has cached.
const FLUSH_FACTOR: u32 = 10;

/// Streams waited this long for one target lately, in µs, all together: it is
/// slow enough to say so.
const SLOW_WAIT: u64 = 400_000;

/// This many files in a row that could not be written: the target is no
/// longer fit for the rest.
const MOST_FAILURES: u32 = 32;

/// When a writer makes a file's `.partial` durable, and whether it reads
/// finished files back.
#[derive(Debug, Clone, Copy)]
pub(super) struct Checkpoints {
    /// Files at least this large: every `every` bytes.
    pub min: u64,
    pub every: u64,
    /// Files of any size: once this long has passed since the last time.
    pub after: Duration,
    /// Read each finished file back from disk.
    pub read_back: bool,
}

/// What everyone working for one target knows about it.
pub(super) struct Shared<'a> {
    pub sink: &'a dyn PartialSink,
    pub progress: Arc<Progress>,
    ckpt: Checkpoints,
    /// Why the target left the job, and whether it did.
    why_out: Mutex<Option<Error>>,
    out: AtomicBool,
    /// Files in a row that could not be written.
    failures: AtomicU32,
    /// When a writer last got anywhere, in ms since `since`.
    since: Instant,
    beat: AtomicU64,
    /// Writers at work now, and those of them that are flushing.
    busy: AtomicU32,
    flushing: AtomicU32,
    lanes: Mutex<Vec<Weak<Lane>>>,
    /// How long streams waited for its writers, in µs, and how it compares
    /// (see [`judge_pace`]).
    waited: AtomicU64,
    score: AtomicU64,
}

/// Mark the one target that the others wait for, if there is one. Called
/// about every second: what happened lately counts most.
pub(super) fn judge_pace(targets: &[Shared<'_>]) {
    let scores: Vec<u64> = targets
        .iter()
        .map(|t| {
            let new = t.waited.swap(0, Ordering::Relaxed);
            let score = t.score.load(Ordering::Relaxed) / 2 + new;
            t.score.store(score, Ordering::Relaxed);
            if t.live() { score } else { 0 }
        })
        .collect();
    let several = targets.iter().filter(|t| t.live()).count() > 1;
    for (n, t) in targets.iter().enumerate() {
        let others = scores.iter().enumerate().filter(|(i, _)| *i != n);
        let next = others.map(|(_, s)| *s).max().unwrap_or(0);
        let slowest = several && scores[n] >= SLOW_WAIT && scores[n] / 3 > next;
        t.progress.sets_pace.store(slowest, Ordering::Relaxed);
    }
}

impl<'a> Shared<'a> {
    pub fn new(sink: &'a dyn PartialSink, progress: Arc<Progress>, ckpt: Checkpoints) -> Self {
        Self {
            sink,
            progress,
            ckpt,
            why_out: Mutex::default(),
            out: AtomicBool::new(false),
            failures: AtomicU32::new(0),
            since: Instant::now(),
            beat: AtomicU64::new(0),
            busy: AtomicU32::new(0),
            flushing: AtomicU32::new(0),
            lanes: Mutex::default(),
            waited: AtomicU64::new(0),
            score: AtomicU64::new(0),
        }
    }

    /// Still part of the job: it neither left nor was cancelled.
    pub fn live(&self) -> bool {
        !self.is_out() && !self.progress.is_cancelled()
    }

    pub fn is_out(&self) -> bool {
        self.out.load(Ordering::Acquire)
    }

    /// Take no further part, for the first reason given. What is queued for
    /// the target is dropped, so that nobody waits for it; a writer stuck
    /// in the system notices when it returns.
    pub fn leave(&self, why: Error) {
        lock(&self.why_out).get_or_insert(why);
        self.out.store(true, Ordering::Release);
        let lanes: Vec<_> = lock(&self.lanes).iter().filter_map(Weak::upgrade).collect();
        lanes.iter().for_each(|l| l.clear());
    }

    /// Why the target left, if it did.
    pub fn take_why(&self) -> Option<Error> {
        lock(&self.why_out).take()
    }

    /// Takes the target out if the thread that holds this panics: the
    /// others would wait for it for ever.
    pub fn out_on_panic(&self) -> OutOnPanic<'_> {
        OutOnPanic {
            leave: Box::new(|| self.leave(Error::Io(io::Error::other("a thread panicked")))),
        }
    }

    /// A queue for one more stream.
    pub fn lane(&self) -> Arc<Lane> {
        let lane = Arc::new(Lane::default());
        {
            let mut lanes = lock(&self.lanes);
            lanes.retain(|l| l.strong_count() > 0);
            lanes.push(Arc::downgrade(&lane));
        }
        // Left just now: `leave` may have missed this one.
        if self.is_out() {
            lane.clear();
        }
        lane
    }

    /// A writer got somewhere.
    fn touch(&self) {
        let now = u64::try_from(self.since.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.beat.store(now, Ordering::Relaxed);
    }

    /// Whether its writers are at work but none got anywhere for `limit`
    /// (longer while one flushes).
    pub fn stalled(&self, limit: Duration) -> bool {
        if self.busy.load(Ordering::Acquire) == 0 {
            return false;
        }
        let limit = if self.flushing.load(Ordering::Relaxed) > 0 {
            limit * FLUSH_FACTOR
        } else {
            limit
        };
        let beat = Duration::from_millis(self.beat.load(Ordering::Relaxed));
        self.since.elapsed().saturating_sub(beat) > limit
    }

    fn at_work(&self) -> Counted<'_> {
        self.touch();
        Counted::new(&self.busy)
    }

    /// `what` failed with `e` for one file. Decides whether that is about
    /// the file only (`false`) or the target can take no more (`true`).
    fn cannot_go_on(&self, what: &str, e: &io::Error) -> bool {
        let row = self.failures.fetch_add(1, Ordering::Relaxed) + 1;
        let why = if destfs::is_full(e) {
            Error::Io(e.raw_os_error().map_or_else(
                || io::Error::new(e.kind(), e.to_string()),
                io::Error::from_raw_os_error,
            ))
        } else if destfs::is_gone(e) || self.sink.reachable().is_err() {
            Error::TargetLost(format!("{what}: {e}"))
        } else if row >= MOST_FAILURES {
            Error::Io(io::Error::other(format!(
                "{row} files in a row could not be written, the last one: {what}: {e}"
            )))
        } else {
            return false;
        };
        self.leave(why);
        true
    }
}

/// See [`Shared::out_on_panic`].
pub(super) struct OutOnPanic<'a> {
    leave: Box<dyn Fn() + 'a>,
}

impl Drop for OutOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            (self.leave)();
        }
    }
}

/// Counts one more while it lives.
struct Counted<'a>(&'a AtomicU32);

impl<'a> Counted<'a> {
    fn new(n: &'a AtomicU32) -> Self {
        n.fetch_add(1, Ordering::AcqRel);
        Self(n)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Buffers of one stream, used again and again, and how many bytes all
/// streams of the job hold.
#[derive(Default)]
pub(super) struct Pool {
    free: Mutex<Vec<Vec<u8>>>,
    held: Arc<AtomicU64>,
}

impl Pool {
    pub fn new(held: Arc<AtomicU64>) -> Arc<Self> {
        Arc::new(Self {
            free: Mutex::default(),
            held,
        })
    }

    /// An emptied buffer, if there is one.
    pub fn buffer(&self) -> Vec<u8> {
        lock(&self.free).pop().unwrap_or_default()
    }

    /// `buf` as a block to hand to the writers.
    pub fn block(self: &Arc<Self>, buf: Vec<u8>) -> Arc<Block> {
        self.held.fetch_add(buf.len() as u64, Ordering::Relaxed);
        Arc::new(Block {
            buf,
            pool: Arc::clone(self),
        })
    }
}

/// Bytes that arrived, shared by the writers of all targets. The last one
/// done with them gives the buffer back.
pub(super) struct Block {
    buf: Vec<u8>,
    pool: Arc<Pool>,
}

impl Drop for Block {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.buf);
        self.pool
            .held
            .fetch_sub(buf.len() as u64, Ordering::Relaxed);
        lock(&self.pool.free).push(buf);
    }
}

/// Stream → one of its writers.
pub(super) enum WriteCmd {
    /// Start (or continue) the `.partial` of this file.
    Open(FileWork),
    /// Next bytes of the open file: the block from this offset on.
    Data(Arc<Block>, usize),
    /// The sender finished the file with this hash.
    End(Digest),
    /// The sender refused the file; `true` if the source changed.
    Refuse(String, bool),
    /// The source is not as listed: the open file starts over, as this.
    Relist(ManifestEntry),
    /// The stream broke or the target leaves: close the open file and give
    /// it back, to be fetched again if there is somebody to tell.
    GiveBack(Option<Arc<Returning>>),
}

/// The queue between a stream and its writer for one target.
#[derive(Default)]
pub(super) struct Lane {
    state: Mutex<LaneState>,
    changed: Condvar,
}

#[derive(Default)]
struct LaneState {
    queue: VecDeque<WriteCmd>,
    /// Nothing more comes; the writer ends once the queue is empty.
    closed: bool,
    /// Writing this file failed: the target wants no more of it.
    failed: Option<FileId>,
}

impl Lane {
    /// Queue `cmd` for `file`, waiting for room. `false` if the target
    /// wants no more of that file, or left.
    pub fn push(&self, target: &Shared<'_>, file: FileId, cmd: WriteCmd) -> bool {
        let mut s = lock(&self.state);
        loop {
            if s.closed || s.failed == Some(file) || !target.live() {
                return false;
            }
            if s.queue.len() < WRITE_QUEUE {
                break;
            }
            // Looks now and then whether the target was cancelled.
            let since = Instant::now();
            s = self
                .changed
                .wait_timeout(s, Duration::from_millis(100))
                .unwrap_or_else(|p| p.into_inner())
                .0;
            let waited = u64::try_from(since.elapsed().as_micros()).unwrap_or(0);
            target.waited.fetch_add(waited, Ordering::Relaxed);
        }
        s.queue.push_back(cmd);
        drop(s);
        self.changed.notify_one();
        true
    }

    /// Queue `cmd` without waiting for room: what ends a file must reach
    /// the writer also when that is slow, and takes no memory.
    pub fn push_now(&self, cmd: WriteCmd) {
        let mut s = lock(&self.state);
        if !s.closed {
            s.queue.push_back(cmd);
            drop(s);
            self.changed.notify_one();
        }
    }

    /// Nothing more comes; what is queued is still written.
    pub fn close(&self) {
        lock(&self.state).closed = true;
        self.changed.notify_all();
    }

    /// Nothing more comes, and what is queued is dropped.
    fn clear(&self) {
        let queue = {
            let mut s = lock(&self.state);
            s.closed = true;
            std::mem::take(&mut s.queue)
        };
        self.changed.notify_all();
        drop(queue);
    }

    fn failed(&self, file: FileId) {
        lock(&self.state).failed = Some(file);
        self.changed.notify_all();
    }

    fn pop(&self) -> Option<WriteCmd> {
        let mut s = lock(&self.state);
        loop {
            if let Some(cmd) = s.queue.pop_front() {
                drop(s);
                self.changed.notify_one();
                return Some(cmd);
            }
            if s.closed {
                return None;
            }
            s = self.changed.wait(s).unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// The file a writer has open.
struct OpenFile {
    file: FileWork,
    writer: Box<dyn PartialWriter>,
    hasher: Hasher,
    /// Bytes written, with those there before.
    written: u64,
    /// Where the next checkpoint is due, for a large file.
    next_ckpt: u64,
    /// When the last one was made (or the file opened), and where.
    last_ckpt: (Instant, u64),
}

/// What could not be done with a file, and why.
type Trouble = (&'static str, io::Error);

impl OpenFile {
    fn open(target: &Shared<'_>, file: &FileWork) -> Result<Self, Trouble> {
        let partial = file.entry.partial_path();
        let mut hasher = Hasher::default();
        let (size, at) = (file.entry.size, file.resume_at);
        let writer = if at > 0 {
            target
                .sink
                .resume(&partial, size, at, &mut hasher, &mut |_| target.touch())
                .map_err(|e| ("cannot continue partial", e))?
        } else {
            target
                .sink
                .create(&partial, size)
                .map_err(|e| ("cannot create partial", e))?
        };
        let mut open = Self {
            file: file.clone(),
            writer,
            hasher,
            written: at,
            next_ckpt: u64::MAX,
            last_ckpt: (Instant::now(), at),
        };
        if size >= target.ckpt.min {
            open.next_ckpt = open.ckpt_after(target.ckpt.every);
        }
        Ok(open)
    }

    fn ckpt_after(&self, every: u64) -> u64 {
        (self.written / every + 1).saturating_mul(every)
    }

    /// Write `data`; returns a point to continue from, if one was made.
    fn write(&mut self, target: &Shared<'_>, data: &[u8]) -> Result<Option<u64>, Trouble> {
        self.hasher.update(data);
        self.written += data.len() as u64;
        self.writer.write(data).map_err(|e| ("write failed", e))?;
        let (when, before) = self.last_ckpt;
        let due = self.written >= self.next_ckpt || when.elapsed() >= target.ckpt.after;
        if !due || self.written >= self.file.entry.size {
            return Ok(None);
        }
        if self.next_ckpt != u64::MAX {
            self.next_ckpt = self.ckpt_after(target.ckpt.every);
        }
        let _flushing = Counted::new(&target.flushing);
        let offset = self.writer.checkpoint().map_err(|e| ("sync failed", e))?;
        self.last_ckpt = (Instant::now(), offset.max(before));
        Ok((offset > before).then_some(offset))
    }

    /// All of it arrived: make it whole and, if asked, read it back.
    fn finish(self, target: &Shared<'_>, expected: Digest) -> Result<Written, Trouble> {
        let len = {
            let _flushing = Counted::new(&target.flushing);
            self.writer.finish().map_err(|e| ("sync failed", e))?
        };
        target.touch();
        target.failures.store(0, Ordering::Relaxed);
        let got = self.hasher.finish();
        let file = self.file;
        // Only worth reading back what arrived intact.
        let on_disk = (target.ckpt.read_back && got == expected).then(|| {
            let mut read = |n| {
                target.touch();
                target.progress.read_back(file.entry.id, n);
            };
            target
                .sink
                .read_back(&file.entry.partial_path(), &mut read)
                .map(|(_, d)| d)
                .map_err(|e| e.to_string())
        });
        Ok(Written {
            file,
            expected,
            got,
            len,
            on_disk,
        })
    }
}

/// Writer of one stream for one target: one `.partial` at a time, in the
/// order they come. Reports each file to the target's keeper once it is
/// closed.
pub(super) fn write_loop(target: &Shared<'_>, lane: &Lane, keep: &mpsc::Sender<Kept>) {
    let _guard = target.out_on_panic();
    // Without a keeper the target left; nobody needs to hear it.
    let tell = |k: Kept| {
        let _ = keep.send(k);
    };
    let fail = |file: FileWork, (what, e): Trouble| {
        lane.failed(file.entry.id);
        tell(if target.cannot_go_on(what, &e) {
            // Not this file's fault: it stays to be copied.
            Kept::Back { file, to: None }
        } else {
            Kept::Refused {
                file,
                reason: format!("{what}: {e}"),
                flag: false,
            }
        });
    };
    let mut cur: Option<OpenFile> = None;
    while let Some(cmd) = lane.pop() {
        let _at_work = target.at_work();
        match cmd {
            WriteCmd::Open(file) => match OpenFile::open(target, &file) {
                Ok(open) => cur = Some(open),
                Err(trouble) => fail(file, trouble),
            },
            WriteCmd::Data(block, from) => {
                let Some(open) = &mut cur else {
                    continue;
                };
                match open.write(target, &block.buf[from..]) {
                    Ok(None) => {}
                    Ok(Some(offset)) => tell(Kept::Checkpoint {
                        file: open.file.entry.id,
                        offset,
                    }),
                    Err(trouble) => {
                        if let Some(OpenFile { file, writer, .. }) = cur.take() {
                            drop(writer);
                            fail(file, trouble);
                        }
                    }
                }
            }
            WriteCmd::End(expected) => {
                let Some(open) = cur.take() else {
                    continue;
                };
                let file = open.file.clone();
                let (id, size) = (file.entry.id, file.entry.size);
                let read_back = target.ckpt.read_back;
                if read_back {
                    target
                        .progress
                        .bytes_to_read_back
                        .fetch_add(size, Ordering::Relaxed);
                }
                let done = open.finish(target, expected);
                // Also when it was not worth reading or could not be read:
                // nothing of it is left to read back.
                if read_back {
                    target.progress.read_back(id, size);
                }
                match done {
                    Ok(written) => tell(Kept::Written(written)),
                    Err(trouble) => fail(file, trouble),
                }
            }
            WriteCmd::Refuse(reason, flag) => {
                if let Some(OpenFile { file, writer, .. }) = cur.take() {
                    drop(writer);
                    tell(Kept::Refused { file, reason, flag });
                }
            }
            WriteCmd::Relist(entry) => {
                if let Some(OpenFile { file, writer, .. }) = cur.take() {
                    drop(writer);
                    tell(Kept::Relisted(ManifestEntry {
                        id: file.entry.id,
                        ..entry
                    }));
                }
            }
            WriteCmd::GiveBack(to) => {
                if let Some(OpenFile { file, writer, .. }) = cur.take() {
                    drop(writer);
                    tell(Kept::Back { file, to });
                }
            }
        }
    }
    // The target left halfway through a file.
    if let Some(OpenFile { file, writer, .. }) = cur {
        drop(writer);
        tell(Kept::Back { file, to: None });
    }
}
