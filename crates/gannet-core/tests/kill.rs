//! Real process-kill tests: a child process runs a job against the real
//! filesystem (`StdFs`) and the SQLite journal, and gets killed hard
//! (SIGKILL / TerminateProcess) at random moments. After every kill the parent
//! checks that no final-named file is incomplete; at the end it resumes the job
//! to completion and checks every file.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use gannet_core::Result;
use gannet_core::destfs::StdFs;
use gannet_core::hash::{Digest, Hasher};
use gannet_core::journal::{Journal, SqliteJournal};
use gannet_core::lifecycle::FileState;
use gannet_core::manifest::{ManifestEntry, PARTIAL_SUFFIX};
use gannet_core::receiver::{Source, run_job};

const CHILD_ENV: &str = "GANNET_KILL_TEST_DIR";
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

/// Entry point for the child process; a no-op in a normal test run.
#[test]
fn kill_child_entry() {
    if let Ok(dir) = std::env::var(CHILD_ENV) {
        run(Path::new(&dir)).expect("child run");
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
    let dir = tempfile::tempdir().unwrap();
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
        Command::new(&exe)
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
    let timed = |dir: &Path| {
        let t = Instant::now();
        assert!(spawn_child(dir).wait().unwrap().success());
        t.elapsed()
    };
    let full = timed(calib.path());
    let idle = timed(calib.path());
    // Each round gets at most a tenth of the work window, so a job takes
    // many killed rounds to finish and kills land at all stages.
    let work_ms = (full.saturating_sub(idle).as_millis() as u64 / 10).max(2);
    let idle_ms = idle.as_millis() as u64;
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
        assert_final_names_complete(&dir.path().join("dest"), &format!("round {round}"));
        if finished {
            break;
        }
    }
    assert!(
        killed > 0,
        "the child was never killed; test is not exercising anything"
    );

    let committed_before = SqliteJournal::open(dir.path().join("job.db"))
        .and_then(|mut j| j.records())
        .map(|r| r.iter().filter(|r| r.state == FileState::Committed).count())
        .unwrap_or(0);
    eprintln!("killed {killed} times; {committed_before}/{FILES} committed before final resume");

    run(dir.path()).unwrap();
    assert_final_names_complete(&dir.path().join("dest"), "final");
    let mut files = vec![];
    walk(&dir.path().join("dest"), &mut files);
    assert_eq!(files.len() as u64, FILES, "leftover or missing files");
    let mut journal = SqliteJournal::open(dir.path().join("job.db")).unwrap();
    for rec in journal.records().unwrap() {
        assert_eq!(rec.state, FileState::Committed, "{:?}", rec.entry);
        let meta = std::fs::metadata(dir.path().join("dest").join(&rec.entry.rel_path)).unwrap();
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
