//! Real process-kill tests: a child process runs a job against the real
//! filesystem (`StdFs`) and the SQLite journal, and gets killed hard
//! (SIGKILL / TerminateProcess) at random moments. After every kill the parent
//! checks that no final-named file is incomplete; at the end it resumes the job
//! to completion and checks every file.
//!
//! On Windows, the one with two targets runs only with GANNET_KILL_TWO_TEST=1
//! (set in the Windows CI job): Microsoft Defender's engine has hung on its
//! files, and then programs that wait for Defender, such as PowerShell, hang
//! until Windows restarts.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use gannet_core::Result;
use gannet_core::destfs::StdFs;
use gannet_core::hash::{Digest, Hasher};
use gannet_core::journal::{Journal, SqliteJournal};
use gannet_core::lifecycle::FileState;
use gannet_core::manifest::{ManifestEntry, PARTIAL_SUFFIX};
use gannet_core::receiver::{
    DirectSink, ReceiveConfig, Remote, Source, Target, TargetOptions, receive_all, run_job,
};
use gannet_core::sender::{Sender, SenderConfig};

const CHILD_ENV: &str = "GANNET_KILL_TEST_DIR";
/// The child copies to two targets with the network engine instead.
const TWO_ENV: &str = "GANNET_KILL_TEST_TWO";
const FILES: u64 = 120;

fn content(id: u64, size: u64) -> Vec<u8> {
    (0..size)
        .map(|i| (i.wrapping_mul(131) ^ id) as u8)
        .collect()
}

fn entries() -> Vec<ManifestEntry> {
    (1..=FILES)
        .map(|id| ManifestEntry {
            id,
            rel_path: format!("reel{}/frame_{id:05}.dpx", id % 3),
            size: (id * 7919) % 65_536,
            mtime: 1_700_000_000_000_000_000 + id as i64 * 1_000_000_000,
            meta: Default::default(),
        })
        .collect()
}

/// Generates file contents on the fly, a little slowly, in 4 KiB chunks.
struct GenSource;

impl Source for GenSource {
    fn fetch(
        &mut self,
        entry: &ManifestEntry,
        sink: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<Digest> {
        let data = content(entry.id, entry.size);
        for chunk in data.chunks(4096) {
            sink(chunk)?;
        }
        std::thread::sleep(Duration::from_micros(300));
        Ok(Hasher::digest(&data))
    }
}

fn run(dir: &Path) -> Result<()> {
    let mut journal = SqliteJournal::open(dir.join("job.db"))?;
    let mut fs = StdFs::new(dir.join("dest"));
    run_job(&mut journal, &mut fs, &mut GenSource, &entries())?;
    Ok(())
}

/// The targets of a run (folder and journal).
fn targets(two: bool) -> &'static [(&'static str, &'static str)] {
    let all = &[("dest", "job.db"), ("dest2", "job2.db")];
    if two { all } else { &all[..1] }
}

/// The files of [`entries`] as real ones, for a sender to read.
fn write_source(dir: &Path) {
    for e in entries() {
        let path = dir.join("src").join(&e.rel_path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content(e.id, e.size)).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        let time = std::time::UNIX_EPOCH + Duration::from_nanos(e.mtime as u64);
        file.set_modified(time).unwrap();
    }
}

/// The same files over loopback to two targets at once, with the engine
/// that real jobs use.
fn run_two(dir: &Path) -> Result<()> {
    let mut cfg = SenderConfig {
        chunk: 4096,
        manifest_batch: 10,
        // About as slow as [`GenSource`].
        scan_delay: Duration::from_millis(2),
        ..Default::default()
    };
    cfg.exports.insert("src".into(), dir.join("src"));
    let sender = Sender::new(cfg);
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let remote = Remote {
        addr: listener.local_addr()?,
        root: "src".into(),
        sub_path: None,
    };
    std::thread::spawn(move || sender.listen(listener));
    let mut parts = Vec::new();
    for (dest, db) in targets(true) {
        let dest = dir.join(dest);
        std::fs::create_dir_all(&dest)?;
        parts.push((
            SqliteJournal::open(dir.join(db))?,
            StdFs::new(&dest),
            DirectSink::new(&dest, 8192),
        ));
    }
    let targets = parts
        .iter_mut()
        .map(|(journal, fs, sink)| Target {
            journal,
            fs,
            sink: &*sink,
            options: TargetOptions::default(),
        })
        .collect();
    for report in receive_all(&remote, targets, &ReceiveConfig::default())? {
        assert!(report?.failed.is_empty());
    }
    Ok(())
}

fn run_any(dir: &Path, two: bool) -> Result<()> {
    if two { run_two(dir) } else { run(dir) }
}

/// Entry point for the child process; a no-op in a normal test run.
#[test]
fn kill_child_entry() {
    if let Ok(dir) = std::env::var(CHILD_ENV) {
        run_any(Path::new(&dir), std::env::var_os(TWO_ENV).is_some()).expect("child run");
    }
}

fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else {
            out.push(p);
        }
    }
}

fn assert_final_names_complete(dest: &Path, ctx: &str) {
    let by_path: std::collections::HashMap<String, ManifestEntry> = entries()
        .into_iter()
        .map(|e| (e.rel_path.clone(), e))
        .collect();
    let mut files = vec![];
    walk(dest, &mut files);
    for f in files {
        let rel = f
            .strip_prefix(dest)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if rel.ends_with(PARTIAL_SUFFIX) {
            continue;
        }
        let e = by_path
            .get(&rel)
            .unwrap_or_else(|| panic!("{ctx}: unexpected {rel}"));
        let data = std::fs::read(&f).unwrap();
        assert!(
            data == content(e.id, e.size),
            "{ctx}: {rel} has its final name but is incomplete ({} of {} bytes)",
            data.len(),
            e.size
        );
    }
}

/// Small xorshift so the test needs no RNG crate; seeded from the clock and
/// printed so a failure can be reproduced.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[test]
fn kill_at_random_moments_then_resume() {
    kill_then_resume(false);
}

#[test]
fn kill_at_random_moments_then_resume_two_targets() {
    if cfg!(windows) && std::env::var("GANNET_KILL_TWO_TEST").as_deref() != Ok("1") {
        eprintln!("skipped: set GANNET_KILL_TWO_TEST=1 (can hang Microsoft Defender)");
        return;
    }
    kill_then_resume(true);
}

fn kill_then_resume(two: bool) {
    let dir = tempfile::tempdir().unwrap();
    write_source(dir.path());
    let seed = std::env::var("GANNET_KILL_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64
                | 1
        });
    eprintln!("GANNET_KILL_SEED={seed}");
    let mut rng = Rng(seed);
    let exe = std::env::current_exe().unwrap();
    let spawn_child = |dir: &Path| {
        let mut child = Command::new(&exe);
        if two {
            child.env(TWO_ENV, "1");
        }
        child
            .args([
                "--exact",
                "kill_child_entry",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    // Calibrate: time a full run, and a run with nothing left to do (process
    // start + journal open). Kill delays are then spread over the window where
    // the child does real work, which matters on Windows where process start
    // alone can take tens of milliseconds.
    let calib = tempfile::tempdir().unwrap();
    write_source(calib.path());
    let timed = |dir: &Path| {
        let t = Instant::now();
        assert!(spawn_child(dir).wait().unwrap().success());
        t.elapsed()
    };
    let full = timed(calib.path());
    let idle = timed(calib.path());
    // Each round gets at most a tenth of the work window, so a job takes
    // many killed rounds to finish and kills land at all stages.
    let (idle_ms, mut work_ms) = if two {
        // Here also a run with nothing left waits for the slow listing, and
        // files are copied from its start: any moment will do.
        (10, (full.as_millis() as u64 * 9 / 10).max(2))
    } else {
        let work = full.saturating_sub(idle).as_millis() as u64 / 10;
        (idle.as_millis() as u64, work.max(2))
    };
    eprintln!("calibration: full run {full:?}, idle run {idle:?}");
    let mut killed = 0;

    for round in 0..25 {
        let mut child = spawn_child(dir.path());
        let delay = Duration::from_millis(idle_ms + rng.next() % work_ms);
        let start = Instant::now();
        let mut finished = false;
        while start.elapsed() < delay {
            if child.try_wait().unwrap().is_some() {
                finished = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        if !finished {
            child.kill().unwrap();
            killed += 1;
        }
        child.wait().unwrap();
        for (dest, _) in targets(two) {
            assert_final_names_complete(&dir.path().join(dest), &format!("{dest}, round {round}"));
        }
        if finished && killed > 0 {
            break;
        }
        if finished {
            // Faster than when it was timed (a busy machine): once more, and
            // killed sooner.
            work_ms = (work_ms / 2).max(1);
            for (dest, db) in targets(two) {
                let _ = std::fs::remove_dir_all(dir.path().join(dest));
                let _ = std::fs::remove_file(dir.path().join(db));
            }
        }
    }
    assert!(
        killed > 0,
        "the child was never killed; test is not exercising anything"
    );

    for (dest, db) in targets(two) {
        let committed = SqliteJournal::open(dir.path().join(db))
            .and_then(|mut j| j.records())
            .map(|r| r.iter().filter(|r| r.state == FileState::Committed).count())
            .unwrap_or(0);
        eprintln!("killed {killed} times; {committed}/{FILES} at {dest} before the final resume");
    }

    run_any(dir.path(), two).unwrap();
    for (dest, db) in targets(two) {
        assert_done(&dir.path().join(dest), &dir.path().join(db));
    }
}

/// Every file is there, as the journal says, and nothing else.
fn assert_done(dest: &Path, journal: &Path) {
    assert_final_names_complete(dest, "final");
    let mut files = vec![];
    walk(dest, &mut files);
    assert_eq!(files.len() as u64, FILES, "leftover or missing files");
    let mut journal = SqliteJournal::open(journal).unwrap();
    for rec in journal.records().unwrap() {
        assert_eq!(rec.state, FileState::Committed, "{:?}", rec.entry);
        let meta = std::fs::metadata(dest.join(&rec.entry.rel_path)).unwrap();
        let mtime = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        assert_eq!(
            mtime.as_nanos() as i64 / 1_000_000_000,
            rec.entry.mtime / 1_000_000_000
        );
    }
}
