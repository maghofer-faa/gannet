//! Copies to several targets at once: real senders on loopback, with
//! targets that are folders or simulated disks that fail, fill up, hang,
//! disappear or lose power.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::net::TcpListener;
use std::path::PathBuf;

use super::*;
use crate::conflict::ConflictPolicy;
use crate::destfs::StdFs;
use crate::hash::Hasher;
use crate::journal::{MemJournal, SqliteJournal};
use crate::lifecycle::FileState;
use crate::manifest::{PARTIAL_SUFFIX, UnixNanos};
use crate::receiver::sink::{DirectSink, PartialWriter};
use crate::scan::join_rel;
use crate::sender::{Sender, SenderConfig};
use crate::sim::{CrashKind, CrashPlan, SimFs, SimJournal};

/// A source of files by path, served on loopback.
struct Source {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    sender: Arc<Sender>,
    remote: Remote,
    files: BTreeMap<String, Vec<u8>>,
}

/// Different for every path, so that a mix-up shows.
fn content(path: &str, len: usize) -> Vec<u8> {
    let mut x = path.bytes().fold(0xcbf2_9ce4_8422_2325u64, |a, b| {
        (a ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect()
}

impl Source {
    fn new(files: &[(&str, usize)]) -> Self {
        let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let dir = tmp.path().join("src");
        let files: BTreeMap<_, _> = files
            .iter()
            .map(|(path, len)| (path.to_string(), content(path, *len)))
            .collect();
        for (path, data) in &files {
            let p = join_rel(&dir, path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, data).unwrap();
        }
        let mut cfg = SenderConfig {
            chunk: 16 << 10,
            manifest_batch: 7,
            ..Default::default()
        };
        cfg.exports.insert("src".into(), dir.clone());
        let sender = Sender::new(cfg);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let serving = Arc::clone(&sender);
        std::thread::spawn(move || serving.listen(listener));
        Self {
            _tmp: tmp,
            dir,
            sender,
            remote: Remote {
                addr,
                root: "src".into(),
                sub_path: None,
            },
            files,
        }
    }

    fn target(&self, name: &str) -> PathBuf {
        let dir = self.dir.with_file_name(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Bytes the sender read for its last job, once that ended.
    fn sent(&self, jobs: usize) -> u64 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let list = self.sender.outbound();
            if list.len() == jobs && list.iter().all(|j| j.ended) {
                return list.last().unwrap().bytes_sent;
            }
            assert!(Instant::now() < deadline, "{list:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn total(&self) -> u64 {
        self.files.values().map(|d| d.len() as u64).sum()
    }
}

type MakeError = fn() -> io::Error;

/// How a target misbehaves.
#[derive(Default)]
struct Fault {
    /// Files (by the start of their path) that cannot be written, and the
    /// error.
    bad: Option<(&'static str, MakeError)>,
    /// Writing hangs while set.
    hang: AtomicBool,
    /// The target is no longer there.
    unplugged: AtomicBool,
}

/// A folder as a target, with its journal.
struct Folder {
    dir: PathBuf,
    journal: MemJournal,
    fs: StdFs,
    sink: FaultySink,
    options: TargetOptions,
}

struct FaultySink {
    inner: DirectSink,
    fault: Arc<Fault>,
}

struct FaultyWriter {
    inner: Box<dyn PartialWriter>,
    fault: Arc<Fault>,
    bad: Option<MakeError>,
}

impl PartialWriter for FaultyWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        while self.fault.hang.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
        if self.fault.unplugged.load(Ordering::Relaxed) {
            return Err(io::Error::other("no such device (test)"));
        }
        match self.bad {
            Some(e) => Err(e()),
            None => self.inner.write(data),
        }
    }
    fn checkpoint(&mut self) -> io::Result<u64> {
        self.inner.checkpoint()
    }
    fn finish(self: Box<Self>) -> io::Result<u64> {
        self.inner.finish()
    }
}

impl FaultySink {
    fn wrap(&self, rel: &str, inner: Box<dyn PartialWriter>) -> Box<dyn PartialWriter> {
        Box::new(FaultyWriter {
            inner,
            fault: Arc::clone(&self.fault),
            bad: self
                .fault
                .bad
                .and_then(|(path, e)| rel.starts_with(path).then_some(e)),
        })
    }
}

impl PartialSink for FaultySink {
    fn create(&self, rel: &str, size: u64) -> io::Result<Box<dyn PartialWriter>> {
        Ok(self.wrap(rel, self.inner.create(rel, size)?))
    }
    fn resume(
        &self,
        rel: &str,
        size: u64,
        at: u64,
        hasher: &mut Hasher,
        read: &mut dyn FnMut(u64),
    ) -> io::Result<Box<dyn PartialWriter>> {
        Ok(self.wrap(rel, self.inner.resume(rel, size, at, hasher, read)?))
    }
    fn read_back(&self, rel: &str, read: &mut dyn FnMut(u64)) -> io::Result<(u64, Digest)> {
        self.inner.read_back(rel, read)
    }
    fn reachable(&self) -> io::Result<()> {
        if self.fault.unplugged.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(())
    }
}

impl Folder {
    fn new(src: &Source, name: &str) -> Self {
        Self::faulty(src, name, Fault::default())
    }

    fn faulty(src: &Source, name: &str, fault: Fault) -> Self {
        let dir = src.target(name);
        Self {
            journal: MemJournal::default(),
            fs: StdFs::new(&dir),
            sink: FaultySink {
                inner: DirectSink::new(&dir, 8192),
                fault: Arc::new(fault),
            },
            options: TargetOptions {
                progress: Some(Arc::default()),
                ..Default::default()
            },
            dir,
        }
    }

    fn progress(&self) -> &Arc<Progress> {
        self.options.progress.as_ref().unwrap()
    }

    /// Ready for another run.
    fn again(&mut self) {
        self.options.progress = Some(Arc::default());
        self.sink.fault = Arc::default();
    }

    fn files(&self) -> BTreeMap<String, Vec<u8>> {
        let listed = crate::scan::scan(&self.dir).unwrap();
        assert!(listed.issues.is_empty(), "leftovers: {:?}", listed.issues);
        listed
            .entries
            .iter()
            .map(|e| {
                let data = fs::read(join_rel(&self.dir, &e.rel_path)).unwrap();
                (e.rel_path.clone(), data)
            })
            .collect()
    }

    /// No file has its real name without being complete.
    fn assert_only_whole_files(&self, src: &Source) {
        let mut dirs = vec![self.dir.clone()];
        while let Some(dir) = dirs.pop() {
            for e in fs::read_dir(dir).unwrap().flatten() {
                let path = e.path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let rel = path.strip_prefix(&self.dir).unwrap();
                let rel = rel.to_string_lossy().replace('\\', "/");
                if !rel.ends_with(PARTIAL_SUFFIX) {
                    assert!(fs::read(&path).unwrap() == src.files[&rel], "{rel}");
                }
            }
        }
    }
}

fn config() -> ReceiveConfig {
    ReceiveConfig {
        streams: 2,
        window: 40_000,
        resume_min: 50_000,
        checkpoint_every: 65_536,
        ..Default::default()
    }
}

fn run(
    src: &Source,
    targets: &mut [&mut Folder],
    cfg: &ReceiveConfig,
) -> Vec<Result<ReceiveReport>> {
    let targets = targets
        .iter_mut()
        .map(|t| Target {
            journal: &mut t.journal,
            fs: &mut t.fs,
            sink: &t.sink,
            options: t.options.clone(),
        })
        .collect();
    receive_all(&src.remote, targets, cfg).unwrap()
}

fn some_files() -> Vec<(String, usize)> {
    let mut files: Vec<_> = (0..40)
        .map(|i| (format!("reel{}/f_{i:04}.dpx", i % 3), 3000 + i * 371))
        .collect();
    files.push(("big.mov".into(), 700_000));
    files.push(("empty.txt".into(), 0));
    files
}

fn source_of(files: &[(String, usize)]) -> Source {
    let files: Vec<_> = files.iter().map(|(p, l)| (p.as_str(), *l)).collect();
    Source::new(&files)
}

#[test]
fn every_target_gets_all_and_the_source_is_read_once() {
    let src = source_of(&some_files());
    let (mut a, mut b, mut c) = (
        Folder::new(&src, "a"),
        Folder::new(&src, "b"),
        Folder::new(&src, "c"),
    );
    let cfg = ReceiveConfig {
        read_back: true,
        ..config()
    };
    for r in run(&src, &mut [&mut a, &mut b, &mut c], &cfg) {
        let r = r.unwrap();
        assert_eq!((r.verified, r.read_back, r.bytes), (42, 42, src.total()));
    }
    assert_eq!(src.sent(1), src.total());
    for t in [&a, &b, &c] {
        assert_eq!(t.files(), src.files);
        let p = t.progress();
        let get = |n: &AtomicU64| n.load(Ordering::Relaxed);
        assert_eq!((get(&p.files_done), get(&p.files_total)), (42, 42));
        assert_eq!(get(&p.bytes_done), src.total());
        assert_eq!(get(&p.bytes_read_back), src.total());
        assert_eq!((get(&p.streams), p.current_files().len()), (0, 0));
        assert_eq!(p.activity().ended.len(), 42);
    }
    // Again: nothing is read.
    for t in [&mut a, &mut b, &mut c] {
        t.again();
    }
    for r in run(&src, &mut [&mut a, &mut b, &mut c], &cfg) {
        let r = r.unwrap();
        assert_eq!((r.verified, r.skipped), (0, 42));
    }
    assert_eq!(src.sent(2), 0);
}

#[test]
fn a_file_is_read_only_if_a_target_lacks_it() {
    let src = source_of(&some_files());
    let (mut a, mut b) = (Folder::new(&src, "a"), Folder::new(&src, "b"));
    for r in run(&src, &mut [&mut a, &mut b], &config()) {
        r.unwrap();
    }
    // Each lost another one, and one is gone from both.
    let lost = ["reel0/f_0003.dpx", "reel1/f_0004.dpx", "reel2/f_0005.dpx"];
    fs::remove_file(join_rel(&a.dir, lost[0])).unwrap();
    fs::remove_file(join_rel(&b.dir, lost[1])).unwrap();
    fs::remove_file(join_rel(&a.dir, lost[2])).unwrap();
    fs::remove_file(join_rel(&b.dir, lost[2])).unwrap();
    a.again();
    b.again();
    for r in run(&src, &mut [&mut a, &mut b], &config()) {
        let r = r.unwrap();
        assert_eq!((r.verified, r.skipped), (2, 40));
    }
    let bytes: usize = lost.iter().map(|p| src.files[*p].len()).sum();
    assert_eq!(src.sent(2), bytes as u64);
    assert_eq!(a.files(), src.files);
    assert_eq!(b.files(), src.files);
}

/// What an interrupted copy of `rel` leaves: `at` bytes that are recorded
/// as durable, then others that are not to be trusted.
fn interrupted(src: &Source, t: &mut Folder, rel: &str, at: usize) {
    let listed = crate::scan::scan(&src.dir).unwrap();
    let entry = listed.entries.iter().find(|e| e.rel_path == rel).unwrap();
    let entry = ManifestEntry {
        id: 0,
        ..entry.clone()
    };
    t.journal.add_entry(&entry).unwrap();
    t.journal.set_checkpoint(0, at as u64).unwrap();
    let mut data = src.files[rel][..at].to_vec();
    data.resize(at + 9000, 0xaa);
    fs::write(join_rel(&t.dir, &entry.partial_path()), data).unwrap();
}

#[test]
fn each_target_continues_from_its_own_point() {
    let src = Source::new(&[("big.mov", 700_000), ("small.txt", 10)]);
    // Neither point is where a block of the sender ends.
    let (at_a, at_b) = (331_776, 65_536 + 8192);
    let (mut a, mut b, mut c) = (
        Folder::new(&src, "a"),
        Folder::new(&src, "b"),
        Folder::new(&src, "c"),
    );
    interrupted(&src, &mut a, "big.mov", at_a);
    interrupted(&src, &mut b, "big.mov", at_b);
    let reports: Vec<_> = run(&src, &mut [&mut a, &mut b], &config())
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!((reports[0].resumed, reports[1].resumed), (1, 1));
    assert_eq!(reports[0].bytes, (700_010 - at_a) as u64);
    assert_eq!(reports[1].bytes, (700_010 - at_b) as u64);
    // Read from the earlier point on.
    assert_eq!(src.sent(1), (700_010 - at_b) as u64);
    assert_eq!(a.files(), src.files);
    assert_eq!(b.files(), src.files);

    // One that has nothing of it: from the start, for that one only.
    let mut d = Folder::new(&src, "d");
    interrupted(&src, &mut d, "big.mov", at_a);
    let reports: Vec<_> = run(&src, &mut [&mut c, &mut d], &config())
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!((reports[0].resumed, reports[1].resumed), (0, 1));
    assert_eq!(reports[0].bytes, 700_010);
    assert_eq!(reports[1].bytes, (700_010 - at_a) as u64);
    let done = |t: &Folder| t.progress().bytes_done.load(Ordering::Relaxed);
    assert_eq!((done(&c), done(&d)), (700_010, 700_010));
    assert_eq!(c.files(), src.files);
    assert_eq!(d.files(), src.files);
}

/// A prefix that is not what the journal says fails that target only.
#[test]
fn a_damaged_partial_fails_only_there() {
    let src = Source::new(&[("big.mov", 300_000)]);
    let (mut a, mut b) = (Folder::new(&src, "a"), Folder::new(&src, "b"));
    interrupted(&src, &mut a, "big.mov", 65_536);
    let partial = a.dir.join("big.mov.partial");
    let mut data = fs::read(&partial).unwrap();
    data[100] ^= 1;
    fs::write(&partial, data).unwrap();
    let r = run(&src, &mut [&mut a, &mut b], &config());
    assert_eq!(r[0].as_ref().unwrap().failed.len(), 1);
    assert_eq!(r[1].as_ref().unwrap().verified, 1);
    assert!(a.files().is_empty());
    assert_eq!(b.files(), src.files);
    a.again();
    run(&src, &mut [&mut a], &config()).remove(0).unwrap();
    assert_eq!(a.files(), src.files);
}

#[test]
fn a_file_that_cannot_be_written_fails_only_there() {
    let src = source_of(&some_files());
    let mut a = Folder::new(&src, "a");
    let bad = "reel1/f_0004.dpx";
    let fault = Fault {
        bad: Some((bad, || io::ErrorKind::PermissionDenied.into())),
        ..Default::default()
    };
    let mut b = Folder::faulty(&src, "b", fault);
    let mut r = run(&src, &mut [&mut a, &mut b], &config());
    let (rb, ra) = (r.pop().unwrap().unwrap(), r.pop().unwrap().unwrap());
    assert_eq!((ra.verified, ra.failed.len()), (42, 0));
    assert_eq!((rb.verified, rb.failed.len()), (41, 1));
    assert_eq!(rb.failed[0].0, bad);
    assert!(rb.failed[0].1.starts_with("write failed: "), "{rb:?}");
    assert_eq!(a.files(), src.files);
    let mut less = src.files.clone();
    less.remove(bad);
    assert_eq!(b.files(), less);
    b.again();
    let r = run(&src, &mut [&mut b], &config()).remove(0).unwrap();
    assert_eq!((r.verified, r.skipped), (1, 41));
    assert_eq!(b.files(), src.files);
}

/// The rest of a large file that nobody can write is not read, and the
/// files after it still arrive, also on the only stream.
#[test]
fn the_rest_of_a_file_nobody_wants_is_not_read() {
    let src = Source::new(&[("a.txt", 10), ("big.mov", 9_000_000), ("z.txt", 10)]);
    let fault = Fault {
        bad: Some(("big.mov", || io::ErrorKind::PermissionDenied.into())),
        ..Default::default()
    };
    let mut a = Folder::faulty(&src, "a", fault);
    let cfg = ReceiveConfig {
        streams: 1,
        ..config()
    };
    let r = run(&src, &mut [&mut a], &cfg).remove(0).unwrap();
    assert_eq!((r.verified, r.failed.len()), (2, 1));
    assert!(src.sent(1) < 2_000_000, "{}", src.sent(1));
}

/// A target that can take no more leaves the job; the others get all, and
/// it continues alone later.
#[test]
fn a_target_that_is_full_or_gone_leaves_and_the_others_go_on() {
    for full in [true, false] {
        let src = source_of(&some_files());
        let mut a = Folder::new(&src, "a");
        let fault = Fault {
            bad: Some((
                "reel1/f_0022",
                if full {
                    || io::ErrorKind::StorageFull.into()
                } else {
                    || io::ErrorKind::NetworkUnreachable.into()
                },
            )),
            ..Default::default()
        };
        let mut b = Folder::faulty(&src, "b", fault);
        let r = run(&src, &mut [&mut a, &mut b], &config());
        assert_eq!(r[0].as_ref().unwrap().verified, 42);
        match &r[1] {
            Err(Error::Io(e)) if full => assert_eq!(e.kind(), io::ErrorKind::StorageFull),
            Err(Error::TargetLost(_)) if !full => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(a.files(), src.files);
        b.assert_only_whole_files(&src);
        // Nothing failed: it was not the files' fault.
        let states: Vec<_> = b.journal.records().unwrap();
        assert!(states.iter().all(|r| r.state != FileState::Failed));
        b.again();
        let r = run(&src, &mut [&mut b], &config()).remove(0).unwrap();
        assert_eq!(r.verified + r.skipped, 42);
        assert_eq!(b.files(), src.files);
    }
}

#[test]
fn a_target_unplugged_halfway_leaves_and_the_others_go_on() {
    let src = source_of(&some_files());
    let (mut a, mut b) = (Folder::new(&src, "a"), Folder::new(&src, "b"));
    let fault = Arc::clone(&b.sink.fault);
    b.options.on_finished = Some(OnFinished(Arc::new(move |_| {
        fault.unplugged.store(true, Ordering::Relaxed);
    })));
    let r = run(&src, &mut [&mut a, &mut b], &config());
    assert_eq!(r[0].as_ref().unwrap().verified, 42);
    assert!(matches!(r[1], Err(Error::TargetLost(_))), "{:?}", r[1]);
    assert_eq!(a.files(), src.files);
    b.assert_only_whole_files(&src);
}

/// Every file of a target fails, one by one: it is given up before the
/// whole source was read for nothing.
#[test]
fn a_target_where_nothing_can_be_written_is_given_up() {
    let files: Vec<_> = (0..200).map(|i| (format!("f{i:03}"), 5000)).collect();
    let src = source_of(&files);
    let fault = Fault {
        bad: Some(("", || io::ErrorKind::PermissionDenied.into())),
        ..Default::default()
    };
    let mut a = Folder::faulty(&src, "a", fault);
    let r = run(&src, &mut [&mut a], &config()).remove(0);
    let Err(Error::Io(e)) = r else {
        panic!("{r:?}");
    };
    assert!(e.to_string().contains("in a row"), "{e}");
    assert!(src.sent(1) < src.total() / 2);
}

/// A mistake in this program must end the job, not hang it.
#[test]
fn a_panic_at_one_target_does_not_hang_the_job() {
    let src = source_of(&some_files());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut a = Folder::new(&src, "a");
        let fault = Fault {
            bad: Some(("reel1/f_0022", || panic!("on purpose (test)"))),
            ..Default::default()
        };
        let mut b = Folder::faulty(&src, "b", fault);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&src, &mut [&mut a, &mut b], &config())
        }));
        let _ = tx.send((r.is_err(), a.files() == src.files));
    });
    let ended = rx.recv_timeout(Duration::from_secs(20));
    assert_eq!(ended.expect("the job never ended"), (true, true));
}

/// One that hangs holds the others up only so long.
#[test]
fn a_target_that_hangs_leaves_and_the_others_go_on() {
    let src = source_of(&some_files());
    let (mut a, mut b) = (Folder::new(&src, "a"), Folder::new(&src, "b"));
    b.sink.fault.hang.store(true, Ordering::Relaxed);
    let cfg = ReceiveConfig {
        target_timeout: Duration::from_millis(300),
        ..config()
    };
    let (fault, done) = (Arc::clone(&b.sink.fault), Arc::clone(a.progress()));
    let r = std::thread::scope(|s| {
        // It answers again only once the other one has everything.
        s.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while done.files_done.load(Ordering::Relaxed) < 42 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            fault.hang.store(false, Ordering::Relaxed);
        });
        run(&src, &mut [&mut a, &mut b], &cfg)
    });
    assert_eq!(r[0].as_ref().unwrap().verified, 42);
    let Err(Error::TargetLost(why)) = &r[1] else {
        panic!("{:?}", r[1]);
    };
    assert!(why.contains("took no data"), "{why}");
    assert_eq!(a.files(), src.files);
    b.assert_only_whole_files(&src);
    b.again();
    run(&src, &mut [&mut b], &config()).remove(0).unwrap();
    assert_eq!(b.files(), src.files);
}

/// A slow target sets the pace and is not dropped for it.
#[test]
fn a_slow_target_is_waited_for() {
    let src = Source::new(&[("big.mov", 600_000)]);
    let (mut a, mut b) = (Folder::new(&src, "a"), Folder::new(&src, "b"));
    let fault = Arc::clone(&b.sink.fault);
    let done = AtomicBool::new(false);
    let cfg = ReceiveConfig {
        target_timeout: Duration::from_millis(400),
        ..config()
    };
    std::thread::scope(|s| {
        // Hangs again and again, for less than the limit each time.
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                fault.hang.store(true, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(100));
                fault.hang.store(false, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(6));
            }
            fault.hang.store(false, Ordering::Relaxed);
        });
        let r = run(&src, &mut [&mut a, &mut b], &cfg);
        done.store(true, Ordering::Relaxed);
        for r in r {
            assert_eq!(r.unwrap().verified, 1);
        }
    });
    assert_eq!(b.files(), src.files);
}

/// The one that the others wait for is named, and only that one.
#[test]
fn a_slow_target_is_said_to_set_the_pace() {
    let src = Source::new(&[("big.mov", 3_000_000)]);
    let (mut a, mut b) = (Folder::new(&src, "a"), Folder::new(&src, "b"));
    let fault = Arc::clone(&b.sink.fault);
    fault.hang.store(true, Ordering::Relaxed);
    let paces = [&a, &b].map(|t| Arc::clone(t.progress()));
    std::thread::scope(|s| {
        // It takes nothing until it is named.
        let told = s.spawn(|| {
            let slow = || [0, 1].map(|n: usize| paces[n].sets_pace.load(Ordering::Relaxed));
            let deadline = Instant::now() + Duration::from_secs(20);
            while slow() == [false; 2] && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let told = slow();
            fault.hang.store(false, Ordering::Relaxed);
            told
        });
        for r in run(&src, &mut [&mut a, &mut b], &config()) {
            assert_eq!(r.unwrap().verified, 1);
        }
        assert_eq!(told.join().unwrap(), [false, true], "which one is slow");
    });
    assert_eq!(b.files(), src.files);
}

/// Pausing one target: the others go on, and it ends at once, not only when
/// they do. It continues from its last durable point.
#[test]
fn a_paused_target_leaves_and_the_others_go_on() {
    let src = Source::new(&[("big.mov", 3_000_000)]);
    let (mut a, mut b) = (Folder::new(&src, "a"), Folder::new(&src, "b"));
    let pause = Arc::clone(b.progress());
    let hold = Arc::clone(&a.sink.fault);
    let r = std::thread::scope(|s| {
        s.spawn(|| {
            while pause.bytes_done.load(Ordering::Relaxed) < 400_000 {
                std::thread::sleep(Duration::from_millis(1));
            }
            pause.cancel();
            hold.hang.store(true, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(100));
            hold.hang.store(false, Ordering::Relaxed);
        });
        run(&src, &mut [&mut a, &mut b], &config())
    });
    assert_eq!(r[0].as_ref().unwrap().verified, 1);
    assert!(matches!(r[1], Err(Error::Cancelled)), "{:?}", r[1]);
    assert_eq!(a.files(), src.files);
    b.assert_only_whole_files(&src);
    let kept = b.journal.records().unwrap()[0].resume_at;
    assert!(kept >= 65_536, "{kept}");
    b.again();
    let r = run(&src, &mut [&mut b], &config()).remove(0).unwrap();
    assert_eq!((r.verified, r.resumed), (1, 1));
    assert_eq!(b.files(), src.files);
}

#[test]
fn each_target_has_its_own_rule_for_existing_files() {
    let src = Source::new(&[("x.txt", 100), ("y.txt", 100)]);
    let (mut a, mut b, mut c) = (
        Folder::new(&src, "a"),
        Folder::new(&src, "b"),
        Folder::new(&src, "c"),
    );
    a.options.on_conflict = ConflictPolicy::Ask;
    b.options.on_conflict = ConflictPolicy::Rename;
    c.options.on_conflict = ConflictPolicy::Skip;
    c.options
        .decisions
        .insert("x.txt".into(), ConflictPolicy::Overwrite);
    for t in [&a, &b, &c] {
        fs::write(t.dir.join("x.txt"), b"mine").unwrap();
    }
    let r: Vec<_> = run(&src, &mut [&mut a, &mut b, &mut c], &config())
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!((r[0].verified, &r[0].conflicts), (1, &vec!["x.txt".into()]));
    assert_eq!((r[1].verified, r[1].renamed.len()), (2, 1));
    assert_eq!(r[2].verified, 2);
    assert_eq!(fs::read(a.dir.join("x.txt")).unwrap(), b"mine");
    assert_eq!(fs::read(b.dir.join("x.txt")).unwrap(), src.files["x.txt"]);
    assert_eq!(fs::read(c.dir.join("x.txt")).unwrap(), src.files["x.txt"]);
}

#[test]
fn files_are_compared_by_content_at_each_target() {
    let src = Source::new(&[("x.txt", 100), ("y.txt", 100)]);
    let (mut a, mut b) = (Folder::new(&src, "a"), Folder::new(&src, "b"));
    fs::write(a.dir.join("x.txt"), &src.files["x.txt"]).unwrap();
    fs::write(b.dir.join("x.txt"), &src.files["y.txt"]).unwrap();
    let cfg = ReceiveConfig {
        compare: Compare::Hash,
        ..config()
    };
    let r: Vec<_> = run(&src, &mut [&mut a, &mut b], &cfg)
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!((r[0].identical, r[0].verified), (1, 1));
    assert_eq!((r[1].identical, r[1].compared_by_hash), (0, 1));
}

/// A file that changed since it was listed goes to every target as it is
/// now.
#[cfg(windows)]
#[test]
fn a_relisted_file_reaches_every_target_as_it_is_now() {
    use std::io::Write;
    let src = Source::new(&[("clip.mov", 200_000)]);
    let other = src.target("elsewhere").join("other.mov");
    fs::hard_link(src.dir.join("clip.mov"), &other).unwrap();
    // The folder entry of `clip.mov` keeps the old size.
    let mut f = fs::OpenOptions::new().append(true).open(&other).unwrap();
    f.write_all(&[7; 5000]).unwrap();
    f.sync_all().unwrap();
    drop(f);
    let now = fs::read(&other).unwrap();
    let (mut a, mut b) = (Folder::new(&src, "a"), Folder::new(&src, "b"));
    for r in run(&src, &mut [&mut a, &mut b], &config()) {
        assert_eq!(r.unwrap().verified, 1);
    }
    for t in [&a, &b] {
        assert_eq!(fs::read(t.dir.join("clip.mov")).unwrap(), now);
        let p = t.progress();
        assert_eq!(p.bytes_done.load(Ordering::Relaxed), 205_000);
        assert_eq!(p.bytes_total.load(Ordering::Relaxed), 205_000);
    }
}

/// A journal of an earlier version is one of these: nothing about it is
/// new, so a target can be added to a copy that began alone.
#[test]
fn a_copy_that_began_alone_continues_with_a_second_target() {
    let src = source_of(&some_files());
    let (mut a, mut b) = (Folder::new(&src, "a"), Folder::new(&src, "b"));
    let mut journal = SqliteJournal::open(src.target("state").join("a.db")).unwrap();
    let mut other = SqliteJournal::open(src.target("state").join("b.db")).unwrap();
    let cfg = ReceiveConfig {
        filter: Filter {
            include: vec![crate::filter::Glob::new("reel0/*").unwrap()],
            ..Default::default()
        },
        ..config()
    };
    let alone = receive(&src.remote, &mut journal, &mut a.fs, &a.sink, &cfg).unwrap();
    assert_eq!(alone.verified, 14);
    let targets = vec![
        Target {
            journal: &mut journal,
            fs: &mut a.fs,
            sink: &a.sink,
            options: TargetOptions::default(),
        },
        Target {
            journal: &mut other,
            fs: &mut b.fs,
            sink: &b.sink,
            options: TargetOptions::default(),
        },
    ];
    let r: Vec<_> = receive_all(&src.remote, targets, &config())
        .unwrap()
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!((r[0].verified, r[0].skipped), (28, 14));
    assert_eq!((r[1].verified, r[1].skipped), (42, 0));
    assert_eq!(a.files(), src.files);
    assert_eq!(b.files(), src.files);
}

/// A simulated disk that writers and keeper share.
#[derive(Clone)]
struct SimDisk {
    fs: Arc<Mutex<SimFs>>,
    plan: Arc<CrashPlan>,
    /// Finished files are synced by one flush for a group.
    grouped: bool,
    unsynced: Arc<Mutex<Vec<String>>>,
}

macro_rules! sim_fs {
    ($($f:ident($($a:ident: $t:ty),*) -> $r:ty;)*) => {
        impl DestFs for SimDisk {
            $(fn $f(&mut self, $($a: $t),*) -> io::Result<$r> {
                lock(&self.fs).$f($($a),*)
            })*
        }
    };
}

sim_fs! {
    create(path: &str) -> ();
    create_dir(path: &str) -> ();
    write_at(path: &str, offset: u64, data: &[u8]) -> ();
    sync_file(path: &str) -> ();
    sync_dir(dir: &str) -> ();
    rename(from: &str, to: &str) -> ();
    remove(path: &str) -> ();
    exists(path: &str) -> bool;
    stat(path: &str) -> Option<(u64, UnixNanos)>;
    hash_file(path: &str) -> (u64, Digest);
    set_meta(path: &str, mtime: UnixNanos, meta: &FileMeta) -> ();
}

struct SimWriter {
    disk: SimDisk,
    path: String,
    at: u64,
}

impl PartialWriter for SimWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.disk.write_at(&self.path, self.at, data)?;
        self.at += data.len() as u64;
        Ok(())
    }
    fn checkpoint(&mut self) -> io::Result<u64> {
        self.disk.sync_file(&self.path)?;
        Ok(self.at)
    }
    fn finish(mut self: Box<Self>) -> io::Result<u64> {
        if self.disk.grouped {
            lock(&self.disk.unsynced).push(self.path.clone());
        } else {
            self.disk.sync_file(&self.path)?;
        }
        Ok(self.at)
    }
}

impl PartialSink for SimDisk {
    fn create(&self, rel: &str, _: u64) -> io::Result<Box<dyn PartialWriter>> {
        lock(&self.fs).create(rel)?;
        Ok(Box::new(SimWriter {
            disk: self.clone(),
            path: rel.into(),
            at: 0,
        }))
    }
    fn resume(
        &self,
        rel: &str,
        _: u64,
        at: u64,
        hasher: &mut Hasher,
        _: &mut dyn FnMut(u64),
    ) -> io::Result<Box<dyn PartialWriter>> {
        let files = lock(&self.fs).files();
        let there = files.get(rel).ok_or(io::ErrorKind::NotFound)?;
        hasher.update(
            there
                .get(..at as usize)
                .ok_or(io::ErrorKind::UnexpectedEof)?,
        );
        Ok(Box::new(SimWriter {
            disk: self.clone(),
            path: rel.into(),
            at,
        }))
    }
    fn read_back(&self, rel: &str, _: &mut dyn FnMut(u64)) -> io::Result<(u64, Digest)> {
        lock(&self.fs).hash_file(rel)
    }
    fn flush_group(&self, _: &str) -> io::Result<()> {
        let paths = std::mem::take(&mut *lock(&self.unsynced));
        let mut fs = lock(&self.fs);
        for path in paths {
            // One of an earlier group has its final name by now.
            if fs.files().contains_key(&path) {
                fs.sync_file(&path)?;
            }
        }
        Ok(())
    }
    fn reachable(&self) -> io::Result<()> {
        if self.plan.crashed() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(())
    }
}

/// A target on a simulated disk.
struct SimTarget {
    disk: SimDisk,
    journal: SimJournal<MemJournal>,
}

impl SimTarget {
    fn new(grouped: bool) -> Self {
        let plan = Arc::new(CrashPlan::default());
        Self {
            disk: SimDisk {
                fs: Arc::new(Mutex::new(SimFs::new(Arc::clone(&plan)))),
                plan: Arc::clone(&plan),
                grouped,
                unsynced: Arc::default(),
            },
            journal: SimJournal::new(plan, MemJournal::default()),
        }
    }

    /// Every file under its final name is whole, and those the journal
    /// calls committed are there.
    fn check(&mut self, src: &Source, ctx: &str) {
        let files = lock(&self.disk.fs).files();
        for (path, data) in &files {
            if !path.ends_with(PARTIAL_SUFFIX) {
                assert!(*data == src.files[path], "{ctx}: {path} is not whole");
            }
        }
        for r in self.journal.inner.records().unwrap() {
            if r.state == FileState::Committed {
                let path = r.entry.final_path();
                assert!(files.contains_key(path), "{ctx}: {path} is missing");
            }
        }
    }

    fn check_done(&mut self, src: &Source, ctx: &str) {
        self.check(src, ctx);
        assert_eq!(lock(&self.disk.fs).files().len(), src.files.len(), "{ctx}");
        for r in self.journal.inner.records().unwrap() {
            assert_eq!(r.state, FileState::Committed, "{ctx}: {:?}", r.entry);
        }
    }
}

fn sim_run(src: &Source, targets: &mut [SimTarget]) -> Result<Vec<Result<ReceiveReport>>> {
    let cfg = ReceiveConfig {
        resume_min: 20_000,
        checkpoint_every: 16_384,
        ..config()
    };
    let mut disks: Vec<_> = targets.iter().map(|t| t.disk.clone()).collect();
    let targets = targets
        .iter_mut()
        .zip(&mut disks)
        .map(|(t, fs)| Target {
            journal: &mut t.journal,
            fs,
            sink: &t.disk,
            options: TargetOptions::default(),
        })
        .collect();
    receive_all(&src.remote, targets, &cfg)
}

fn sim_source() -> Source {
    Source::new(&[
        ("a/empty", 0),
        ("a/one", 1),
        ("b/block", 16_384),
        ("b/large", 90_000),
        ("some", 10_000),
    ])
}

/// How many operations a run to two targets takes at the second.
fn sim_ops(src: &Source, grouped: bool) -> u64 {
    let mut t = [SimTarget::new(grouped), SimTarget::new(grouped)];
    for r in sim_run(src, &mut t).unwrap() {
        assert_eq!(r.unwrap().verified, 5);
    }
    t[1].check_done(src, "no crash");
    t[1].disk.plan.ops()
}

/// Run `f` for every number below `n`, some side by side.
fn side_by_side(n: u64, f: impl Fn(&Source, u64) + Sync) {
    const THREADS: u64 = 6;
    std::thread::scope(|s| {
        for first in 0..THREADS {
            let f = &f;
            s.spawn(move || {
                let src = sim_source();
                (first..n)
                    .step_by(THREADS as usize)
                    .for_each(|i| f(&src, i));
            });
        }
    });
}

/// One of two targets disappears after any operation (unplugged, or its
/// computer lost power) while the other goes on: the other gets
/// everything, no file with its final name is ever incomplete at either,
/// and the first one continues later, alone or with the other.
#[test]
fn one_target_disappears_after_any_operation() {
    let src = sim_source();
    for grouped in [false, true] {
        let total = sim_ops(&src, grouped);
        assert!(total > 40, "{total}");
        side_by_side(total, |src, at| {
            // Alternating keeps the test short; both see every other point.
            let kind = [CrashKind::Kill, CrashKind::PowerLoss][(at % 2) as usize];
            let ctx = format!("{kind:?} after {at}, grouped: {grouped}");
            let mut t = [SimTarget::new(grouped), SimTarget::new(grouped)];
            t[1].disk.plan.arm(at);
            let r = sim_run(src, &mut t).unwrap();
            assert_eq!(r[0].as_ref().unwrap().verified, 5, "{ctx}");
            assert_eq!(r[1].is_err(), t[1].disk.plan.crashed(), "{ctx}: {r:?}");
            t[1].disk.plan.disarm();
            lock(&t[1].disk.unsynced).clear();
            lock(&t[1].disk.fs).crash(kind);
            t[0].check_done(src, &ctx);
            t[1].check(src, &ctx);
            let again = if at % 4 < 2 { &mut t[1..] } else { &mut t[..] };
            for r in sim_run(src, again).unwrap() {
                assert!(r.unwrap().failed.is_empty(), "{ctx}");
            }
            t[0].check_done(src, &ctx);
            t[1].check_done(src, &ctx);
        });
    }
}

/// The PC that copies stops or loses power: both targets are cut off, each
/// somewhere else, also while they recover from the first time.
#[test]
fn both_targets_are_cut_off_and_continue_together() {
    let total = sim_ops(&sim_source(), true);
    side_by_side(120, |src, n| {
        let kind = [CrashKind::Kill, CrashKind::PowerLoss][(n % 2) as usize];
        let ctx = format!("{kind:?}, round {n}");
        let mut t = [SimTarget::new(n % 3 == 0), SimTarget::new(n % 3 != 0)];
        for again in 0..3 {
            for (i, t) in t.iter().enumerate() {
                t.disk
                    .plan
                    .arm((n * 7 + again * 13 + i as u64 * 29) % total);
            }
            // Whether it ends well depends on how far that was.
            let _ = sim_run(src, &mut t);
            for t in &mut t {
                t.disk.plan.disarm();
                lock(&t.disk.unsynced).clear();
                lock(&t.disk.fs).crash(kind);
                t.check(src, &ctx);
            }
        }
        for r in sim_run(src, &mut t).unwrap() {
            assert!(r.unwrap().failed.is_empty(), "{ctx}");
        }
        t[0].check_done(src, &ctx);
        t[1].check_done(src, &ctx);
    });
}
