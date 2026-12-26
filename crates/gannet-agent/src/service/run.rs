//! A copy at work: one run of the engine for the jobs of all its targets.
//! What they share is read once; how it ended is settled for each job by
//! itself, as soon as it is known.

use std::sync::atomic::AtomicBool;

use gannet_core::Error;
use gannet_core::journal::Journal;
use gannet_core::lifecycle::FileState;
use gannet_core::receiver::{OnConnected, OnEnded, Target, TargetOptions, receive_all};

use super::*;

/// Forget the decisions about files that were copied since. Each was about the
/// file found there then: one that somebody changes later is a new question.
fn forget_used_decisions(path: &Path, journal: &mut SqliteJournal) -> Result<(), String> {
    let mut decisions = load_decisions(path);
    if decisions.is_empty() {
        return Ok(());
    }
    let before = decisions.len();
    for r in journal.records().map_err(|e| e.to_string())? {
        if r.state == FileState::Committed {
            decisions.remove(&r.entry.rel_path);
        }
    }
    if decisions.len() == before {
        return Ok(());
    }
    save_decisions(path, &decisions).map_err(|e| format!("cannot save decisions: {e}"))
}

/// Whether a copy that broke off is tried again by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Again {
    No,
    /// The other PC could not be reached, or the connection to it was lost.
    Sender,
    /// The target went away or got stuck.
    Target,
    /// The target is full: once so many bytes are free.
    Room(u64),
}

/// What the targets of a copy have in common.
pub(super) struct Copying {
    pub inner: Arc<Inner>,
    /// The sender's address, the root there and the path in it.
    pub from: String,
    pub root: String,
    pub sub: String,
    /// The key to show, and the one the sender must have.
    pub key: Option<Arc<LocalKey>>,
    pub expect: Option<[u8; 32]>,
    /// 0: as many as turn out well.
    pub streams: usize,
    pub filter: Filter,
}

/// The files a job keeps in the state folder.
pub(super) struct StateFiles {
    pub journal: PathBuf,
    pub report: PathBuf,
    pub start: PathBuf,
}

impl StateFiles {
    pub fn of(inner: &Inner, key: &str) -> Self {
        let dir = inner.state_dir.join("jobs");
        let file = |suffix: &str| dir.join(format!("{key}{suffix}"));
        Self {
            journal: file(".db"),
            report: file(history::REPORT_SUFFIX),
            start: file(history::JOB_SUFFIX),
        }
    }
}

/// How a job ended, from what the engine says.
fn outcome_of(job: &Job, ended: &gannet_core::Result<ReceiveReport>) -> Outcome {
    let e = match ended {
        Ok(report) => return Outcome::Done(Box::new(report.clone())),
        Err(_) if job.progress.is_cancelled() => return Outcome::Cancelled,
        Err(e) => e,
    };
    let left = || {
        let p = &job.progress;
        let done = p.bytes_done.load(Ordering::Relaxed);
        p.bytes_total.load(Ordering::Relaxed).saturating_sub(done)
    };
    Outcome::Failed {
        why: e.to_string(),
        again: match e {
            Error::ConnectionLost(_) => Again::Sender,
            Error::TargetLost(_) => Again::Target,
            Error::Io(e) if gannet_core::destfs::is_full(e) => Again::Room(left().max(1)),
            _ => Again::No,
        },
    }
}

impl Copying {
    /// Copy to the targets of `jobs` and leave each with its outcome.
    pub fn run(self, jobs: Vec<Arc<Job>>) {
        let now = Instant::now();
        for job in &jobs {
            *lock(&job.started) = now;
            let name = match job.request.sent_item.as_str() {
                "" => Path::new(&job.source)
                    .file_name()
                    .map_or(job.source.clone(), |n| n.to_string_lossy().into_owned()),
                // The source of what was sent is only a token.
                sent => sent.to_owned(),
            };
            job.note("info", format!("Started: {name} to {}", job.dest));
            if jobs.len() > 1 {
                let n = jobs.len();
                job.note("info", format!("Read once for {n} targets"));
            }
        }
        let ends = Ends {
            all: jobs.len(),
            told: Mutex::default(),
        };
        let settled: Vec<AtomicBool> = jobs.iter().map(|_| AtomicBool::new(false)).collect();
        let settle = |i: usize, outcome: Outcome| {
            if !settled[i].swap(true, Ordering::AcqRel) {
                self.settle(&jobs[i], outcome, &ends);
            }
        };
        self.copy(&jobs, &settle);
        if let Some(source) = &jobs[0].served {
            for _ in &jobs {
                AgentService::unserve_local(&self.inner, source);
            }
        }
    }

    /// Run the engine; `settle` is told how it ended for each job.
    fn copy(&self, jobs: &[Arc<Job>], settle: &(impl Fn(usize, Outcome) + Sync)) {
        let fail = |i: usize, why: String| {
            let failed = Outcome::Failed {
                why,
                again: Again::No,
            };
            settle(
                i,
                match jobs[i].progress.is_cancelled() {
                    true => Outcome::Cancelled,
                    false => failed,
                },
            );
        };
        let request = &jobs[0].request;
        let addr = match jobs[0].served {
            Some(_) => resolve(&self.from),
            None => AgentService {
                inner: Arc::clone(&self.inner),
            }
            .reach_sender(jobs, &self.from),
        };
        let addr = match addr {
            Ok(a) => a,
            Err(why) => return (0..jobs.len()).for_each(|i| fail(i, why.clone())),
        };
        // A target that can't be opened fails by itself.
        let mut open = Vec::with_capacity(jobs.len());
        for (i, job) in jobs.iter().enumerate() {
            // Two ways to one folder, such as a path and a share.
            let twin = |(_, other, _): &(usize, &Arc<Job>, Opened)| {
                same_file::is_same_file(&job.folder, &other.folder).unwrap_or(false)
            };
            match self.open(job) {
                Ok(_) if open.iter().any(twin) => {
                    fail(i, "it is the same folder as another target".into());
                }
                Ok(target) => open.push((i, job, target)),
                Err(why) => fail(i, why),
            }
        }
        if open.is_empty() {
            return;
        }
        let several = jobs.len() > 1;
        let metadata = MetaOptions {
            created: request.keep_created,
            attributes: request.keep_attributes,
        };
        let on_network = |job: &Job| gannet_core::sender::is_network_path(&job.folder);
        let cfg = ReceiveConfig {
            whole_drop: jobs[0].served.is_some(),
            streams: self.streams,
            filter: self.filter.clone(),
            compare: if request.compare_hash {
                Compare::Hash
            } else {
                Compare::Metadata
            },
            metadata,
            read_back: request.verify_read_back,
            key: self.key.clone(),
            // A local copy reads from this very agent.
            encrypt: jobs[0].served.is_none() && lock(&self.inner.settings).encrypt,
            on_connected: jobs[0].served.is_none().then(|| {
                let jobs = open
                    .iter()
                    .map(|(_, j, _)| Arc::clone(j))
                    .collect::<Vec<_>>();
                OnConnected(Arc::new(move |encrypted| {
                    if encrypted {
                        for job in &jobs {
                            job.note("info", "The connection is encrypted");
                        }
                    }
                }))
            }),
            // A share as destination: small files write one block at a
            // time, so start with more files in flight (measured over
            // 2.5GbE: 192 MB/s with 2 streams, 267 with 8).
            // A local copy, or a share as destination: small files spend
            // their time waiting on the file system, so start with more
            // in flight.
            start_streams: if self.expect.is_some() || open.iter().any(|(_, j, _)| on_network(j)) {
                8
            } else {
                2
            },
            expect: self
                .expect
                .or_else(|| gannet_api::identity::parse_fingerprint(&request.expect_fingerprint))
                .map_or(
                    gannet_core::auth::Expect::Anyone,
                    gannet_core::auth::Expect::Device,
                ),
            ..Default::default()
        };
        std::thread::scope(|scope| {
            // One that ends before the others is settled at once: it frees
            // its disk and can be resumed. The engine's callback has to be
            // 'static, so it only passes the word on.
            let (tx, rx) = std::sync::mpsc::channel();
            if several {
                scope.spawn(move || {
                    for (i, outcome) in rx {
                        scope.spawn(move || settle(i, outcome));
                    }
                });
            }
            let targets = open
                .iter_mut()
                .map(|(i, job, t)| Target {
                    journal: &mut t.journal,
                    fs: &mut t.fs,
                    sink: &t.sink,
                    options: TargetOptions {
                        on_ended: several.then(|| {
                            let (i, job, tx) = (*i, Arc::clone(job), tx.clone());
                            OnEnded(Arc::new(move |r| {
                                // What was moved waits for the engine to
                                // let go of the originals.
                                if !(job.request.r#move && r.is_ok()) {
                                    let _ = tx.send((i, outcome_of(&job, r)));
                                }
                            }))
                        }),
                        ..self.options(job, on_network(job))
                    },
                })
                .collect();
            drop(tx);
            let remote = Remote {
                addr,
                root: self.root.clone(),
                sub_path: (!self.sub.is_empty()).then(|| self.sub.clone()),
            };
            // (One that is settled already stays so.)
            match receive_all(&remote, targets, &cfg) {
                Ok(ended) => {
                    for ((i, job, _), r) in open.iter().zip(ended) {
                        settle(*i, outcome_of(job, &r));
                    }
                }
                // Nothing ran.
                Err(e) => {
                    let e = Err(e);
                    for (i, job, _) in &open {
                        settle(*i, outcome_of(job, &e));
                    }
                }
            }
        });
    }

    /// Open the journal and the folder of `job`'s target.
    fn open(&self, job: &Job) -> Result<Opened, String> {
        let dest = &job.folder;
        std::fs::create_dir_all(dest)
            .map_err(|e| format!("cannot create {}: {e}", dest.display()))?;
        let journal = StateFiles::of(&self.inner, &job.key).journal;
        if let Some(dir) = journal.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("state dir: {e}"))?;
        }
        let mut journal = SqliteJournal::open(&journal).map_err(|e| e.to_string())?;
        forget_used_decisions(
            &AgentService::decisions_path(&self.inner, &job.key),
            &mut journal,
        )?;
        Ok(Opened {
            journal,
            fs: StdFs::new(dest),
            sink: DirectSink::new(dest, WRITE_BLOCK),
        })
    }

    fn options(&self, job: &Arc<Job>, on_network: bool) -> TargetOptions {
        let decisions = AgentService::decisions_path(&self.inner, &job.key);
        TargetOptions {
            progress: Some(Arc::clone(&job.progress)),
            on_conflict: job.on_conflict,
            decisions: load_decisions(&decisions)
                .into_iter()
                .filter_map(|(path, p)| Some((path, p.parse().ok()?)))
                .collect(),
            // Each resume point flushes the file; over a share that stalls
            // the writes (a 2 GiB file: 165 MB/s with a point every 256
            // MiB, 232 without). There the point made every few seconds
            // (`ReceiveConfig::checkpoint_after`) mostly comes first.
            checkpoint_every: Some(if on_network { 2 << 30 } else { 256 << 20 }),
            on_finished: Some({
                let job = Arc::clone(job);
                OnFinished(Arc::new(move |f| {
                    let line = lock(&job.file_log).finished(f, Instant::now());
                    if let Some(line) = line {
                        job.note("info", line);
                    }
                }))
            }),
            on_ended: None,
        }
    }

    /// `job` ended with `outcome`: do what is left to do, write its report
    /// and let the next job on its disk start.
    fn settle(&self, job: &Arc<Job>, outcome: Outcome, ends: &Ends) {
        let inner = &self.inner;
        let files = StateFiles::of(inner, &job.key);
        let dest = &job.folder;
        // Before a move deletes anything. Whoever cancels or pauses now
        // gets that: the next run finds all files in place, and saves the
        // list then.
        let outcome = match outcome {
            Outcome::Done(r)
                if job.request.save_checksums
                    && !save_list(job, &r, dest, &files.journal, self.filter.clone()) =>
            {
                Outcome::Cancelled
            }
            o => o,
        };
        let outcome = match outcome {
            Outcome::Cancelled if job.pausing.load(Ordering::Relaxed) => Outcome::Paused,
            o => o,
        };
        // A move: the originals go once their copies are verified, at every
        // target.
        if let (Outcome::Done(report), Some(source), true) =
            (&outcome, &job.served, job.request.r#move)
        {
            let clean = report.failed.is_empty() && report.flagged.is_empty();
            let several = !job.request.group.is_empty();
            let moved = if several && !(clean && report.conflicts.is_empty()) {
                job.note(
                    "warn",
                    "This target does not have all files, so the originals stay",
                );
                None
            } else if clean {
                let moved = inner.move_ends(job, source, report);
                if moved.is_none() {
                    job.note(
                        "info",
                        "The originals stay until all targets have their copies",
                    );
                }
                moved
            } else {
                Some(crate::moving::Moved::kept_all(
                    source,
                    "some files failed or changed during the copy; nothing was deleted",
                ))
            };
            *lock(&job.moved) = moved;
        }
        let elapsed = job.elapsed_ms();
        job.note_end(&outcome, elapsed);
        let failure = outcome.failure();
        if let Some(why) = &failure {
            inner.on_error.report(&format!(
                "gannet job {} ({} -> {}) failed: {why}",
                job.id, job.source, job.dest
            ));
        }
        let stopped_by_agent =
            matches!(outcome, Outcome::Cancelled) && inner.stopping.load(Ordering::Relaxed);
        // The report is in place before clients see the job as ended.
        // A job the stopping agent cancelled writes none: it stays
        // interrupted, and the next start continues it.
        if !stopped_by_agent && report::write(&files.report, &job.report(&outcome, elapsed)).is_ok()
        {
            *lock(&job.report_path) = Some(files.report.display().to_string());
        }
        // A drop that failed to copy can be accepted again.
        if let (Some(why), Some(token), Some(drops)) = (
            &failure,
            gannet_core::proto::drop_token(&job.request.root),
            &inner.drops,
        ) {
            let peer = gannet_api::identity::parse_fingerprint(&job.request.expect_fingerprint);
            drops.copy_failed(token, peer, why);
        }
        // A drop copied completely: the PC that offered it may forget it.
        if let (Outcome::Done(report), Some(token), Some(drops)) = (
            &outcome,
            gannet_core::proto::drop_token(&job.request.root),
            &inner.drops,
        ) && report.failed.is_empty()
            && report.flagged.is_empty()
            && let Some(addr) = job.sender_addr()
        {
            let peer = gannet_api::identity::parse_fingerprint(&job.request.expect_fingerprint);
            drops.copied(addr, token, peer);
        }
        if let Some(end) = ends.add(outcome.told()) {
            tell_the_sender(inner, job, end);
        }
        {
            let mut slot = lock(&job.outcome);
            job.ended_ms.store(elapsed, Ordering::Relaxed);
            *slot = Some(outcome);
        }
        inner.launch_next();
    }
}

struct Opened {
    journal: SqliteJournal,
    fs: StdFs,
    sink: DirectSink,
}

/// How the copy ended for each of its targets. The PC it copied from knows
/// one copy and is told the worst, once.
struct Ends {
    all: usize,
    told: Mutex<Vec<Option<CopyEnd>>>,
}

impl Ends {
    /// One more target ended; what to tell if it was the last.
    fn add(&self, end: Option<CopyEnd>) -> Option<CopyEnd> {
        let mut told = lock(&self.told);
        told.push(end);
        if told.len() < self.all {
            return None;
        }
        // Not told while it is tried again.
        let ends: Vec<CopyEnd> = std::mem::take(&mut *told)
            .into_iter()
            .collect::<Option<_>>()?;
        ends.into_iter().max_by_key(|e| match e {
            CopyEnd::Done => (0, 0),
            CopyEnd::Problems(n) => (1, *n),
            CopyEnd::Unfinished => (2, 0),
            CopyEnd::Failed => (3, 0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sender_is_told_the_worst_end_once() {
        let ends = |list: &[Option<CopyEnd>]| {
            let ends = Ends {
                all: list.len(),
                told: Mutex::default(),
            };
            let (last, first) = list.split_last().unwrap();
            for e in first {
                assert_eq!(ends.add(*e), None);
            }
            ends.add(*last)
        };
        use CopyEnd::{Done, Failed, Problems, Unfinished};
        assert_eq!(ends(&[Some(Done)]), Some(Done));
        assert_eq!(ends(&[Some(Failed), Some(Done)]), Some(Failed));
        assert_eq!(
            ends(&[Some(Problems(2)), Some(Problems(5)), Some(Done)]),
            Some(Problems(5))
        );
        assert_eq!(ends(&[Some(Unfinished), Some(Done)]), Some(Unfinished));
        assert_eq!(ends(&[None, Some(Done)]), None);
    }
}
