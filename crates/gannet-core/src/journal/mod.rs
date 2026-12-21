//! The receiver's job journal: the source of truth for resume.

mod memory;
mod sqlite;

pub use memory::MemJournal;
pub use sqlite::SqliteJournal;

use crate::Result;
use crate::hash::Digest;
use crate::lifecycle::FileState;
use crate::manifest::{FileId, ManifestEntry};

/// Journal row for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRecord {
    /// Manifest entry as received from the sender.
    pub entry: ManifestEntry,
    /// Current lifecycle state.
    pub state: FileState,
    /// The sender's hash, known from `Written` on.
    pub expected: Option<Digest>,
    /// While `Pending`: bytes of the `.partial` that were synced to disk
    /// in an earlier attempt, so the copy can continue there (0: start
    /// over). Any state change or reset clears it.
    pub resume_at: u64,
}

/// Persistent per-job state. A successful call is durable when it returns.
pub trait Journal {
    /// Insert `entry` as `Pending` if its ID is unknown; leave existing rows alone.
    fn add_entry(&mut self, entry: &ManifestEntry) -> Result<()>;
    /// [`add_entry`](Self::add_entry) for many entries, durable together
    /// (one transaction where the journal supports it).
    fn add_entries(&mut self, entries: &[ManifestEntry]) -> Result<()> {
        entries.iter().try_for_each(|e| self.add_entry(e))
    }
    /// Move a file to `state`. Rejects illegal transitions.
    fn set_state(&mut self, id: FileId, state: FileState, expected: Option<Digest>) -> Result<()>;
    /// [`set_state`](Self::set_state) for many changes, in order, durable
    /// together (one transaction where the journal supports it): all or
    /// none. Lets a receiver commit a group of finished files with one
    /// sync instead of several per file.
    fn set_states(&mut self, changes: &[(FileId, FileState, Option<Digest>)]) -> Result<()> {
        changes
            .iter()
            .try_for_each(|&(id, state, expected)| self.set_state(id, state, expected))
    }
    /// Replace the manifest data of an existing row (the source file changed
    /// or was renumbered) and reset it to `Pending`. Only allowed while the
    /// row is at rest: `Pending`, `Committed` or `Failed`.
    fn reset_entry(&mut self, entry: &ManifestEntry) -> Result<()>;
    /// Record that the first `offset` bytes of the file's `.partial` are on
    /// stable storage. Only for `Pending` rows (the state while fetching).
    fn set_checkpoint(&mut self, id: FileId, offset: u64) -> Result<()>;
    /// Fetch one record.
    fn get(&mut self, id: FileId) -> Result<FileRecord>;
    /// All records, ordered by ID.
    fn records(&mut self) -> Result<Vec<FileRecord>>;
}

#[cfg(test)]
mod conformance {
    //! Behaviour every journal implementation must share.
    use super::*;
    use crate::hash::Hasher;

    fn entry(id: FileId) -> ManifestEntry {
        ManifestEntry {
            id,
            rel_path: format!("d/f{id}"),
            size: id * 10,
            mtime: -5,
            meta: crate::manifest::FileMeta {
                created: Some(id as i64),
                attrs: id.is_multiple_of(2).then_some(0x20),
                mode: (!id.is_multiple_of(2)).then_some(0o640),
            },
        }
    }

    fn check<J: Journal>(mut j: J) {
        j.add_entry(&entry(2)).unwrap();
        j.add_entry(&entry(1)).unwrap();
        // Re-adding does not reset state.
        j.set_state(1, FileState::Sending, None).unwrap();
        j.add_entry(&entry(1)).unwrap();
        assert_eq!(j.get(1).unwrap().state, FileState::Sending);
        // Expected hash is kept across later transitions and cleared on restart.
        let d = Hasher::digest(b"x");
        j.set_state(1, FileState::Written, Some(d)).unwrap();
        j.set_state(1, FileState::Verified, None).unwrap();
        assert_eq!(j.get(1).unwrap().expected, Some(d));
        j.set_state(1, FileState::Pending, None).unwrap();
        assert_eq!(j.get(1).unwrap().expected, None);
        // Illegal transitions and unknown ids are rejected.
        assert!(j.set_state(2, FileState::Committed, None).is_err());
        assert!(matches!(j.get(99), Err(crate::Error::UnknownFile(99))));
        // Ordered by id, entry round-trips.
        let recs = j.records().unwrap();
        assert_eq!(
            recs.iter().map(|r| r.entry.id).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(recs[1].entry, entry(2));

        // reset_entry replaces metadata and returns the row to Pending, but
        // only for rows at rest.
        j.set_state(2, FileState::Sending, None).unwrap();
        let changed = ManifestEntry {
            size: 777,
            ..entry(2)
        };
        assert!(j.reset_entry(&changed).is_err(), "in-flight row");
        j.set_state(2, FileState::Failed, None).unwrap();
        j.reset_entry(&changed).unwrap();
        let r = j.get(2).unwrap();
        assert_eq!(
            (r.state, r.entry.size, r.expected),
            (FileState::Pending, 777, None)
        );
        assert!(matches!(
            j.reset_entry(&entry(42)),
            Err(crate::Error::UnknownFile(42))
        ));
        // Checkpoints: Pending rows only; any state change clears them.
        j.set_checkpoint(3, 10).unwrap_err();
        j.add_entry(&entry(5)).unwrap();
        j.set_checkpoint(5, 1 << 40).unwrap();
        assert_eq!(j.get(5).unwrap().resume_at, 1 << 40);
        j.set_state(5, FileState::Sending, None).unwrap();
        assert_eq!(j.get(5).unwrap().resume_at, 0);
        assert!(j.set_checkpoint(5, 7).is_err(), "not Pending");
        j.set_state(5, FileState::Failed, None).unwrap();
        j.reset_entry(&entry(5)).unwrap();
        j.set_checkpoint(5, 7).unwrap();
        j.reset_entry(&entry(5)).unwrap();
        assert_eq!(j.get(5).unwrap().resume_at, 0);
        assert!(j.set_checkpoint(99, 1).is_err());
        // add_entries: new ids become Pending, known ids keep their state.
        j.add_entries(&[entry(3), entry(1), entry(4)]).unwrap();
        assert_eq!(j.get(3).unwrap().state, FileState::Pending);
        assert_eq!(j.get(4).unwrap().entry, entry(4));
        assert_eq!(j.records().unwrap().len(), 5);
    }

    #[test]
    fn mem_journal() {
        check(MemJournal::default());
    }

    #[test]
    fn sqlite_journal() {
        check(SqliteJournal::open_in_memory().unwrap());
    }

    #[test]
    fn sqlite_set_states_is_all_or_nothing_and_sees_its_own_changes() {
        let mut j = SqliteJournal::open_in_memory().unwrap();
        j.add_entries(&[entry(1), entry(2)]).unwrap();
        let d = Some(Hasher::digest(b"x"));
        // A whole commit path in one go: each step checked against the
        // one before it in the same transaction.
        j.set_states(&[
            (1, FileState::Sending, None),
            (1, FileState::Written, d),
            (1, FileState::Verified, d),
            (1, FileState::Committing, None),
        ])
        .unwrap();
        assert_eq!(j.get(1).unwrap().state, FileState::Committing);
        // An illegal step anywhere undoes the whole group.
        assert!(
            j.set_states(&[(1, FileState::Committed, None), (2, FileState::Verified, d),])
                .is_err()
        );
        assert_eq!(j.get(1).unwrap().state, FileState::Committing);
        assert_eq!(j.get(2).unwrap().state, FileState::Pending);
    }

    #[test]
    fn sqlite_add_entries_is_all_or_nothing() {
        let mut j = SqliteJournal::open_in_memory().unwrap();
        let too_big = ManifestEntry {
            size: u64::MAX,
            ..entry(2)
        };
        assert!(j.add_entries(&[entry(1), too_big]).is_err());
        assert!(j.records().unwrap().is_empty());
    }

    #[test]
    fn sqlite_journal_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("job.db");
        {
            let mut j = SqliteJournal::open(&path).unwrap();
            j.add_entry(&entry(1)).unwrap();
            j.set_state(1, FileState::Sending, None).unwrap();
        }
        let mut j = SqliteJournal::open(&path).unwrap();
        assert_eq!(j.get(1).unwrap().state, FileState::Sending);
    }
}
