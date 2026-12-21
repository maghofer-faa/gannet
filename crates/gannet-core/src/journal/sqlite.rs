use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use super::{FileRecord, Journal};
use crate::hash::Digest;
use crate::lifecycle::FileState;
use crate::manifest::{FileId, FileMeta, ManifestEntry};
use crate::{Error, Result};

/// Version 2 adds the `created`, `attrs` and `mode` columns, version 3
/// `resume_at`.
const SCHEMA_VERSION: i64 = 3;

/// Upgrade a version 1 journal (written before metadata options). Runs
/// inside the transaction that also sets the new version.
const MIGRATE_1_TO_2: &str = "ALTER TABLE files ADD COLUMN created INTEGER;
     ALTER TABLE files ADD COLUMN attrs   INTEGER;
     ALTER TABLE files ADD COLUMN mode    INTEGER;";

/// Upgrade a version 2 journal (written before chunk resume).
const MIGRATE_2_TO_3: &str = "ALTER TABLE files ADD COLUMN resume_at INTEGER NOT NULL DEFAULT 0;";

/// SQLite-backed journal (WAL mode, `synchronous=FULL`): every call is one
/// transaction and is durable when it returns.
#[derive(Debug)]
pub struct SqliteJournal {
    conn: Connection,
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Journal(e.to_string())
    }
}

fn state_code(s: FileState) -> i64 {
    match s {
        FileState::Pending => 0,
        FileState::Sending => 1,
        FileState::Written => 2,
        FileState::Verified => 3,
        FileState::Committing => 4,
        FileState::Committed => 5,
        FileState::Failed => 6,
    }
}

fn state_from_code(c: i64) -> Result<FileState> {
    FileState::ALL
        .into_iter()
        .find(|s| state_code(*s) == c)
        .ok_or_else(|| Error::Journal(format!("unknown state code {c}")))
}

fn to_sql_id(id: FileId) -> Result<i64> {
    i64::try_from(id).map_err(|_| Error::Journal(format!("file id {id} out of range")))
}

impl SqliteJournal {
    /// Open (or create) a journal file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    /// In-memory journal (tests).
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        let mut version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        // A journal an earlier build left half made: killed between creating
        // the table and recording its version. Its columns tell which
        // version it has; the migrations below take it from there.
        if version == 0 {
            let columns: Vec<String> = conn
                .prepare("SELECT name FROM pragma_table_info('files')")?
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            if !columns.is_empty() {
                version = if columns.iter().any(|c| c == "resume_at") {
                    3
                } else if columns.iter().any(|c| c == "created") {
                    2
                } else {
                    1
                };
                conn.pragma_update(None, "user_version", version)?;
            }
        }
        // The schema change and the version that records it commit in one
        // transaction (user_version is transactional in SQLite): a process
        // killed in between leaves the old schema and version, never a new
        // table under an old version that the next open would create again.
        match version {
            0 => {
                conn.execute_batch(&format!(
                    "BEGIN;
                     CREATE TABLE files (
                         id       INTEGER PRIMARY KEY,
                         rel_path TEXT    NOT NULL,
                         size     INTEGER NOT NULL,
                         mtime    INTEGER NOT NULL,
                         state    INTEGER NOT NULL,
                         expected BLOB,
                         created  INTEGER,
                         attrs    INTEGER,
                         mode     INTEGER,
                         resume_at INTEGER NOT NULL DEFAULT 0
                     );
                     CREATE INDEX files_state ON files(state);
                     PRAGMA user_version = {SCHEMA_VERSION};
                     COMMIT;"
                ))?;
            }
            1 | 2 => {
                let first = if version == 1 { MIGRATE_1_TO_2 } else { "" };
                conn.execute_batch(&format!(
                    "BEGIN;
                     {first}
                     {MIGRATE_2_TO_3}
                     PRAGMA user_version = {SCHEMA_VERSION};
                     COMMIT;"
                ))?;
            }
            SCHEMA_VERSION => {}
            v => {
                return Err(Error::Journal(format!(
                    "journal schema version {v} is newer than supported {SCHEMA_VERSION}"
                )));
            }
        }
        Ok(Self { conn })
    }

    fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<(FileRecord, i64)> {
        let expected: Option<Vec<u8>> = row.get(5)?;
        let resume_at: i64 = row.get(9)?;
        let size: i64 = row.get(2)?;
        let id: i64 = row.get(0)?;
        Ok((
            FileRecord {
                entry: ManifestEntry {
                    id: id as u64,
                    rel_path: row.get(1)?,
                    size: size as u64,
                    mtime: row.get(3)?,
                    meta: FileMeta {
                        created: row.get(6)?,
                        attrs: row.get(7)?,
                        mode: row.get(8)?,
                    },
                },
                state: FileState::Pending,
                expected: expected
                    .and_then(|b| <[u8; 16]>::try_from(b).ok())
                    .map(Digest),
                resume_at: resume_at as u64,
            },
            row.get(4)?,
        ))
    }
}

/// One state change inside `tx`, checked against the state the row has in
/// that transaction (earlier changes of the same transaction included).
fn set_state_in(
    tx: &rusqlite::Transaction<'_>,
    id: FileId,
    state: FileState,
    expected: Option<Digest>,
) -> Result<()> {
    let sql_id = to_sql_id(id)?;
    let current: Option<i64> = tx
        .query_row("SELECT state FROM files WHERE id = ?1", [sql_id], |r| {
            r.get(0)
        })
        .optional()?;
    let current = state_from_code(current.ok_or(Error::UnknownFile(id))?)?;
    if current != state && !current.can_transition_to(state) {
        return Err(Error::Journal(format!(
            "illegal transition {current:?} -> {state:?} for file {id}"
        )));
    }
    match (expected, state) {
        (Some(d), _) => tx.execute(
            "UPDATE files SET state = ?2, expected = ?3, resume_at = 0 WHERE id = ?1",
            params![sql_id, state_code(state), d.0.as_slice()],
        )?,
        (None, FileState::Pending) => tx.execute(
            "UPDATE files SET state = ?2, expected = NULL, resume_at = 0 WHERE id = ?1",
            params![sql_id, state_code(state)],
        )?,
        (None, _) => tx.execute(
            "UPDATE files SET state = ?2, resume_at = 0 WHERE id = ?1",
            params![sql_id, state_code(state)],
        )?,
    };
    Ok(())
}

const SELECT: &str =
    "SELECT id, rel_path, size, mtime, state, expected, created, attrs, mode, resume_at FROM files";

impl Journal for SqliteJournal {
    fn add_entry(&mut self, entry: &ManifestEntry) -> Result<()> {
        self.add_entries(std::slice::from_ref(entry))
    }

    fn add_entries(&mut self, entries: &[ManifestEntry]) -> Result<()> {
        // One transaction: a single sync instead of one per file, which
        // matters for manifests with 100k+ entries.
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO files
                     (id, rel_path, size, mtime, state, expected, created, attrs, mode)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7, ?8)",
            )?;
            for entry in entries {
                let size = i64::try_from(entry.size)
                    .map_err(|_| Error::Journal(format!("size {} out of range", entry.size)))?;
                stmt.execute(params![
                    to_sql_id(entry.id)?,
                    entry.rel_path,
                    size,
                    entry.mtime,
                    state_code(FileState::Pending),
                    entry.meta.created,
                    entry.meta.attrs,
                    entry.meta.mode,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn set_state(&mut self, id: FileId, state: FileState, expected: Option<Digest>) -> Result<()> {
        self.set_states(&[(id, state, expected)])
    }

    fn set_states(&mut self, changes: &[(FileId, FileState, Option<Digest>)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for &(id, state, expected) in changes {
            set_state_in(&tx, id, state, expected)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn reset_entry(&mut self, entry: &ManifestEntry) -> Result<()> {
        let sql_id = to_sql_id(entry.id)?;
        let size = i64::try_from(entry.size)
            .map_err(|_| Error::Journal(format!("size {} out of range", entry.size)))?;
        let tx = self.conn.transaction()?;
        let current: Option<i64> = tx
            .query_row("SELECT state FROM files WHERE id = ?1", [sql_id], |r| {
                r.get(0)
            })
            .optional()?;
        let current = state_from_code(current.ok_or(Error::UnknownFile(entry.id))?)?;
        if !current.is_at_rest() {
            return Err(Error::Journal(format!(
                "cannot reset file {} while {current:?}",
                entry.id
            )));
        }
        tx.execute(
            "UPDATE files SET rel_path = ?2, size = ?3, mtime = ?4, state = ?5, expected = NULL,
                              created = ?6, attrs = ?7, mode = ?8, resume_at = 0
             WHERE id = ?1",
            params![
                sql_id,
                entry.rel_path,
                size,
                entry.mtime,
                state_code(FileState::Pending),
                entry.meta.created,
                entry.meta.attrs,
                entry.meta.mode,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn set_checkpoint(&mut self, id: FileId, offset: u64) -> Result<()> {
        let sql_id = to_sql_id(id)?;
        let offset = i64::try_from(offset)
            .map_err(|_| Error::Journal(format!("offset {offset} out of range")))?;
        let n = self.conn.execute(
            "UPDATE files SET resume_at = ?2 WHERE id = ?1 AND state = ?3",
            params![sql_id, offset, state_code(FileState::Pending)],
        )?;
        if n == 1 {
            return Ok(());
        }
        // Say why: unknown file, or not Pending.
        let rec = self.get(id)?;
        Err(Error::Journal(format!(
            "checkpoint for file {id} while {:?}",
            rec.state
        )))
    }

    fn get(&mut self, id: FileId) -> Result<FileRecord> {
        let (mut rec, code) = self
            .conn
            .query_row(
                &format!("{SELECT} WHERE id = ?1"),
                [to_sql_id(id)?],
                Self::row_to_record,
            )
            .optional()?
            .ok_or(Error::UnknownFile(id))?;
        rec.state = state_from_code(code)?;
        Ok(rec)
    }

    fn records(&mut self) -> Result<Vec<FileRecord>> {
        let mut stmt = self.conn.prepare_cached(&format!("{SELECT} ORDER BY id"))?;
        let rows = stmt.query_map([], Self::row_to_record)?;
        rows.map(|r| {
            let (mut rec, code) = r?;
            rec.state = state_from_code(code)?;
            Ok(rec)
        })
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_journal_killed_while_being_created_opens() {
        let tmp = tempfile::tempdir().unwrap();
        // As an earlier build left it when killed after creating the table
        // and before recording its version: current schema, version 0.
        let current = tmp.path().join("current.journal");
        {
            let c = Connection::open(&current).unwrap();
            c.execute_batch(
                "CREATE TABLE files (
                     id INTEGER PRIMARY KEY, rel_path TEXT NOT NULL, size INTEGER NOT NULL,
                     mtime INTEGER NOT NULL, state INTEGER NOT NULL, expected BLOB,
                     created INTEGER, attrs INTEGER, mode INTEGER,
                     resume_at INTEGER NOT NULL DEFAULT 0);
                 CREATE INDEX files_state ON files(state);",
            )
            .unwrap();
        }
        let mut j = SqliteJournal::open(&current).unwrap();
        assert!(j.records().unwrap().is_empty());
        drop(j);
        let version: i64 = Connection::open(&current)
            .unwrap()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // The same with an M1 build's table: it is migrated, not recreated.
        let old = tmp.path().join("old.journal");
        {
            let c = Connection::open(&old).unwrap();
            c.execute_batch(
                "CREATE TABLE files (
                     id INTEGER PRIMARY KEY, rel_path TEXT NOT NULL, size INTEGER NOT NULL,
                     mtime INTEGER NOT NULL, state INTEGER NOT NULL, expected BLOB);
                 INSERT INTO files VALUES (1, 'a.dpx', 3, 7, 5, NULL);",
            )
            .unwrap();
        }
        let mut j = SqliteJournal::open(&old).unwrap();
        assert_eq!(j.get(1).unwrap().state, FileState::Committed);
    }

    #[test]
    fn upgrades_version_1_journal_to_current() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("job.journal");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE files (
                     id INTEGER PRIMARY KEY, rel_path TEXT NOT NULL, size INTEGER NOT NULL,
                     mtime INTEGER NOT NULL, state INTEGER NOT NULL, expected BLOB);
                 CREATE INDEX files_state ON files(state);
                 INSERT INTO files VALUES (1, 'a.dpx', 3, 7, 5, NULL);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let mut j = SqliteJournal::open(&path).unwrap();
        let old = j.get(1).unwrap();
        assert_eq!(old.state, FileState::Committed);
        assert_eq!(old.entry.meta, FileMeta::default());
        let e = ManifestEntry {
            id: 2,
            rel_path: "b.dpx".into(),
            size: 1,
            mtime: 2,
            meta: FileMeta {
                created: Some(-3),
                attrs: Some(0x21),
                mode: None,
            },
        };
        j.add_entry(&e).unwrap();
        drop(j);
        let mut j = SqliteJournal::open(&path).unwrap();
        assert_eq!(j.get(2).unwrap().entry, e);
        j.set_checkpoint(2, 1 << 33).unwrap();
        drop(j);
        let mut j = SqliteJournal::open(&path).unwrap();
        assert_eq!(j.get(2).unwrap().resume_at, 1 << 33);
    }
}
