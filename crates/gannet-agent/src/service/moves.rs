//! Moves to several targets: the originals go once every target has all of
//! its copies, and not before. Which targets that waits for is kept beside
//! the journals, so it holds after a restart too.

use serde::{Deserialize, Serialize};

use super::*;
use crate::moving::{Copied, Moved, delete_originals};

const SUFFIX: &str = ".move.json";

/// The moves to several targets, by their group.
#[derive(Debug, Default)]
pub(super) struct Moves {
    known: Mutex<HashMap<String, Move>>,
    /// Held while a move is looked at and its originals are deleted.
    at_work: Mutex<()>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Move {
    targets: Vec<MoveTarget>,
    /// The originals were deleted.
    #[serde(default)]
    finished: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MoveTarget {
    /// The journal key of the copy to it.
    key: String,
    folder: PathBuf,
    /// Its copy is complete: the folders in it that were empty at the source.
    #[serde(default)]
    done: Option<Vec<String>>,
    /// The user said not to wait for it.
    #[serde(default)]
    left_out: bool,
}

impl Move {
    /// Whether every target that counts has its copy.
    fn is_complete(&self) -> bool {
        let mut counts = self.targets.iter().filter(|t| !t.left_out).peekable();
        counts.peek().is_some() && counts.all(|t| t.done.is_some())
    }

    fn target(&mut self, key: &str) -> Option<&mut MoveTarget> {
        self.targets.iter_mut().find(|t| t.key == key)
    }
}

impl Moves {
    pub fn load(jobs_dir: &Path) -> Self {
        let mut known = HashMap::new();
        for entry in std::fs::read_dir(jobs_dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let group = name.to_str().and_then(|n| n.strip_suffix(SUFFIX));
            let read = || serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok();
            if let Some(group) = group
                && let Some(m) = read()
            {
                known.insert(group.to_owned(), m);
            }
        }
        Self {
            known: Mutex::new(known),
            at_work: Mutex::default(),
        }
    }
}

impl Inner {
    /// Change what is known of move `group`, on disk first. An error means
    /// that nothing changed.
    fn change_move(
        &self,
        group: &str,
        change: impl FnOnce(&mut Move) -> Result<(), String>,
    ) -> Result<Move, String> {
        let mut known = lock(&self.moves.known);
        let mut m = known.get(group).cloned().unwrap_or_default();
        change(&mut m)?;
        let dir = self.state_dir.join("jobs");
        let path = dir.join(format!("{group}{SUFFIX}"));
        let save = || {
            std::fs::create_dir_all(&dir)?;
            let tmp = path.with_extension("json.tmp");
            let mut file = std::fs::File::create(&tmp)?;
            serde_json::to_writer(&mut file, &m)?;
            file.sync_all()?;
            std::fs::rename(&tmp, &path)
        };
        save().map_err(|e: std::io::Error| format!("cannot write {}: {e}", path.display()))?;
        known.insert(group.to_owned(), m.clone());
        Ok(m)
    }

    /// `jobs` of one move start: it waits for them. `fresh`: these are all
    /// its targets.
    pub(super) fn move_starts(&self, jobs: &[Arc<Job>], fresh: bool) -> Result<(), String> {
        let Some(group) = group_of(&jobs[0]) else {
            return Ok(());
        };
        let _at_work = lock(&self.moves.at_work);
        self.change_move(group, |m| {
            for job in jobs {
                let target = MoveTarget {
                    key: job.key.clone(),
                    folder: job.folder.clone(),
                    done: None,
                    left_out: false,
                };
                match m.target(&job.key) {
                    Some(t) => *t = target,
                    None if fresh => m.targets.push(target),
                    // Never delete by a list that may lack a target.
                    None => {
                        return Err("it is no longer known which targets this move has; \
                                    copy instead, and delete the originals yourself"
                            .to_owned());
                    }
                }
            }
            m.finished = false;
            Ok(())
        })?;
        Ok(())
    }

    /// The copy of `job` is complete. Deletes the originals if it was the
    /// last one of its move; `None` if others are still to come.
    pub(super) fn move_ends(
        &self,
        job: &Job,
        source: &Source,
        report: &ReceiveReport,
    ) -> Option<Moved> {
        let journal = |key: &str| StateFiles::of(self, key).journal;
        let Some(group) = group_of(job) else {
            let copy = Copied {
                dest: &job.folder,
                journal: &journal(&job.key),
                empty_dirs: &report.empty_dirs,
            };
            return Some(delete_originals(source, &[copy]));
        };
        let _at_work = lock(&self.moves.at_work);
        let ended = self.change_move(group, |m| {
            let target = m.target(&job.key).ok_or("this target is not known")?;
            target.done = Some(report.empty_dirs.clone());
            Ok(())
        });
        match ended {
            Ok(m) => self.finish_move(group, &m, source),
            Err(why) => Some(Moved::kept_all(source, &why)),
        }
    }

    /// Delete the originals of `m` if all its targets have their copies.
    fn finish_move(&self, group: &str, m: &Move, source: &Source) -> Option<Moved> {
        if !m.is_complete() {
            return None;
        }
        let counts = || m.targets.iter().filter(|t| !t.left_out);
        let journals: Vec<PathBuf> = counts()
            .map(|t| StateFiles::of(self, &t.key).journal)
            .collect();
        let copies: Vec<Copied<'_>> = counts()
            .zip(&journals)
            .map(|(t, journal)| Copied {
                dest: &t.folder,
                journal,
                empty_dirs: t.done.as_deref().unwrap_or_default(),
            })
            .collect();
        let moved = delete_originals(source, &copies);
        let marked = self.change_move(group, |m| {
            m.finished = true;
            Ok(())
        });
        if let Err(why) = marked {
            eprintln!("{why}");
        }
        Some(moved)
    }

    /// Do not wait for the target with `key` any longer. Returns what became
    /// of the originals if that was the last one missing.
    fn move_without(
        &self,
        group: &str,
        key: &str,
        source: &Source,
    ) -> Result<Option<Moved>, String> {
        let _at_work = lock(&self.moves.at_work);
        // It may have been started again meanwhile.
        if (lock(&self.jobs).values()).any(|j| j.key == key && j.is_running()) {
            return Err("this target is being copied to; cancel that first".into());
        }
        let m = self.change_move(group, |m| {
            let others = |t: &MoveTarget| t.key != key && !t.left_out;
            if m.finished {
                return Err("the originals were already deleted".into());
            }
            if !m.targets.iter().any(others) {
                return Err("no other target is left; the originals stay".into());
            }
            let target = m.target(key).ok_or("this target is not known")?;
            if target.done.is_some() {
                return Err("this target has its copy; there is nothing to wait for".into());
            }
            target.left_out = true;
            Ok(())
        })?;
        Ok(self.finish_move(group, &m, source))
    }

    /// Say in `status` how it stands with its move, if it is one to several
    /// targets.
    pub(super) fn tell_move(&self, key: &str, status: &mut JobStatus) {
        let Some(r) = &status.request else { return };
        if !r.r#move || r.group.is_empty() {
            return;
        }
        let mut known = lock(&self.moves.known);
        let Some(m) = known.get_mut(&r.group) else {
            return;
        };
        let finished = m.finished;
        status.move_state = m.target(key).map(|t| gannet_api::v1::MoveState {
            waits: t.done.is_some() && !finished,
            left_out: t.left_out,
        });
    }
}

/// The group of a job that is one target of a move to several.
fn group_of(job: &Job) -> Option<&str> {
    let r = &job.request;
    (r.r#move && !r.group.is_empty()).then_some(r.group.as_str())
}

impl AgentService {
    /// The move that job `id` belongs to goes on without its target.
    pub(super) fn leave_out(&self, id: u64) -> Result<gannet_api::v1::LeftOut, Status> {
        let request = self.request_of(id)?;
        if !request.r#move || request.group.is_empty() {
            return Err(Status::failed_precondition(format!(
                "job {id} is not one target of a move to several"
            )));
        }
        let source = local_source_of(&request)?
            .ok_or_else(|| Status::failed_precondition("the move has no source"))?;
        let job = self.job(id).ok();
        let key = match &job {
            Some(job) => job.key.clone(),
            None => {
                let history = lock(&self.inner.history);
                let past = history.get(&id);
                past.map(|p| p.key.clone())
                    .ok_or_else(|| Status::not_found(format!("no job {id}")))?
            }
        };
        let moved = self
            .inner
            .move_without(&request.group, &key, &source)
            .map_err(Status::failed_precondition)?;
        // Nor is it tried again.
        lock(&self.inner.retries).remove(&id);
        lock(&self.inner.given_up).insert(id, 0);
        let mut said = vec![(
            "warn",
            "Left out: the originals are deleted without a copy at this target".to_owned(),
        )];
        if let Some(m) = &moved {
            said.push(("info", told(m)));
        }
        if let Some(job) = &job {
            for (level, text) in said {
                job.note(level, text);
            }
            *lock(&job.moved) = moved.clone();
            let outcome = lock(&job.outcome).clone();
            if let Some(outcome) = outcome {
                let path = StateFiles::of(&self.inner, &key).report;
                let report = job.report(&outcome, job.ended_ms.load(Ordering::Relaxed));
                if let Err(e) = report::write(&path, &report) {
                    eprintln!("cannot write {}: {e}", path.display());
                }
            }
        } else if let Some(past) = lock(&self.inner.history).get_mut(&id)
            && let Some(m) = &moved
        {
            past.status.moved = m.deleted;
            past.status.not_moved = named(m);
        }
        Ok(gannet_api::v1::LeftOut {
            waits: moved.is_none(),
            moved: moved.as_ref().map_or(0, |m| m.deleted),
            not_moved: moved.as_ref().map(named).unwrap_or_default(),
        })
    }
}

/// The originals left in place, as the API has them.
pub(super) fn named(m: &Moved) -> Vec<FailedFile> {
    m.left
        .iter()
        .map(|(path, reason)| FailedFile {
            path: path.clone(),
            reason: reason.clone(),
        })
        .collect()
}

/// What the log says about it.
pub(super) fn told(m: &Moved) -> String {
    format!(
        "{} originals deleted, {} left in place",
        thousands(m.deleted),
        thousands(m.left.len() as u64)
    )
}
