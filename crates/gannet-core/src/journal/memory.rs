use std::collections::BTreeMap;

use super::{FileRecord, Journal};
use crate::hash::Digest;
use crate::lifecycle::FileState;
use crate::manifest::{FileId, ManifestEntry};
use crate::{Error, Result};

/// In-memory journal, used for tests and as the reference behaviour.
#[derive(Debug, Clone, Default)]
pub struct MemJournal {
    rows: BTreeMap<FileId, FileRecord>,
}

impl Journal for MemJournal {
    fn add_entry(&mut self, entry: &ManifestEntry) -> Result<()> {
        self.rows.entry(entry.id).or_insert_with(|| FileRecord {
            entry: entry.clone(),
            state: FileState::Pending,
            expected: None,
            resume_at: 0,
        });
        Ok(())
    }

    fn set_state(&mut self, id: FileId, state: FileState, expected: Option<Digest>) -> Result<()> {
        let row = self.rows.get_mut(&id).ok_or(Error::UnknownFile(id))?;
        if row.state != state && !row.state.can_transition_to(state) {
            return Err(Error::Journal(format!(
                "illegal transition {:?} -> {:?} for file {id}",
                row.state, state
            )));
        }
        row.state = state;
        row.resume_at = 0;
        if expected.is_some() || state == FileState::Pending {
            row.expected = expected;
        }
        Ok(())
    }

    fn reset_entry(&mut self, entry: &ManifestEntry) -> Result<()> {
        let row = self
            .rows
            .get_mut(&entry.id)
            .ok_or(Error::UnknownFile(entry.id))?;
        if !row.state.is_at_rest() {
            return Err(Error::Journal(format!(
                "cannot reset file {} while {:?}",
                entry.id, row.state
            )));
        }
        *row = FileRecord {
            entry: entry.clone(),
            state: FileState::Pending,
            expected: None,
            resume_at: 0,
        };
        Ok(())
    }

    fn set_checkpoint(&mut self, id: FileId, offset: u64) -> Result<()> {
        let row = self.rows.get_mut(&id).ok_or(Error::UnknownFile(id))?;
        if row.state != FileState::Pending {
            return Err(Error::Journal(format!(
                "checkpoint for file {id} while {:?}",
                row.state
            )));
        }
        row.resume_at = offset;
        Ok(())
    }

    fn get(&mut self, id: FileId) -> Result<FileRecord> {
        self.rows.get(&id).cloned().ok_or(Error::UnknownFile(id))
    }

    fn records(&mut self) -> Result<Vec<FileRecord>> {
        Ok(self.rows.values().cloned().collect())
    }
}
