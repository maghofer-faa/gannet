//! Resume tests: crash after every single operation (process kill and power
//! loss), check that no final-named file is ever incomplete or unverified, then
//! resume and check the job completes exactly.

use std::collections::HashMap;
use std::sync::Arc;

use proptest::prelude::*;

use super::*;
use crate::journal::MemJournal;
use crate::manifest::PARTIAL_SUFFIX;
use crate::sim::{CrashKind, CrashPlan, SimFs, SimJournal, SimSource};

struct World<J: Journal = MemJournal> {
    plan: Arc<CrashPlan>,
    fs: SimFs,
    journal: SimJournal<J>,
    source: SimSource,
    entries: Vec<ManifestEntry>,
}

impl World {
    fn new(sizes: &[usize], chunk: usize) -> Self {
        Self::with_journal(sizes, chunk, MemJournal::default())
    }
}

impl<J: Journal> World<J> {
    fn with_journal(sizes: &[usize], chunk: usize, journal: J) -> Self {
        let plan = Arc::new(CrashPlan::default());
        let mut files = HashMap::new();
        let entries = sizes
            .iter()
            .enumerate()
            .map(|(i, &size)| {
                let id = i as u64 + 1;
                let data: Vec<u8> = (0..size).map(|b| (b as u64 * 31 + id) as u8).collect();
                files.insert(id, data);
                ManifestEntry {
                    id,
                    rel_path: format!("reel{}/frame_{id:05}.dpx", i % 2),
                    size: size as u64,
                    mtime: 1_700_000_000_000_000_000 + id as i64,
                    meta: crate::manifest::FileMeta {
                        created: Some(id as i64),
                        attrs: Some(0x20),
                        mode: None,
                    },
                }
            })
            .collect();
        Self {
            fs: SimFs::new(plan.clone()),
            journal: SimJournal::new(plan.clone(), journal),
            plan,
            source: SimSource {
                files,
                chunk,
                corrupt: vec![],
            },
            entries,
        }
    }

    fn run(&mut self) -> Result<JobReport> {
        run_job(
            &mut self.journal,
            &mut self.fs,
            &mut self.source,
            &self.entries,
        )
    }

    /// Run with a crash injected after `at` operations. Returns whether the
    /// crash actually fired (false = the run finished first).
    fn run_crashing(&mut self, at: u64, kind: CrashKind) -> bool {
        self.plan.arm(at);
        let res = self.run();
        let crashed = self.plan.crashed();
        self.plan.disarm();
        if crashed {
            assert!(res.is_err(), "a crashed run must not report success");
            self.fs.crash(kind);
        } else {
            res.expect("run without crash must succeed");
        }
        crashed
    }

    /// The core invariant: every file under its final name is complete and
    /// byte-identical to the source.
    fn assert_final_names_complete(&self, ctx: &str) {
        let by_path: HashMap<&str, &ManifestEntry> =
            self.entries.iter().map(|e| (e.final_path(), e)).collect();
        for (path, data) in self.fs.files() {
            if path.ends_with(PARTIAL_SUFFIX) {
                continue;
            }
            let entry = by_path
                .get(path.as_str())
                .unwrap_or_else(|| panic!("{ctx}: unexpected file {path}"));
            assert_eq!(
                &data, &self.source.files[&entry.id],
                "{ctx}: {path} has its final name but is incomplete or wrong"
            );
        }
    }

    /// Journal `Committed` must match a complete final file.
    fn assert_committed_means_on_disk(&mut self, ctx: &str) {
        let files = self.fs.files();
        for rec in self.journal.inner.records().unwrap() {
            if rec.state == FileState::Committed {
                let data = files.get(rec.entry.final_path());
                assert_eq!(
                    data,
                    Some(&self.source.files[&rec.entry.id]),
                    "{ctx}: journal says committed but file is missing or wrong"
                );
            }
        }
    }

    fn assert_done(&mut self, ctx: &str) {
        self.assert_final_names_complete(ctx);
        let files = self.fs.files();
        assert_eq!(
            files.len(),
            self.entries.len(),
            "{ctx}: leftovers: {:?}",
            files.keys()
        );
        for e in &self.entries {
            assert_eq!(self.fs.mtime(e.final_path()), Some(e.mtime), "{ctx}: mtime");
            assert_eq!(self.fs.meta(e.final_path()), Some(e.meta), "{ctx}: meta");
        }
        for rec in self.journal.inner.records().unwrap() {
            assert_eq!(rec.state, FileState::Committed, "{ctx}: {:?}", rec.entry);
        }
    }
}

const SIZES: &[usize] = &[0, 1, 4096, 10_000];

fn clean_run_ops(sizes: &[usize], chunk: usize) -> u64 {
    let mut w = World::new(sizes, chunk);
    w.run().unwrap();
    w.assert_done("clean run");
    w.plan.ops()
}

#[test]
fn clean_run_commits_everything() {
    let mut w = World::new(SIZES, 4096);
    let report = w.run().unwrap();
    assert_eq!(
        report,
        JobReport {
            verified: 4,
            skipped: 0,
            failed: 0
        }
    );
    w.assert_done("clean");
    // A second run skips everything.
    let report = w.run().unwrap();
    assert_eq!(
        report,
        JobReport {
            verified: 0,
            skipped: 4,
            failed: 0
        }
    );
}

/// Crash after every operation of a clean run, for both crash kinds.
#[test]
fn single_crash_at_every_operation() {
    single_crash_at_every_operation_with(MemJournal::default);
}

/// Same, with the real SQLite journal underneath.
#[test]
fn single_crash_at_every_operation_sqlite() {
    single_crash_at_every_operation_with(|| {
        crate::journal::SqliteJournal::open_in_memory().unwrap()
    });
}

fn single_crash_at_every_operation_with<J: Journal>(mk: impl Fn() -> J) {
    let total = clean_run_ops(SIZES, 4096);
    assert!(
        total > 30,
        "expected a non-trivial number of ops, got {total}"
    );
    for kind in [CrashKind::Kill, CrashKind::PowerLoss] {
        for at in 0..=total {
            let ctx = format!("{kind:?} after op {at}");
            let mut w = World::with_journal(SIZES, 4096, mk());
            w.run_crashing(at, kind);
            w.assert_final_names_complete(&ctx);
            w.assert_committed_means_on_disk(&ctx);
            w.run()
                .unwrap_or_else(|e| panic!("{ctx}: resume failed: {e}"));
            w.assert_done(&ctx);
        }
    }
}

/// Crash at every point of the *resume* run too (crash during recovery).
#[test]
fn double_crash_including_during_recovery() {
    let total = clean_run_ops(SIZES, 4096);
    for kind in [CrashKind::Kill, CrashKind::PowerLoss] {
        for first in (0..total).step_by(3) {
            for second in 0..total {
                let ctx = format!("{kind:?} after ops {first} then {second}");
                let mut w = World::new(SIZES, 4096);
                w.run_crashing(first, kind);
                if !w.run_crashing(second, kind) {
                    w.assert_done(&ctx);
                    break;
                }
                w.assert_final_names_complete(&ctx);
                w.assert_committed_means_on_disk(&ctx);
                w.run()
                    .unwrap_or_else(|e| panic!("{ctx}: resume failed: {e}"));
                w.assert_done(&ctx);
            }
        }
    }
}

#[test]
fn corrupted_transfer_is_never_committed() {
    let mut w = World::new(SIZES, 1000);
    w.source.corrupt = vec![4];
    let report = w.run().unwrap();
    assert_eq!(
        report,
        JobReport {
            verified: 3,
            skipped: 0,
            failed: 1
        }
    );
    w.assert_final_names_complete("corrupt");
    assert!(!w.fs.files().contains_key(w.entries[3].final_path()));
    assert!(!w.fs.files().contains_key(&w.entries[3].partial_path()));
}

#[test]
fn truncated_partial_after_written_is_refetched() {
    // Simulate a disk that lost data after `Written` was journaled: recovery
    // must re-hash, notice, and restart instead of committing.
    let mut w = World::new(&[5000], 1000);
    let e = w.entries[0].clone();
    w.journal.inner.add_entry(&e).unwrap();
    for s in [FileState::Sending, FileState::Written] {
        w.journal
            .inner
            .set_state(
                e.id,
                s,
                Some(crate::hash::Hasher::digest(&w.source.files[&1])),
            )
            .unwrap();
    }
    w.fs.create(&e.partial_path()).unwrap();
    w.fs.write_at(&e.partial_path(), 0, &[1, 2, 3]).unwrap();
    w.run().unwrap();
    w.assert_done("truncated partial");
}

/// A file left `Committing` whose bytes a crash lost (its size or data
/// was not durable yet): recovery must check it, drop it and fetch again,
/// whether the rename happened or not.
#[test]
fn damaged_file_left_committing_is_refetched_not_named() {
    for renamed in [false, true] {
        let mut w = World::new(&[5000], 1000);
        let e = w.entries[0].clone();
        let digest = Some(crate::hash::Hasher::digest(&w.source.files[&1]));
        w.journal.inner.add_entry(&e).unwrap();
        w.journal
            .inner
            .set_states(&[
                (e.id, FileState::Sending, None),
                (e.id, FileState::Written, digest),
                (e.id, FileState::Verified, digest),
                (e.id, FileState::Committing, None),
            ])
            .unwrap();
        let path = if renamed {
            e.final_path().to_string()
        } else {
            e.partial_path()
        };
        w.fs.create(&path).unwrap();
        w.fs.write_at(&path, 0, &[1, 2, 3]).unwrap();
        w.run().unwrap();
        w.assert_done(if renamed {
            "damaged final"
        } else {
            "damaged partial"
        });
    }
}

#[test]
fn committed_file_deleted_from_destination_is_refetched() {
    let mut w = World::new(&[100, 200], 64);
    w.run().unwrap();
    let path = w.entries[1].final_path().to_string();
    w.fs.remove(&path).unwrap();
    let report = w.run().unwrap();
    assert_eq!(
        report,
        JobReport {
            verified: 1,
            skipped: 1,
            failed: 0
        }
    );
    w.assert_done("deleted");
}

#[test]
fn committed_file_changed_at_the_destination_is_refetched() {
    let mut w = World::new(&[100, 200], 64);
    w.run().unwrap();
    let path = w.entries[1].final_path().to_string();
    w.fs.write_at(&path, 0, &[1, 2, 3]).unwrap();
    w.fs.set_meta(&path, 5, &Default::default()).unwrap();
    let report = w.run().unwrap();
    assert_eq!((report.verified, report.skipped), (1, 1));
    w.assert_done("changed");
}

#[test]
fn journal_rejects_illegal_transitions() {
    let mut j = MemJournal::default();
    let e = ManifestEntry {
        id: 7,
        rel_path: "a".into(),
        size: 0,
        mtime: 0,
        meta: Default::default(),
    };
    j.add_entry(&e).unwrap();
    assert!(j.set_state(7, FileState::Committed, None).is_err());
    assert!(j.set_state(7, FileState::Verified, None).is_err());
    assert!(j.set_state(8, FileState::Sending, None).is_err());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Random datasets, chunk sizes and up to five crashes of random kinds.
    #[test]
    fn random_crash_schedules_never_expose_incomplete_files(
        sizes in prop::collection::vec(0usize..20_000, 1..8),
        chunk in 1usize..8192,
        crashes in prop::collection::vec((0u64..400, any::<bool>()), 0..5),
    ) {
        let mut w = World::new(&sizes, chunk);
        for (i, (at, power)) in crashes.iter().enumerate() {
            let kind = if *power { CrashKind::PowerLoss } else { CrashKind::Kill };
            let ctx = format!("crash #{i} at {at} ({kind:?})");
            w.run_crashing(*at, kind);
            w.assert_final_names_complete(&ctx);
            w.assert_committed_means_on_disk(&ctx);
        }
        w.run().unwrap();
        w.assert_done("final resume");
    }
}
