use crate::destfs::DestFs;
use crate::hash::{Digest, Hasher};
use crate::journal::{FileRecord, Journal};
use crate::lifecycle::FileState;
use crate::manifest::ManifestEntry;
use crate::{Error, Result};

/// Supplies a file's bytes from the sender.
pub trait Source {
    /// Stream the whole file into `sink`, chunk by chunk, and return the
    /// sender's hash of what it read.
    fn fetch(
        &mut self,
        entry: &ManifestEntry,
        sink: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<Digest>;
}

/// Result of transferring one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOutcome {
    /// Verified and committed under its final name.
    Committed,
    /// Already committed earlier; nothing done.
    Skipped,
    /// Size or hash did not match; the file was not committed.
    Failed,
}

/// Counts reported at the end of a job.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobReport {
    /// Files committed in this run.
    pub verified: u64,
    /// Files already committed before this run.
    pub skipped: u64,
    /// Files that failed verification.
    pub failed: u64,
}

/// Transfer and commit one file that is in `Pending` state.
pub fn transfer_file<J: Journal, F: DestFs, S: Source>(
    journal: &mut J,
    fs: &mut F,
    source: &mut S,
    rec: &FileRecord,
) -> Result<FileOutcome> {
    let entry = &rec.entry;
    match rec.state {
        FileState::Committed => return Ok(FileOutcome::Skipped),
        FileState::Failed => return Ok(FileOutcome::Failed),
        FileState::Pending => {}
        other => {
            return Err(Error::Journal(format!(
                "file {} is {other:?}; run recover() first",
                entry.id
            )));
        }
    }

    let partial = entry.partial_path();
    journal.set_state(entry.id, FileState::Sending, None)?;
    fs.create(&partial)?;

    let mut offset = 0u64;
    let mut hasher = Hasher::default();
    let expected = source.fetch(entry, &mut |chunk| {
        fs.write_at(&partial, offset, chunk)?;
        hasher.update(chunk);
        offset += chunk.len() as u64;
        Ok(())
    })?;
    fs.sync_file(&partial)?;
    journal.set_state(entry.id, FileState::Written, Some(expected))?;

    if offset != entry.size || hasher.finish() != expected {
        fs.remove(&partial)?;
        journal.set_state(entry.id, FileState::Failed, None)?;
        return Ok(FileOutcome::Failed);
    }
    journal.set_state(entry.id, FileState::Verified, Some(expected))?;
    commit(journal, fs, entry)?;
    Ok(FileOutcome::Committed)
}

/// `Verified` -> `Committed`: rename to the final name, make it durable, then
/// apply metadata.
pub(crate) fn commit<J: Journal, F: DestFs>(
    journal: &mut J,
    fs: &mut F,
    entry: &ManifestEntry,
) -> Result<()> {
    journal.set_state(entry.id, FileState::Committing, None)?;
    fs.rename(&entry.partial_path(), entry.final_path())?;
    finish_commit(journal, fs, entry)
}

/// After the rename: sync the directory, apply metadata, mark committed.
fn finish_commit<J: Journal, F: DestFs>(
    journal: &mut J,
    fs: &mut F,
    entry: &ManifestEntry,
) -> Result<()> {
    fs.sync_dir(entry.parent_dir())?;
    fs.set_meta(entry.final_path(), entry.mtime, &entry.meta)?;
    journal.set_state(entry.id, FileState::Committed, None)?;
    Ok(())
}

/// Restart a file from scratch: drop any partial data.
fn restart<J: Journal, F: DestFs>(
    journal: &mut J,
    fs: &mut F,
    entry: &ManifestEntry,
) -> Result<()> {
    fs.remove(&entry.partial_path())?;
    journal.set_state(entry.id, FileState::Pending, None)
}

/// Reconcile every in-flight journal record with the destination after a
/// crash, so that each file ends up `Pending`, `Committed` or `Failed`.
pub fn recover<J: Journal, F: DestFs>(journal: &mut J, fs: &mut F) -> Result<()> {
    // Committed files gone from the destination, fetched again: recorded
    // together at the end (a destination emptied since the last run would
    // otherwise cost one journal sync per file).
    let mut refetch = Vec::new();
    for rec in journal.records()? {
        let entry = &rec.entry;
        let partial = entry.partial_path();
        match rec.state {
            FileState::Pending => {
                // Keep a `.partial` that holds at least its checkpoint: the
                // copy continues there (and the whole-file hash still
                // checks every byte).
                let keep = rec.resume_at > 0
                    && fs
                        .stat(&partial)?
                        .is_some_and(|(len, _)| len >= rec.resume_at);
                if !keep {
                    if rec.resume_at > 0 {
                        journal.set_checkpoint(entry.id, 0)?;
                    }
                    if fs.exists(&partial)? {
                        fs.remove(&partial)?;
                    }
                }
            }
            FileState::Failed => {}
            FileState::Sending => restart(journal, fs, entry)?,
            FileState::Written => {
                // Data was synced before `Written` was recorded, but verify the
                // bytes on disk rather than trusting it.
                let ok = fs.exists(&partial)?
                    && rec.expected.is_some()
                    && fs.hash_file(&partial)?
                        == (entry.size, rec.expected.unwrap_or(Digest([0; 16])));
                if ok {
                    journal.set_state(entry.id, FileState::Verified, rec.expected)?;
                    commit(journal, fs, entry)?;
                } else {
                    restart(journal, fs, entry)?;
                }
            }
            FileState::Verified => {
                if fs.exists(&partial)? {
                    commit(journal, fs, entry)?;
                } else {
                    restart(journal, fs, entry)?;
                }
            }
            FileState::Committing => {
                // The data is on disk, but a file system may lose its size
                // or name in a crash (writes made durable without a flush
                // of the file): check the bytes before naming them.
                let good = |fs: &mut F, path: &str| -> Result<bool> {
                    Ok(rec.expected.is_some()
                        && fs.hash_file(path)?
                            == (entry.size, rec.expected.unwrap_or(Digest([0; 16]))))
                };
                if fs.exists(&partial)? {
                    if good(fs, &partial)? {
                        // Rename did not happen (or was lost): redo it.
                        fs.rename(&partial, entry.final_path())?;
                        finish_commit(journal, fs, entry)?;
                    } else {
                        restart(journal, fs, entry)?;
                    }
                } else if fs.exists(entry.final_path())? {
                    if good(fs, entry.final_path())? {
                        // Renamed; directory sync or metadata may be missing.
                        finish_commit(journal, fs, entry)?;
                    } else {
                        // Ours, half made: drop it and fetch again.
                        fs.remove(entry.final_path())?;
                        restart(journal, fs, entry)?;
                    }
                } else {
                    restart(journal, fs, entry)?;
                }
            }
            FileState::Committed => {
                if !fs.exists(entry.final_path())? {
                    // Removed from the destination since; fetch again.
                    refetch.push((entry.id, FileState::Pending, None));
                }
            }
        }
    }
    journal.set_states(&refetch)
}

/// Run (or resume) a job: register entries, recover, transfer what is left.
pub fn run_job<J: Journal, F: DestFs, S: Source>(
    journal: &mut J,
    fs: &mut F,
    source: &mut S,
    entries: &[ManifestEntry],
) -> Result<JobReport> {
    for e in entries {
        journal.add_entry(e)?;
    }
    let before: std::collections::HashSet<_> = journal
        .records()?
        .into_iter()
        .filter(|r| r.state == FileState::Committed)
        .map(|r| r.entry.id)
        .collect();
    recover(journal, fs)?;

    let mut report = JobReport::default();
    for rec in journal.records()? {
        match transfer_file(journal, fs, source, &rec)? {
            FileOutcome::Committed => report.verified += 1,
            FileOutcome::Skipped if before.contains(&rec.entry.id) => report.skipped += 1,
            FileOutcome::Skipped => report.verified += 1,
            FileOutcome::Failed => report.failed += 1,
        }
    }
    Ok(report)
}

#[cfg(test)]
#[path = "resume_tests.rs"]
mod resume_tests;
