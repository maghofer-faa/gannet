//! End-to-end tests: a real sender on loopback TCP, the receiver writing to a
//! temporary destination, plus a scripted fake sender for failure paths.

use std::collections::HashMap;
use std::fs;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::*;
use crate::conflict::ConflictPolicy;
use crate::destfs::StdFs;
use crate::hash::Hasher;
use crate::journal::{MemJournal, SqliteJournal};
use crate::lifecycle::FileState;
use crate::manifest::FileMeta;
use crate::proto::{ErrorCode, WireEntry};
use crate::receiver::sink::{DirectSink, PartialWriter};
use crate::scan::join_rel;
use crate::sender::{Sender, SenderConfig};

struct Env {
    _tmp: tempfile::TempDir,
    src: PathBuf,
    dst: PathBuf,
    addr: SocketAddr,
}

fn content(path: &str, len: usize) -> Vec<u8> {
    let seed = path
        .bytes()
        .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    (0..len)
        .map(|i| {
            (i as u32)
                .wrapping_mul(2_654_435_761)
                .wrapping_add(seed)
                .to_be_bytes()[0]
        })
        .collect()
}

fn write_src(src: &Path, rel: &str, len: usize) {
    let p = join_rel(src, rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, content(rel, len)).unwrap();
}

fn env(files: &[(&str, usize)]) -> Env {
    env_with(files, std::time::Duration::ZERO)
}

/// Like [`env`], with a sender that pauses after each scanned file.
fn env_with(files: &[(&str, usize)], scan_delay: std::time::Duration) -> Env {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    for (rel, len) in files {
        write_src(&src, rel, *len);
    }
    let mut cfg = SenderConfig {
        chunk: 16 << 10,
        manifest_batch: 7,
        scan_delay,
        ..Default::default()
    };
    cfg.exports.insert("src".into(), src.clone());
    let sender = Sender::new(cfg);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || Arc::clone(&sender).listen(listener));
    Env {
        _tmp: tmp,
        src,
        dst,
        addr,
    }
}

impl Env {
    fn remote(&self) -> Remote {
        Remote {
            addr: self.addr,
            root: "src".into(),
            sub_path: None,
        }
    }

    fn run<J: Journal + Send>(&self, journal: &mut J, streams: usize) -> Result<ReceiveReport> {
        let cfg = ReceiveConfig {
            streams,
            window: 20_000, // small, to exercise credit top-ups
            ..Default::default()
        };
        receive(
            &self.remote(),
            journal,
            &mut StdFs::new(&self.dst),
            &DirectSink::new(&self.dst, 8192),
            &cfg,
        )
    }

    /// Every source file exists at the destination with identical bytes and
    /// mtime, and no `.partial` is left anywhere.
    fn assert_mirrored(&self) {
        let src = crate::scan::scan(&self.src).unwrap();
        let dst = crate::scan::scan(&self.dst).unwrap();
        assert!(
            dst.issues.is_empty(),
            "leftovers at destination: {:?}",
            dst.issues
        );
        let d: HashMap<_, _> = dst
            .entries
            .iter()
            .map(|e| (e.rel_path.clone(), e))
            .collect();
        assert_eq!(src.entries.len(), dst.entries.len());
        for e in &src.entries {
            let got = d
                .get(&e.rel_path)
                .unwrap_or_else(|| panic!("missing {}", e.rel_path));
            assert_eq!(got.size, e.size, "{}", e.rel_path);
            assert_eq!(got.mtime, e.mtime, "mtime of {}", e.rel_path);
            let a = fs::read(join_rel(&self.src, &e.rel_path)).unwrap();
            let b = fs::read(join_rel(&self.dst, &e.rel_path)).unwrap();
            assert!(a == b, "content of {}", e.rel_path);
        }
    }
}

fn dpx_set(n: usize) -> Vec<(String, usize)> {
    (0..n)
        .map(|i| (format!("reel{}/f_{i:04}.dpx", i % 3), 1000 + i * 977))
        .collect()
}

fn as_refs(v: &[(String, usize)]) -> Vec<(&str, usize)> {
    v.iter().map(|(p, l)| (p.as_str(), *l)).collect()
}

#[test]
fn copies_a_tree_and_resume_skips_everything() {
    let files = dpx_set(30);
    let mut all = as_refs(&files);
    all.extend([("empty", 0), ("big.mov", 200_001), ("x/4096", 4096)]);
    let e = env(&all);
    let mut j = SqliteJournal::open_in_memory().unwrap();

    let r = e.run(&mut j, 4).unwrap();
    assert_eq!(r.verified, all.len() as u64);
    assert_eq!(r.skipped, 0);
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    assert_eq!(r.bytes, all.iter().map(|(_, l)| *l as u64).sum::<u64>());
    e.assert_mirrored();
    assert!(
        j.records()
            .unwrap()
            .iter()
            .all(|r| r.state == FileState::Committed)
    );

    let r = e.run(&mut j, 4).unwrap();
    assert_eq!((r.verified, r.skipped, r.bytes), (0, all.len() as u64, 0));
}

#[test]
fn single_stream_works_too() {
    let files = dpx_set(5);
    let e = env(&as_refs(&files));
    let r = e.run(&mut MemJournal::default(), 1).unwrap();
    assert_eq!(r.verified, 5);
    e.assert_mirrored();
}

#[test]
fn resume_handles_source_changes_and_renumbering() {
    let files = dpx_set(10);
    let e = env(&as_refs(&files));
    let mut j = MemJournal::default();
    e.run(&mut j, 3).unwrap();

    // A new file that sorts first shifts every sender ID by one; one file
    // changes; one is deleted at the destination.
    write_src(&e.src, "aaa_new.dpx", 1234);
    write_src(&e.src, "reel1/f_0001.dpx", 55);
    fs::remove_file(join_rel(&e.dst, "reel2/f_0002.dpx")).unwrap();

    let r = e.run(&mut j, 3).unwrap();
    assert_eq!(r.verified, 3, "new + changed + deleted-at-destination");
    assert_eq!(r.skipped, 8);
    e.assert_mirrored();
    // Journal IDs stay stable: the new file got a fresh one.
    let recs = j.records().unwrap();
    assert_eq!(recs.len(), 11);
    assert_eq!(recs.last().unwrap().entry.rel_path, "aaa_new.dpx");
}

#[test]
fn leftover_partial_from_a_crash_is_replaced() {
    let e = env(&[("a.dpx", 50_000)]);
    let mut j = MemJournal::default();
    // A previous run crashed while writing: Pending row plus garbage partial.
    j.add_entry(&ManifestEntry {
        id: 0,
        rel_path: "a.dpx".into(),
        size: 50_000,
        mtime: crate::scan::scan(&e.src).unwrap().entries[0].mtime,
        meta: Default::default(),
    })
    .unwrap();
    fs::write(e.dst.join("a.dpx.partial"), b"garbage").unwrap();
    let r = e.run(&mut j, 2).unwrap();
    assert_eq!(r.verified, 1);
    e.assert_mirrored();
}

#[test]
fn unknown_root_is_an_error() {
    let e = env(&[("a", 1)]);
    let remote = Remote {
        root: "nope".into(),
        ..e.remote()
    };
    let res = receive(
        &remote,
        &mut MemJournal::default(),
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &ReceiveConfig::default(),
    );
    assert!(matches!(res, Err(Error::Network(_))), "{res:?}");
}

/// A sender's `Hello` at protocol 6 (before the key handshake).
fn hello_v6(agent: &str) -> Msg {
    Msg::Hello {
        min_version: proto::MIN_PROTO_VERSION,
        max_version: 6,
        agent: agent.into(),
    }
}

/// Windows lists a hard link with the size and time it had when it was last
/// opened through that folder, not with what the file has now.
#[test]
fn a_hard_link_changed_through_its_other_name_is_copied_as_it_is_now() {
    let e = env(&[("a/x.bin", 5000), ("b/other.bin", 10)]);
    let (a, b) = (e.src.join("a/x.bin"), e.src.join("b/x.bin"));
    std::fs::hard_link(&a, &b).unwrap();
    write_src(&e.src, "a/x.bin", 90_000);
    let progress = Arc::new(Progress::default());
    let cfg = ReceiveConfig {
        streams: 2,
        progress: Some(Arc::clone(&progress)),
        ..Default::default()
    };
    let r = receive(
        &e.remote(),
        &mut MemJournal::default(),
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &cfg,
    )
    .unwrap();
    assert!(r.flagged.is_empty() && r.failed.is_empty(), "{r:?}");
    assert_eq!(r.verified, 3);
    e.assert_mirrored();
    let get = |n: &AtomicU64| n.load(Ordering::Relaxed);
    assert_eq!(get(&progress.bytes_total), 180_010);
    assert_eq!(get(&progress.bytes_done), 180_010);
    assert_eq!(get(&progress.files_done), 3);
}

/// Scripted sender: file 0 → Changed every time, file 1 → data whose hash does not
/// match, file 2 → error, file 3 → correct.
fn fake_sender() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { return };
            std::thread::spawn(move || {
                let mut fr = FrameReader::new();
                let mut recv = |c: &mut std::net::TcpStream| match fr.read(c) {
                    Ok(Frame::Control(m)) => Some(m),
                    _ => None,
                };
                let Some(Msg::Hello { .. }) = recv(&mut conn) else {
                    return;
                };
                // Protocol 6: the scripted part needs no key handshake.
                write_msg(&mut conn, &hello_v6("fake")).unwrap();
                let entries: Vec<WireEntry> = (0..4)
                    .map(|i| WireEntry {
                        id: i,
                        path: format!("f{i}"),
                        size: 10,
                        mtime: 0,
                    })
                    .collect();
                match recv(&mut conn) {
                    Some(Msg::OpenJob { .. }) => {
                        write_msg(
                            &mut conn,
                            &Msg::JobOpened {
                                job: 1,
                                files: 4,
                                bytes: 40,
                                skipped: 0,
                            },
                        )
                        .unwrap();
                        let metas =
                            vec![proto::WireMeta::from(&FileMeta::default()); entries.len()];
                        write_msg(
                            &mut conn,
                            &Msg::ManifestBatch {
                                entries,
                                last: true,
                                skipped: 0,
                            },
                        )
                        .unwrap();
                        write_msg(&mut conn, &Msg::ManifestMeta { metas }).unwrap();
                    }
                    Some(Msg::AttachJob { .. }) => {
                        write_msg(
                            &mut conn,
                            &Msg::JobOpened {
                                job: 1,
                                files: 4,
                                bytes: 40,
                                skipped: 0,
                            },
                        )
                        .unwrap();
                    }
                    _ => return,
                }
                while let Some(m) = recv(&mut conn) {
                    let Msg::Read { req, file, .. } = m else {
                        continue;
                    };
                    let data = [file as u8; 10];
                    match file {
                        0 => {
                            proto::write_data(&mut conn, req, file, 0, &data).unwrap();
                            let (size, mtime) = (11, 1);
                            write_msg(&mut conn, &Msg::Changed { req, size, mtime }).unwrap();
                        }
                        1 => {
                            proto::write_data(&mut conn, req, file, 0, &data).unwrap();
                            let wrong = Hasher::digest(b"not this");
                            write_msg(&mut conn, &Msg::file_end(req, Some(wrong))).unwrap();
                        }
                        2 => write_msg(
                            &mut conn,
                            &Msg::Error {
                                req: Some(req),
                                code: ErrorCode::ReadFailed,
                                msg: "disk on fire".into(),
                            },
                        )
                        .unwrap(),
                        _ => {
                            proto::write_data(&mut conn, req, file, 0, &data).unwrap();
                            write_msg(&mut conn, &Msg::file_end(req, Some(Hasher::digest(&data))))
                                .unwrap();
                        }
                    }
                }
            });
        }
    });
    addr
}

#[test]
fn failures_are_reported_and_never_committed() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let dst = tmp.path();
    let remote = Remote {
        addr: fake_sender(),
        root: "any".into(),
        sub_path: None,
    };
    let mut j = MemJournal::default();
    let cfg = ReceiveConfig {
        streams: 2,
        ..Default::default()
    };
    let r = receive(
        &remote,
        &mut j,
        &mut StdFs::new(dst),
        &DirectSink::new(dst, 8192),
        &cfg,
    )
    .unwrap();
    assert_eq!(r.verified, 1);
    let mut failed: Vec<_> = r.failed.iter().map(|(p, _)| p.as_str()).collect();
    failed.sort_unstable();
    assert_eq!(failed, ["f1", "f2"]);
    assert!(r.empty_dirs_untold, "the sender speaks protocol 6");
    // A file that changed at the source is flagged for the user, not failed.
    assert_eq!(r.flagged.len(), 1, "{:?}", r.flagged);
    assert_eq!(r.flagged[0].0, "f0");
    assert!(r.flagged[0].1.contains("changed at source"));
    assert!(
        r.failed
            .iter()
            .any(|(p, why)| p == "f1" && why == "hash mismatch")
    );
    // Only the good file exists, under its final name; no partials.
    let left: Vec<_> = crate::scan::scan(dst)
        .unwrap()
        .entries
        .into_iter()
        .map(|e| e.rel_path)
        .collect();
    assert_eq!(left, ["f3"]);
    assert!(crate::scan::scan(dst).unwrap().issues.is_empty());
    let states: Vec<_> = j.records().unwrap().iter().map(|r| r.state).collect();
    assert_eq!(
        states,
        [
            FileState::Failed,
            FileState::Failed,
            FileState::Failed,
            FileState::Committed
        ]
    );
}

#[test]
fn progress_counts_and_cancel() {
    let files = dpx_set(8);
    let e = env(&as_refs(&files));
    let total: u64 = files.iter().map(|(_, l)| *l as u64).sum();

    // Cancelled before any file starts: nothing is committed, rows stay
    // Pending for the next run.
    let progress = Arc::new(Progress::default());
    progress.cancel();
    let cfg = ReceiveConfig {
        progress: Some(Arc::clone(&progress)),
        streams: 2,
        ..Default::default()
    };
    let mut j = MemJournal::default();
    let res = receive(
        &e.remote(),
        &mut j,
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &cfg,
    );
    assert!(matches!(res, Err(Error::Cancelled)), "{res:?}");
    assert!(
        j.records()
            .unwrap()
            .iter()
            .all(|r| r.state == FileState::Pending)
    );
    // The listing may be cut short by the cancel.
    assert!(progress.files_total.load(Ordering::Relaxed) <= 8);
    assert!(progress.bytes_total.load(Ordering::Relaxed) <= total);

    // A normal run fills the counters.
    let progress = Arc::new(Progress::default());
    let cfg = ReceiveConfig {
        progress: Some(Arc::clone(&progress)),
        ..cfg
    };
    receive(
        &e.remote(),
        &mut j,
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &cfg,
    )
    .unwrap();
    assert_eq!(progress.files_done.load(Ordering::Relaxed), 8);
    assert_eq!(progress.bytes_done.load(Ordering::Relaxed), total);
    assert_eq!(progress.bytes_skipped.load(Ordering::Relaxed), 0);
    assert_eq!(progress.files_failed.load(Ordering::Relaxed), 0);
    // Nothing is being received once it ended, and each file ended once.
    assert!(progress.current_files().is_empty());
    let mut a = progress.activity();
    a.ended.sort_unstable();
    let all: Vec<u64> = j.records().unwrap().iter().map(|r| r.entry.id).collect();
    assert_eq!((a.receiving, a.arrived, a.ended), (vec![], vec![], all));
    assert!(a.amounts.is_empty());
    assert_eq!(progress.bytes_to_read_back.load(Ordering::Relaxed), 0);
    e.assert_mirrored();

    // A resume counts the files already there as done, and as skipped so the
    // rate shown is only what this run moved.
    let progress = Arc::new(Progress::default());
    let cfg = ReceiveConfig {
        progress: Some(Arc::clone(&progress)),
        ..cfg
    };
    receive(
        &e.remote(),
        &mut j,
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &cfg,
    )
    .unwrap();
    assert_eq!(progress.bytes_done.load(Ordering::Relaxed), total);
    assert_eq!(progress.bytes_skipped.load(Ordering::Relaxed), total);
}

/// Fails writes to one file; everything else goes to a [`DirectSink`].
struct FlakySink {
    inner: DirectSink,
    bad: &'static str,
}

struct FailingWriter;

impl PartialWriter for FailingWriter {
    fn write(&mut self, _: &[u8]) -> std::io::Result<()> {
        Err(std::io::Error::other("disk full (test)"))
    }
    fn checkpoint(&mut self) -> std::io::Result<u64> {
        Err(std::io::Error::other("unreachable in test"))
    }
    fn finish(self: Box<Self>) -> std::io::Result<u64> {
        Err(std::io::Error::other("unreachable in test"))
    }
}

impl PartialSink for FlakySink {
    fn create(&self, rel: &str, size: u64) -> std::io::Result<Box<dyn PartialWriter>> {
        if rel.starts_with(self.bad) {
            // Create it for real so the cleanup of the partial is exercised.
            drop(self.inner.create(rel, size)?);
            Ok(Box::new(FailingWriter))
        } else {
            self.inner.create(rel, size)
        }
    }
    fn resume(
        &self,
        rel: &str,
        size: u64,
        at: u64,
        hasher: &mut Hasher,
        read: &mut dyn FnMut(u64),
    ) -> std::io::Result<Box<dyn PartialWriter>> {
        self.inner.resume(rel, size, at, hasher, read)
    }
    fn read_back(&self, rel: &str, read: &mut dyn FnMut(u64)) -> std::io::Result<(u64, Digest)> {
        self.inner.read_back(rel, read)
    }
}

#[test]
fn local_write_failure_fails_that_file_and_others_still_arrive() {
    let set = dpx_set(30);
    let e = env(&as_refs(&set));
    let bad = "reel1/f_0004.dpx";
    let sink = FlakySink {
        inner: DirectSink::new(&e.dst, 8192),
        bad,
    };
    let progress = Arc::new(Progress::default());
    let cfg = ReceiveConfig {
        streams: 3,
        window: 20_000,
        read_back: true,
        progress: Some(Arc::clone(&progress)),
        ..Default::default()
    };
    let mut journal = MemJournal::default();
    let report = receive(
        &e.remote(),
        &mut journal,
        &mut StdFs::new(&e.dst),
        &sink,
        &cfg,
    )
    .unwrap();
    assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
    assert_eq!(report.failed[0].0, bad);
    assert!(
        report.failed[0].1.contains("disk full"),
        "{:?}",
        report.failed
    );
    assert_eq!(report.verified, 29);
    // Nothing is left to read back, though that file never was.
    let get = |n: &AtomicU64| n.load(Ordering::Relaxed);
    assert!(get(&progress.bytes_to_read_back) > 0);
    assert_eq!(
        get(&progress.bytes_read_back),
        get(&progress.bytes_to_read_back)
    );
    assert!(!join_rel(&e.dst, bad).exists());
    assert!(!join_rel(&e.dst, &format!("{bad}.partial")).exists());

    // A clean resume fetches only the failed file.
    let report = e.run(&mut journal, 2).unwrap();
    assert_eq!((report.verified, report.skipped), (1, 29));
    e.assert_mirrored();
}

/// A folder where a file should go ends the job with an error; it must not
/// leave the streams waiting (the job then never ended).
#[test]
fn an_error_at_the_destination_ends_the_job() {
    // Found while listing (skip-identical looks at what is there), or only
    // when the finished file gets its name (overwrite).
    for on_conflict in [ConflictPolicy::SkipIdentical, ConflictPolicy::Overwrite] {
        let set = dpx_set(60);
        // Slow listing: the error comes while files are still listed.
        let e = env_with(&as_refs(&set), std::time::Duration::from_millis(5));
        fs::create_dir_all(join_rel(&e.dst, "reel0/f_0000.dpx/in_the_way")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let cfg = ReceiveConfig {
                on_conflict,
                ..Default::default()
            };
            let r = receive(
                &e.remote(),
                &mut MemJournal::default(),
                &mut StdFs::new(&e.dst),
                &DirectSink::new(&e.dst, 8192),
                &cfg,
            );
            let _ = tx.send(r);
        });
        let r = rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the job never ended");
        assert!(matches!(r, Err(Error::Io(_))), "{r:?}");
    }
}

/// Sender that opens a job with one file and then never sends any data.
fn stalling_sender() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { return };
            std::thread::spawn(move || {
                let mut fr = FrameReader::new();
                let mut recv = |c: &mut std::net::TcpStream| match fr.read(c) {
                    Ok(Frame::Control(m)) => Some(m),
                    _ => None,
                };
                let Some(Msg::Hello { .. }) = recv(&mut conn) else {
                    return;
                };
                // Protocol 6: the scripted part needs no key handshake.
                write_msg(&mut conn, &hello_v6("stall")).unwrap();
                let opened = Msg::JobOpened {
                    job: 1,
                    files: 1,
                    bytes: 10,
                    skipped: 0,
                };
                if let Some(Msg::OpenJob { .. }) = recv(&mut conn) {
                    write_msg(&mut conn, &opened).unwrap();
                    let entries = vec![WireEntry {
                        id: 0,
                        path: "f".into(),
                        size: 10,
                        mtime: 0,
                    }];
                    let metas = vec![proto::WireMeta::from(&FileMeta::default()); entries.len()];
                    write_msg(
                        &mut conn,
                        &Msg::ManifestBatch {
                            entries,
                            last: true,
                            skipped: 0,
                        },
                    )
                    .unwrap();
                    write_msg(&mut conn, &Msg::ManifestMeta { metas }).unwrap();
                }
                // Swallow everything, answer nothing.
                while recv(&mut conn).is_some() {}
            });
        }
    });
    addr
}

fn stalled_receive(cfg: &ReceiveConfig) -> (Result<ReceiveReport>, std::time::Duration) {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let remote = Remote {
        addr: stalling_sender(),
        root: "x".into(),
        sub_path: None,
    };
    let t = std::time::Instant::now();
    let r = receive(
        &remote,
        &mut MemJournal::default(),
        &mut StdFs::new(tmp.path()),
        &DirectSink::new(tmp.path(), 8192),
        cfg,
    );
    (r, t.elapsed())
}

#[test]
fn silent_sender_times_out_instead_of_hanging() {
    let cfg = ReceiveConfig {
        streams: 1,
        idle_timeout: std::time::Duration::from_millis(300),
        ..Default::default()
    };
    let (r, took) = stalled_receive(&cfg);
    // Worth trying again: a dropped link looks just like this.
    assert!(matches!(r, Err(Error::ConnectionLost(_))), "{r:?}");
    let err = r.unwrap_err().to_string();
    assert!(err.contains("files left"), "{err}");
    assert!(err.contains("MTU"), "stall hint missing: {err}");
    assert!(took < std::time::Duration::from_secs(5), "{took:?}");
}

#[test]
fn stall_after_data_blames_the_link_not_the_mtu() {
    let timeout = ProtoError::Io(std::io::Error::from(std::io::ErrorKind::TimedOut));
    let idle = std::time::Duration::from_secs(60);
    let before = describe_read_error(&timeout, idle, false);
    assert!(before.contains("MTU"), "{before}");
    let after = describe_read_error(&timeout, idle, true);
    assert!(!after.contains("MTU"), "{after}");
    assert!(after.contains("resume"), "{after}");
    // Other errors pass through unchanged.
    let reset = ProtoError::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
    assert!(!describe_read_error(&reset, idle, false).contains("MTU"));
}

#[test]
fn cancel_interrupts_a_stalled_read() {
    let progress = Arc::new(Progress::default());
    let cfg = ReceiveConfig {
        streams: 1,
        idle_timeout: std::time::Duration::from_secs(600),
        progress: Some(Arc::clone(&progress)),
        ..Default::default()
    };
    let p = Arc::clone(&progress);
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        p.cancel();
    });
    let (r, took) = stalled_receive(&cfg);
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    assert!(took < std::time::Duration::from_secs(5), "{took:?}");
}

/// Also when it comes while the streams connect. On Windows about one in a
/// hundred of these used to wait for the timeout.
#[test]
fn cancel_while_connecting_does_not_hang() {
    std::thread::scope(|s| {
        for t in 0..8u64 {
            s.spawn(move || {
                for i in 0..40u64 {
                    let progress = Arc::new(Progress::default());
                    let cfg = ReceiveConfig {
                        streams: 1,
                        idle_timeout: std::time::Duration::from_secs(30),
                        progress: Some(Arc::clone(&progress)),
                        ..Default::default()
                    };
                    let after = std::time::Duration::from_micros((i * 8 + t) * 100);
                    std::thread::spawn(move || {
                        std::thread::sleep(after);
                        progress.cancel();
                    });
                    let (r, took) = stalled_receive(&cfg);
                    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
                    assert!(took.as_secs() < 20, "cancelled after {after:?}: {took:?}");
                }
            });
        }
    });
}

#[test]
fn automatic_streams_add_and_retire_without_losing_files() {
    // A tiny window makes the tuner add and retire streams many times
    // during the job; every file must still arrive exactly once.
    let set = dpx_set(300);
    let e = env(&as_refs(&set));
    let progress = Arc::new(Progress::default());
    let cfg = ReceiveConfig {
        streams: 0,
        max_streams: 6,
        tune_window: std::time::Duration::from_millis(5),
        window: 20_000,
        progress: Some(Arc::clone(&progress)),
        ..Default::default()
    };
    let mut journal = MemJournal::default();
    let report = receive(
        &e.remote(),
        &mut journal,
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &cfg,
    )
    .unwrap();
    assert_eq!(report.verified, 300, "{:?}", report.failed);
    assert!(report.failed.is_empty());
    assert_eq!(progress.streams.load(Ordering::Relaxed), 0);
    e.assert_mirrored();
}

/// Most streams an automatic copy of `e` had at once, sampled while it ran.
fn most_streams(e: &Env) -> u64 {
    let progress = Arc::new(Progress::default());
    let cfg = ReceiveConfig {
        window: 20_000,
        progress: Some(Arc::clone(&progress)),
        ..Default::default()
    };
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        let sampler = s.spawn(|| {
            let mut most = 0;
            while !done.load(Ordering::Relaxed) {
                most = most.max(progress.streams.load(Ordering::Relaxed));
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            most
        });
        let r = receive(
            &e.remote(),
            &mut MemJournal::default(),
            &mut StdFs::new(&e.dst),
            &DirectSink::new(&e.dst, 8192),
            &cfg,
        );
        done.store(true, Ordering::Relaxed);
        assert!(r.unwrap().failed.is_empty());
        sampler.join().unwrap()
    })
}

#[test]
fn automatic_streams_start_with_two_and_with_more_for_small_files() {
    // Too short for the tuner to change anything (its window is 5 s).
    let e = env(&[
        ("a.mov", 9_000_000),
        ("b.mov", 9_000_000),
        ("c.mov", 9_000_000),
    ]);
    assert_eq!(most_streams(&e), 2);
    let set: Vec<_> = (0..400).map(|i| (format!("s/{i}.txt"), 3000)).collect();
    let e = env(&as_refs(&set));
    assert_eq!(most_streams(&e), SMALL_FILE_STREAMS as u64);
    e.assert_mirrored();
}

#[test]
fn stream_count_retires_only_above_target() {
    let c = StreamCount::default();
    c.target.store(2, Ordering::Relaxed);
    c.running.store(3, Ordering::Relaxed);
    assert!(c.try_retire());
    assert!(!c.try_retire());
    assert_eq!(c.running.load(Ordering::Relaxed), 2);
}

#[test]
fn fetching_starts_while_the_sender_still_scans() {
    let set = dpx_set(120);
    let e = env_with(&as_refs(&set), std::time::Duration::from_millis(4));
    let progress = Arc::new(Progress::default());
    let cfg = ReceiveConfig {
        streams: 2,
        progress: Some(Arc::clone(&progress)),
        ..Default::default()
    };
    // Watch for a committed file while the listing is still incomplete.
    let early = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (p, early, stop) = (Arc::clone(&progress), Arc::clone(&early), Arc::clone(&stop));
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let listed = p.files_total.load(Ordering::Relaxed);
                if p.files_done.load(Ordering::Relaxed) > 0 && listed < 120 {
                    early.store(true, Ordering::Relaxed);
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        })
    };
    let report = receive(
        &e.remote(),
        &mut MemJournal::default(),
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &cfg,
    )
    .unwrap();
    stop.store(true, Ordering::Relaxed);
    watcher.join().unwrap();
    assert_eq!(report.verified, 120);
    assert!(
        early.load(Ordering::Relaxed),
        "no file finished before the listing ended"
    );
    e.assert_mirrored();
}

#[test]
fn cancel_during_the_listing_then_resume() {
    let set = dpx_set(120);
    // A slow listing (1.2 s) so slow CI runners cancel well before its end.
    let e = env_with(&as_refs(&set), std::time::Duration::from_millis(10));
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let db = tmp.path().join("journal.db");
    let progress = Arc::new(Progress::default());
    let cfg = ReceiveConfig {
        streams: 2,
        progress: Some(Arc::clone(&progress)),
        ..Default::default()
    };
    {
        let p = Arc::clone(&progress);
        std::thread::spawn(move || {
            while p.files_done.load(Ordering::Relaxed) < 5 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            p.cancel();
        });
    }
    let mut j = SqliteJournal::open(&db).unwrap();
    let r = receive(
        &e.remote(),
        &mut j,
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &cfg,
    );
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    let listed = progress.files_total.load(Ordering::Relaxed);
    assert!(
        listed < 120,
        "cancel came after the listing ({listed} files)"
    );
    drop(j);

    // The next run lists everything, skips what was committed, fetches the rest.
    let mut j = SqliteJournal::open(&db).unwrap();
    let report = e.run(&mut j, 2).unwrap();
    assert!(report.skipped >= 5, "{report:?}");
    assert_eq!(report.skipped + report.verified, 120);
    e.assert_mirrored();
}

#[test]
fn filters_leave_files_untouched_and_a_wider_run_fetches_the_rest() {
    use crate::filter::{Filter, FrameRange, Glob};
    let mut files = dpx_set(60);
    files.push(("reel1/notes.txt".into(), 10));
    files.push(("reel1/f_0013.dpx.tmp".into(), 10));
    let e = env(&as_refs(&files));
    let mut journal = MemJournal::default();
    let progress = Arc::new(Progress::default());
    let cfg = ReceiveConfig {
        progress: Some(progress.clone()),
        streams: 2,
        filter: Filter {
            include: vec![Glob::new("reel1/**").unwrap()],
            exclude: vec![Glob::new("*.tmp").unwrap()],
            frames: Some(FrameRange::parse("10-30").unwrap()),
            ..Default::default()
        },
        ..Default::default()
    };
    let r = receive(
        &e.remote(),
        &mut journal,
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &cfg,
    )
    .unwrap();
    // reel1 holds frames 1, 4, 7, …: those in 10..=30 are 10, 13, …, 28.
    let want: Vec<String> = (10..=30)
        .filter(|i| i % 3 == 1)
        .map(|i| format!("reel1/f_{i:04}.dpx"))
        .collect();
    assert_eq!(r.verified, want.len() as u64);
    assert_eq!(r.filtered, files.len() as u64 - want.len() as u64);
    assert_eq!(
        progress.files_total.load(Ordering::Relaxed),
        want.len() as u64
    );
    let got = crate::scan::scan(&e.dst).unwrap();
    let mut got: Vec<String> = got.entries.into_iter().map(|x| x.rel_path).collect();
    got.sort();
    assert_eq!(got, want);

    // Same journal, no filter: only the files left out before are fetched.
    let r = e.run(&mut journal, 2).unwrap();
    assert_eq!(r.skipped, want.len() as u64);
    assert_eq!(r.verified, files.len() as u64 - want.len() as u64);
    assert_eq!(r.filtered, 0);
    e.assert_mirrored();
}

/// Put `data` at `rel` in the destination with the source file's mtime
/// (`same_time`) or an hour older.
fn put_dst(e: &Env, rel: &str, data: &[u8], same_time: bool) {
    let p = join_rel(&e.dst, rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, data).unwrap();
    let mut t = fs::metadata(join_rel(&e.src, rel))
        .unwrap()
        .modified()
        .unwrap();
    if !same_time {
        t -= std::time::Duration::from_secs(3600);
    }
    fs::File::options()
        .write(true)
        .open(&p)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

fn run_policy<J: Journal + Send>(
    e: &Env,
    journal: &mut J,
    on_conflict: ConflictPolicy,
) -> ReceiveReport {
    let cfg = ReceiveConfig {
        streams: 2,
        on_conflict,
        ..Default::default()
    };
    receive(
        &e.remote(),
        journal,
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &cfg,
    )
    .unwrap()
}

/// a.dpx: same size and time at the destination but other bytes (so a skip
/// is visible); b.dpx: different; c.dpx: missing.
fn conflict_env() -> Env {
    let e = env(&[("r/a.dpx", 3000), ("r/b.dpx", 4000), ("r/c.dpx", 5000)]);
    put_dst(&e, "r/a.dpx", &[7u8; 3000], true);
    put_dst(&e, "r/b.dpx", b"older version", false);
    e
}

fn dst_bytes(e: &Env, rel: &str) -> Vec<u8> {
    fs::read(join_rel(&e.dst, rel)).unwrap()
}

#[test]
fn conflict_skip_identical_replaces_only_what_differs() {
    let e = conflict_env();
    let mut j = MemJournal::default();
    let r = run_policy(&e, &mut j, ConflictPolicy::SkipIdentical);
    assert_eq!((r.verified, r.skipped, r.identical), (2, 1, 1));
    assert!(r.kept.is_empty() && r.renamed.is_empty());
    assert_eq!(
        dst_bytes(&e, "r/a.dpx"),
        vec![7u8; 3000],
        "identical by size and time: left alone"
    );
    assert_eq!(dst_bytes(&e, "r/b.dpx"), content("r/b.dpx", 4000));
    assert_eq!(dst_bytes(&e, "r/c.dpx"), content("r/c.dpx", 5000));
    // Again: still skipped, the rest is committed.
    let r = run_policy(&e, &mut j, ConflictPolicy::SkipIdentical);
    assert_eq!((r.verified, r.skipped, r.identical), (0, 3, 1));
}

#[test]
fn conflict_overwrite_replaces_everything() {
    let e = conflict_env();
    let r = run_policy(&e, &mut MemJournal::default(), ConflictPolicy::Overwrite);
    assert_eq!((r.verified, r.skipped, r.identical), (3, 0, 0));
    e.assert_mirrored();
}

#[test]
fn conflict_skip_never_touches_existing_files() {
    let e = conflict_env();
    let mut j = MemJournal::default();
    let r = run_policy(&e, &mut j, ConflictPolicy::Skip);
    assert_eq!((r.verified, r.skipped, r.identical), (1, 1, 1));
    assert_eq!(r.kept, ["r/b.dpx"]);
    assert_eq!(dst_bytes(&e, "r/b.dpx"), b"older version");
    let r = run_policy(&e, &mut j, ConflictPolicy::Skip);
    assert_eq!((r.verified, r.kept.len()), (0, 1));
    // Changing the policy later copies it after all.
    let r = run_policy(&e, &mut j, ConflictPolicy::Overwrite);
    assert_eq!(r.verified, 2, "b.dpx and a.dpx (other bytes) are fetched");
    e.assert_mirrored();
}

#[test]
fn conflict_rename_keeps_the_old_file_aside() {
    let e = conflict_env();
    fs::write(join_rel(&e.dst, "r/b (old).dpx"), b"an even older one").unwrap();
    let r = run_policy(&e, &mut MemJournal::default(), ConflictPolicy::Rename);
    assert_eq!((r.verified, r.identical), (2, 1));
    assert_eq!(
        r.renamed,
        [("r/b.dpx".to_string(), "r/b (old 2).dpx".to_string())]
    );
    assert_eq!(dst_bytes(&e, "r/b.dpx"), content("r/b.dpx", 4000));
    assert_eq!(dst_bytes(&e, "r/b (old 2).dpx"), b"older version");
    assert_eq!(dst_bytes(&e, "r/b (old).dpx"), b"an even older one");
    assert_eq!(dst_bytes(&e, "r/a.dpx"), vec![7u8; 3000]);
}

#[test]
fn conflict_ask_waits_for_a_decision_per_file() {
    let e = conflict_env();
    put_dst(&e, "r/c.dpx", b"third", false);
    let mut j = MemJournal::default();
    let r = run_policy(&e, &mut j, ConflictPolicy::Ask);
    assert_eq!((r.verified, r.identical), (0, 1));
    assert_eq!(r.conflicts, ["r/b.dpx", "r/c.dpx"]);
    assert_eq!(dst_bytes(&e, "r/b.dpx"), b"older version");
    assert_eq!(dst_bytes(&e, "r/c.dpx"), b"third");

    // Decide b.dpx only: rename it; c.dpx still waits.
    let cfg = ReceiveConfig {
        streams: 2,
        on_conflict: ConflictPolicy::Ask,
        decisions: [("r/b.dpx".to_string(), ConflictPolicy::Rename)].into(),
        ..Default::default()
    };
    let r = receive(
        &e.remote(),
        &mut j,
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &cfg,
    )
    .unwrap();
    assert_eq!(r.verified, 1);
    assert_eq!(
        r.renamed,
        [("r/b.dpx".to_string(), "r/b (old).dpx".to_string())]
    );
    assert_eq!(r.conflicts, ["r/c.dpx"]);
    assert_eq!(dst_bytes(&e, "r/b.dpx"), content("r/b.dpx", 4000));
    assert_eq!(dst_bytes(&e, "r/c.dpx"), b"third");
}

/// A finished copy of `r/a.dpx` and `r/b.dpx`, with `b` changed at the
/// destination since.
fn edited_env(edit: &[u8]) -> (Env, MemJournal) {
    let e = env(&[("r/a.dpx", 3000), ("r/b.dpx", 4000)]);
    let mut j = MemJournal::default();
    assert_eq!(e.run(&mut j, 2).unwrap().verified, 2);
    put_dst(&e, "r/b.dpx", edit, false);
    (e, j)
}

#[test]
fn a_file_changed_at_the_destination_since_is_up_to_the_policy() {
    // Of another size, and of the same.
    for edit in [b"edited".to_vec(), vec![7u8; 4000]] {
        for policy in [ConflictPolicy::SkipIdentical, ConflictPolicy::Overwrite] {
            let (e, mut j) = edited_env(&edit);
            let r = run_policy(&e, &mut j, policy);
            assert_eq!((r.verified, r.skipped), (1, 1), "{policy:?}");
            e.assert_mirrored();
            let r = run_policy(&e, &mut j, policy);
            assert_eq!((r.verified, r.skipped), (0, 2), "{policy:?}");
        }

        let (e, mut j) = edited_env(&edit);
        for _ in 0..2 {
            let r = run_policy(&e, &mut j, ConflictPolicy::Skip);
            assert_eq!((r.verified, r.skipped), (0, 1));
            assert_eq!(r.kept, ["r/b.dpx"]);
            let r = run_policy(&e, &mut j, ConflictPolicy::Ask);
            assert_eq!((r.verified, r.skipped), (0, 1));
            assert_eq!(r.conflicts, ["r/b.dpx"]);
            assert_eq!(dst_bytes(&e, "r/b.dpx"), edit);
        }

        let r = run_policy(&e, &mut j, ConflictPolicy::Rename);
        assert_eq!((r.verified, r.skipped), (1, 1));
        assert_eq!(dst_bytes(&e, "r/b.dpx"), content("r/b.dpx", 4000));
        assert_eq!(dst_bytes(&e, "r/b (old).dpx"), edit);
    }
}

/// Some disks don't keep times, and some programs change nothing else.
#[test]
fn a_copied_file_with_another_time_only_is_still_done() {
    for policy in [
        ConflictPolicy::SkipIdentical,
        ConflictPolicy::Overwrite,
        ConflictPolicy::Ask,
        ConflictPolicy::Rename,
    ] {
        let (e, mut j) = edited_env(&content("r/b.dpx", 4000));
        let r = run_policy(&e, &mut j, policy);
        assert_eq!((r.verified, r.skipped), (0, 2), "{policy:?}");
        assert!(r.conflicts.is_empty() && r.renamed.is_empty());
    }
}

/// Only what a run copies is looked at: the rest is none of its business.
#[test]
fn a_changed_file_that_the_filter_leaves_out_stays_as_it_is() {
    let (e, mut j) = edited_env(b"edited");
    let cfg = ReceiveConfig {
        streams: 2,
        filter: crate::filter::Filter {
            exclude: vec![crate::filter::Glob::new("b.dpx").unwrap()],
            ..Default::default()
        },
        ..Default::default()
    };
    let r = receive(
        &e.remote(),
        &mut j,
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &cfg,
    )
    .unwrap();
    assert_eq!((r.verified, r.skipped, r.filtered), (0, 1, 1));
    assert_eq!(dst_bytes(&e, "r/b.dpx"), b"edited");
}

#[test]
fn compare_by_hash_looks_at_contents_not_times() {
    // a.dpx: same size and time, other bytes -> differs by hash.
    // b.dpx: other size -> differs without hashing.
    // d.dpx: same bytes, an hour older -> identical by hash.
    let e = env(&[
        ("r/a.dpx", 3000),
        ("r/b.dpx", 4000),
        ("r/c.dpx", 5000),
        ("r/d.dpx", 6000),
    ]);
    put_dst(&e, "r/a.dpx", &[7u8; 3000], true);
    put_dst(&e, "r/b.dpx", b"older version", false);
    put_dst(&e, "r/d.dpx", &content("r/d.dpx", 6000), false);
    let cfg = ReceiveConfig {
        streams: 2,
        compare: crate::conflict::Compare::Hash,
        ..Default::default()
    };
    let r = receive(
        &e.remote(),
        &mut MemJournal::default(),
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &cfg,
    )
    .unwrap();
    assert_eq!(
        (r.verified, r.skipped, r.identical, r.compared_by_hash),
        (3, 1, 1, 2)
    );
    assert_eq!(dst_bytes(&e, "r/a.dpx"), content("r/a.dpx", 3000));
    assert_eq!(dst_bytes(&e, "r/b.dpx"), content("r/b.dpx", 4000));
    assert_eq!(dst_bytes(&e, "r/c.dpx"), content("r/c.dpx", 5000));
    // d.dpx was left alone, older time included.
    let src_t = fs::metadata(join_rel(&e.src, "r/d.dpx"))
        .unwrap()
        .modified()
        .unwrap();
    let dst_t = fs::metadata(join_rel(&e.dst, "r/d.dpx"))
        .unwrap()
        .modified()
        .unwrap();
    assert!(dst_t < src_t);
}

/// Copy the `src` export into `dst` with these metadata options.
fn run_meta(e: &Env, dst: &Path, metadata: MetaOptions) -> ReceiveReport {
    fs::create_dir_all(dst).unwrap();
    let cfg = ReceiveConfig {
        streams: 1,
        metadata,
        ..Default::default()
    };
    receive(
        &e.remote(),
        &mut MemJournal::default(),
        &mut StdFs::new(dst),
        &DirectSink::new(dst, 8192),
        &cfg,
    )
    .unwrap()
}

#[test]
fn attributes_and_creation_times_are_copied_only_when_asked() {
    let e = env(&[("a.dpx", 5000), ("ro.dpx", 3000)]);
    let src = |rel: &str| join_rel(&e.src, rel);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(src("a.dpx"), fs::Permissions::from_mode(0o604)).unwrap();
        fs::set_permissions(src("ro.dpx"), fs::Permissions::from_mode(0o444)).unwrap();
    }
    #[cfg(windows)]
    {
        use gannet_sys::meta::{ATTR_HIDDEN, ATTR_READONLY, set_windows_attributes};
        use std::os::windows::fs::FileTimesExt;
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::OpenOptions::new()
            .write(true)
            .open(src("a.dpx"))
            .unwrap()
            .set_times(fs::FileTimes::new().set_created(old))
            .unwrap();
        set_windows_attributes(&src("a.dpx"), ATTR_HIDDEN).unwrap();
        set_windows_attributes(&src("ro.dpx"), ATTR_READONLY).unwrap();
    }
    let plain = e.dst.join("plain");
    let kept = e.dst.join("kept");
    run_meta(&e, &plain, MetaOptions::default());
    let all = MetaOptions {
        created: true,
        attributes: true,
    };
    let r = run_meta(&e, &kept, all);
    assert_eq!(r.verified, 2);
    let meta = |dir: &Path, rel: &str| fs::metadata(join_rel(dir, rel)).unwrap();
    // Without the options a copy is a plain, writable file.
    assert!(!meta(&plain, "ro.dpx").permissions().readonly());
    assert!(meta(&kept, "ro.dpx").permissions().readonly());
    for rel in ["a.dpx", "ro.dpx"] {
        assert_eq!(
            meta(&kept, rel).modified().unwrap(),
            meta(&e.src, rel).modified().unwrap()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |dir: &Path, rel: &str| meta(dir, rel).permissions().mode() & 0o7777;
        assert_eq!(mode(&kept, "a.dpx"), 0o604);
        assert_eq!(mode(&kept, "ro.dpx"), 0o444);
        assert_ne!(mode(&plain, "a.dpx"), 0o604);
    }
    #[cfg(windows)]
    {
        use gannet_sys::meta::{ATTR_HIDDEN, COPIED_ATTRS};
        use std::os::windows::fs::MetadataExt;
        let attrs = |dir: &Path, rel: &str| meta(dir, rel).file_attributes() & COPIED_ATTRS;
        assert_eq!(attrs(&kept, "a.dpx") & ATTR_HIDDEN, ATTR_HIDDEN);
        assert_eq!(attrs(&plain, "a.dpx") & ATTR_HIDDEN, 0);
        let created = |dir: &Path| meta(dir, "a.dpx").created().unwrap();
        assert_eq!(created(&kept), created(&e.src));
        assert_ne!(created(&plain), created(&e.src));
    }
    // Read-only copies are left removable for the temp dir cleanup.
    for dir in [&kept, &e.src] {
        let p = join_rel(dir, "ro.dpx");
        let mut perms = fs::metadata(&p).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(&p, perms).unwrap();
    }
}

#[test]
fn metadata_options_need_a_protocol_4_sender() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut fr = FrameReader::new();
        let _hello = fr.read(&mut conn).unwrap();
        write_msg(
            &mut conn,
            &Msg::Hello {
                min_version: 2,
                max_version: 3,
                agent: "old".into(),
            },
        )
        .unwrap();
        let _open = fr.read(&mut conn).unwrap();
        write_msg(
            &mut conn,
            &Msg::JobOpened {
                job: 1,
                files: 0,
                bytes: 0,
                skipped: 0,
            },
        )
        .unwrap();
    });
    let tmp = tempfile::tempdir().unwrap();
    let cfg = ReceiveConfig {
        metadata: MetaOptions {
            created: false,
            attributes: true,
        },
        ..Default::default()
    };
    let err = receive(
        &Remote {
            addr,
            root: "src".into(),
            sub_path: None,
        },
        &mut MemJournal::default(),
        &mut StdFs::new(tmp.path()),
        &DirectSink::new(tmp.path(), 8192),
        &cfg,
    )
    .unwrap_err();
    assert!(err.to_string().contains("protocol 4"), "{err}");
}

/// Copy with checkpoints every 64 KiB for every file.
fn run_resumable<J: Journal + Send>(e: &Env, journal: &mut J) -> Result<ReceiveReport> {
    let cfg = ReceiveConfig {
        streams: 1,
        window: 20_000,
        resume_min: 0,
        checkpoint_every: 64 << 10,
        ..Default::default()
    };
    receive(
        &e.remote(),
        journal,
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &cfg,
    )
}

/// Journal wrapper that records every checkpoint.
#[derive(Default)]
struct Watched {
    inner: MemJournal,
    checkpoints: Vec<(FileId, u64)>,
}

impl Journal for Watched {
    fn add_entry(&mut self, entry: &ManifestEntry) -> Result<()> {
        self.inner.add_entry(entry)
    }
    fn set_state(&mut self, id: FileId, state: FileState, expected: Option<Digest>) -> Result<()> {
        self.inner.set_state(id, state, expected)
    }
    fn reset_entry(&mut self, entry: &ManifestEntry) -> Result<()> {
        self.inner.reset_entry(entry)
    }
    fn set_checkpoint(&mut self, id: FileId, offset: u64) -> Result<()> {
        self.checkpoints.push((id, offset));
        self.inner.set_checkpoint(id, offset)
    }
    fn get(&mut self, id: FileId) -> Result<crate::journal::FileRecord> {
        self.inner.get(id)
    }
    fn records(&mut self) -> Result<Vec<crate::journal::FileRecord>> {
        self.inner.records()
    }
}

#[test]
fn large_files_record_checkpoints_while_copying() {
    let e = env(&[("big.mov", 300_000), ("small.dpx", 1000)]);
    let mut j = Watched::default();
    let r = run_resumable(&e, &mut j).unwrap();
    assert_eq!((r.verified, r.resumed), (2, 0));
    e.assert_mirrored();
    let offsets: Vec<u64> = j.checkpoints.iter().map(|c| c.1).collect();
    // Every 64 KiB, at what the writer had on disk (whole 8 KiB blocks).
    assert_eq!(offsets.len(), 4, "{offsets:?}");
    for (i, &o) in offsets.iter().enumerate() {
        let mark = (i as u64 + 1) * 65_536;
        assert!(
            o % 8192 == 0 && o >= mark && o < mark + 32_768,
            "{offsets:?}"
        );
    }
    for rec in j.records().unwrap() {
        assert_eq!((rec.state, rec.resume_at), (FileState::Committed, 0));
    }
}

#[test]
fn a_file_of_any_size_records_checkpoints_as_time_passes() {
    let e = env(&[("frame.dpx", 100_000)]);
    let run = |after| {
        let mut j = Watched::default();
        let cfg = ReceiveConfig {
            streams: 1,
            window: 20_000,
            checkpoint_after: after,
            ..Default::default()
        };
        let sink = DirectSink::new(&e.dst, 8192);
        let r = receive(&e.remote(), &mut j, &mut StdFs::new(&e.dst), &sink, &cfg).unwrap();
        assert_eq!((r.verified, r.resumed), (1, 0));
        e.assert_mirrored();
        fs::remove_file(e.dst.join("frame.dpx")).unwrap();
        j.checkpoints.iter().map(|c| c.1).collect::<Vec<u64>>()
    };
    assert_eq!(run(Duration::from_secs(600)), [], "it arrived long before");
    let offsets = run(Duration::ZERO);
    assert!(!offsets.is_empty());
    // Only where something new is on disk.
    assert!(offsets.is_sorted_by(|a, b| a < b), "{offsets:?}");
    assert!(offsets.iter().all(|o| o % 8192 == 0), "{offsets:?}");
}

/// The journal and `.partial` an interrupted run leaves: `at` bytes durable,
/// then `tail` (what was written after the checkpoint, not trusted).
fn interrupted(e: &Env, rel: &str, prefix: &[u8], at: u64, tail: &[u8]) -> MemJournal {
    let src = crate::scan::scan(&e.src).unwrap();
    let entry = src.entries.iter().find(|x| x.rel_path == rel).unwrap();
    let mut j = MemJournal::default();
    j.add_entry(entry).unwrap();
    j.set_checkpoint(entry.id, at).unwrap();
    let mut data = prefix.to_vec();
    data.extend_from_slice(tail);
    fs::write(join_rel(&e.dst, &entry.partial_path()), data).unwrap();
    j
}

#[test]
fn interrupted_large_file_continues_from_its_checkpoint() {
    let size = 300_000;
    let e = env(&[("big.mov", size)]);
    let want = content("big.mov", size);
    let at = 131_072;
    // Junk after the checkpoint must be overwritten.
    let mut j = interrupted(&e, "big.mov", &want[..at], at as u64, &[0xAA; 5000]);
    let progress = Arc::new(Progress::default());
    let cfg = ReceiveConfig {
        streams: 1,
        progress: Some(Arc::clone(&progress)),
        resume_min: 0,
        checkpoint_every: 64 << 10,
        ..Default::default()
    };
    let r = receive(
        &e.remote(),
        &mut j,
        &mut StdFs::new(&e.dst),
        &DirectSink::new(&e.dst, 8192),
        &cfg,
    )
    .unwrap();
    assert_eq!((r.verified, r.resumed), (1, 1));
    assert_eq!(
        r.bytes,
        (size - at) as u64,
        "only the rest crossed the wire"
    );
    assert_eq!(progress.bytes_skipped.load(Ordering::Relaxed), at as u64);
    e.assert_mirrored();
}

#[test]
fn a_bad_partial_prefix_fails_the_hash_and_the_next_run_starts_over() {
    let size = 300_000;
    let e = env(&[("big.mov", size)]);
    let mut prefix = content("big.mov", size)[..65_536].to_vec();
    prefix[100] ^= 1;
    let mut j = interrupted(&e, "big.mov", &prefix, 65_536, &[]);
    let r = run_resumable(&e, &mut j).unwrap();
    assert_eq!(r.verified, 0);
    assert_eq!(r.failed.len(), 1, "{:?}", r.failed);
    assert!(r.failed[0].1.contains("hash"), "{:?}", r.failed);
    let r = run_resumable(&e, &mut j).unwrap();
    assert_eq!((r.verified, r.resumed), (1, 0));
    e.assert_mirrored();
}

#[test]
fn a_missing_partial_is_fetched_from_the_start() {
    let e = env(&[("big.mov", 300_000)]);
    let mut j = interrupted(&e, "big.mov", &[], 65_536, &[]);
    fs::remove_file(join_rel(&e.dst, "big.mov.partial")).unwrap();
    let r = run_resumable(&e, &mut j).unwrap();
    assert_eq!((r.verified, r.resumed), (1, 0));
    e.assert_mirrored();
}

/// Forward connections to `to`; the `cut`th connection (from 0) is closed
/// after `after` bytes from the sender, like a link that drops.
fn cutting_proxy(to: SocketAddr, cut: usize, after: usize) -> SocketAddr {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for (n, down) in listener.incoming().enumerate() {
            let Ok(down) = down else { return };
            let up = TcpStream::connect(to).unwrap();
            let (mut d2, mut u2) = (down.try_clone().unwrap(), up.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut d2, &mut u2);
                let _ = u2.shutdown(Shutdown::Write);
            });
            std::thread::spawn(move || {
                let (mut up, mut down) = (up, down);
                let limit = if n == cut { after } else { usize::MAX };
                let mut buf = [0u8; 4096];
                let mut sent = 0;
                while sent < limit {
                    let Ok(k) = up.read(&mut buf) else { break };
                    if k == 0 {
                        break;
                    }
                    let k = k.min(limit - sent);
                    if down.write_all(&buf[..k]).is_err() {
                        break;
                    }
                    sent += k;
                }
                let _ = down.shutdown(Shutdown::Both);
                let _ = up.shutdown(Shutdown::Both);
            });
        }
    });
    addr
}

#[test]
fn a_dropped_link_keeps_the_checkpointed_part_for_the_next_run() {
    dropped_link(&ReceiveConfig {
        resume_min: 0,
        checkpoint_every: 64 << 10,
        ..Default::default()
    });
}

/// Too small for checkpoints every so many bytes, but slow to arrive.
#[test]
fn a_dropped_link_keeps_the_part_of_a_smaller_file_too() {
    dropped_link(&ReceiveConfig {
        checkpoint_after: Duration::ZERO,
        ..Default::default()
    });
}

fn dropped_link(cfg: &ReceiveConfig) {
    let size = 300_000;
    let e = env(&[("big.mov", size)]);
    // Connection 0 lists the files, 1 fetches: cut it part way through.
    let proxy = cutting_proxy(e.addr, 1, 200_000);
    let remote = Remote {
        addr: proxy,
        ..e.remote()
    };
    let cfg = ReceiveConfig {
        streams: 1,
        window: 20_000,
        ..cfg.clone()
    };
    let mut j = MemJournal::default();
    let run = |j: &mut MemJournal, remote: &Remote| {
        receive(
            remote,
            j,
            &mut StdFs::new(&e.dst),
            &DirectSink::new(&e.dst, 8192),
            &cfg,
        )
    };
    // The link was closed, not reset: that counts as lost too.
    let err = run(&mut j, &remote).unwrap_err();
    assert!(matches!(err, Error::ConnectionLost(_)), "{err:?}");
    assert!(err.to_string().contains("resume"), "{err}");
    let at = j.records().unwrap()[0].resume_at;
    assert!(at >= 65_536, "a checkpoint was recorded: {at}");
    assert!(join_rel(&e.dst, "big.mov.partial").exists());
    let r = run(&mut j, &e.remote()).unwrap();
    assert_eq!((r.verified, r.resumed), (1, 1));
    assert_eq!(r.bytes, size as u64 - at);
    e.assert_mirrored();
}

/// A [`DirectSink`] on a "disk" that damages one file after it was written:
/// the bytes that arrived were right, what is on disk is not.
struct RottingSink {
    inner: DirectSink,
    root: PathBuf,
    bad: &'static str,
}

struct RottingWriter {
    inner: Box<dyn PartialWriter>,
    path: Option<PathBuf>,
}

impl PartialWriter for RottingWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.inner.write(data)
    }
    fn checkpoint(&mut self) -> std::io::Result<u64> {
        self.inner.checkpoint()
    }
    fn finish(self: Box<Self>) -> std::io::Result<u64> {
        let len = self.inner.finish()?;
        if let Some(p) = self.path {
            let mut data = fs::read(&p)?;
            data[len as usize / 2] ^= 0x10;
            fs::write(&p, data)?;
        }
        Ok(len)
    }
}

impl PartialSink for RottingSink {
    fn create(&self, rel: &str, size: u64) -> std::io::Result<Box<dyn PartialWriter>> {
        Ok(Box::new(RottingWriter {
            inner: self.inner.create(rel, size)?,
            path: rel.starts_with(self.bad).then(|| join_rel(&self.root, rel)),
        }))
    }
    fn resume(
        &self,
        rel: &str,
        size: u64,
        at: u64,
        hasher: &mut Hasher,
        read: &mut dyn FnMut(u64),
    ) -> std::io::Result<Box<dyn PartialWriter>> {
        self.inner.resume(rel, size, at, hasher, read)
    }
    fn read_back(&self, rel: &str, read: &mut dyn FnMut(u64)) -> std::io::Result<(u64, Digest)> {
        self.inner.read_back(rel, read)
    }
}

fn run_read_back(e: &Env, dst: &Path, read_back: bool) -> ReceiveReport {
    fs::create_dir_all(dst).unwrap();
    let progress = Arc::new(Progress::default());
    let cfg = ReceiveConfig {
        progress: Some(Arc::clone(&progress)),
        streams: 2,
        read_back,
        ..Default::default()
    };
    let sink = RottingSink {
        inner: DirectSink::new(dst, 8192),
        root: dst.to_path_buf(),
        bad: "reel0/f_0003.dpx",
    };
    let report = receive(
        &e.remote(),
        &mut MemJournal::default(),
        &mut StdFs::new(dst),
        &sink,
        &cfg,
    )
    .unwrap();
    // What is to be read back is what arrived, and all of that was read.
    let get = |n: &AtomicU64| n.load(Ordering::Relaxed);
    let all = if read_back {
        get(&progress.bytes_total)
    } else {
        0
    };
    assert_eq!(get(&progress.bytes_to_read_back), all);
    assert_eq!(get(&progress.bytes_read_back), all);
    report
}

#[test]
fn read_back_catches_data_damaged_on_the_way_to_disk() {
    let set = dpx_set(8);
    let e = env(&as_refs(&set));
    let bad = "reel0/f_0003.dpx";
    assert!(set.iter().any(|(p, _)| p == bad), "{set:?}");
    // Without read-back the damage goes unnoticed: the stream hash was fine.
    let plain = e.dst.join("plain");
    let r = run_read_back(&e, &plain, false);
    assert_eq!((r.verified, r.read_back), (8, 0));
    assert_ne!(
        fs::read(join_rel(&plain, bad)).unwrap(),
        fs::read(join_rel(&e.src, bad)).unwrap()
    );
    // With it, that file fails and is never committed; the rest are checked.
    let checked = e.dst.join("checked");
    let r = run_read_back(&e, &checked, true);
    assert_eq!((r.verified, r.read_back), (7, 7));
    assert_eq!(r.failed.len(), 1, "{:?}", r.failed);
    assert_eq!(r.failed[0].0, bad);
    assert!(r.failed[0].1.contains("read back"), "{:?}", r.failed);
    assert!(!join_rel(&checked, bad).exists());
    assert!(!join_rel(&checked, &format!("{bad}.partial")).exists());
}

#[test]
fn every_file_of_a_folder_is_listed_without_opening_a_job() {
    use crate::receiver::browse::{self, BrowseConfig};
    use std::sync::atomic::AtomicBool;
    let e = env(&[
        ("reel1/f_0001.dpx", 10),
        ("reel1/sub/f_0002.dpx", 20),
        ("Notes.txt", 5),
    ]);
    let cfg = BrowseConfig::default();
    let stop = AtomicBool::new(false);
    let mut all = Vec::new();
    let skipped =
        browse::list_files(e.addr, &cfg, "src", None, &stop, |b, _| all.extend(b)).unwrap();
    let mut paths: Vec<(String, u64)> = all.into_iter().map(|w| (w.path, w.size)).collect();
    paths.sort();
    assert_eq!(
        paths,
        [
            ("Notes.txt".to_owned(), 5),
            ("reel1/f_0001.dpx".to_owned(), 10),
            ("reel1/sub/f_0002.dpx".to_owned(), 20),
        ]
    );
    assert!(skipped.is_empty());
    // Inside a folder, paths are relative to it.
    let mut inner = Vec::new();
    browse::list_files(e.addr, &cfg, "src", Some("reel1"), &stop, |b, _| {
        inner.extend(b)
    })
    .unwrap();
    assert!(inner.iter().any(|w| w.path == "sub/f_0002.dpx"));
    let err = browse::list_files(e.addr, &cfg, "nope", None, &stop, |_, _| {}).unwrap_err();
    assert!(err.to_string().contains("not exported"), "{err}");
    // A copy still works afterwards.
    let mut journal = MemJournal::default();
    e.run(&mut journal, 2).unwrap();
    e.assert_mirrored();
}

#[test]
fn what_the_sender_leaves_out_is_named_in_the_report_and_the_listing() {
    use crate::receiver::browse::{self, BrowseConfig};
    let e = env(&[("reel1/f_0001.dpx", 10), ("Notes.txt", 5)]);
    for f in ["reel1/f_0002.dpx.partial", "Notes.txt.partial"] {
        fs::write(join_rel(&e.src, f), b"x").unwrap();
    }
    let named = |i: &crate::issues::Issues| -> Vec<String> {
        i.left_out.iter().map(|i| i.path.clone()).collect()
    };
    let all = ["Notes.txt.partial", "reel1/f_0002.dpx.partial"];
    let stop = std::sync::atomic::AtomicBool::new(false);
    let listed = browse::list_files(
        e.addr,
        &BrowseConfig::default(),
        "src",
        None,
        &stop,
        |_, _| {},
    )
    .unwrap();
    assert_eq!(named(&listed), all);

    let mut journal = MemJournal::default();
    let r = e.run(&mut journal, 2).unwrap();
    assert_eq!((r.verified, r.sender_skipped), (2, 2));
    assert_eq!(named(&r.issues), all);
    assert!(r.issues.left_out[0].reason.contains(".partial"));
}

#[test]
fn a_sender_can_be_browsed_before_a_copy() {
    use crate::receiver::browse::{self, BrowseConfig};
    let e = env(&[
        ("reel1/f_0001.dpx", 10),
        ("reel1/f_0002.dpx", 20),
        ("Notes.txt", 5),
    ]);
    fs::create_dir_all(e.src.join("empty")).unwrap();
    let cfg = BrowseConfig::default();
    assert_eq!(browse::list_exports(e.addr, &cfg).unwrap(), ["src"]);

    // Folders first, then files, by name.
    let root = browse::list_dir(e.addr, &cfg, "src", None).unwrap();
    let names: Vec<(&str, bool)> = root
        .entries
        .iter()
        .map(|d| (d.name.as_str(), d.dir))
        .collect();
    assert_eq!(
        names,
        [("empty", true), ("reel1", true), ("Notes.txt", false)]
    );
    assert!(!root.truncated);

    let reel = browse::list_dir(e.addr, &cfg, "src", Some("reel1/")).unwrap();
    let sizes: Vec<u64> = reel.entries.iter().map(|d| d.size).collect();
    assert_eq!(sizes, [10, 20]);
    assert!(reel.entries[0].mtime > 0);

    // A long reel is listed whole.
    fs::create_dir_all(e.src.join("long")).unwrap();
    for n in 0..5100 {
        fs::write(e.src.join(format!("long/f_{n:05}.dpx")), b"").unwrap();
    }
    fs::create_dir_all(e.src.join("long/sound")).unwrap();
    let long = browse::list_dir(e.addr, &cfg, "src", Some("long")).unwrap();
    assert_eq!((long.entries.len(), long.truncated), (5101, false));
    assert_eq!(long.entries[0].name, "sound");
    assert_eq!(long.entries[5100].name, "f_05099.dpx");
    fs::remove_dir_all(e.src.join("long")).unwrap();

    // Unknown roots and folders are errors; paths outside the root never
    // reach the sender.
    let err = browse::list_dir(e.addr, &cfg, "nope", None).unwrap_err();
    assert!(err.to_string().contains("not exported"), "{err}");
    assert!(browse::list_dir(e.addr, &cfg, "src", Some("missing")).is_err());
    assert!(browse::list_dir(e.addr, &cfg, "src", Some("../up")).is_err());

    // Browsing leaves the sender able to copy as before.
    let mut journal = MemJournal::default();
    e.run(&mut journal, 2).unwrap();
    e.assert_mirrored();
}

/// Names the destination cannot keep apart never share a `.partial`: a
/// path listed twice is refused, and on Windows and macOS a name that
/// differs from an earlier one only in case is left out as failed.
#[test]
fn a_name_listed_twice_or_differing_only_in_case_is_not_fetched_twice() {
    let entry = |id: u64, path: &str| ManifestEntry {
        id,
        rel_path: path.into(),
        size: 10,
        mtime: 0,
        meta: FileMeta::default(),
    };
    let mut journal = MemJournal::default();
    let mut planner = crate::receiver::keep::Planner::new(&mut journal).unwrap();
    let (work, _, clashes) = planner
        .batch(&mut journal, &[entry(0, "r/A.dpx"), entry(1, "r/a.dpx")])
        .unwrap();
    if cfg!(any(windows, target_os = "macos")) {
        assert_eq!(work.len(), 1);
        assert_eq!(clashes.len(), 1);
        assert_eq!(clashes[0].0, "r/a.dpx");
        assert!(clashes[0].1.contains("only in case"), "{}", clashes[0].1);
    } else {
        assert_eq!(work.len(), 2);
        assert!(clashes.is_empty());
    }
    // The same path again, in a later batch: a broken or hostile sender.
    let e = planner
        .batch(&mut journal, &[entry(2, "r/A.dpx")])
        .unwrap_err()
        .to_string();
    assert!(e.contains("listed \"r/A.dpx\" twice"), "{e}");
}

#[test]
fn current_files_follow_each_stream() {
    let p = Progress::default();
    p.set_current(1, Some("b.dpx"));
    p.set_current(2, Some("a.dpx"));
    assert_eq!(p.current_files(), ["a.dpx", "b.dpx"]);
    p.set_current(1, Some("c.dpx"));
    p.set_current(2, None);
    assert_eq!(p.current_files(), ["c.dpx"]);
}

#[test]
fn a_file_is_received_arrives_and_ends_or_is_given_back() {
    let p = Progress::default();
    [3, 1, 2, 4].iter().for_each(|f| p.began(*f, 0));
    p.gave_back(1);
    p.arrived(2);
    p.arrived(4);
    p.ended(2);
    p.began(1, 4096);
    p.received(3, 10);
    p.read_back(4, 5);
    p.read_back(4, 7);
    let a = p.activity();
    let amount = |received, read_back| Amount {
        received,
        read_back,
    };
    assert_eq!(
        a.amounts,
        [
            (3, amount(10, None)),
            (1, amount(4096, None)),
            (4, amount(0, Some(7)))
        ]
        .into()
    );
    assert_eq!(p.bytes_read_back.load(Ordering::Relaxed), 7);
    assert_eq!(a.receiving, [3, 1]);
    assert_eq!(a.arrived, [4]);
    assert_eq!(a.ended, [2]);
    p.gave_back(4);
    assert!(p.activity().arrived.is_empty());
    assert_eq!(p.activity().amounts.len(), 2);
}

#[test]
fn the_sender_lists_its_outbound_job_and_stopping_it_fails_the_rest() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&dst).unwrap();
    for i in 0..20 {
        write_src(&src, &format!("f{i:02}.bin"), 50_000);
    }
    let mut cfg = SenderConfig {
        chunk: 16 << 10,
        manifest_batch: 1,
        // Slow enough to be seen, and stopped, while it runs.
        scan_delay: std::time::Duration::from_millis(40),
        ..Default::default()
    };
    cfg.exports.insert("src".into(), src.clone());
    let sender = Sender::new(cfg);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let serving = Arc::clone(&sender);
    std::thread::spawn(move || serving.listen(listener));

    let watcher = {
        let sender = Arc::clone(&sender);
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                // Let a file go first.
                let job = sender.outbound().first().cloned();
                if let Some(job) = job.filter(|j| j.files_sent > 0) {
                    assert_eq!(job.root, "src");
                    assert!(job.from.is_some());
                    assert!(sender.stop_job(job.id));
                    return sender.outbound().first().cloned().unwrap();
                }
                assert!(std::time::Instant::now() < deadline, "no outbound job");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        })
    };
    let mut j = MemJournal::default();
    let report = receive(
        &Remote {
            addr,
            root: "src".into(),
            sub_path: None,
        },
        &mut j,
        &mut StdFs::new(&dst),
        &DirectSink::new(&dst, 8192),
        &ReceiveConfig {
            streams: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let stopped = watcher.join().unwrap();
    assert!(stopped.stopped);
    assert!(
        stopped.bytes_sent > 0 && stopped.files_sent > 0,
        "{stopped:?}"
    );
    assert!(!report.failed.is_empty(), "{report:?}");
    assert!(
        report
            .failed
            .iter()
            .all(|(_, why)| why.contains("stopped by the sending PC")),
        "{report:?}"
    );
    // Once the receiver is gone, the job is listed as ended, with what
    // was sent.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !sender.outbound().first().is_some_and(|j| j.ended) {
        assert!(std::time::Instant::now() < deadline, "the job did not end");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let ended = sender.outbound().first().cloned().unwrap();
    assert!(ended.stopped);
    assert_eq!(ended.files_total, 20);
    assert!(ended.bytes_sent >= stopped.bytes_sent);
}

/// The sender counts what the receiver fetches, not all that is in the
/// folder: a copy of a part of it, or one with files already there, ends as
/// sent in full.
#[test]
fn the_sender_counts_what_the_receiver_fetches() {
    use crate::filter::{Filter, Glob};
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&dst).unwrap();
    for i in 0..20 {
        write_src(&src, &format!("f{i:02}.bin"), 1000);
    }
    let mut cfg = SenderConfig {
        manifest_batch: 7,
        ..Default::default()
    };
    cfg.exports.insert("src".into(), src.clone());
    let sender = Sender::new(cfg);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let serving = Arc::clone(&sender);
    std::thread::spawn(move || serving.listen(listener));

    // The last job once its receiver is gone.
    let ended = |jobs: usize| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let list = sender.outbound();
            if list.len() == jobs && list.iter().all(|j| j.ended) {
                return list.last().cloned().unwrap();
            }
            assert!(std::time::Instant::now() < deadline, "{list:?}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    let run = |include: &[&str]| {
        receive(
            &Remote {
                addr,
                root: "src".into(),
                sub_path: None,
            },
            &mut MemJournal::default(),
            &mut StdFs::new(&dst),
            &DirectSink::new(&dst, 8192),
            &ReceiveConfig {
                streams: 2,
                filter: Filter {
                    include: include.iter().map(|g| Glob::new(g).unwrap()).collect(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap()
    };
    let counts = |j: &crate::sender::OutboundJob| {
        assert!(j.wanted_known, "{j:?}");
        (j.files_total, j.bytes_total, j.files_sent, j.bytes_sent)
    };
    // Three of the twenty.
    assert_eq!(run(&["f0[0-2].bin"]).verified, 3);
    assert_eq!(counts(&ended(1)), (3, 3000, 3, 3000));
    // The rest: the three are there already.
    assert_eq!(run(&[]).verified, 17);
    assert_eq!(counts(&ended(2)), (17, 17_000, 17, 17_000));
    // Nothing left to fetch.
    assert_eq!(run(&[]).verified, 0);
    assert_eq!(counts(&ended(3)), (0, 0, 0, 0));
}

/// Empty folders arrive with the files, are found again by the next run, and
/// one that cannot be made is a failure of its own.
#[test]
fn empty_folders_are_copied() {
    use crate::filter::{Filter, Glob};
    let e = env(&[("reel1/f_0001.dpx", 10), ("notes/a.txt", 5)]);
    for d in ["reel1/sound/raw", "later", "proxy/x"] {
        fs::create_dir_all(join_rel(&e.src, d)).unwrap();
    }
    let run = |dst: &Path, exclude: &[&str]| {
        let cfg = ReceiveConfig {
            streams: 1,
            filter: Filter {
                exclude: exclude.iter().map(|g| Glob::new(g).unwrap()).collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        receive(
            &e.remote(),
            &mut MemJournal::default(),
            &mut StdFs::new(dst),
            &DirectSink::new(dst, 8192),
            &cfg,
        )
        .unwrap()
    };
    let all = ["later", "proxy/x", "reel1/sound/raw"];
    let r = run(&e.dst, &[]);
    assert_eq!((r.verified, r.empty_dirs_untold), (2, false));
    assert_eq!(r.empty_dirs, all);
    assert_eq!(crate::scan::scan(&e.dst).unwrap().empty_dirs, all);

    // Again: what is there stays, also one that is not empty any more.
    fs::write(e.dst.join("later/new.txt"), b"x").unwrap();
    let r = run(&e.dst, &[]);
    assert_eq!((r.identical, r.empty_dirs.len()), (2, 3));
    assert!(e.dst.join("later/new.txt").exists());

    // Neither what a pattern covers, nor a folder whose files it leaves out.
    let some = e.dst.join("some");
    let r = run(&some, &["*.txt", "proxy/**"]);
    assert_eq!(r.empty_dirs, ["later", "reel1/sound/raw"]);
    assert!(!some.join("proxy").exists() && !some.join("notes").exists());

    // A file in the way.
    let blocked = e.dst.join("blocked");
    fs::create_dir_all(&blocked).unwrap();
    fs::write(blocked.join("later"), b"a file").unwrap();
    let r = run(&blocked, &[]);
    assert_eq!((r.verified, r.empty_dirs.len()), (2, 2));
    assert_eq!(r.failed.len(), 1, "{:?}", r.failed);
    assert_eq!(r.failed[0].0, "later");
    assert_eq!(fs::read(blocked.join("later")).unwrap(), b"a file");
}
