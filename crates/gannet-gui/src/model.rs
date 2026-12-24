//! The window's view model: what the agent reported, turned into rows and
//! labels. Pure data and formatting, no GPUI, so it is unit-tested directly.

use std::collections::{BTreeMap, BTreeSet};

pub use gannet_api::text::{duration, human_bytes, thousands};
use gannet_api::v1::{
    AgentInfo, CheckResult, DeviceList, DropList, FailedFile, JobState, JobStatus, PairingList,
    PreviewPage, TrustedList,
};

use crate::speed_graph::SpeedGraph;

/// How the GUI is connected to the local agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    /// Trying to reach the agent (first attempt, or after it went away).
    Connecting,
    /// The agent answers.
    Connected,
    /// Nothing answers on the endpoint; the GUI keeps retrying.
    AgentNotRunning,
    /// The agent runs but refuses this account.
    AccessDenied,
}

impl Connection {
    /// Short state for the header.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Connecting => "Connecting",
            Self::Connected => "Connected",
            Self::AgentNotRunning => "Agent not running",
            Self::AccessDenied => "Access denied",
        }
    }
}

/// Everything the agent link has learned, shared with the window.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// Connection state.
    pub connection: Connection,
    /// Latest status per job ID.
    pub jobs: BTreeMap<u64, JobStatus>,
    /// Jobs whose cancellation was requested and that still run.
    pub cancelling: BTreeSet<u64>,
    /// Recent speed of each running job, from its statuses.
    pub pace: BTreeMap<u64, Pace>,
    /// Speed over the whole of each job followed since it ran, kept once it
    /// has ended.
    pub graphs: BTreeMap<u64, SpeedGraph>,
    /// Last error from a command (such as Cancel), for the header.
    pub error: Option<String>,
    /// What the agent says about itself, once known.
    pub info: Option<AgentInfo>,
    /// The devices the agent knows; `None` from an agent before discovery.
    pub devices: Option<DeviceList>,
    /// Drops sent and offers got; `None` from an agent before drops.
    pub drops: Option<DropList>,
    /// What other PCs copy from this one now.
    pub outbound: Vec<gannet_api::v1::Outbound>,
    /// Pairings in progress; `None` from an agent before pairing.
    pub pairings: Option<PairingList>,
    /// The PCs this one trusts; `None` from an agent before pairing.
    pub trusted: Option<TrustedList>,
    /// Counts the times an agent was reached: after each, its jobs may be
    /// numbered anew.
    pub session: u64,
    /// `outbound` and `drops` are from this session.
    pub outbound_heard: bool,
    pub drops_heard: bool,
    /// Bumped on every change, so the window redraws only when needed.
    pub revision: u64,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            connection: Connection::Connecting,
            jobs: BTreeMap::new(),
            cancelling: BTreeSet::new(),
            pace: BTreeMap::new(),
            graphs: BTreeMap::new(),
            error: None,
            info: None,
            devices: None,
            drops: None,
            outbound: Vec::new(),
            pairings: None,
            trusted: None,
            session: 0,
            outbound_heard: false,
            drops_heard: false,
            revision: 0,
        }
    }
}

impl Snapshot {
    /// Record a new connection state.
    pub fn set_connection(&mut self, connection: Connection) {
        if self.connection != connection {
            self.connection = connection;
            self.revision += 1;
        }
    }

    /// Record the agent's info.
    pub fn set_info(&mut self, info: AgentInfo) {
        if self.info.as_ref() != Some(&info) {
            self.info = Some(info);
            self.revision += 1;
        }
    }

    /// Record the agent's device list.
    pub fn set_devices(&mut self, devices: DeviceList) {
        if self.devices.as_ref() != Some(&devices) {
            self.devices = Some(devices);
            self.revision += 1;
        }
    }

    /// Record the agent's pairings and trusted PCs.
    pub fn set_trust(&mut self, pairings: PairingList, trusted: TrustedList) {
        if self.pairings.as_ref() != Some(&pairings) || self.trusted.as_ref() != Some(&trusted) {
            self.pairings = Some(pairings);
            self.trusted = Some(trusted);
            self.revision += 1;
        }
    }

    /// Record what other PCs copy from this one.
    pub fn set_outbound(&mut self, outbound: Vec<gannet_api::v1::Outbound>) {
        if self.outbound != outbound || !self.outbound_heard {
            self.outbound = outbound;
            self.outbound_heard = true;
            self.revision += 1;
        }
    }

    /// Record the agent's drops and offers.
    pub fn set_drops(&mut self, drops: DropList) {
        if self.drops.as_ref() != Some(&drops) || !self.drops_heard {
            self.drops = Some(drops);
            self.drops_heard = true;
            self.revision += 1;
        }
    }

    /// Replace the job list with the agent's (a ListJobs answer).
    ///
    /// A watched job may already hold a newer status than the list (watch
    /// snapshots arrive more often); [`Snapshot::merge`] keeps the newer one.
    pub fn apply_list(&mut self, jobs: Vec<JobStatus>) {
        let ids: BTreeSet<u64> = jobs.iter().map(|j| j.id).collect();
        let before = self.jobs.len();
        self.jobs.retain(|id, _| ids.contains(id));
        self.pace.retain(|id, _| ids.contains(id));
        self.graphs.retain(|id, _| ids.contains(id));
        let mut changed = self.jobs.len() != before;
        for job in jobs {
            changed |= self.merge(job);
        }
        if changed {
            self.revision += 1;
        }
    }

    /// Take one job status (from ListJobs or WatchJob). Returns whether it
    /// changed anything. Does not bump the revision; callers do.
    pub fn merge(&mut self, job: JobStatus) -> bool {
        let id = job.id;
        if is_running(&job) {
            self.pace
                .entry(id)
                .or_default()
                .sample(job.elapsed_ms, bytes_moved(&job));
            // The graph is of the copy, not of the read back after it.
            if list_share(&job).or(read_back_share(&job)).is_none() {
                self.graphs.entry(id).or_default().sample(&job);
            }
        } else {
            if let Some(graph) = self.graphs.get_mut(&id) {
                graph.finish(&job);
            }
            self.cancelling.remove(&id);
            self.pace.remove(&id);
        }
        match self.jobs.get(&id) {
            Some(old) if old == &job => false,
            // An older snapshot of a job that is still running: keep ours.
            Some(old) if is_running(&job) && job.elapsed_ms < old.elapsed_ms => false,
            // A job that has ended does not start running again.
            Some(old) if !is_running(old) && is_running(&job) => false,
            _ => {
                self.jobs.insert(id, job);
                true
            }
        }
    }

    /// Rows for the table, newest job first.
    pub fn rows(&self) -> Vec<JobRow> {
        self.jobs
            .values()
            .rev()
            .map(|j| {
                let mut row =
                    JobRow::with_pace(j, self.cancelling.contains(&j.id), self.pace.get(&j.id));
                self.name_drop(&mut row);
                row
            })
            .collect()
    }

    /// The name of the PC at `address`, if this one knows it.
    pub fn name_at(&self, address: &str) -> Option<String> {
        let known = self.devices.as_ref().and_then(|d| {
            (d.devices.iter()).find(|dev| dev.addresses.iter().any(|a| a == address))
        });
        if let Some(dev) = known.filter(|d| !d.name.is_empty()) {
            return Some(dev.name.clone());
        }
        (self.info.as_ref())
            .is_some_and(|i| !i.listen.is_empty() && i.listen == address)
            .then(|| "This PC".to_owned())
    }

    /// A job that copies something another PC sent is named by what it is
    /// and who sent it, not by the drop's token.
    pub fn name_drop(&self, row: &mut JobRow) {
        if row.from == "local" {
            // A copy on this PC: the item's name, the full path in the detail.
            row.from = "This PC".to_owned();
            if let Some(name) = std::path::Path::new(&row.source).file_name() {
                row.source = name.to_string_lossy().into_owned();
            }
            return;
        }
        if !row.source.starts_with("drop/") {
            // The detail keeps the address.
            if let Some(name) = self.name_at(&row.from) {
                row.from = name;
            }
            return;
        }
        // The agent keeps both names with the job; an older one only while
        // it lists the offer.
        if let Some(r) = self
            .jobs
            .get(&row.id)
            .and_then(|j| j.request.as_ref())
            .filter(|r| !r.sent_item.is_empty())
        {
            row.source = r.sent_item.clone();
            if !r.sent_by.is_empty() {
                row.from = r.sent_by.clone();
            }
            return;
        }
        let offer = self
            .drops
            .as_ref()
            .and_then(|d| d.offers.iter().find(|o| o.job == row.id));
        match offer {
            Some(o) => {
                row.from = o.name.clone();
                row.source = o.item.clone();
            }
            // Where it went says most: a folder goes into one of its own
            // name.
            None => row.source = last_part(&row.dest),
        }
    }
}

/// Whether the agent reports the job as running.
pub fn is_running(job: &JobStatus) -> bool {
    job.state == JobState::Running as i32 || job.state == JobState::Queued as i32
}

/// Whether the job moves its files (deletes the originals once copied).
pub fn is_move(job: &JobStatus) -> bool {
    job.request.as_ref().is_some_and(|r| r.r#move)
}

/// Whether the job checks files against a checksum list, and copies none.
pub fn is_check(job: &JobStatus) -> bool {
    job.check.is_some()
}

/// What a check found wrong: "2 changed, 1 missing"; empty if nothing.
pub fn check_problems(c: &CheckResult) -> String {
    [
        (c.changed, "changed"),
        (c.missing, "missing"),
        (c.unreadable, "unreadable"),
        (c.not_checked, "not checked"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{} {what}", thousands(n)))
    .collect::<Vec<_>>()
    .join(", ")
}

/// Whether Resume applies: the job stopped before every file was copied. A
/// check has nothing to go on from; it is done anew with Check again.
pub fn is_resumable(job: &JobStatus) -> bool {
    if is_check(job) {
        return false;
    }
    match JobState::try_from(job.state).unwrap_or(JobState::Unspecified) {
        JobState::Paused | JobState::Cancelled | JobState::Failed | JobState::Interrupted => true,
        JobState::Done => !job.failed.is_empty() || !job.flagged.is_empty(),
        _ => false,
    }
}

/// What a job's row says about it: its state, as people act on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowStatus {
    /// Copying.
    Running,
    /// Cancel was asked for; still running.
    Cancelling,
    /// Ended with every file accounted for.
    Done,
    /// Ended with conflicts that wait for a decision.
    NeedsDecision,
    /// Ended, but some files failed or changed during the copy.
    DoneWithErrors,
    /// Did not run to the end.
    Failed,
    /// Stopped on request.
    Cancelled,
    /// Cut off by an agent stop; running the copy again resumes it.
    Interrupted,
    /// Waiting for another copy to the same disk.
    Queued,
    /// Stopped by Pause; Resume goes on.
    Paused,
    /// Not started: files picked or dropped, waiting for a destination or
    /// for Start copy (it lives in the window, not the agent).
    Draft,
    /// The other PC went away; the agent tries again by itself.
    Waiting,
}

impl RowStatus {
    /// The status of `job`.
    pub fn of(job: &JobStatus, cancelling: bool) -> Self {
        match JobState::try_from(job.state).unwrap_or(JobState::Unspecified) {
            JobState::Running if cancelling => Self::Cancelling,
            JobState::Running => Self::Running,
            JobState::Queued if cancelling => Self::Cancelling,
            JobState::Queued => Self::Queued,
            JobState::Paused => Self::Paused,
            JobState::Done if !job.conflicts.is_empty() => Self::NeedsDecision,
            JobState::Done if !job.failed.is_empty() || !job.flagged.is_empty() => {
                Self::DoneWithErrors
            }
            JobState::Done => Self::Done,
            JobState::Failed if job.retry_in_ms > 0 => Self::Waiting,
            JobState::Failed | JobState::Unspecified => Self::Failed,
            JobState::Cancelled => Self::Cancelled,
            JobState::Interrupted => Self::Interrupted,
        }
    }

    /// Its place in the list: decisions (0), copies not finished (1), what
    /// is being set up (2), then what has ended (3).
    pub fn rank(self) -> u8 {
        match self {
            Self::NeedsDecision => 0,
            Self::Running
            | Self::Cancelling
            | Self::Queued
            | Self::Waiting
            | Self::Paused
            | Self::Interrupted => 1,
            Self::Draft => 2,
            Self::Done | Self::DoneWithErrors | Self::Failed | Self::Cancelled => 3,
        }
    }

    /// The word shown with the state's icon.
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Cancelling => "Cancelling",
            Self::Done => "Done",
            Self::NeedsDecision => "Needs decision",
            Self::DoneWithErrors => "Done, with errors",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
            Self::Interrupted => "Interrupted",
            Self::Queued => "Queued",
            Self::Paused => "Paused",
            Self::Draft => "Draft",
            Self::Waiting => "Waiting",
        }
    }
}

/// The status of a transfer to several targets, of those of its targets.
/// What still goes on comes first, then what needs the user.
pub fn status_of_all(targets: &[RowStatus]) -> RowStatus {
    use RowStatus::*;
    let has = |s: RowStatus| targets.contains(&s);
    let going = [
        Running,
        Cancelling,
        Queued,
        Waiting,
        NeedsDecision,
        Paused,
        Interrupted,
    ];
    if let Some(s) = going.into_iter().find(|s| has(*s)) {
        s
    } else if targets.iter().all(|s| *s == Failed) {
        Failed
    } else if has(Failed) || has(DoneWithErrors) {
        DoneWithErrors
    } else if has(Cancelled) {
        Cancelled
    } else {
        Done
    }
}

/// Whether the user said not to wait for this target of a move.
pub fn is_left_out(job: &JobStatus) -> bool {
    job.move_state.as_ref().is_some_and(|m| m.left_out)
}

/// The copy that `job` is one target of; `None` for a copy to one target.
pub fn group_of(job: &JobStatus) -> Option<&str> {
    let group = job.request.as_ref()?.group.as_str();
    (!group.is_empty()).then_some(group)
}

/// The jobs of each copy together, in the order they come.
pub fn by_copy<'a>(jobs: impl IntoIterator<Item = &'a JobStatus>) -> Vec<Vec<&'a JobStatus>> {
    let mut copies: Vec<Vec<&JobStatus>> = Vec::new();
    for job in jobs {
        let of_copy =
            |c: &&mut Vec<&JobStatus>| group_of(job).is_some() && group_of(c[0]) == group_of(job);
        match copies.iter_mut().find(of_copy) {
            Some(copy) => copy.push(job),
            None => copies.push(vec![job]),
        }
    }
    copies
}

/// One table row, already formatted.
#[derive(Debug, Clone, PartialEq)]
pub struct JobRow {
    /// Job ID (stable identity of the row).
    pub id: u64,
    /// What the row says about the job.
    pub status: RowStatus,
    /// State label.
    pub state: &'static str,
    /// Whether Cancel and Pause apply (running or queued).
    pub running: bool,
    /// Whether Resume applies.
    pub resumable: bool,
    /// Whether Copy again applies: not to what another PC sent, which
    /// only that PC can offer again.
    pub can_copy_again: bool,
    /// Cancellation requested, job still running.
    pub cancelling: bool,
    /// Sender, `host:port`.
    pub from: String,
    /// Export (and path inside it) on the sender.
    pub source: String,
    /// Destination folder here.
    pub dest: String,
    /// Its last folders, for a narrow column (the full path is in `dest`).
    pub dest_short: String,
    /// `done/total files`.
    pub files: String,
    /// `done / total` bytes.
    pub bytes: String,
    /// Completed share, 0–100.
    pub percent: f32,
    /// All of it arrived, and the files are read back: `percent` is of that.
    pub reading_back: bool,
    /// All files are in place, and their checksum list is made: `percent` is
    /// of that.
    pub saving_list: bool,
    /// Whether a bar tells anything: not for a job that ended before it
    /// knew what to copy.
    pub show_bar: bool,
    /// Short progress for the list: share and time left while running,
    /// what was copied once ended, why it failed.
    pub progress: String,
    /// The full counts, for a tooltip.
    pub progress_detail: String,
    /// Transfer rate, empty once the job has ended without data.
    pub speed: String,
    /// Streams fetching now, empty when none.
    pub streams: String,
    /// Why the job failed, or empty.
    pub error: String,
}

impl JobRow {
    /// Format one job, with no recent pace to go by (time left from the
    /// whole run's average).
    pub fn new(job: &JobStatus, cancelling: bool) -> Self {
        Self::with_pace(job, cancelling, None)
    }

    /// Format one job; `pace` is its recent speed, when followed.
    pub fn with_pace(job: &JobStatus, cancelling: bool, pace: Option<&Pace>) -> Self {
        let running = is_running(job);
        let read_back = read_back_share(job);
        let list = list_share(job);
        let percent = if let Some(share) = list.or(read_back) {
            share * 100.0
        } else if job.bytes_total > 0 {
            (job.bytes_done as f64 / job.bytes_total as f64 * 100.0) as f32
        } else if job.files_total > 0 {
            (job.files_done as f64 / job.files_total as f64 * 100.0) as f32
        } else if running || job.state == JobState::Interrupted as i32 {
            0.0
        } else {
            100.0
        };
        let status = RowStatus::of(job, cancelling);
        // A bar only where the share tells something: a copy that moves, or
        // one that stopped part way. A finished copy is a receipt.
        let known = job.files_total > 0 || job.bytes_total > 0;
        let show_bar = match status {
            RowStatus::Running | RowStatus::Cancelling => true,
            RowStatus::Paused
            | RowStatus::Interrupted
            | RowStatus::Cancelled
            | RowStatus::Waiting => known && percent < 100.0,
            _ => false,
        };
        let files = format!(
            "{} of {} files",
            thousands(job.files_done),
            thousands(job.files_total)
        );
        let data = format!(
            "{} of {}",
            human_bytes(job.bytes_done),
            human_bytes(job.bytes_total)
        );
        let short_data = format!(
            "{} / {}",
            human_bytes(job.bytes_done),
            human_bytes(job.bytes_total)
        );
        let pct = format!("{:.0}%", percent.floor());
        let count = |n: u64, one: &str, many: &str| {
            format!("{} {}", thousands(n), if n == 1 { one } else { many })
        };
        let speed_now = pace.and_then(Pace::speed);
        let left = || match (pace, time_left_with(job, speed_now)) {
            (Some(p), _) if p.stalled() => "Stalled".to_owned(),
            (_, Some(secs)) => time_left_text(secs),
            _ => "Calculating time left…".to_owned(),
        };
        let checked = job.check.as_ref();
        let progress = match status {
            RowStatus::Draft => String::new(),
            RowStatus::Running if checked.is_some() && !known => "Reading the list…".to_owned(),
            RowStatus::Cancelled if checked.is_some() => "Cancelled, with no result".to_owned(),
            RowStatus::Interrupted if checked.is_some() => "Interrupted, with no result".to_owned(),
            RowStatus::Queued => match disk_of(&job.dest) {
                Some(disk) => format!("Waiting for {disk}"),
                None => "Waiting for the copy to the same disk".to_owned(),
            },
            RowStatus::Running | RowStatus::Cancelling if !known => "Listing files…".to_owned(),
            RowStatus::Waiting => {
                let mut text = format!(
                    "{} \u{b7} trying again in {}",
                    why_waiting(job),
                    time_left_text_short(job.retry_in_ms.div_ceil(1000))
                );
                if job.bytes_done > 0 && known {
                    text.push_str(&format!(" \u{b7} {pct} copied"));
                }
                text
            }
            RowStatus::Running if list.is_some() => match list_bytes(job) {
                Some((read, all)) => format!(
                    "Reading for the checksum list {pct} · {} / {} · {}",
                    human_bytes(read),
                    human_bytes(all),
                    left()
                ),
                None => format!("Saving the checksum list {pct}"),
            },
            RowStatus::Running if read_back.is_some() => format!(
                "Reading back {pct} · {} / {} · {}",
                human_bytes(job.bytes_read_back),
                human_bytes(job.bytes_to_read_back),
                left()
            ),
            RowStatus::Running | RowStatus::Cancelling => {
                format!("{pct} · {short_data} · {}", left())
            }
            _ if !job.error.is_empty() => job.error.clone(),
            RowStatus::Paused => format!("Paused at {pct} · {short_data}"),
            RowStatus::Interrupted => format!("Interrupted at {pct} · {short_data}"),
            RowStatus::Cancelled => format!(
                "Cancelled at {pct} · {} copied",
                human_bytes(job.bytes_done)
            ),
            RowStatus::Done | RowStatus::DoneWithErrors if let Some(c) = checked => {
                let mut text = match check_problems(c) {
                    none if none.is_empty() => match c.ok {
                        1 => "The file is OK".to_owned(),
                        n => format!("All {} files are OK", thousands(n)),
                    },
                    bad => format!("{bad}, {} OK", thousands(c.ok)),
                };
                if c.unlisted > 0 {
                    text += &format!(
                        " · {}{} not in the list",
                        if c.unlisted_more { "more than " } else { "" },
                        count(c.unlisted, "file is", "files are")
                    );
                }
                text
            }
            RowStatus::NeedsDecision => {
                let n = job.conflicts.len() as u64;
                format!(
                    "{} · {} of {} verified",
                    count(n, "conflict", "conflicts"),
                    thousands(job.files_total.saturating_sub(n)),
                    thousands(job.files_total)
                )
            }
            RowStatus::DoneWithErrors => {
                let bad = (job.failed.len() + job.flagged.len()) as u64;
                let why = job
                    .failed
                    .first()
                    .or(job.flagged.first())
                    .map(|f| format!(" · {}", one_line(&f.reason)))
                    .unwrap_or_default();
                format!(
                    "{} of {} failed{why}",
                    thousands(bad),
                    thousands(job.files_total)
                )
            }
            // One target of a move to several: the job that came last says
            // what was moved.
            RowStatus::Done
                if is_move(job)
                    && group_of(job).is_some()
                    && job.moved == 0
                    && job.not_moved.is_empty() =>
            {
                let waits = job.move_state.as_ref().is_some_and(|m| m.waits);
                format!(
                    "{} · {} · Verified{}",
                    count(job.files_total, "file", "files"),
                    human_bytes(job.bytes_total),
                    if waits {
                        " · the originals wait for the other targets"
                    } else {
                        ""
                    }
                )
            }
            RowStatus::Done if is_move(job) => {
                let kept = job.not_moved.len();
                let moved = format!(
                    "{} moved · {}",
                    count(job.moved, "file", "files"),
                    human_bytes(job.bytes_total)
                );
                if kept == 0 {
                    moved
                } else {
                    format!("{moved} · {kept} left in place")
                }
            }
            RowStatus::Done => format!(
                "{} · {} · Verified{}",
                count(job.files_total, "file", "files"),
                human_bytes(job.bytes_total),
                match list_error(job) {
                    Some(_) => " · no checksum list saved",
                    None => "",
                }
            ),
            RowStatus::Failed => "Failed".to_owned(),
        };
        let speed = match status {
            RowStatus::Running | RowStatus::Cancelling => {
                if list.is_some() && list_bytes(job).is_none() {
                    // It only looks the files up.
                    String::new()
                } else if pace.is_some_and(Pace::stalled) {
                    "0 B/s".to_owned()
                } else if list.or(read_back).is_some() {
                    // Not the average of the copy before it.
                    speed_now.map_or_else(String::new, |s| format!("{}/s", human_bytes(s)))
                } else {
                    format!("{}/s", human_bytes(speed_now.unwrap_or_else(|| rate(job))))
                }
            }
            RowStatus::Queued
            | RowStatus::Paused
            | RowStatus::Interrupted
            | RowStatus::Draft
            | RowStatus::Waiting => String::new(),
            // Ended: the run's average, when it moved data.
            _ if job.bytes_done > job.bytes_skipped => format!("{}/s", human_bytes(rate(job))),
            _ => String::new(),
        };
        Self {
            id: job.id,
            status,
            state: match status {
                RowStatus::Done if checked.is_some() => "All OK",
                RowStatus::DoneWithErrors if checked.is_some() => "Problems found",
                _ => status.label(),
            },
            running,
            resumable: is_resumable(job),
            can_copy_again: !job.source.starts_with("drop/") && !is_check(job),
            cancelling: cancelling && running,
            from: job.from.clone(),
            source: job.source.clone(),
            dest: job.dest.clone(),
            dest_short: short_path(&job.dest),
            show_bar,
            progress,
            progress_detail: format!("{files} · {data}"),
            files: format!("{}/{}", job.files_done, job.files_total),
            bytes: short_data,
            percent: percent.clamp(0.0, 100.0),
            reading_back: read_back.is_some(),
            saving_list: list.is_some(),
            speed,
            streams: if running {
                job.streams.to_string()
            } else {
                String::new()
            },
            error: job.error.clone(),
        }
    }
}

/// "20 s", "2 min": a short wait.
pub fn time_left_text_short(secs: u64) -> String {
    if secs < 60 {
        format!("{} s", secs.max(1))
    } else {
        format!("{} min", secs.div_ceil(60))
    }
}

/// What `job`, which is tried again by itself, waits for.
fn why_waiting(job: &JobStatus) -> &'static str {
    let e = job.error.to_ascii_lowercase();
    if FULL.iter().any(|w| e.contains(w)) {
        "The target disk is full"
    } else if job.from == "local" || e.starts_with("destination ") {
        "The target can't be reached"
    } else {
        "The other PC can't be reached"
    }
}

/// What the system says when a disk is full.
const FULL: &[&str] = &[
    "no space",
    "disk full",
    "not enough space",
    "os error 112)",
    "os error 28)",
];

/// Why a copy failed, for people: the cause and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureHelp {
    /// One or two sentences.
    pub text: String,
    /// Another target would help.
    pub change_target: bool,
}

/// What `error`, which ended a copy into `dest`, means and what to do. An
/// error gannet does not know is told as it is, without its technical ends.
pub fn failure_help(error: &str, dest: &str) -> FailureHelp {
    let e = error.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| e.contains(w));
    let dest = dest.trim_end_matches(['/', '\\']).to_ascii_lowercase();
    // "cannot create Q:\Archive\Documents: …" and the like: about the target
    // when it names it, and more than a drive.
    let on_target = e.starts_with("destination ") || (dest.len() > 2 && e.contains(&dest));
    let help = |text: &str, change_target| FailureHelp {
        text: text.to_owned(),
        change_target,
    };
    if has(FULL) {
        help(
            "The target disk is full. Free some space and retry, or change the target.",
            true,
        )
    } else if has(&[
        "access is denied",
        "permission denied",
        "os error 5)",
        "os error 13)",
    ]) {
        if on_target {
            help(
                "No permission to write to the target. Change the target, or check the rights \
                 of its folder.",
                true,
            )
        } else {
            help(
                "Access was denied. Check the rights of the source and the target.",
                true,
            )
        }
    } else if has(&["stopped by the sending pc"]) {
        help("The other PC stopped sending it.", false)
    } else if has(&["not exported", "no such root"]) {
        help("The other PC no longer shares that folder.", false)
    } else if has(&[
        "connection refused",
        "actively refused",
        "timed out",
        "unreachable",
        "forcibly closed",
        "connection reset",
        "os error 10060)",
        "os error 10061)",
        "os error 10054)",
    ]) {
        help(
            "The other PC could not be reached. Check that it is on and visible, then retry.",
            false,
        )
    } else if has(&["fingerprint", "key does not match", "not the device"]) {
        help("A different PC answered at that address.", false)
    } else if has(&[
        "cannot find the",
        "no such file or directory",
        "device is not ready",
        "network path was not found",
        "network name cannot be found",
    ]) {
        if on_target {
            help(
                "The target can't be reached. Connect its drive and retry, or change the \
                 target.",
                true,
            )
        } else {
            help(
                "A file or folder it needs isn't there. Check that the source and the target \
                 are still in place, then retry.",
                true,
            )
        }
    } else {
        help(&plain_error(error), on_target)
    }
}

/// `error` as a sentence: without the part of gannet it came from and
/// without the system's error number.
pub fn plain_error(error: &str) -> String {
    let mut e = error.trim();
    for prefix in ["transfer error: ", "destination I/O error: ", "io: "] {
        e = e.strip_prefix(prefix).unwrap_or(e);
    }
    if let Some((before, number)) = e.rsplit_once(" (os error ")
        && number.trim_end_matches(')').parse::<i64>().is_ok()
    {
        e = before;
    }
    let mut chars = e.chars();
    match chars.next() {
        // A path keeps its case.
        Some(c) if !e.contains(['/', '\\']) => c.to_uppercase().chain(chars).collect(),
        _ => e.to_owned(),
    }
}

/// Which jobs the list shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum JobFilter {
    /// Every job.
    #[default]
    All,
    /// Running, queued, paused or interrupted: copies not finished.
    Active,
    /// Conflicts to decide, or files that failed.
    NeedsYou,
    /// Done (with or without errors), failed or cancelled.
    Finished,
}

impl JobFilter {
    /// Every filter, in the strip's order.
    pub const ALL: [Self; 4] = [Self::All, Self::Active, Self::NeedsYou, Self::Finished];

    /// Its label in the strip.
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Active => "Active",
            Self::NeedsYou => "Needs you",
            Self::Finished => "Finished",
        }
    }

    /// Whether a row with `status` is shown.
    pub fn keeps(self, status: RowStatus) -> bool {
        use RowStatus::*;
        match self {
            Self::All => true,
            Self::Active => matches!(
                status,
                Running | Cancelling | Queued | Paused | Interrupted | Draft | Waiting
            ),
            Self::NeedsYou => matches!(status, NeedsDecision | DoneWithErrors | Failed),
            Self::Finished => matches!(status, Done | DoneWithErrors | Failed | Cancelled),
        }
    }
}

/// When a job ended, in Unix seconds (its start plus its time); `None`
/// while it runs.
pub fn ended_unix(job: &JobStatus) -> Option<u64> {
    (!is_running(job)).then(|| job.started_unix + job.elapsed_ms / 1000)
}

/// Whether Clear finished takes this row away: a quiet ending (done or
/// cancelled), not one that still needs you.
pub fn clears(status: RowStatus) -> bool {
    matches!(status, RowStatus::Done | RowStatus::Cancelled)
}

/// The line on the right of the filter strip while copies run: total speed,
/// how many run, and the longest time left. `None` when none runs.
pub fn live_summary(snapshot: &Snapshot) -> Option<String> {
    let running: Vec<&JobStatus> = snapshot
        .jobs
        .values()
        .filter(|j| j.state == JobState::Running as i32)
        .collect();
    if running.is_empty() {
        return None;
    }
    let pace = |j: &JobStatus| snapshot.pace.get(&j.id);
    // What goes to several targets is read once.
    let copies = by_copy(running.iter().copied());
    // A read back has no speed until it is measured: the average is of the
    // copy before it.
    let speed = |j: &JobStatus| {
        let average = || read_back_share(j).is_none().then(|| rate(j));
        pace(j).and_then(Pace::speed).or_else(average)
    };
    let speeds: Vec<u64> = copies
        .iter()
        .filter_map(|targets| targets.iter().filter_map(|j| speed(j)).max())
        .collect();
    let left = running
        .iter()
        .map(|j| time_left_with(j, pace(j).and_then(Pace::speed)))
        .collect::<Option<Vec<u64>>>()
        .and_then(|v| v.into_iter().max());
    let n = copies.len();
    let mut line = format!("{n} running");
    if !speeds.is_empty() {
        line = format!("{}/s · {line}", human_bytes(speeds.iter().sum()));
    }
    if let Some(secs) = left {
        line += &format!(" · {}", time_left_text(secs));
    }
    Some(line)
}

/// The drive or share a path is on, as people name it: `D:\`,
/// `\\nas01\renders`; `None` for other paths.
pub fn disk_of(path: &str) -> Option<String> {
    let b = path.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        return Some(format!("{}:\\", (b[0] as char).to_ascii_uppercase()));
    }
    let rest = path.strip_prefix(r"\\")?;
    let mut parts = rest.split('\\').filter(|p| !p.is_empty());
    let (host, share) = (parts.next()?, parts.next()?);
    Some(format!(r"\\{host}\{share}"))
}

/// An error cut to one short line for a row; the detail has all of it.
fn one_line(reason: &str) -> String {
    let r = reason.lines().next().unwrap_or("").trim();
    if r.chars().count() > 60 {
        let mut out: String = r.chars().take(59).collect();
        out.push('…');
        out
    } else {
        r.to_owned()
    }
}

/// A followed job's recent speed: samples of (elapsed ms, bytes done) from
/// the agent, kept for the last few seconds.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pace {
    samples: std::collections::VecDeque<(u64, u64)>,
    /// Elapsed ms when bytes last grew.
    moved_at: u64,
}

/// How far back the recent speed looks.
const PACE_WINDOW_MS: u64 = 8_000;
/// Time left shows once the recent speed spans this much.
const PACE_SETTLE_MS: u64 = 2_000;
/// No new bytes for this long reads as stalled.
const STALL_MS: u64 = 4_000;

impl Pace {
    /// Take a status of the job (its elapsed time and bytes done). Fewer
    /// bytes than before start over: the job reads back what it copied.
    pub fn sample(&mut self, elapsed_ms: u64, bytes_done: u64) {
        if self.samples.back().is_some_and(|&(_, b)| bytes_done < b) {
            self.samples.clear();
        }
        match self.samples.back() {
            Some(&(t, _)) if elapsed_ms <= t => return,
            Some(&(_, b)) if bytes_done > b => self.moved_at = elapsed_ms,
            None => self.moved_at = elapsed_ms,
            _ => {}
        }
        self.samples.push_back((elapsed_ms, bytes_done));
        while self.samples.len() > 2
            && self
                .samples
                .front()
                .is_some_and(|&(t, _)| elapsed_ms.saturating_sub(t) > PACE_WINDOW_MS)
        {
            self.samples.pop_front();
        }
    }

    /// Bytes per second over the recent window, once it spans enough time.
    pub fn speed(&self) -> Option<u64> {
        let (&(t0, b0), &(t1, b1)) = (self.samples.front()?, self.samples.back()?);
        let span = t1.saturating_sub(t0);
        (span >= PACE_SETTLE_MS).then(|| b1.saturating_sub(b0) * 1000 / span.max(1))
    }

    /// No new bytes for a while, though the copy runs.
    pub fn stalled(&self) -> bool {
        self.samples
            .back()
            .is_some_and(|&(t, _)| t.saturating_sub(self.moved_at) >= STALL_MS)
    }
}

/// How much was read back, 0 to 1, of a copy whose files all arrived and
/// that still reads them back; `None` for every other job, and from an agent
/// that does not count this.
pub fn read_back_share(job: &JobStatus) -> Option<f32> {
    (is_running(job)
        && job.bytes_total > 0
        && job.bytes_done >= job.bytes_total
        && job.bytes_read_back < job.bytes_to_read_back)
        .then(|| (job.bytes_read_back as f64 / job.bytes_to_read_back as f64) as f32)
}

/// How far the checksum list is, 0 to 1, that a job makes once its files are
/// in place; `None` while it makes none.
pub fn list_share(job: &JobStatus) -> Option<f32> {
    let list = job.checksum_list.as_ref()?;
    (is_running(job) && list.saving).then(|| {
        let (done, all) = list_bytes(job).unwrap_or((list.files_done, list.files_total));
        (done as f64 / all.max(1) as f64).min(1.0) as f32
    })
}

/// Bytes read, of all to be read, for the checksum list that is being made:
/// of files that were there before the copy.
pub fn list_bytes(job: &JobStatus) -> Option<(u64, u64)> {
    let list = job.checksum_list.as_ref()?;
    (list.saving && list.bytes_to_read > 0).then_some((list.bytes_read, list.bytes_to_read))
}

/// Why the job saved no checksum list, though it was to.
pub fn list_error(job: &JobStatus) -> Option<&str> {
    let list = job.checksum_list.as_ref()?;
    (!list.error.is_empty()).then_some(list.error.as_str())
}

/// The bytes that tell how fast `job` is now: copied, or read back, or read
/// for its checksum list.
fn bytes_moved(job: &JobStatus) -> u64 {
    if list_share(job).is_some() {
        return list_bytes(job).map_or(0, |(read, _)| read);
    }
    match read_back_share(job) {
        Some(_) => job.bytes_read_back,
        None => job.bytes_done,
    }
}

/// How far a file being copied is, 0 to 1, and whether that is of reading
/// it back; `None` from an agent that does not say.
pub fn file_share(f: &gannet_api::v1::JobFile) -> Option<(f32, bool)> {
    let bytes = (f.bytes).filter(|_| matches!(f.state.as_str(), "copying" | "checking"))?;
    let share = if f.size == 0 {
        1.0
    } else {
        (bytes as f64 / f.size as f64).min(1.0) as f32
    };
    Some((share, f.reading_back))
}

/// Seconds until a running job ends at `speed` (its recent speed), or at
/// this run's average once two seconds in; `None` while there is no rate
/// to go by.
pub fn time_left_with(job: &JobStatus, speed: Option<u64>) -> Option<u64> {
    if !is_running(job) || job.bytes_total == 0 {
        return None;
    }
    if list_share(job).is_some() {
        let (read, all) = list_bytes(job)?;
        let left = all.saturating_sub(read);
        return speed.filter(|s| *s > 0).map(|s| left.div_ceil(s));
    }
    if read_back_share(job).is_some() {
        let left = job.bytes_to_read_back.saturating_sub(job.bytes_read_back);
        return speed.filter(|s| *s > 0).map(|s| left.div_ceil(s));
    }
    let rate = match speed {
        Some(s) => s,
        None if job.elapsed_ms >= PACE_SETTLE_MS => rate(job),
        None => return None,
    };
    (rate > 0).then(|| {
        job.bytes_total
            .saturating_sub(job.bytes_done)
            .div_ceil(rate)
    })
}

/// Seconds until a running job ends at this run's average.
pub fn time_left(job: &JobStatus) -> Option<u64> {
    time_left_with(job, None)
}

/// `about 3 min left`, rounded the way people say it.
pub fn time_left_text(secs: u64) -> String {
    match secs {
        0..60 => "less than a minute left".to_owned(),
        60..3600 => format!("about {} min left", secs.div_ceil(60)),
        _ => {
            let mins = secs.div_ceil(60);
            format!("about {} h {:02} min left", mins / 60, mins % 60)
        }
    }
}

/// `40 s`, `5 min`, `1 h 05`: time left, for a narrow column.
pub fn time_left_brief(secs: u64) -> String {
    match secs {
        0..3600 => time_left_text_short(secs),
        _ => {
            let mins = secs.div_ceil(60);
            format!("{} h {:02}", mins / 60, mins % 60)
        }
    }
}

/// `path` in about `room` characters: folders are left out of its middle,
/// so that the drive or share and the last folder can still be read.
pub fn fit_path(path: &str, room: usize) -> String {
    if path.chars().count() <= room {
        return path.to_owned();
    }
    let is_sep = |c| c == '/' || c == '\\';
    let end = path.trim_end_matches(is_sep);
    // "C:\", "/", or the server of a share.
    let lead = path.len() - path.trim_start_matches(is_sep).len();
    let first = path[lead..]
        .find(is_sep)
        .map_or(path.len(), |i| lead + i + 1);
    let head = if lead == 1 {
        &path[..1]
    } else {
        &path[..first]
    };
    let mut from = end.rfind(is_sep).unwrap_or(0);
    if from <= head.len() {
        return path.to_owned();
    }
    let fits = |from: usize| head.chars().count() + 1 + path[from..].chars().count() <= room;
    while let Some(next) = path[..from].rfind(is_sep)
        && next >= head.len()
        && fits(next)
    {
        from = next;
    }
    format!("{head}…{}", &path[from..])
}

/// The last two parts of a path, after `…`, when there are more: the
/// folders that tell copies apart.
pub fn short_path(path: &str) -> String {
    let sep = if path.contains('\\') { '\\' } else { '/' };
    let parts: Vec<&str> = path.split(sep).filter(|p| !p.is_empty()).collect();
    if parts.len() <= 3 {
        return path.to_owned();
    }
    format!("…{sep}{}", parts[parts.len() - 2..].join(&sep.to_string()))
}

/// How long an ended copy took from its start; `None` while it goes on, and
/// for one that never ran.
pub fn took(job: &JobStatus) -> Option<String> {
    (!is_running(job) && job.elapsed_ms >= 50).then(|| duration(job.elapsed_ms))
}

/// Bytes per second transferred by this run: the same formula as the CLI's
/// progress line, so bytes that were already complete (resume, skipped
/// files) do not inflate it.
pub fn rate(job: &JobStatus) -> u64 {
    // Making the checksum list copies nothing.
    let list = job.checksum_list.as_ref().map_or(0, |l| l.took_ms);
    let secs = (job.elapsed_ms.saturating_sub(list) as f64 / 1000.0).max(0.001);
    (job.bytes_done.saturating_sub(job.bytes_skipped) as f64 / secs) as u64
}

/// State label, as the CLI prints it.
pub fn state_name(job: &JobStatus) -> &'static str {
    match JobState::try_from(job.state).unwrap_or(JobState::Unspecified) {
        JobState::Running => "running",
        JobState::Done => "done",
        JobState::Failed => "failed",
        JobState::Cancelled => "cancelled",
        JobState::Interrupted => "interrupted",
        JobState::Queued => "queued",
        JobState::Paused => "paused",
        JobState::Unspecified => "unknown",
    }
}

/// `path` with a zero-width space after each separator, so a long path
/// wraps between folders rather than inside a name or after the drive.
pub fn breakable_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + path.len() / 8);
    for c in path.chars() {
        out.push(c);
        if c == '\\' || c == '/' {
            out.push('\u{200b}');
        }
    }
    out
}

/// The Setup tab's facts: Copy or Move, existing files, filters.
pub fn setup_facts(job: &JobStatus) -> Vec<(&'static str, String)> {
    use gannet_api::v1::ConflictPolicy as Api;
    let Some(r) = &job.request else {
        return vec![("Settings", "Not recorded by this agent".to_owned())];
    };
    let policy = match Api::try_from(r.on_conflict) {
        Ok(Api::Overwrite) => "Replace",
        Ok(Api::Skip) => "Skip",
        Ok(Api::Rename) => "Rename",
        Ok(Api::Ask) => "Ask",
        _ => "Skip identical",
    };
    let mut facts = vec![
        (
            "Operation",
            if r.r#move { "Move" } else { "Copy" }.to_owned(),
        ),
        ("If files exist", policy.to_owned()),
    ];
    let f = r.filter.clone().unwrap_or_default();
    let mut filters = Vec::new();
    let picks = gannet_api::copy::picks_of(f.picks.clone());
    if !picks.is_empty() {
        filters.push(picks.to_string());
    }
    if !f.include.is_empty() {
        filters.push(format!("only {}", f.include.join(", ")));
    }
    if !f.exclude.is_empty() {
        filters.push(format!("not {}", f.exclude.join(", ")));
    }
    if f.frame_first.is_some() || f.frame_last.is_some() {
        filters.push(format!(
            "frames {}–{}",
            f.frame_first.map(|n| n.to_string()).unwrap_or_default(),
            f.frame_last.map(|n| n.to_string()).unwrap_or_default()
        ));
    }
    if f.min_size.is_some() || f.max_size.is_some() {
        filters.push("by size".to_owned());
    }
    if f.newer_than.is_some() || f.older_than.is_some() {
        filters.push("by date".to_owned());
    }
    facts.push((
        "Filters",
        if filters.is_empty() {
            "Every file".to_owned()
        } else {
            filters.join(" · ")
        },
    ));
    facts
}

/// The Options tab's facts: how the job checks and copies.
pub fn option_facts(job: &JobStatus) -> Vec<(&'static str, String)> {
    let Some(r) = &job.request else {
        return vec![("Options", "Not recorded by this agent".to_owned())];
    };
    let yes = |b: bool| if b { "Yes" } else { "No" }.to_owned();
    vec![
        (
            "Verification",
            if r.verify_read_back {
                "XXH3 while copying, and read back from disk".to_owned()
            } else {
                "XXH3 while copying".to_owned()
            },
        ),
        ("Compare by contents", yes(r.compare_hash)),
        ("Keep created time", yes(r.keep_created)),
        ("Keep attributes", yes(r.keep_attributes)),
        (
            "Streams",
            if r.streams == 0 {
                "Automatic".to_owned()
            } else {
                r.streams.to_string()
            },
        ),
        ("Auto-resume", yes(r.auto_resume != Some(false))),
        ("Save checksums when done", yes(r.save_checksums)),
    ]
}

/// The detail pane's title and the line under it: the item the job
/// copies, by its own name, then what kind of job it is and from where.
pub fn detail_title(job: &JobStatus) -> (String, String) {
    let local = job.from == "local";
    let name = if local {
        std::path::Path::new(&job.source)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| job.source.clone())
    } else if job.source.starts_with("drop/") {
        match job.request.as_ref().map(|r| r.sent_item.as_str()) {
            Some(item) if !item.is_empty() => item.to_owned(),
            _ => last_part(&job.dest),
        }
    } else {
        job.source
            .rsplit('/')
            .find(|p| !p.is_empty())
            .unwrap_or(&job.source)
            .to_owned()
    };
    if is_check(job) {
        return (name, format!("Check · job {}", job.id));
    }
    let kind = if is_move(job) { "Move" } else { "Copy" };
    let from = match job.request.as_ref().map(|r| r.sent_by.as_str()) {
        _ if local => "This PC",
        Some(by) if !by.is_empty() => by,
        _ => job.from.as_str(),
    };
    (name, format!("{kind} · from {from} · job {}", job.id))
}

/// Where the source is, in full: a path on this PC, or the PC and the
/// export path on it.
pub fn source_location(job: &JobStatus) -> String {
    if job.from == "local" {
        return job.source.clone();
    }
    // Something sent: its token says nothing, its name and sender do.
    match &job.request {
        Some(r) if !r.sent_item.is_empty() => {
            format!("{} ({}) · {}", r.sent_by, job.from, r.sent_item)
        }
        _ => format!("{} · {}", job.from, job.source),
    }
}

/// The last folder (or file) name of `path`, Windows or Unix.
fn last_part(path: &str) -> String {
    path.rsplit(['/', '\\'])
        .find(|p| !p.is_empty())
        .unwrap_or(path)
        .to_owned()
}

/// "1 file", "1,240 files".
pub fn files_text(n: u64) -> String {
    format!("{} file{}", thousands(n), if n == 1 { "" } else { "s" })
}

/// What is copied: "1,240 files", "1,240 files, 2 empty folders", or only
/// "2 empty folders". `files` is their number as text, for `n` of them.
pub fn with_empty_folders(files: String, n: u64, empty: u64) -> String {
    let folders = match empty {
        0 => return files,
        1 => "1 empty folder".to_owned(),
        _ => format!("{} empty folders", thousands(empty)),
    };
    match n {
        0 => folders,
        _ => format!("{files}, {folders}"),
    }
}

/// How the two sides of a conflict differ, in two words, and each side in
/// a line: size and when it was changed, in this PC's time.
pub fn conflict_lines(c: &gannet_api::v1::ConflictFile) -> (String, String, String) {
    const SAME_TIME_NS: i64 = 2_000_000_000;
    let tag = if c.source_mtime > c.dest_mtime + SAME_TIME_NS {
        "Source newer"
    } else if c.source_mtime + SAME_TIME_NS < c.dest_mtime {
        "Source older"
    } else if c.source_size != c.dest_size {
        "Different size"
    } else {
        "Different contents"
    };
    let side = |size: u64, mtime: i64| format!("{} · {}", human_bytes(size), local_time(mtime));
    (
        tag.to_owned(),
        side(c.source_size, c.source_mtime),
        side(c.dest_size, c.dest_mtime),
    )
}

/// The local clock time of `ns` (Unix nanoseconds), with seconds.
pub fn clock_time(ns: i64) -> String {
    jiff::Timestamp::from_nanosecond(i128::from(ns))
        .map(|at| {
            at.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime("%H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

/// A file time (ns since the epoch) as people read it here: "today 14:22",
/// "yesterday 09:10", else the date.
pub fn local_time(ns: i64) -> String {
    let tz = jiff::tz::TimeZone::system();
    let Ok(at) = jiff::Timestamp::from_nanosecond(i128::from(ns)) else {
        return String::new();
    };
    let at = at.to_zoned_datetime(tz.clone());
    let today = jiff::Timestamp::now().to_zoned_datetime(tz).date();
    let clock = at.strftime("%H:%M").to_string();
    if at.date() == today {
        format!("today {clock}")
    } else if today.yesterday().is_ok_and(|y| y == at.date()) {
        format!("yesterday {clock}")
    } else {
        format!("{} {clock}", at.strftime("%Y-%m-%d"))
    }
}

/// The facts shown at the top of a job's detail, as (label, value) pairs;
/// counts that are zero and do not tell anything are left out.
pub fn detail_facts(job: &JobStatus) -> Vec<(&'static str, String)> {
    let mut facts = vec![
        (
            "Files",
            format!("{} of {}", job.files_done, job.files_total),
        ),
        (
            "Data",
            format!(
                "{} of {}",
                human_bytes(job.bytes_done),
                human_bytes(job.bytes_total)
            ),
        ),
        ("Time", duration(job.elapsed_ms)),
    ];
    if is_running(job) || job.bytes_done > job.bytes_skipped {
        facts.push(("Speed", format!("{}/s", human_bytes(rate(job)))));
    }
    if let Some(c) = &job.check {
        if job.state == JobState::Done as i32 {
            for (label, n) in [
                ("OK", c.ok),
                ("Changed", c.changed),
                ("Missing", c.missing),
                ("Unreadable", c.unreadable),
                ("Not checked", c.not_checked),
                ("Not in the list", c.unlisted),
            ] {
                if n > 0 {
                    facts.push((label, thousands(n)));
                }
            }
        }
        facts.push((
            "Checked",
            format!(
                "Each file in the list read from the disk and its {} checksum compared",
                c.checksum
            ),
        ));
        return facts;
    }
    if is_running(job) {
        facts.push(("Streams", job.streams.to_string()));
    }
    // Every file the job looked at lands in one of these, so they add up to
    // the files total once it ended. (Empty folders are no files.)
    let counts = [
        ("Verified", job.verified),
        ("Skipped", job.skipped),
        ("Already there", job.identical),
        ("Empty folders", job.empty_folders),
        ("Conflicts", job.conflicts.len() as u64),
        ("Failed", job.failed.len() as u64),
        ("Changed during the copy", job.flagged.len() as u64),
        ("Left out by filter", job.filtered),
        ("Left out at the source", job.sender_skipped),
        ("Missing frames", job.missing_frames_total),
    ];
    for (label, n) in counts {
        if n > 0 {
            facts.push((label, n.to_string()));
        }
    }
    if is_move(job) && job.state == JobState::Done as i32 {
        facts.push(("Originals deleted", job.moved.to_string()));
    }
    if let Some(list) = job.checksum_list.as_ref().filter(|l| !l.path.is_empty()) {
        let files = if list.files == 1 { "file" } else { "files" };
        let mut text = format!("{} · {} {files}", list.path, thousands(list.files));
        if list.left_out > 0 {
            text += &format!(", {} left out (see Log)", thousands(list.left_out));
        }
        if list.was_there {
            text += " · was there already and says the same";
        }
        facts.push(("Checksum list", text));
    }
    facts.push(("Checked", verification(job)));
    facts
}

/// Paths of the source, each with a note.
pub type Notes = Vec<(String, String)>;

/// What to know about a draft's source before it starts, whatever its
/// filters say: a title, the first ones by name, and how many there are.
pub fn source_notes(page: &PreviewPage) -> Vec<(&'static str, Notes, u64)> {
    let notes = |v: &[FailedFile]| -> Notes {
        v.iter()
            .map(|f| (f.path.clone(), f.reason.clone()))
            .collect()
    };
    [
        (LEFT_OUT, notes(&page.left_out), page.left_out_total),
        (
            NAME_WARNINGS,
            notes(&page.name_warnings),
            page.name_warnings_total,
        ),
        (
            MISSING_FRAMES,
            notes(&page.missing_frames),
            page.incomplete_sequences,
        ),
    ]
    .into_iter()
    .filter(|(_, _, total)| *total > 0)
    .collect()
}

/// Titles of the lists of what a scan of the source found.
pub const LEFT_OUT: &str = "Left out at the source";
pub const NAME_WARNINGS: &str = "Names that differ only in upper and lower case";
pub const MISSING_FRAMES: &str = "Sequences with missing frames";

/// `source_notes` in a few words, for the draft's own line.
pub fn source_notes_text(page: &PreviewPage) -> Option<String> {
    let mut parts = Vec::new();
    if page.left_out_total > 0 {
        parts.push(format!(
            "{} can't be copied",
            thousands(page.left_out_total)
        ));
    }
    if page.name_warnings_total > 0 {
        parts.push(match page.name_warnings_total {
            1 => "1 name clash".to_owned(),
            n => format!("{} name clashes", thousands(n)),
        });
    }
    if page.missing_frames_total > 0 {
        parts.push(match page.missing_frames_total {
            1 => "1 frame missing".to_owned(),
            n => format!("{} frames missing", thousands(n)),
        });
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// The first `most` of all notes, one a line, to show on hover.
pub fn source_notes_lines(page: &PreviewPage, most: usize) -> String {
    let mut lines = Vec::new();
    for (title, named, total) in source_notes(page) {
        lines.push(format!("{title} ({}):", thousands(total)));
        let shown = named.len().min(most);
        lines.extend(
            named
                .into_iter()
                .take(most)
                .map(|(p, why)| format!("{p}: {why}")),
        );
        if total > shown as u64 {
            lines.push(format!("and {} more", thousands(total - shown as u64)));
        }
    }
    lines.join("\n")
}

/// How a job checks what it copies, for people.
pub fn verification(job: &JobStatus) -> String {
    let r = job.request.clone().unwrap_or_default();
    let mut how = "each file hashed (XXH3-128) as it is copied and compared with the \
                   sender's hash"
        .to_owned();
    if r.verify_read_back {
        how.push_str(", then read back from the target disk and hashed again");
    }
    if r.compare_hash {
        how.push_str("; files already there compared by contents");
    }
    capitalize_first(&how)
}

fn capitalize_first(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

/// One line about the agent for the header: machine, version, exports.
/// The uptime is left out so the line changes only when something does.
pub fn info_line(info: &AgentInfo) -> String {
    let exports = if info.exports.is_empty() {
        "no exports".to_string()
    } else {
        let names: Vec<&str> = info.exports.iter().map(|e| e.name.as_str()).collect();
        format!("exports: {}", names.join(", "))
    };
    let listen = if info.listen.is_empty() {
        "receive only".to_string()
    } else {
        format!("listening on {}", info.listen)
    };
    format!(
        "{} · gannet {} · {listen} · {exports}",
        info.hostname, info.version
    )
}

/// What to do when the agent does not answer: a sentence, and the command
/// to run when there is one. `service` is how this PC's agent ran when the
/// window last saw it: a Windows service's name, `""` for a console agent,
/// `None` when it never answered.
pub fn start_hint(service: Option<&str>) -> (String, Option<String>) {
    const RECONNECTS: &str = "This window reconnects by itself.";
    match service {
        Some(name) if !name.is_empty() => {
            let command = if name == "gannet-agent" {
                "gannet-agent service start".to_owned()
            } else {
                format!("gannet-agent service start --name {name}")
            };
            (
                format!(
                    "The agent runs as the Windows service {name}. Start it from a command \
                     prompt run as administrator. {RECONNECTS}"
                ),
                Some(command),
            )
        }
        Some(_) => (
            format!("Start gannet-agent on this PC again. {RECONNECTS}"),
            Some("gannet-agent".to_owned()),
        ),
        None if cfg!(windows) => (
            format!(
                "Start gannet-agent on this PC, or its service with \"gannet-agent service \
                 start\" as administrator. {RECONNECTS}"
            ),
            None,
        ),
        None => (
            format!(
                "Start gannet-agent on this PC, or its systemd unit with \"systemctl start \
                 gannet-agent\". {RECONNECTS}"
            ),
            None,
        ),
    }
}

/// Why this account may not use the agent, and who can change that.
pub fn access_denied_help(account: &str) -> String {
    let who = if account.is_empty() {
        "This account".to_owned()
    } else {
        format!("This account ({account})")
    };
    format!(
        "{who} may not use the gannet agent on this PC. An administrator can add it under \
         Settings, Allowed users, or to allowed_users in the agent's settings.toml, and then \
         restart the agent."
    )
}

/// The account this window runs as, for people: `DOMAIN\name` or a Unix
/// user name; empty when it cannot be told.
pub fn this_account() -> String {
    let env = |k| std::env::var(k).ok().filter(|v: &String| !v.is_empty());
    if cfg!(windows) {
        match (env("USERDOMAIN"), env("USERNAME")) {
            (Some(d), Some(u)) => format!("{d}\\{u}"),
            (None, Some(u)) => u,
            _ => String::new(),
        }
    } else {
        env("USER").or_else(|| env("LOGNAME")).unwrap_or_default()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use gannet_api::v1::SubmitJobRequest;

    fn job(id: u64, state: JobState, done: u64, elapsed_ms: u64) -> JobStatus {
        JobStatus {
            id,
            state: state as i32,
            from: "192.0.2.54:7700".into(),
            source: "scans".into(),
            dest: r"F:\tmp\full".into(),
            files_total: 10,
            files_done: 4,
            bytes_total: 10_000_000_000,
            bytes_done: done,
            elapsed_ms,
            streams: 3,
            ..Default::default()
        }
    }

    #[test]
    fn a_known_pc_goes_by_its_name() {
        let mut s = Snapshot::default();
        assert_eq!(s.name_at("10.0.0.5:7700"), None);
        s.devices = Some(gannet_api::v1::DeviceList {
            devices: vec![gannet_api::v1::Device {
                name: "Scanner room".into(),
                addresses: vec!["10.0.0.5:7700".into()],
                ..Default::default()
            }],
            ..Default::default()
        });
        assert_eq!(s.name_at("10.0.0.5:7700").as_deref(), Some("Scanner room"));
        assert_eq!(s.name_at("10.0.0.6:7700"), None);
    }

    #[test]
    fn a_received_drop_is_named_by_what_and_who() {
        let mut s = Snapshot::default();
        let mut j = job(4, JobState::Running, 0, 0);
        j.source = "drop/abc".into();
        s.apply_list(vec![j]);
        // An older agent that forgot the offer: where it went.
        assert_eq!(s.rows()[0].source, last_part(&s.rows()[0].dest));
        s.set_drops(DropList {
            offers: vec![gannet_api::v1::IncomingOffer {
                name: "Edit bay".into(),
                item: "reel1".into(),
                job: 4,
                ..Default::default()
            }],
            ..Default::default()
        });
        let row = &s.rows()[0];
        assert_eq!(
            (row.from.as_str(), row.source.as_str()),
            ("Edit bay", "reel1")
        );
        // The agent keeps both with the job, also when the offer is gone.
        let mut j = job(5, JobState::Done, 0, 0);
        j.source = "drop/def".into();
        j.request = Some(SubmitJobRequest {
            sent_item: "reel2".into(),
            sent_by: "Scanner room".into(),
            ..Default::default()
        });
        assert_eq!(detail_title(&j).0, "reel2");
        assert!(detail_title(&j).1.contains("from Scanner room"));
        assert!(source_location(&j).starts_with("Scanner room ("));
        assert!(!source_location(&j).contains("drop/"));
        s.apply_list(vec![j]);
        let row = &s.rows()[0];
        assert_eq!(
            (row.from.as_str(), row.source.as_str()),
            ("Scanner room", "reel2")
        );
    }

    #[test]
    fn a_failure_says_what_to_do_first() {
        let help = |e: &str| failure_help(e, r"Q:\Archive\Documents");
        let full =
            help("destination I/O error: There is not enough space on the disk. (os error 112)");
        assert!(full.text.starts_with("The target disk is full"));
        assert!(full.change_target);
        let away = help("transfer error: io: No connection could be made (os error 10061)");
        assert!(away.text.contains("could not be reached") && !away.change_target);
        // The target's drive is gone: another target helps.
        let gone = help(
            r"cannot create Q:\Archive\Documents: The system cannot find the path specified. (os error 3)",
        );
        assert!(gone.text.starts_with("The target can't be reached"));
        assert!(gone.change_target);
        // The same about something else is not blamed on the target.
        let other = help(r"C:\in\a.txt: The system cannot find the file specified. (os error 2)");
        assert!(!other.text.contains("The target can't"));
        // One it does not know is told plainly.
        assert_eq!(
            help("transfer error: something else (os error 7)").text,
            "Something else"
        );
    }

    #[test]
    fn a_copy_that_waits_to_try_again_says_so() {
        let mut j = job(3, JobState::Failed, 10_000_000_000, 8_000);
        j.error = "transfer error: connection refused".into();
        j.retry_in_ms = 19_200;
        let row = JobRow::new(&j, false);
        assert_eq!(row.status, RowStatus::Waiting);
        assert!(
            row.progress.contains("trying again in 20 s"),
            "{}",
            row.progress
        );
        assert!(JobFilter::Active.keeps(row.status));
    }

    #[test]
    fn detail_facts_skip_empty_counts() {
        let mut j = job(3, JobState::Done, 10_000_000_000, 8_000);
        j.verified = 4;
        let facts = detail_facts(&j);
        let labels: Vec<&str> = facts.iter().map(|(l, _)| *l).collect();
        assert_eq!(
            labels,
            ["Files", "Data", "Time", "Speed", "Verified", "Checked"]
        );
        assert!(facts[5].1.starts_with("Each file hashed (XXH3-128)"));
        assert_eq!(source_location(&j), "192.0.2.54:7700 · scans");
        assert_eq!(facts[2].1, "8.0 s");
        assert_eq!(duration(245_000), "4 min 05 s");
        let run = |state, ms| took(&job(1, state, 0, ms));
        assert_eq!(run(JobState::Done, 245_000).unwrap(), "4 min 05 s");
        assert_eq!(run(JobState::Running, 245_000), None);
        assert_eq!(run(JobState::Cancelled, 1), None, "it never ran");
        assert_eq!(duration(3_720_000), "1 h 02 min");
    }

    #[test]
    fn bytes_are_human() {
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(12_500_000), "12.5 MB");
        assert_eq!(human_bytes(10_000_000_000_000), "10.0 TB");
    }

    #[test]
    fn a_check_is_no_copy() {
        let mut j = job(3, JobState::Done, 10_000_000_000, 8_000);
        j.from = "local".into();
        j.source = r"D:\archive\reel.xxh128".into();
        j.check = Some(CheckResult {
            checksum: "XXH128".into(),
            ok: 1200,
            unlisted: 1,
            ..Default::default()
        });
        let row = JobRow::new(&j, false);
        assert_eq!(
            row.progress,
            "All 1,200 files are OK · 1 file is not in the list"
        );
        assert_eq!((row.status, row.state), (RowStatus::Done, "All OK"));
        assert!(!row.can_copy_again && !row.resumable);

        let c = j.check.as_mut().unwrap();
        (c.changed, c.missing, c.unlisted) = (2, 1, 0);
        j.failed = vec![Default::default(); 3];
        let row = JobRow::new(&j, false);
        assert_eq!(row.progress, "2 changed, 1 missing, 1,200 OK");
        assert_eq!(row.status, RowStatus::DoneWithErrors);
        assert_eq!(row.state, "Problems found");
        assert!(!row.can_copy_again && !row.resumable);
        let facts = detail_facts(&j);
        let labels: Vec<&str> = facts.iter().map(|(l, _)| *l).collect();
        assert_eq!(
            labels,
            [
                "Files", "Data", "Time", "Speed", "OK", "Changed", "Missing", "Checked"
            ]
        );

        j.state = JobState::Cancelled as i32;
        j.failed.clear();
        let row = JobRow::new(&j, false);
        assert_eq!(row.progress, "Cancelled, with no result");
        assert!(!row.can_copy_again && !row.resumable);
    }

    #[test]
    fn rate_ignores_bytes_skipped_on_resume() {
        let s = JobStatus {
            bytes_done: 6_000_000_000,
            bytes_skipped: 5_000_000_000,
            elapsed_ms: 1000,
            ..Default::default()
        };
        assert_eq!(rate(&s), 1_000_000_000);
        // No time yet: no division by zero.
        assert_eq!(rate(&JobStatus::default()), 0);
    }

    #[test]
    fn a_running_row_is_formatted_like_the_cli() {
        let row = JobRow::new(&job(7, JobState::Running, 2_500_000_000, 2000), false);
        assert_eq!(row.id, 7);
        assert_eq!(row.state, "Running");
        assert!(row.running && !row.cancelling);
        assert_eq!(row.files, "4/10");
        assert_eq!(row.bytes, "2.5 GB / 10.0 GB");
        assert_eq!(row.speed, "1.2 GB/s");
        assert_eq!(row.streams, "3");
        assert!((row.percent - 25.0).abs() < 1e-3);
    }

    #[test]
    fn ended_rows_show_no_streams_and_a_full_bar_when_empty() {
        let mut j = job(1, JobState::Done, 0, 10);
        j.bytes_total = 0;
        j.files_total = 0;
        let row = JobRow::new(&j, true);
        assert_eq!(row.state, "Done", "a finished job is not cancelling");
        assert!(!row.cancelling && !row.running);
        assert_eq!(row.streams, "");
        assert_eq!(row.percent, 100.0);
        assert_eq!(row.speed, "", "nothing moved, no speed");
    }

    #[test]
    fn cancelling_shows_until_the_job_ends() {
        let mut s = Snapshot::default();
        s.apply_list(vec![job(3, JobState::Running, 1, 100)]);
        s.cancelling.insert(3);
        assert_eq!(s.rows()[0].state, "Cancelling");
        s.apply_list(vec![job(3, JobState::Cancelled, 1, 200)]);
        assert_eq!(s.rows()[0].state, "Cancelled");
        assert!(s.cancelling.is_empty());
    }

    #[test]
    fn rows_are_newest_first_and_follow_the_list() {
        let mut s = Snapshot::default();
        s.apply_list(vec![
            job(1, JobState::Done, 1, 1),
            job(2, JobState::Running, 1, 1),
        ]);
        let r0 = s.revision;
        assert_eq!(s.rows().iter().map(|r| r.id).collect::<Vec<_>>(), [2, 1]);
        // The same list again changes nothing.
        s.apply_list(vec![
            job(1, JobState::Done, 1, 1),
            job(2, JobState::Running, 1, 1),
        ]);
        assert_eq!(s.revision, r0);
        // A job the agent no longer lists (agent restarted) disappears.
        s.apply_list(vec![job(2, JobState::Running, 2, 2)]);
        assert_eq!(s.rows().len(), 1);
        assert!(s.revision > r0);
    }

    #[test]
    fn an_older_snapshot_does_not_move_progress_back() {
        let mut s = Snapshot::default();
        assert!(s.merge(job(5, JobState::Running, 900, 900)));
        // The list answer was taken before the last watch snapshot.
        assert!(!s.merge(job(5, JobState::Running, 800, 800)));
        assert_eq!(s.jobs[&5].bytes_done, 900);
        // The end state always wins, and a late running snapshot cannot undo it.
        assert!(s.merge(job(5, JobState::Done, 1000, 950)));
        assert!(!s.merge(job(5, JobState::Running, 999, 999)));
        assert_eq!(s.jobs[&5].state, JobState::Done as i32);
    }

    #[test]
    fn interrupted_jobs_from_history_show_no_progress() {
        let j = JobStatus {
            id: 9,
            state: JobState::Interrupted as i32,
            error: "the agent stopped".into(),
            ..Default::default()
        };
        let row = JobRow::new(&j, false);
        assert_eq!(row.state, "Interrupted");
        assert!(!row.running);
        assert_eq!(row.percent, 0.0);
        assert_eq!(row.speed, "");
    }

    #[test]
    fn the_info_line_names_machine_version_and_exports() {
        use gannet_api::v1::Export;
        let mut i = AgentInfo {
            hostname: "PC1".into(),
            version: "0.1.0".into(),
            ..Default::default()
        };
        assert_eq!(
            info_line(&i),
            "PC1 · gannet 0.1.0 · receive only · no exports"
        );
        i.listen = "0.0.0.0:7700".into();
        i.exports = vec![
            Export {
                name: "big".into(),
                path: "E:/big".into(),
                ..Default::default()
            },
            Export {
                name: "scans".into(),
                path: "E:/m".into(),
                ..Default::default()
            },
        ];
        assert_eq!(
            info_line(&i),
            "PC1 · gannet 0.1.0 · listening on 0.0.0.0:7700 · exports: big, scans"
        );
        let mut s = Snapshot::default();
        s.set_info(i.clone());
        let r = s.revision;
        s.set_info(i);
        assert_eq!(s.revision, r, "the same info changes nothing");
    }

    #[test]
    fn connection_changes_bump_the_revision_once() {
        let mut s = Snapshot::default();
        assert_eq!(s.connection.label(), "Connecting");
        s.set_connection(Connection::AgentNotRunning);
        let r = s.revision;
        s.set_connection(Connection::AgentNotRunning);
        assert_eq!(s.revision, r);
        assert_eq!(s.connection.label(), "Agent not running");
    }
    #[test]
    fn states_say_what_needs_attention() {
        let mut j = job(4, JobState::Done, 5_000, 100);
        assert_eq!(RowStatus::of(&j, false), RowStatus::Done);
        j.failed = vec![gannet_api::v1::FailedFile::default()];
        assert_eq!(RowStatus::of(&j, false), RowStatus::DoneWithErrors);
        j.conflicts = vec!["a.dpx".into(), "b.dpx".into()];
        let row = JobRow::new(&j, false);
        assert_eq!(row.status, RowStatus::NeedsDecision);
        assert_eq!(row.progress, "2 conflicts · 8 of 10 verified");
        assert!(!row.show_bar, "an ended copy is a receipt, not a bar");
        let failed = JobStatus {
            id: 3,
            state: JobState::Failed as i32,
            error: "root \"archive\" is not exported".into(),
            ..Default::default()
        };
        let row = JobRow::new(&failed, false);
        assert_eq!(row.status, RowStatus::Failed);
        assert!(!row.show_bar, "nothing was known to copy, so no bar");
        assert_eq!(row.progress, failed.error);
        assert_eq!(
            RowStatus::of(&job(1, JobState::Running, 1, 1), true).label(),
            "Cancelling"
        );
    }

    #[test]
    fn a_running_row_shows_share_and_time_left() {
        // 2.5 of 10 GB in 2 s: 1.25 GB/s, 6 s to go.
        let row = JobRow::new(&job(7, JobState::Running, 2_500_000_000, 2000), false);
        assert_eq!(
            row.progress,
            "25% · 2.5 GB / 10.0 GB · less than a minute left"
        );
        assert_eq!(row.progress_detail, "4 of 10 files · 2.5 GB of 10.0 GB");
        // Too early to tell.
        let early = JobRow::new(&job(7, JobState::Running, 1_000, 500), false);
        assert_eq!(
            early.progress,
            "0% · 1.0 KB / 10.0 GB · Calculating time left…"
        );
        assert_eq!(time_left_text(61), "about 2 min left");
        assert_eq!(time_left_text(3_725), "about 1 h 03 min left");
        let done = JobRow::new(&job(1, JobState::Done, 10_000_000_000, 9000), false);
        assert_eq!(done.progress, "10 files · 10.0 GB · Verified");
        assert!(!done.show_bar);
    }

    /// Once everything arrived, a copy that reads its files back says so,
    /// with the speed and the time left of that.
    #[test]
    fn the_read_back_after_a_copy_has_its_own_progress() {
        let copied = JobStatus {
            bytes_total: 10_000_000_000,
            bytes_to_read_back: 9_000_000_000,
            bytes_read_back: 4_000_000_000,
            ..job(1, JobState::Running, 9_999_999_999, 10_000)
        };
        // Files are read back while others still arrive.
        assert!(!JobRow::new(&copied, false).reading_back);
        let mut s = Snapshot::default();
        s.merge(copied.clone());
        for t in 0..=3u64 {
            s.merge(JobStatus {
                bytes_done: 10_000_000_000,
                bytes_to_read_back: 10_000_000_000,
                bytes_read_back: 4_000_000_000 + t * 1_000_000_000,
                elapsed_ms: 11_000 + t * 1000,
                ..copied.clone()
            });
        }
        let row = JobRow::with_pace(&s.jobs[&1], false, s.pace.get(&1));
        assert!(row.reading_back && row.show_bar);
        assert_eq!(row.percent, 70.);
        assert_eq!(row.speed, "1.0 GB/s");
        assert_eq!(
            row.progress,
            "Reading back 70% · 7.0 GB / 10.0 GB · less than a minute left"
        );
        assert_eq!(
            live_summary(&s).unwrap(),
            "1.0 GB/s · 1 running · less than a minute left"
        );
        s.pace.clear();
        assert_eq!(live_summary(&s).unwrap(), "1 running");
        // An agent that does not count it: as before.
        let old = JobStatus {
            bytes_to_read_back: 0,
            bytes_read_back: 0,
            ..s.jobs[&1].clone()
        };
        assert!(!JobRow::new(&old, false).reading_back);
        assert_eq!(JobRow::new(&old, false).percent, 100.);
    }

    #[test]
    fn a_file_being_copied_says_how_far_it_is() {
        let file = |state: &str, size, bytes, reading_back| gannet_api::v1::JobFile {
            state: state.into(),
            size,
            bytes,
            reading_back,
            ..Default::default()
        };
        assert_eq!(
            file_share(&file("copying", 200, Some(50), false)),
            Some((0.25, false))
        );
        assert_eq!(
            file_share(&file("copying", 200, Some(100), true)),
            Some((0.5, true))
        );
        assert_eq!(
            file_share(&file("copying", 0, Some(0), false)),
            Some((1., false))
        );
        assert_eq!(file_share(&file("copying", 200, None, false)), None);
        assert_eq!(file_share(&file("done", 200, Some(200), false)), None);
    }

    /// Time left follows the recent speed, not the whole run's average; a
    /// copy that stops moving says so instead of counting up.
    #[test]
    fn time_left_follows_the_recent_speed_and_says_stalled() {
        let mut pace = Pace::default();
        // 1 GB/s for 10 s, then 100 MB/s.
        for s in 0..=10u64 {
            pace.sample(s * 1000, s * 1_000_000_000);
        }
        for s in 11..=20u64 {
            pace.sample(s * 1000, 10_000_000_000 + (s - 10) * 100_000_000);
        }
        assert_eq!(pace.speed(), Some(100_000_000));
        let j = JobStatus {
            bytes_total: 20_000_000_000,
            ..job(1, JobState::Running, 11_000_000_000, 20_000)
        };
        let row = JobRow::with_pace(&j, false, Some(&pace));
        assert!(
            row.progress.ends_with("about 2 min left"),
            "{}",
            row.progress
        );
        assert_eq!(row.speed, "100.0 MB/s");
        // No bytes for 4 s.
        for s in 21..=24u64 {
            pace.sample(s * 1000, 11_000_000_000);
        }
        assert!(pace.stalled());
        let row = JobRow::with_pace(&j, false, Some(&pace));
        assert!(row.progress.ends_with("Stalled"), "{}", row.progress);
        assert_eq!(row.speed, "0 B/s");
    }

    /// The Setup and Options tabs read the request the job was started
    /// with, and say so when the agent did not record it.
    #[test]
    fn setup_and_options_tabs_read_the_request() {
        let mut j = job(3, JobState::Done, 0, 0);
        assert_eq!(setup_facts(&j)[0].1, "Not recorded by this agent");
        j.request = Some(SubmitJobRequest {
            r#move: true,
            on_conflict: gannet_api::v1::ConflictPolicy::Rename as i32,
            verify_read_back: true,
            streams: 4,
            auto_resume: Some(false),
            filter: Some(gannet_api::v1::Filter {
                exclude: vec!["*.tmp".into()],
                frame_first: Some(1001),
                frame_last: Some(1200),
                ..Default::default()
            }),
            ..Default::default()
        });
        let setup = setup_facts(&j);
        assert_eq!(setup[0], ("Operation", "Move".to_owned()));
        assert_eq!(setup[1].1, "Rename");
        assert_eq!(setup[2].1, "not *.tmp · frames 1001–1200");
        let options = option_facts(&j);
        assert!(options[0].1.contains("read back"));
        assert_eq!(options[4], ("Streams", "4".to_owned()));
        assert_eq!(options[5].1, "No");
    }

    #[test]
    fn a_path_keeps_its_ends_in_a_column() {
        let path = r"C:\work\2026\scans\reel_0412";
        assert_eq!(fit_path(path, 40), path);
        assert_eq!(fit_path(path, 22), r"C:\…\scans\reel_0412");
        assert_eq!(fit_path(path, 5), r"C:\…\reel_0412");
        assert_eq!(fit_path(r"\\nas\film\a\b", 12), r"\\nas\…\a\b");
        assert_eq!(fit_path("/mnt/film/lto/reel", 12), "/…/lto/reel");
        assert_eq!(
            fit_path("a device with a long name", 5),
            "a device with a long name"
        );
    }

    #[test]
    fn time_left_is_brief_in_a_column() {
        let brief = [40, 61, 3_600, 7_500].map(time_left_brief);
        assert_eq!(brief, ["40 s", "2 min", "1 h 00", "2 h 05"]);
    }

    /// The strip's filters each keep their rows, and the drive or share a
    /// copy waits for is named as people name it.
    #[test]
    fn filters_keep_their_rows_and_disks_have_names() {
        use RowStatus::*;
        assert!(JobFilter::Active.keeps(Queued) && JobFilter::Active.keeps(Paused));
        assert!(!JobFilter::Active.keeps(Done));
        assert!(JobFilter::NeedsYou.keeps(NeedsDecision) && JobFilter::NeedsYou.keeps(Failed));
        assert!(JobFilter::Finished.keeps(Cancelled) && !JobFilter::Finished.keeps(Running));
        assert!(clears(Done) && !clears(NeedsDecision) && !clears(Failed));
        assert_eq!(disk_of(r"d:\renders\shot04").as_deref(), Some(r"D:\"));
        assert_eq!(
            disk_of(r"\\nas01\dailies\x").as_deref(),
            Some(r"\\nas01\dailies")
        );
        assert_eq!(disk_of("/mnt/scans"), None);
    }

    /// A queued copy says what it waits for and can be cancelled; a paused
    /// or cut-off one, or one that left failed files, offers Resume.
    #[test]
    fn queued_and_paused_rows_say_what_comes_next() {
        let queued = JobRow::new(&job(3, JobState::Queued, 0, 0), false);
        assert_eq!(queued.state, "Queued");
        assert!(queued.running && !queued.resumable);
        assert_eq!(queued.progress, r"Waiting for F:\");
        assert_eq!(queued.speed, "");
        let paused = JobRow::new(&job(3, JobState::Paused, 1_000, 1000), false);
        assert_eq!(paused.state, "Paused");
        assert!(!paused.running && paused.resumable);
        for state in [JobState::Cancelled, JobState::Failed, JobState::Interrupted] {
            assert!(
                JobRow::new(&job(3, state, 0, 0), false).resumable,
                "{state:?}"
            );
        }
        let done = job(3, JobState::Done, 0, 0);
        assert!(!JobRow::new(&done, false).resumable);
        let with_failures = JobStatus {
            failed: vec![gannet_api::v1::FailedFile {
                path: "a".into(),
                reason: "read error".into(),
            }],
            ..done
        };
        assert!(JobRow::new(&with_failures, false).resumable);
        let sent = JobStatus {
            source: "drop/abc".into(),
            ..job(3, JobState::Done, 0, 0)
        };
        assert!(!JobRow::new(&sent, false).can_copy_again);
    }

    /// A finished move says how many originals went, and how many stayed.
    #[test]
    fn the_checksum_list_after_a_copy_has_its_own_progress() {
        use gannet_api::v1::ChecksumList;
        let with = |list| JobStatus {
            state: JobState::Running as i32,
            files_total: 4,
            files_done: 4,
            bytes_total: 1000,
            bytes_done: 1000,
            checksum_list: Some(list),
            ..Default::default()
        };
        let looking = with(ChecksumList {
            saving: true,
            files_done: 1,
            files_total: 4,
            ..Default::default()
        });
        let row = JobRow::new(&looking, false);
        assert!(row.saving_list && row.speed.is_empty(), "{row:?}");
        assert_eq!(row.progress, "Saving the checksum list 25%");
        let reading = with(ChecksumList {
            saving: true,
            files_done: 4,
            files_total: 4,
            bytes_read: 300,
            bytes_to_read: 400,
            ..Default::default()
        });
        assert_eq!(JobRow::new(&reading, false).percent, 75.0);
        assert_eq!(time_left_with(&reading, Some(50)), Some(2));
        // Without a list the copy is as good as with one.
        let failed = JobStatus {
            state: JobState::Done as i32,
            ..with(ChecksumList {
                error: "disk full".into(),
                ..Default::default()
            })
        };
        let row = JobRow::new(&failed, false);
        assert_eq!((row.status, row.saving_list), (RowStatus::Done, false));
        assert!(row.progress.ends_with("Verified · no checksum list saved"));
        let saved = JobStatus {
            state: JobState::Done as i32,
            ..with(ChecksumList {
                path: "/in/a.xxh128".into(),
                files: 3,
                left_out: 1,
                took_ms: 9_000,
                ..Default::default()
            })
        };
        let long = JobStatus {
            elapsed_ms: 10_000,
            ..saved.clone()
        };
        assert_eq!(rate(&long), 1000, "of the copy alone");
        let fact = "/in/a.xxh128 · 3 files, 1 left out (see Log)";
        assert!(detail_facts(&saved).contains(&("Checksum list", fact.into())));
    }

    #[test]
    fn a_move_row_counts_what_was_moved() {
        let moved = JobStatus {
            request: Some(SubmitJobRequest {
                r#move: true,
                ..Default::default()
            }),
            moved: 9,
            not_moved: vec![gannet_api::v1::FailedFile {
                path: "b.dpx".into(),
                reason: "changed since it was copied".into(),
            }],
            ..job(3, JobState::Done, 10_000, 1000)
        };
        let row = JobRow::new(&moved, false);
        assert_eq!(row.progress, "9 files moved · 10.0 GB · 1 left in place");
        assert!(detail_facts(&moved).contains(&("Originals deleted", "9".into())));
    }

    #[test]
    fn long_destinations_keep_their_last_folders() {
        assert_eq!(
            short_path(r"C:\Users\alex\AppData\Local\Temp\inbox\grade"),
            r"…\inbox\grade"
        );
        assert_eq!(short_path(r"F:\tmp\full"), r"F:\tmp\full");
        assert_eq!(short_path("/mnt/scans/2026/reel1"), "…/2026/reel1");
        assert_eq!(thousands(30_000), "30,000");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_234_567), "1,234,567");
    }
    #[test]
    fn a_stopped_agent_says_how_to_start_it() {
        let (text, cmd) = start_hint(Some("gannet-agent"));
        assert!(text.contains("administrator"), "{text}");
        assert_eq!(cmd.as_deref(), Some("gannet-agent service start"));
        let (_, cmd) = start_hint(Some("gannet-b"));
        assert_eq!(
            cmd.as_deref(),
            Some("gannet-agent service start --name gannet-b")
        );
        let (_, cmd) = start_hint(Some(""));
        assert_eq!(cmd.as_deref(), Some("gannet-agent"));
        let (text, cmd) = start_hint(None);
        assert!(
            text.ends_with("This window reconnects by itself."),
            "{text}"
        );
        assert_eq!(cmd, None);
        let help = access_denied_help(r"OFFICE\anna");
        assert!(
            help.starts_with(r"This account (OFFICE\anna) may not use"),
            "{help}"
        );
        assert!(access_denied_help("").starts_with("This account may not use"));
    }

    #[test]
    fn empty_folders_are_told_beside_the_files() {
        let text = |n, empty| with_empty_folders(files_text(n), n, empty);
        assert_eq!(text(1240, 0), "1,240 files");
        assert_eq!(text(1, 1), "1 file, 1 empty folder");
        assert_eq!(text(0, 1200), "1,200 empty folders");
        assert_eq!(text(0, 0), "0 files");
    }

    #[test]
    fn a_draft_says_what_its_source_leaves_out() {
        assert_eq!(source_notes_text(&PreviewPage::default()), None);
        let page = PreviewPage {
            left_out: vec![
                FailedFile {
                    path: "latest".into(),
                    reason: "a link".into(),
                };
                9
            ],
            left_out_total: 1200,
            name_warnings: vec![FailedFile {
                path: "a.txt".into(),
                reason: "differs only in case".into(),
            }],
            name_warnings_total: 1,
            missing_frames: vec![FailedFile {
                path: "scan/reel_042".into(),
                reason: "2 frames missing: 1100, 1200".into(),
            }],
            incomplete_sequences: 1,
            missing_frames_total: 2,
            ..Default::default()
        };
        assert_eq!(
            source_notes_text(&page).as_deref(),
            Some("1,200 can't be copied, 1 name clash, 2 frames missing")
        );
        let lines = source_notes_lines(&page, 2);
        let lines: Vec<&str> = lines.lines().collect();
        assert_eq!(
            lines,
            [
                "Left out at the source (1,200):",
                "latest: a link",
                "latest: a link",
                "and 1,198 more",
                "Names that differ only in upper and lower case (1):",
                "a.txt: differs only in case",
                "Sequences with missing frames (1):",
                "scan/reel_042: 2 frames missing: 1100, 1200",
            ]
        );
    }
}
