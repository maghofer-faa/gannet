//! Follows the copies and says when they ended: those on this PC, those that
//! come from another PC and those that go to one.
//!
//! Copies that end together give one notice: it waits until no other copy
//! of the same kind, with the same PC, runs any more.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use gannet_api::v1::{CopyEnd, DropState, JobStatus, Outbound, SentDrop};

use super::{cards, selection};
use crate::model::{Connection, JobRow, RowStatus, Snapshot, human_bytes, is_running, thousands};

/// Identifies a notice about what finished, with what it is about, so a new
/// one replaces it.
pub(super) struct CopiesFinished;

/// What to say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Notice {
    /// Which copies it is about; a later notice about the same replaces it.
    pub about: String,
    pub title: String,
    pub text: String,
    /// All went well.
    pub ok: bool,
    /// The one folder they all went to, on this PC.
    pub dest: Option<String>,
}

/// Which way copies went, and the other PC's name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Way {
    From(String),
    To(String),
}

/// Something this PC sent that has ended.
#[derive(Debug, Clone)]
struct Sent {
    item: String,
    files: u64,
    bytes: u64,
    how: How,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum How {
    Done,
    /// So many files failed there.
    Problems(u64),
    /// It broke off there.
    Failed,
    /// It never began, and why.
    NotSent(String),
}

/// How far a job from another PC was at the last look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    Active,
    /// It lost the connection, and is tried again.
    Waiting,
    Over,
}

/// The copies followed.
#[derive(Debug, Default)]
pub(super) struct Finishes {
    session: u64,
    /// Copies and checks on this PC that run or wait now, and those that
    /// ended since the last time none did.
    local: BTreeSet<u64>,
    local_ended: Vec<JobStatus>,
    /// Jobs from other PCs. `None` until the agent has listed them: those
    /// over by then are old.
    jobs: Option<BTreeMap<u64, Seen>>,
    received: BTreeMap<Way, Vec<JobStatus>>,
    /// What other PCs copy from this one, and whether that is over and dealt
    /// with. The same for what this PC sent, by token.
    outbound: Option<BTreeMap<u64, bool>>,
    drops: Option<BTreeMap<String, bool>>,
    sent: BTreeMap<Way, Vec<Sent>>,
}

impl Finishes {
    /// Take in the agent's latest news. Returns what there is to say. Rows
    /// the user deleted (`removed`) are not worth a word.
    pub fn look(&mut self, snapshot: &Snapshot, removed: &HashSet<String>) -> Option<Notice> {
        if snapshot.connection != Connection::Connected {
            return None;
        }
        if self.session != snapshot.session {
            // Another agent, or the same one after a while: what ended
            // meanwhile is old, and numbers may mean other jobs.
            *self = Self {
                session: snapshot.session,
                ..Self::default()
            };
        }
        let mut notices: Vec<Notice> = Vec::new();
        notices.extend(self.look_here(snapshot, removed));
        self.look_received(snapshot, removed, &mut notices);
        self.look_sent(snapshot, &mut notices);
        if notices.len() < 2 {
            return notices.pop();
        }
        Some(Notice {
            about: "several".into(),
            title: "Transfers finished".into(),
            text: notices
                .iter()
                .map(|n| format!("{}: {}", n.title, n.text))
                .collect::<Vec<_>>()
                .join(" "),
            ok: notices.iter().all(|n| n.ok),
            dest: None,
        })
    }

    /// Copies and checks on this PC.
    fn look_here(&mut self, snapshot: &Snapshot, removed: &HashSet<String>) -> Option<Notice> {
        let active: BTreeSet<u64> = (snapshot.jobs.values())
            .filter(|j| {
                // One target of several may be tried again by itself.
                let waits = RowStatus::of(j, false) == RowStatus::Waiting;
                j.from == "local" && (is_running(j) || waits)
            })
            .map(|j| j.id)
            .collect();
        for id in self.local.difference(&active) {
            // Gone from the list (resumed as a new job, or deleted here):
            // not an end.
            if let Some(job) = snapshot.jobs.get(id)
                && !removed.contains(&selection::job_key(job))
            {
                self.local_ended.push(job.clone());
            }
        }
        self.local = active;
        if !self.local.is_empty() || self.local_ended.is_empty() {
            return None;
        }
        let ended = with_other_targets(std::mem::take(&mut self.local_ended), snapshot);
        let (title, text, ok) = finished_text(&ended);
        Some(Notice {
            about: "here".into(),
            title: title.into(),
            text,
            ok,
            dest: one_dest(&ended),
        })
    }

    /// Copies from other PCs.
    fn look_received(
        &mut self,
        snapshot: &Snapshot,
        removed: &HashSet<String>,
        notices: &mut Vec<Notice>,
    ) {
        let before = self.jobs.take();
        let mut now = BTreeMap::new();
        let mut busy = BTreeSet::new();
        for job in snapshot.jobs.values().filter(|j| j.from != "local") {
            let was = before.as_ref().and_then(|b| b.get(&job.id)).copied();
            let status = RowStatus::of(job, false);
            let seen = match status {
                RowStatus::Running | RowStatus::Queued => Seen::Active,
                RowStatus::Waiting => Seen::Waiting,
                _ => Seen::Over,
            };
            now.insert(job.id, seen);
            if seen == Seen::Active {
                busy.insert(Way::From(source_of(job, snapshot).0));
            }
            let worth_it = match status {
                RowStatus::Done | RowStatus::DoneWithErrors | RowStatus::NeedsDecision => true,
                // Told to stop trying: no news. After as many tries as it
                // makes, it is.
                RowStatus::Failed => was != Some(Seen::Waiting) || job.retries > 0,
                // The rest was stopped on this PC.
                _ => false,
            };
            // A short one may be over the first time it is seen.
            if before.is_some()
                && was != Some(Seen::Over)
                && worth_it
                && !removed.contains(&selection::job_key(job))
            {
                let way = Way::From(source_of(job, snapshot).0);
                self.received.entry(way).or_default().push(job.clone());
            }
        }
        self.jobs = Some(now);
        for (way, ended) in take_ready(&mut self.received, &busy) {
            let ended = with_other_targets(ended, snapshot);
            notices.push(received_notice(&way, &ended, snapshot));
        }
    }

    /// What other PCs copy from this one, and what this PC sent.
    fn look_sent(&mut self, snapshot: &Snapshot, notices: &mut Vec<Notice>) {
        let mut busy = BTreeSet::new();
        let drops = snapshot.drops.as_ref().map_or(&[][..], |d| &d.sent);
        if snapshot.outbound_heard {
            let before = self.outbound.take();
            let mut now = BTreeMap::new();
            for o in &snapshot.outbound {
                let dealt_with = before.as_ref().and_then(|b| b.get(&o.id)).copied();
                if !o.ended {
                    busy.insert(Way::To(cards::receiver_of(o)));
                    now.insert(o.id, false);
                    continue;
                }
                let how = how_it_ended(o);
                // Over at the first look: old. Else dealt with once it is
                // known how it ended.
                let old = before.is_none() || dealt_with == Some(true);
                now.insert(o.id, old || how.is_some());
                if let (false, Some(Some(how))) = (old, how) {
                    let of_drop = drops.iter().find(|d| d.token == o.drop_token);
                    self.sent
                        .entry(Way::To(cards::receiver_of(o)))
                        .or_default()
                        .push(Sent {
                            item: of_drop.map_or_else(|| cards::item_of(o), |d| d.item.clone()),
                            files: o.files_total,
                            bytes: o.bytes_total,
                            how,
                        });
                }
            }
            self.outbound = Some(now);
        }
        if snapshot.drops_heard {
            let before = self.drops.take();
            let mut now = BTreeMap::new();
            for d in drops {
                let ended = drop_ended(d);
                now.insert(d.token.clone(), ended.is_some());
                let was = before.as_ref().map(|b| b.get(&d.token).copied());
                // The copy of it told already, or is about to.
                let told = (snapshot.outbound.iter())
                    .any(|o| o.drop_token == d.token && o.tells_end && !o.stopped);
                let how = match ended {
                    Some(Some(How::Done)) if told => continue,
                    Some(Some(how)) => how,
                    _ => continue,
                };
                if matches!(was, Some(None | Some(false))) {
                    self.sent
                        .entry(Way::To(d.device_name.clone()))
                        .or_default()
                        .push(Sent {
                            item: d.item.clone(),
                            files: d.files,
                            bytes: d.bytes,
                            how,
                        });
                }
            }
            self.drops = Some(now);
        }
        for (way, ended) in take_ready(&mut self.sent, &busy) {
            notices.push(sent_notice(&way, &ended));
        }
    }
}

/// Take out the groups of which nothing is under way any more.
fn take_ready<T>(
    groups: &mut BTreeMap<Way, Vec<T>>,
    busy: &BTreeSet<Way>,
) -> BTreeMap<Way, Vec<T>> {
    let ready = |way: &Way| !busy.contains(way);
    let (out, kept) = std::mem::take(groups)
        .into_iter()
        .partition(|(way, _)| ready(way));
    *groups = kept;
    out
}

/// How a copy that another PC made from this one ended: `None` while that is
/// not known, `Some(None)` if there is nothing to say.
fn how_it_ended(o: &Outbound) -> Option<Option<How>> {
    if o.stopped {
        return Some(None);
    }
    match CopyEnd::try_from(o.end).unwrap_or(CopyEnd::Unspecified) {
        CopyEnd::CopyDone => Some(Some(How::Done)),
        CopyEnd::CopyProblems => Some(Some(How::Problems(o.files_bad))),
        CopyEnd::CopyFailed => Some(Some(How::Failed)),
        CopyEnd::CopyUnfinished => Some(None),
        CopyEnd::Unspecified if o.tells_end => None,
        // An older gannet there: only what was sent tells. One that broke
        // off may have been stopped there, or is tried again. What was sent
        // to it as a drop, it reports as copied.
        CopyEnd::Unspecified if cards::sent_all(o) && o.drop_token.is_empty() => {
            Some(Some(How::Done))
        }
        CopyEnd::Unspecified => Some(None),
    }
}

/// The same for something this PC sent.
fn drop_ended(d: &SentDrop) -> Option<Option<How>> {
    match DropState::try_from(d.state).unwrap_or(DropState::Unspecified) {
        DropState::DropDone => Some(Some(How::Done)),
        DropState::DropDeclined => Some(Some(How::NotSent("declined".into()))),
        DropState::DropExpired => Some(Some(How::NotSent("not taken within a day".into()))),
        DropState::DropFailed => Some(Some(How::NotSent(d.detail.clone()))),
        DropState::DropCancelled => Some(None),
        _ => None,
    }
}

/// The PC a job copies from and what it copies, as its row names them.
fn source_of(job: &JobStatus, snapshot: &Snapshot) -> (String, String) {
    let mut row = JobRow::new(job, false);
    snapshot.name_drop(&mut row);
    let item = row.source.trim_end_matches(['/', '\\']);
    let item = item.rsplit(['/', '\\']).next().unwrap_or(item).to_owned();
    (row.from, item)
}

/// Where all of `ended` went, if that is one folder: a notice offers to open
/// it.
fn one_dest(ended: &[JobStatus]) -> Option<String> {
    let first = ended.first()?.dest.clone();
    ended.iter().all(|j| j.dest == first).then_some(first)
}

/// "Copy from Edit bay", or "Copies to Edit bay", and how that went.
fn title(way: &Way, many: bool, how: &str) -> String {
    let copies = if many { "Copies" } else { "Copy" };
    match way {
        Way::From(pc) => format!("{copies} from {pc} {how}"),
        Way::To(pc) => format!("{copies} to {pc} {how}"),
    }
}

fn received_notice(way: &Way, ended: &[JobStatus], snapshot: &Snapshot) -> Notice {
    let copies = crate::model::by_copy(ended);
    let statuses: Vec<RowStatus> = copies.iter().map(|c| status_of_copy(c)).collect();
    let all = |s: RowStatus| statuses.iter().all(|x| *x == s);
    let how = if all(RowStatus::Done) {
        "finished"
    } else if all(RowStatus::Failed) {
        "failed"
    } else if all(RowStatus::NeedsDecision) {
        "waiting for a decision"
    } else {
        "finished with problems"
    };
    let text = match ended {
        [one] => {
            let what = JobRow::new(one, false).progress;
            let item = source_of(one, snapshot).1;
            format!("{item}: {}.", what.trim_end_matches('.'))
        }
        _ => copies_text(ended).0,
    };
    Notice {
        about: format!("{way:?}"),
        title: title(way, copies.len() > 1, how),
        text,
        ok: all(RowStatus::Done),
        dest: one_dest(ended),
    }
}

fn sent_notice(way: &Way, ended: &[Sent]) -> Notice {
    let count = |f: fn(&How) -> bool| ended.iter().filter(|s| f(&s.how)).count();
    let done = count(|h| *h == How::Done);
    let bad = count(|h| matches!(h, How::Problems(_)));
    let failed = count(|h| *h == How::Failed);
    let not_sent = count(|h| matches!(h, How::NotSent(_)));
    let how = if done == ended.len() {
        "finished"
    } else if done == 0 && bad == 0 {
        "failed"
    } else {
        "finished with problems"
    };
    let amount = |files: u64, bytes: u64| {
        let s = if files == 1 { "" } else { "s" };
        format!("{} file{s}, {}", thousands(files), human_bytes(bytes))
    };
    let text = match ended {
        [one] => {
            let what = match &one.how {
                How::Done if one.files == 0 => "nothing was left to copy".to_owned(),
                How::Done => amount(one.files, one.bytes),
                How::Problems(1) => "1 file failed there".to_owned(),
                How::Problems(n) => format!("{} files failed there", thousands(*n)),
                How::Failed => "the copy broke off there; gannet on that PC says why".to_owned(),
                How::NotSent(why) => why.trim_end_matches('.').to_owned(),
            };
            format!("{}: {what}.", one.item)
        }
        _ => {
            let good = || ended.iter().filter(|s| s.how == How::Done);
            let of_done = amount(good().map(|s| s.files).sum(), good().map(|s| s.bytes).sum());
            let parts = [
                (done, format!("done ({of_done})")),
                (bad, "with problems".to_owned()),
                (failed, "failed there".to_owned()),
                (not_sent, "not taken or not sent".to_owned()),
            ];
            let parts: Vec<String> = parts
                .into_iter()
                .filter(|(n, _)| *n > 0)
                .map(|(n, what)| format!("{n} {what}"))
                .collect();
            format!("{}.", parts.join(", "))
        }
    };
    Notice {
        about: format!("{way:?}"),
        title: title(way, ended.len() > 1, how),
        text,
        ok: done == ended.len(),
        dest: None,
    }
}

/// What the notice says about `ended`: its title, its text, and whether all
/// went well.
pub(crate) fn finished_text(ended: &[JobStatus]) -> (&'static str, String, bool) {
    let (checks, copies): (Vec<JobStatus>, Vec<JobStatus>) =
        ended.iter().cloned().partition(crate::model::is_check);
    match (&checks[..], &copies[..]) {
        ([], _) => {
            let (text, ok) = copies_text(&copies);
            ("Copies finished", text, ok)
        }
        (_, []) => {
            let (text, ok) = checks_text(&checks);
            let title = match checks.len() {
                1 => "Check finished",
                _ => "Checks finished",
            };
            (title, text, ok)
        }
        _ => {
            let (copied, copies_ok) = copies_text(&copies);
            let (checked, checks_ok) = checks_text(&checks);
            let text = format!("{copied} {checked}");
            ("Transfers finished", text, copies_ok && checks_ok)
        }
    }
}

/// What came out of the checks `ended`, and whether all were good.
fn checks_text(ended: &[JobStatus]) -> (String, bool) {
    if let [one] = ended {
        let row = JobRow::new(one, false);
        let text = format!("{}: {}.", crate::model::detail_title(one).0, row.progress);
        return (text, row.status == RowStatus::Done);
    }
    let count = |s: RowStatus| {
        (ended.iter())
            .filter(|j| RowStatus::of(j, false) == s)
            .count()
    };
    let good = count(RowStatus::Done);
    let bad = count(RowStatus::DoneWithErrors);
    let other = ended.len() - good - bad;
    let text = [
        (good, "with all files OK"),
        (bad, "with problems"),
        (other, "without a result"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, how)| format!("{n} check{} {how}", if n == 1 { "" } else { "s" }))
    .collect::<Vec<_>>()
    .join(", ");
    (format!("{text}."), good == ended.len())
}

/// `ended`, and the other targets of the same copies: one may have ended long
/// before the last, or before the window was there.
fn with_other_targets(mut ended: Vec<JobStatus>, snapshot: &Snapshot) -> Vec<JobStatus> {
    use crate::model::group_of;
    let more: Vec<JobStatus> = (snapshot.jobs.values())
        .filter(|j| {
            let same = |e: &JobStatus| group_of(e).is_some() && group_of(e) == group_of(j);
            ended.iter().any(same) && ended.iter().all(|e| e.id != j.id)
        })
        .cloned()
        .collect();
    ended.extend(more);
    ended
}

/// How a copy to all of `targets` ended.
fn status_of_copy(targets: &[&JobStatus]) -> RowStatus {
    let statuses: Vec<RowStatus> = (targets.iter())
        .filter(|j| !crate::model::is_left_out(j))
        .map(|j| RowStatus::of(j, false))
        .collect();
    // One that failed is what counts, also while another one is paused.
    let failed = statuses.contains(&RowStatus::Failed);
    if failed && targets.len() > 1 && statuses.iter().any(|s| *s != RowStatus::Failed) {
        return RowStatus::DoneWithErrors;
    }
    crate::model::status_of_all(&statuses)
}

/// The same for copies. One to several targets is one copy.
fn copies_text(ended: &[JobStatus]) -> (String, bool) {
    let copies = crate::model::by_copy(ended);
    let rows: Vec<RowStatus> = copies.iter().map(|c| status_of_copy(c)).collect();
    let count = |s: RowStatus| rows.iter().filter(|&&r| r == s).count();
    let done = count(RowStatus::Done);
    let of_done = |amount: fn(&JobStatus) -> u64| -> u64 {
        copies
            .iter()
            .filter(|c| status_of_copy(c) == RowStatus::Done)
            .filter_map(|c| c.iter().map(|j| amount(j)).max())
            .sum()
    };
    let files = of_done(|j| j.files_total);
    let bytes = of_done(|j| j.bytes_total);
    // Said of a single one.
    let (mut to, mut at_each, mut reached) = (String::new(), "", String::new());
    if let [targets] = &copies[..]
        && targets.len() > 1
    {
        let good = targets
            .iter()
            .filter(|j| RowStatus::of(j, false) == RowStatus::Done)
            .count();
        to = format!(" to {} targets", targets.len());
        at_each = " at each";
        reached = format!(" ({good} of {} targets verified)", targets.len());
    }
    let plural = |n: usize, one: &str, many: &str| {
        if n == 1 {
            format!("1 {one}")
        } else {
            format!("{n} {many}")
        }
    };
    let mut parts = Vec::new();
    if done > 0 {
        let took = match &copies[..] {
            [targets] => (targets.iter().max_by_key(|j| j.elapsed_ms))
                .and_then(|j| crate::model::took(j))
                .map(|t| format!(" in {t}")),
            _ => None,
        };
        parts.push(format!(
            "{}{to} done{} ({}, {} verified{at_each})",
            plural(done, "copy", "copies"),
            took.unwrap_or_default(),
            plural(
                usize::try_from(files).unwrap_or(usize::MAX),
                "file",
                "files"
            ),
            crate::model::human_bytes(bytes)
        ));
    }
    let problems = count(RowStatus::DoneWithErrors) + count(RowStatus::Failed);
    if problems > 0 {
        parts.push(format!(
            "{} with problems{reached}",
            plural(problems, "copy", "copies")
        ));
    }
    let decide = count(RowStatus::NeedsDecision);
    if decide > 0 {
        parts.push(format!(
            "{} waiting for a decision",
            plural(decide, "copy", "copies")
        ));
    }
    let stopped = count(RowStatus::Paused) + count(RowStatus::Cancelled);
    if stopped > 0 {
        parts.push(format!(
            "{} stopped{reached}",
            plural(stopped, "copy", "copies")
        ));
    }
    let ok = problems == 0 && decide == 0;
    (format!("{}.", parts.join(", ")), ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gannet_api::v1::{DropList, FailedFile, JobState, SubmitJobRequest};

    fn job(id: u64, state: JobState) -> JobStatus {
        JobStatus {
            id,
            state: state as i32,
            from: "10.0.0.5:7700".into(),
            source: "drop/x".into(),
            dest: format!("/in/reel{id}"),
            files_total: 3,
            bytes_total: 3_000,
            request: Some(SubmitJobRequest {
                sent_item: format!("reel{id}"),
                sent_by: "Edit bay".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn here(id: u64, state: JobState) -> JobStatus {
        JobStatus {
            from: "local".into(),
            source: format!("/s/reel{id}"),
            ..job(id, state)
        }
    }

    fn out(id: u64, ended: bool, end: CopyEnd) -> Outbound {
        Outbound {
            id,
            export: "scans".into(),
            path: format!("a/reel{id}"),
            device_name: "Scanner".into(),
            files_total: 4,
            bytes_total: 4_000,
            files_sent: 4,
            bytes_sent: 4_000,
            wanted_known: true,
            tells_end: true,
            ended,
            end: end as i32,
            ..Default::default()
        }
    }

    fn drop_in(state: DropState) -> SentDrop {
        SentDrop {
            token: "t".into(),
            item: "reel7".into(),
            files: 2,
            bytes: 2_000,
            device_name: "Scanner".into(),
            state: state as i32,
            ..Default::default()
        }
    }

    /// An agent just reached, with `jobs`.
    fn reached(jobs: Vec<JobStatus>) -> Snapshot {
        let mut s = Snapshot {
            connection: Connection::Connected,
            session: 1,
            ..Default::default()
        };
        s.apply_list(jobs);
        s.set_outbound(Vec::new());
        s.set_drops(DropList::default());
        s
    }

    fn look(f: &mut Finishes, s: &Snapshot) -> Option<(String, String, bool)> {
        f.look(s, &HashSet::new()).map(|n| (n.title, n.text, n.ok))
    }

    fn says(title: &str, text: &str, ok: bool) -> Option<(String, String, bool)> {
        Some((title.into(), text.into(), ok))
    }

    /// A copy to several targets is one copy, and is told once.
    #[test]
    fn a_copy_to_several_targets_is_told_once() {
        let target = |place: u32, state| {
            let mut job = here(u64::from(place) + 1, state);
            let r = job.request.as_mut().unwrap();
            (r.group, r.place) = ("g".into(), place);
            job.elapsed_ms = 2000;
            job
        };
        let mut f = Finishes::default();
        let mut s = reached(vec![
            target(0, JobState::Running),
            target(1, JobState::Running),
        ]);
        assert_eq!(look(&mut f, &s), None);
        s.apply_list(vec![
            target(0, JobState::Done),
            target(1, JobState::Running),
        ]);
        assert_eq!(look(&mut f, &s), None);
        // Tried again by itself: not over yet.
        let mut lost = target(1, JobState::Failed);
        lost.retry_in_ms = 5000;
        s.apply_list(vec![target(0, JobState::Done), lost]);
        assert_eq!(look(&mut f, &s), None);
        s.apply_list(vec![target(0, JobState::Done), target(1, JobState::Done)]);
        assert_eq!(
            look(&mut f, &s),
            says(
                "Copies finished",
                "1 copy to 2 targets done in 2.0 s (3 files, 3.0 KB verified at each).",
                true
            )
        );
        // One that failed before the window was there is part of it.
        let mut f = Finishes::default();
        let mut s = reached(vec![
            target(0, JobState::Running),
            target(1, JobState::Failed),
        ]);
        assert_eq!(look(&mut f, &s), None);
        s.apply_list(vec![target(0, JobState::Done), target(1, JobState::Failed)]);
        let text = "1 copy with problems (1 of 2 targets verified).";
        assert_eq!(look(&mut f, &s), says("Copies finished", text, false));
        let ended = [JobState::Done, JobState::Paused, JobState::Failed];
        let ended: Vec<JobStatus> = (0..).zip(ended).map(|(n, s)| target(n, s)).collect();
        let text = "1 copy with problems (1 of 3 targets verified).";
        assert_eq!(copies_text(&ended), (text.into(), false));
        let text = "1 copy stopped (1 of 2 targets verified).";
        assert_eq!(copies_text(&ended[..2]), (text.into(), true));
    }

    #[test]
    fn a_copy_from_another_pc_says_when_it_ends_and_how() {
        let mut f = Finishes::default();
        let mut s = reached(vec![job(1, JobState::Running)]);
        assert_eq!(look(&mut f, &s), None);
        s.apply_list(vec![job(1, JobState::Done)]);
        let n = f.look(&s, &HashSet::new()).unwrap();
        assert_eq!(n.title, "Copy from Edit bay finished");
        assert!(n.text.starts_with("reel1: 3 files"), "{}", n.text);
        assert_eq!((n.ok, n.dest.as_deref()), (true, Some("/in/reel1")));
        // Said once.
        assert_eq!(look(&mut f, &s), None);
        // So short that it was never seen running, and with a failure.
        let failed = JobStatus {
            error: "The disk is full.".into(),
            ..job(2, JobState::Failed)
        };
        s.apply_list(vec![job(1, JobState::Done), failed]);
        assert_eq!(
            look(&mut f, &s),
            says(
                "Copy from Edit bay failed",
                "reel2: The disk is full.",
                false
            )
        );
        let some_failed = JobStatus {
            failed: vec![FailedFile::default()],
            ..job(3, JobState::Done)
        };
        s.apply_list(vec![some_failed]);
        let (title, _, ok) = look(&mut f, &s).unwrap();
        assert_eq!(
            (title.as_str(), ok),
            ("Copy from Edit bay finished with problems", false)
        );
        let asks = JobStatus {
            conflicts: vec!["a.dpx".into()],
            ..job(4, JobState::Done)
        };
        s.apply_list(vec![asks]);
        let (title, _, ok) = look(&mut f, &s).unwrap();
        assert_eq!(
            (title.as_str(), ok),
            ("Copy from Edit bay waiting for a decision", false)
        );
    }

    #[test]
    fn what_was_over_before_or_was_stopped_is_no_news() {
        let mut f = Finishes::default();
        let mut s = reached(vec![job(1, JobState::Done), job(2, JobState::Running)]);
        s.set_outbound(vec![out(1, true, CopyEnd::CopyDone)]);
        s.set_drops(DropList {
            sent: vec![drop_in(DropState::DropDone)],
            ..Default::default()
        });
        assert_eq!(look(&mut f, &s), None);
        // Paused, cancelled, cut off, deleted.
        for (id, state) in [
            (2, JobState::Paused),
            (3, JobState::Cancelled),
            (4, JobState::Interrupted),
        ] {
            s.apply_list(vec![job(id, state)]);
            assert_eq!(look(&mut f, &s), None, "{state:?}");
        }
        let gone = job(5, JobState::Failed);
        let removed = HashSet::from([selection::job_key(&gone)]);
        s.apply_list(vec![gone]);
        assert_eq!(f.look(&s, &removed), None);
        // The agent was away: its list is old news, whatever it numbers so.
        s.apply_list(vec![job(6, JobState::Running)]);
        assert_eq!(look(&mut f, &s), None);
        s.connection = Connection::AgentNotRunning;
        assert_eq!(look(&mut f, &s), None);
        let mut s = reached(vec![job(6, JobState::Done)]);
        s.session = 2;
        assert_eq!(look(&mut f, &s), None);
    }

    #[test]
    fn a_lost_connection_is_no_end_while_it_is_tried_again() {
        let mut f = Finishes::default();
        let mut s = reached(vec![job(1, JobState::Running)]);
        look(&mut f, &s);
        let waits = |id| JobStatus {
            retry_in_ms: 5_000,
            ..job(id, JobState::Failed)
        };
        s.apply_list(vec![waits(1)]);
        assert_eq!(look(&mut f, &s), None);
        // Each try is a new job.
        s.apply_list(vec![job(2, JobState::Running)]);
        assert_eq!(look(&mut f, &s), None);
        s.apply_list(vec![waits(2)]);
        assert_eq!(look(&mut f, &s), None);
        // One that waits doesn't hold up what others have to say.
        s.apply_list(vec![waits(2), job(3, JobState::Done)]);
        assert!(look(&mut f, &s).is_some());
        // Given up after many tries; the other was told to stop trying.
        let given_up = JobStatus {
            retries: 64,
            ..job(2, JobState::Failed)
        };
        s.apply_list(vec![given_up, waits(4)]);
        let (title, ..) = look(&mut f, &s).unwrap();
        assert_eq!(title, "Copy from Edit bay failed");
        s.apply_list(vec![job(4, JobState::Failed)]);
        assert_eq!(look(&mut f, &s), None);
    }

    #[test]
    fn copies_that_end_together_give_one_notice() {
        let mut f = Finishes::default();
        let mut s = reached(vec![job(1, JobState::Running), job(2, JobState::Running)]);
        look(&mut f, &s);
        s.apply_list(vec![job(1, JobState::Done), job(2, JobState::Running)]);
        assert_eq!(look(&mut f, &s), None);
        // Another PC's copy doesn't wait for them, and neither do they.
        s.set_outbound(vec![out(1, true, CopyEnd::CopyDone)]);
        assert_eq!(
            look(&mut f, &s),
            says("Copy to Scanner finished", "reel1: 4 files, 4.0 KB.", true)
        );
        s.apply_list(vec![
            job(1, JobState::Done),
            job(2, JobState::Done),
            here(3, JobState::Running),
        ]);
        let (title, text, ok) = look(&mut f, &s).unwrap();
        assert_eq!(
            (title.as_str(), ok),
            ("Copies from Edit bay finished", true)
        );
        assert!(text.starts_with("2 copies done (6 files"), "{text}");
        // Here and there at the same moment.
        s.apply_list(vec![here(3, JobState::Done), job(4, JobState::Done)]);
        let (title, text, ok) = look(&mut f, &s).unwrap();
        assert_eq!((title.as_str(), ok), ("Transfers finished", true));
        assert!(text.starts_with("Copies finished: 1 copy done"), "{text}");
        assert!(
            text.contains(" Copy from Edit bay finished: reel4: "),
            "{text}"
        );
    }

    #[test]
    fn what_this_pc_sent_ends_as_the_other_one_says() {
        let mut f = Finishes::default();
        let mut s = reached(Vec::new());
        look(&mut f, &s);
        // All is sent, but it is still being checked there.
        s.set_outbound(vec![out(1, true, CopyEnd::Unspecified)]);
        assert_eq!(look(&mut f, &s), None);
        let bad = Outbound {
            files_bad: 2,
            ..out(1, true, CopyEnd::CopyProblems)
        };
        s.set_outbound(vec![bad]);
        assert_eq!(
            look(&mut f, &s),
            says(
                "Copy to Scanner finished with problems",
                "reel1: 2 files failed there.",
                false
            )
        );
        assert_eq!(look(&mut f, &s), None);
        s.set_outbound(vec![out(2, true, CopyEnd::CopyFailed)]);
        let (title, _, ok) = look(&mut f, &s).unwrap();
        assert_eq!((title.as_str(), ok), ("Copy to Scanner failed", false));
        // Stopped here or there.
        let stopped = Outbound {
            stopped: true,
            ..out(3, true, CopyEnd::CopyFailed)
        };
        s.set_outbound(vec![stopped, out(4, true, CopyEnd::CopyUnfinished)]);
        assert_eq!(look(&mut f, &s), None);
        // An older gannet there says nothing: what was sent tells, and one
        // that broke off may be tried again.
        let old = |id, files_sent| Outbound {
            tells_end: false,
            files_sent,
            ..out(id, true, CopyEnd::Unspecified)
        };
        s.set_outbound(vec![old(5, 3)]);
        assert_eq!(look(&mut f, &s), None);
        s.set_outbound(vec![old(6, 4)]);
        assert!(look(&mut f, &s).unwrap().2);
    }

    #[test]
    fn a_sent_item_is_told_once_by_its_copy_or_by_its_state() {
        let mut f = Finishes::default();
        let mut s = reached(Vec::new());
        let set = |s: &mut Snapshot, state| {
            s.set_drops(DropList {
                sent: vec![drop_in(state)],
                ..Default::default()
            });
        };
        set(&mut s, DropState::DropOffered);
        look(&mut f, &s);
        let copy = |end| Outbound {
            export: String::new(),
            path: String::new(),
            drop_token: "t".into(),
            ..out(1, true, end)
        };
        s.set_outbound(vec![copy(CopyEnd::CopyDone)]);
        assert_eq!(
            look(&mut f, &s),
            says("Copy to Scanner finished", "reel7: 4 files, 4.0 KB.", true)
        );
        set(&mut s, DropState::DropDone);
        assert_eq!(look(&mut f, &s), None);
        // An older gannet there only says that the item was copied.
        for (state, title, text) in [
            (
                DropState::DropDone,
                "Copy to Scanner finished",
                "reel7: 2 files, 2.0 KB.",
            ),
            (
                DropState::DropDeclined,
                "Copy to Scanner failed",
                "reel7: declined.",
            ),
        ] {
            let mut f = Finishes::default();
            let mut s = reached(Vec::new());
            set(&mut s, DropState::DropCopying);
            look(&mut f, &s);
            let quiet = Outbound {
                tells_end: false,
                ..copy(CopyEnd::Unspecified)
            };
            s.set_outbound(vec![quiet]);
            assert_eq!(look(&mut f, &s), None);
            set(&mut s, state);
            assert_eq!(
                look(&mut f, &s),
                says(title, text, state == DropState::DropDone)
            );
        }
        // Taken back here.
        let mut f = Finishes::default();
        let mut s = reached(Vec::new());
        set(&mut s, DropState::DropOffered);
        look(&mut f, &s);
        set(&mut s, DropState::DropCancelled);
        assert_eq!(look(&mut f, &s), None);
    }
}
