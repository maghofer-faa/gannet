//! The agent's local API: runs copy jobs (the receiver side) on behalf of
//! clients such as `gannet` and the GUI.

use std::collections::{BTreeMap, HashMap};
use std::net::{SocketAddr, TcpListener, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use gannet_api::SettingField;
use gannet_api::text::{duration, human_bytes, thousands};
use gannet_api::tonic::{self, Request, Response, Status};
use gannet_api::v1::agent_server::Agent;
use gannet_api::v1::{
    AcceptOfferRequest, DropList, DropRef, DropState, IncomingOffer, ListDropsRequest, OfferRef,
    OfferState as ApiOfferState, SendDropRequest, SentDrop,
};
use gannet_api::v1::{
    AgentInfo, AgentSettings, CancelJobResponse, ConflictPolicy as ApiConflict,
    Device as ApiDevice, DeviceAddress, DeviceList, DeviceRef, Export, ExportAudience, FailedFile,
    GetAgentInfoRequest, GetSettingsRequest, JobRef, JobRefs, JobReport as ApiJobReport, JobState,
    JobStatus, LeftOut, ListDevicesRequest, ListJobsRequest, ListJobsResponse, ListPairingsRequest,
    ListTrustedRequest, PairTarget, Pairing as ApiPairing, PairingAnswer, PairingList,
    PairingState, PauseJobResponse, RenamedFile, ResolveConflictsRequest, StartedJobs,
    SubmitJobRequest, TrustedDevice as ApiTrusted, TrustedList, UpdateSettingsResponse, Visibility,
};
use gannet_api::v1::{CheckFilesRequest, CheckPlan, CopyEnd as ApiCopyEnd, PlanCheckRequest};
use gannet_api::v1::{
    ChecksumFormat, ChecksumsPlan, PlanChecksumsRequest, QuitRequest, QuitResponse,
    SaveChecksumsRequest, SaveChecksumsUpdate, SavedChecksums,
};
use gannet_core::auth::LocalKey;
use gannet_core::checksums::check::CheckError;
use gannet_core::conflict::{Compare, ConflictPolicy};
use gannet_core::destfs::StdFs;
use gannet_core::filter::{Filter, FrameRange, Glob};
use gannet_core::journal::SqliteJournal;
use gannet_core::proto::CopyEnd;
use gannet_core::receiver::{
    DirectSink, MetaOptions, OnFinished, Progress, ReceiveConfig, ReceiveReport, Remote,
};
use gannet_core::sender::{Sender, StopListening};
use gannet_core::sources::{Several, Source};
use gannet_sys::awake::StayAwake;
use tokio_stream::wrappers::ReceiverStream;

use crate::awake::{self, Awake};
use crate::check::{self, CheckSpec, Checking, Manifest};
use crate::checksums::{self, Copied, ListNote, SaveError};
use crate::discovery::{self, Announcement, Discovery};
use crate::drops::{Drops, OfferState, SentState};
use crate::file_log::{FileLog, rate};
use crate::history::{self, JobStart, PastJob};
use crate::identity::Identity;
use crate::report::{self, FileNote, JobReport};
use crate::route;
use crate::settings::{self, AudienceGroup, AudienceSetting, Settings};
use crate::trust::{PairState, Trust};

mod lookup;
mod moves;
mod queue;
mod run;

use run::{Again, Copying, StateFiles};

/// How often `WatchJob` sends a snapshot.
const WATCH_INTERVAL: Duration = Duration::from_millis(100);
/// Write block size for destination files.
const WRITE_BLOCK: usize = 4 << 20;
/// How settings changes take effect, for GetSettings.
const ALLOWED_USERS_NOTE: &str = "Exports and the listen address apply at once; \
     allowed_users changes take effect when the agent restarts.";
/// Where a PC listens when it is made visible without a listen address.
pub const DEFAULT_LISTEN: &str = "0.0.0.0:7700";
/// Files left out of a checksum list that are named to the client.
const LEFT_OUT_TOLD: usize = 1000;

/// Files with a problem that a check's status names; ListJobFiles has all.
const CHECK_FAILED_TOLD: usize = 1000;
/// Jobs kept in the list (this run's and earlier runs').
pub const KEEP_JOBS: usize = 200;

/// Local API service. Cheap to clone.
#[derive(Debug, Clone)]
pub struct AgentService {
    inner: Arc<Inner>,
}

/// The private sender local copies read through: on 127.0.0.1 only,
/// never announced, serving each source as a drop that only its own key
/// (made for this run) may open.
#[derive(Debug)]
struct LocalSource {
    sender: Arc<Sender>,
    addr: String,
    key: Arc<LocalKey>,
    /// Sources being copied, by token, with how many jobs use each.
    drops: HashMap<String, (gannet_core::sender::DropExport, usize)>,
}

impl LocalSource {
    fn start() -> Result<Self, String> {
        let key = Arc::new(LocalKey::generate());
        let sender = Sender::new(gannet_core::sender::SenderConfig {
            key: Some(Arc::clone(&key)),
            ..Default::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        let addr = listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .to_string();
        let serving = Arc::clone(&sender);
        std::thread::Builder::new()
            .name("gannet-local".into())
            .spawn(move || {
                if let Err(e) = serving.listen(listener) {
                    eprintln!("local copies stopped: {e}");
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            sender,
            addr,
            key,
            drops: HashMap::new(),
        })
    }

    fn publish(&self) {
        self.sender.set_drops(
            self.drops
                .iter()
                .map(|(t, (d, _))| (t.clone(), d.clone()))
                .collect(),
        );
    }
}

/// The drop token of a local source: the same path, the same token, so a
/// resumed copy finds its journal.
fn local_token(source: &Source) -> String {
    use sha2::{Digest as _, Sha256};
    hex(&Sha256::digest(source_text(source, |p| p.to_string_lossy().into_owned()).as_bytes())[..16])
}

/// `source` as one text that no other source has: the path, or each name
/// and path, in the order of the names.
fn source_text(source: &Source, text: impl Fn(&Path) -> String) -> String {
    match source {
        Source::One(path) => text(path),
        Source::Several(s) => {
            let mut lines: Vec<String> = s
                .iter()
                .map(|(name, path)| format!("{name}\t{}", text(path)))
                .collect();
            lines.sort();
            lines.join("\n")
        }
    }
}

/// What a job of `source` is called in lists: its path, or the first of
/// several with how many more there are.
fn source_shown(source: &Source) -> String {
    match source.paths()[..] {
        [] => String::new(),
        [path] => display_path(path),
        [first, ref more @ ..] => format!("{} +{} more", display_path(first), more.len()),
    }
}

/// What a local copy reads: the files and folders `r` names on this PC, or
/// `None` for a copy from another one.
fn local_source_of(r: &SubmitJobRequest) -> Result<Option<Source>, Status> {
    let find = |given: &str| {
        let given = PathBuf::from(given.trim());
        if !given.is_absolute() {
            return Err(Status::invalid_argument(
                "the source must be an absolute path on the agent's machine",
            ));
        }
        let found = std::fs::canonicalize(&given).map_err(|e| {
            Status::invalid_argument(format!("cannot read {}: {e}", given.display()))
        })?;
        Ok((given, found))
    };
    match &r.local_sources[..] {
        [] if r.local_source.trim().is_empty() => Ok(None),
        [] => Ok(Some(find(&r.local_source)?.1.into())),
        _ if !r.local_source.trim().is_empty() => Err(Status::invalid_argument(
            "give either one source or several, not both",
        )),
        several => {
            let named = several
                .iter()
                .map(|given| {
                    let (given, found) = find(given)?;
                    let name = given.file_name().ok_or_else(|| {
                        Status::invalid_argument(format!(
                            "{} has no name to copy it under",
                            given.display()
                        ))
                    })?;
                    Ok((name.to_string_lossy().into_owned(), found))
                })
                .collect::<Result<Vec<_>, Status>>()?;
            Several::new(named)
                .map(|s| Some(Source::Several(s)))
                .map_err(|e| Status::invalid_argument(e.to_string()))
        }
    }
}

/// Where the sender listens, and how to stop it.
#[derive(Debug)]
struct Listening {
    addr: String,
    stop: StopListening,
    /// The accept loop, joined on stop so the port is free again.
    thread: Option<std::thread::JoinHandle<()>>,
}

/// What a device exports to this PC, as last asked.
#[derive(Debug, Clone, Default)]
struct DeviceExports {
    asked: Option<Instant>,
    asking: bool,
    /// 0 not asked yet, 1 known, 2 unreachable (as in the API).
    state: u32,
    names: Vec<String>,
    error: String,
}

/// How long a device's export list is kept before it is asked again.
const EXPORTS_FRESH: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct Inner {
    /// When each device was last seen, by fingerprint (this run).
    last_seen: Mutex<HashMap<String, u64>>,
    /// Copies from another PC that failed because it went away, and when
    /// to try them again, by job.
    retries: Mutex<HashMap<u64, Retry>>,
    /// Failed copies the user told not to try again (Cancel on a waiting
    /// copy).
    given_up: Mutex<HashMap<u64, u32>>,
    /// Files & Filters listings of files on this PC.
    previews: crate::preview::Previews,
    /// What each device exports, by its fingerprint (or address).
    exports_index: Mutex<HashMap<String, DeviceExports>>,
    /// Journals live here, one per (source, destination) pair.
    state_dir: PathBuf,
    /// This run's jobs.
    jobs: Mutex<BTreeMap<u64, Arc<Job>>>,
    /// The jobs that wait for their disk. Locked before `jobs`.
    queue: Mutex<queue::Queue>,
    /// Which targets a move to several waits for.
    moves: moves::Moves,
    /// Jobs of earlier runs, read from the state directory at start.
    history: Mutex<BTreeMap<u64, PastJob>>,
    next_id: AtomicU64,
    /// The settings file and what it holds now.
    settings_path: PathBuf,
    settings: Mutex<Settings>,
    /// The sender, when the agent listens.
    sender: Option<Arc<Sender>>,
    /// Where the sender listens now, while this PC is visible.
    listening: Mutex<Option<Listening>>,
    /// `--export` was given: the file's exports do not apply this run.
    exports_from_cli: bool,
    /// allowed_users as the file had them at start, and who that resolved to.
    allowed_at_start: Vec<String>,
    access_in_effect: Vec<String>,
    endpoint: String,
    /// Windows service name, empty in a console.
    service: String,
    /// Account this process runs as.
    account: String,
    /// Where the output goes, when it is a file.
    log_path: Option<PathBuf>,
    /// Who this agent is to people and other agents.
    identity: Option<Arc<Identity>>,
    /// Other agents on the LAN and devices added by address.
    discovery: Option<Discovery>,
    /// Trusted devices and pairings.
    trust: Option<Arc<Trust>>,
    /// Drops sent and offers got.
    drops: Option<Arc<Drops>>,
    /// PCs asked at an address who they are.
    lookups: lookup::Lookups,
    /// The address last used for a device, by fingerprint.
    routes: Mutex<HashMap<String, route::Kept>>,
    /// The links this agent last announced.
    announced_links: Mutex<route::Links>,
    /// Where local copies read from, once the first one started.
    local: Mutex<Option<LocalSource>>,
    started: Instant,
    /// The agent is stopping: jobs it cancels now write no report, so they
    /// stay interrupted and the next start continues them.
    stopping: std::sync::atomic::AtomicBool,
    /// A client asked the agent to stop.
    quit: tokio::sync::Notify,
    on_error: ErrorSink,
}

/// Where errors that need someone's attention also go (the Windows Event
/// Log, for the service), besides the job list and the log.
#[derive(Clone, Default)]
pub struct ErrorSink(Option<Arc<ErrorFn>>);

type ErrorFn = dyn Fn(&str) + Send + Sync;

impl ErrorSink {
    /// Send errors to `f`.
    pub fn new(f: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(f)))
    }

    fn report(&self, text: &str) {
        if let Some(f) = &self.0 {
            f(text);
        }
    }
}

impl std::fmt::Debug for ErrorSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "ErrorSink(set)"
        } else {
            "ErrorSink(none)"
        })
    }
}

/// Builds an [`AgentService`]: where state lives and how this run was set up.
#[derive(Debug)]
pub struct AgentBuilder {
    state_dir: PathBuf,
    settings_path: Option<PathBuf>,
    settings: Settings,
    sender: Option<Arc<Sender>>,
    listen: String,
    exports_from_cli: bool,
    endpoint: String,
    service: String,
    log_path: Option<PathBuf>,
    identity: Option<Arc<Identity>>,
    discovery: Option<Discovery>,
    trust: Option<Arc<Trust>>,
    drops: Option<Arc<Drops>>,
    access_in_effect: Vec<String>,
    on_error: ErrorSink,
}

impl AgentBuilder {
    /// Trusted devices and pairing. The sender (if any) is told who is
    /// trusted.
    pub fn trust(mut self, trust: Arc<Trust>) -> Self {
        self.trust = Some(trust);
        self
    }

    /// Drops: sending files to other PCs and offers from them. The sender
    /// (if any) serves the live drops.
    pub fn drops(mut self, drops: Arc<Drops>) -> Self {
        self.drops = Some(drops);
        self
    }

    /// This agent's identity (its key and names, for `GetAgentInfo`).
    pub fn identity(mut self, identity: Arc<Identity>) -> Self {
        self.identity = Some(identity);
        self
    }

    /// Discovery of other agents (and this one's announcement).
    pub fn discovery(mut self, discovery: Discovery) -> Self {
        self.discovery = Some(discovery);
        self
    }

    /// The agent runs as Windows service `name`, its output in `log_path`
    /// (for `GetAgentInfo`).
    pub fn service(mut self, name: impl Into<String>, log_path: PathBuf) -> Self {
        self.service = name.into();
        self.log_path = Some(log_path);
        self
    }

    /// Also send failed jobs' errors to `sink`.
    pub fn on_error(mut self, sink: ErrorSink) -> Self {
        self.on_error = sink;
        self
    }

    /// Who may use the API this run (from `gannet_api::Access::describe`).
    pub fn access_in_effect(mut self, who: Vec<String>) -> Self {
        self.access_in_effect = who;
        self
    }

    /// The settings file and its contents (default: `state/settings.toml`,
    /// empty settings).
    pub fn settings(mut self, path: PathBuf, settings: Settings) -> Self {
        self.settings_path = Some(path);
        self.settings = settings;
        self
    }

    /// The sender and the address it already listens on (empty: it does
    /// not listen yet; [`AgentService::start_listening`] starts it). Export changes
    /// apply to it at once.
    pub fn sender(mut self, sender: Arc<Sender>, listen: String) -> Self {
        self.sender = Some(sender);
        self.listen = listen;
        self
    }

    /// Exports come from the command line this run: saving settings does not
    /// change them until the agent restarts without `--export`.
    pub fn exports_from_cli(mut self, from_cli: bool) -> Self {
        self.exports_from_cli = from_cli;
        self
    }

    /// The local API endpoint, for `GetAgentInfo`.
    pub fn endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    /// Load the earlier runs' jobs and build the service.
    pub fn build(self) -> AgentService {
        let jobs_dir = self.state_dir.join("jobs");
        let past = history::load(&jobs_dir, KEEP_JOBS);
        let mut history = BTreeMap::new();
        for (ix, mut job) in past.into_iter().enumerate() {
            let id = ix as u64 + 1;
            job.status.id = id;
            history.insert(id, job);
        }
        let next_id = history.len() as u64 + 1;
        if let (Some(trust), Some(sender)) = (&self.trust, &self.sender) {
            trust.attach_sender(sender);
        }
        if let (Some(drops), Some(sender)) = (&self.drops, &self.sender) {
            drops.attach_sender(sender);
        }
        if let Some(sender) = &self.sender
            && !self.exports_from_cli
        {
            sender.set_audiences(settings::resolve_audiences(
                &self.settings.exports,
                &self.settings.audiences,
            ));
        }
        let service = AgentService {
            inner: Arc::new(Inner {
                settings_path: self
                    .settings_path
                    .unwrap_or_else(|| self.state_dir.join(settings::FILE_NAME)),
                state_dir: self.state_dir,
                jobs: Mutex::new(BTreeMap::new()),
                queue: Mutex::default(),
                moves: moves::Moves::load(&jobs_dir),
                exports_index: Mutex::new(HashMap::new()),
                previews: Default::default(),
                retries: Mutex::new(HashMap::new()),
                given_up: Mutex::new(Default::default()),
                last_seen: Mutex::new(HashMap::new()),
                lookups: Default::default(),
                history: Mutex::new(history),
                next_id: AtomicU64::new(next_id),
                allowed_at_start: self.settings.allowed_users.clone(),
                access_in_effect: self.access_in_effect,
                settings: Mutex::new(self.settings),
                sender: self.sender,
                listening: Mutex::new((!self.listen.is_empty()).then(|| Listening {
                    addr: self.listen,
                    stop: StopListening::default(),
                    thread: None,
                })),
                exports_from_cli: self.exports_from_cli,
                endpoint: self.endpoint,
                service: self.service,
                account: current_account(),
                log_path: self.log_path,
                identity: self.identity,
                discovery: self.discovery,
                trust: self.trust,
                drops: self.drops,
                routes: Mutex::default(),
                announced_links: Mutex::default(),
                local: Mutex::new(None),
                started: Instant::now(),
                stopping: std::sync::atomic::AtomicBool::new(false),
                quit: tokio::sync::Notify::new(),
                on_error: self.on_error,
            }),
        };
        service.name_changed();
        service.encrypt_changed();
        {
            // Copies whose sending PC went away are tried again.
            let weak = Arc::downgrade(&service.inner);
            let _ = std::thread::Builder::new()
                .name("gannet-retry".into())
                .spawn(move || {
                    for tick in 1u64.. {
                        std::thread::sleep(RETRY_TICK);
                        let Some(inner) = weak.upgrade() else {
                            break;
                        };
                        let service = AgentService { inner };
                        service.retry_lost_copies();
                        if tick.is_multiple_of(LINKS_TICKS) {
                            service.announce_changed_links();
                            service.remember_addresses();
                        }
                    }
                });
        }
        {
            let weak = Arc::downgrade(&service.inner);
            let _ = std::thread::Builder::new()
                .name("gannet-awake".into())
                .spawn(move || {
                    let mut awake = Awake::new(|| StayAwake::new("gannet is copying files"));
                    while let Some(inner) = weak.upgrade() {
                        let service = AgentService { inner };
                        let wanted = service.keeps_awake() && service.is_copying();
                        drop(service);
                        if let Some(e) = awake.set(wanted, SystemTime::now()) {
                            eprintln!(
                                "cannot keep this PC awake while files are copied \
                                 (it may go to sleep during a copy): {e}"
                            );
                        }
                        std::thread::sleep(awake::TICK);
                    }
                });
        }
        if let Some(drops) = &service.inner.drops {
            // Weak: the drops live inside the service.
            let weak = Arc::downgrade(&service.inner);
            drops.on_offer(move |id| {
                if let Some(inner) = weak.upgrade() {
                    AgentService { inner }.offer_arrived(id);
                }
            });
        }
        service
    }
}

/// How often failed copies are looked at for another try.
const RETRY_TICK: Duration = Duration::from_secs(1);
/// After so many of those, whether this PC's links are still as announced.
const LINKS_TICKS: u64 = 10;
/// How long after the agent's start a copy waits for its PC to show up on
/// the network: before that, only the address it was started with is known.
const FIND_FOR: Duration = Duration::from_secs(4);
/// Waits between tries: 5 s, 10 s, 20 s, 40 s, then each minute.
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_MOST: Duration = Duration::from_secs(60);
/// Tries before giving up (about an hour).
const RETRY_LIMIT: u32 = 64;

/// The next try of a copy whose sending PC went away.
#[derive(Debug, Clone, Copy)]
struct Retry {
    at: Instant,
    /// Tries made so far.
    tries: u32,
}

#[derive(Debug)]
struct Job {
    id: u64,
    key: String,
    from: String,
    source: String,
    dest: String,
    /// The folder the files land in (that of the files, for a check).
    folder: PathBuf,
    /// When the copy started running (when it was submitted, while queued).
    started: Mutex<Instant>,
    started_at: SystemTime,
    progress: Arc<Progress>,
    /// The destination disk, for a local copy: one copy per disk runs at a
    /// time, the others wait in submission order.
    disk: Option<String>,
    /// A local copy: what it reads, offered to it by [`LocalSource`].
    served: Option<Source>,
    /// A check of files, not a copy.
    check: Option<Checking>,
    /// The first files a check found something wrong with.
    check_failed: Mutex<Vec<FailedFile>>,
    /// It waits in the queue for its disk.
    queued: std::sync::atomic::AtomicBool,
    /// Pause was asked: the job ends as paused, not cancelled.
    pausing: std::sync::atomic::AtomicBool,
    /// A move, once its originals were dealt with.
    moved: Mutex<Option<crate::moving::Moved>>,
    /// The checksum list it saves at its end.
    list: Mutex<Option<ListNote>>,
    /// What happened to the job, oldest first.
    log: Mutex<Vec<crate::report::LogNote>>,
    /// What the log says about its files.
    file_log: Mutex<FileLog>,
    /// The report file, once written.
    report_path: Mutex<Option<String>>,
    /// The job's filter as text, for the report (empty: every file).
    filter: String,
    on_conflict: ConflictPolicy,
    /// The request that started this job (`ResolveConflicts` runs it again).
    request: SubmitJobRequest,
    /// The sender's address this run used, once chosen.
    reached: Mutex<Option<SocketAddr>>,
    outcome: Mutex<Option<Outcome>>,
    /// Elapsed milliseconds when the job ended (0 while running).
    ended_ms: AtomicU64,
}

#[derive(Debug, Clone)]
enum Outcome {
    Done(Box<ReceiveReport>),
    /// A check came to its end, whatever it found.
    Checked,
    Failed {
        why: String,
        /// Whether trying again later can help.
        again: Again,
    },
    Cancelled,
    /// Stopped by Pause; Resume continues it. Never resumed by itself.
    Paused,
}

impl Outcome {
    /// What the PC it copied from is told about it. `None` if the connection
    /// was lost: that PC can't be reached, and the copy is tried again.
    fn told(&self) -> Option<CopyEnd> {
        Some(match self {
            Outcome::Failed {
                again: Again::Sender,
                ..
            } => return None,
            Outcome::Done(r) if nothing_delivered(r).is_some() => CopyEnd::Failed,
            Outcome::Done(r) if !r.conflicts.is_empty() => CopyEnd::Unfinished,
            Outcome::Done(r) => match (r.failed.len() + r.flagged.len()) as u64 {
                0 => CopyEnd::Done,
                n => CopyEnd::Problems(n),
            },
            Outcome::Failed { .. } => CopyEnd::Failed,
            Outcome::Checked | Outcome::Cancelled | Outcome::Paused => CopyEnd::Unfinished,
        })
    }

    /// Why the job counts as failed, if it does: it broke off, or it ran to
    /// its end without delivering a single file. (One that delivered some
    /// is done, and names the files that failed.)
    fn failure(&self) -> Option<String> {
        match self {
            Outcome::Failed { why, .. } => Some(why.clone()),
            Outcome::Done(r) => nothing_delivered(r),
            Outcome::Checked | Outcome::Cancelled | Outcome::Paused => None,
        }
    }
}

fn nothing_delivered(r: &ReceiveReport) -> Option<String> {
    let (path, why) = r.failed.first()?;
    let there = r.verified + r.skipped + (r.kept.len() + r.conflicts.len()) as u64;
    if there > 0 {
        return None;
    }
    Some(match r.failed.len() + r.flagged.len() {
        1 => format!("{path} could not be copied: {why}"),
        n => format!("none of the {n} files could be copied; the first, {path}: {why}"),
    })
}

/// How the log starts a line about an entry that the scan left out.
const LEFT_OUT: &str = "Left out at the source";

/// Most log lines kept for one job. Lines about its files stay well below
/// (see [`FileLog`]), so that its end is always told.
const LOG_MAX: usize = 400;

impl Job {
    /// The address of the PC it copies from: the one used, else as given.
    fn sender_addr(&self) -> Option<SocketAddr> {
        let used = *lock(&self.reached);
        used.or_else(|| resolve(&self.from).ok())
    }

    /// Add a line to the job's log.
    fn note(&self, level: &str, text: impl Into<String>) {
        let mut log = lock(&self.log);
        if log.len() >= LOG_MAX {
            return;
        }
        log.push(crate::report::LogNote {
            unix_ms: u64::try_from(
                SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
            )
            .unwrap_or(u64::MAX),
            level: level.to_owned(),
            text: text.into(),
        });
    }

    /// Note how the job ended, after `elapsed` ms.
    fn note_end(&self, outcome: &Outcome, elapsed: u64) {
        let rest = lock(&self.file_log).rest();
        if let Some(line) = rest {
            self.note("info", line);
        }
        let took = duration(elapsed);
        match outcome {
            Outcome::Done(r) => {
                for (path, why) in r.failed.iter().take(50) {
                    self.note("error", format!("{path} failed: {why}"));
                }
                for (path, why) in r.flagged.iter().take(50) {
                    self.note("warn", format!("{path} changed during the copy: {why}"));
                }
                self.note_issues(r);
                if !r.conflicts.is_empty() {
                    self.note(
                        "warn",
                        format!(
                            "{} files exist at the destination and differ; waiting for a decision",
                            r.conflicts.len()
                        ),
                    );
                }
                if !r.empty_dirs.is_empty() {
                    self.note(
                        "info",
                        format!(
                            "Empty folders created or already there: {}",
                            thousands(r.empty_dirs.len() as u64)
                        ),
                    );
                }
                if r.empty_dirs_untold {
                    self.note(
                        "info",
                        "The other PC has an older gannet, which does not tell about empty \
                         folders. If there are any, they were not copied",
                    );
                }
                let moved = lock(&self.moved).clone();
                if let Some(m) = moved {
                    self.note(
                        if m.left.is_empty() { "info" } else { "warn" },
                        moves::told(&m),
                    );
                }
                let mut end = format!(
                    "Finished in {took}: {} verified, {} skipped, {} failed",
                    thousands(r.verified),
                    thousands(r.skipped),
                    thousands(r.failed.len() as u64)
                );
                // Making the checksum list copies nothing.
                let list = lock(&self.list).as_ref().map_or(0, |l| l.took_ms);
                let copied_in = elapsed.saturating_sub(list);
                if r.bytes > 0 && copied_in >= 1000 {
                    end += &format!(
                        " · {} at {}/s on average",
                        human_bytes(r.bytes),
                        human_bytes(rate(r.bytes, copied_in))
                    );
                }
                self.note(
                    if r.failed.is_empty() && r.flagged.is_empty() {
                        "info"
                    } else {
                        "warn"
                    },
                    end,
                );
            }
            Outcome::Checked => self.note_checked(&took, elapsed),
            Outcome::Failed { why, .. } => {
                self.note("error", format!("Failed after {took}: {why}"));
            }
            Outcome::Cancelled => self.note("warn", format!("Cancelled after {took}")),
            Outcome::Paused => self.note("info", format!("Paused after {took}")),
        }
    }

    /// Note what the source has but the copy left out, names that may not get
    /// along, and frames the source lacks.
    fn note_issues(&self, r: &ReceiveReport) {
        let i = &r.issues;
        for i in i.left_out.iter().take(20) {
            self.note("warn", format!("{LEFT_OUT}: {} ({})", i.path, i.reason));
        }
        let more = r.sender_skipped.saturating_sub(20);
        if more > 0 && !i.left_out.is_empty() {
            self.note("warn", format!("{LEFT_OUT}: {} more", thousands(more)));
        }
        for i in i.warnings.iter().take(10) {
            self.note("warn", format!("{} {}", i.path, i.reason));
        }
        let more = i.warnings_total.saturating_sub(10);
        if more > 0 {
            self.note(
                "warn",
                format!(
                    "{} more names that differ only in upper and lower case",
                    thousands(more)
                ),
            );
        }
        for i in r.missing_frames.named.iter().take(20) {
            self.note("warn", format!("{}: {}", i.path, i.reason));
        }
        let more = r.missing_frames.sequences.saturating_sub(20);
        if more > 0 {
            self.note(
                "warn",
                format!("{} more sequences lack frames", thousands(more)),
            );
        }
        if r.sender_skipped > 0 && i.left_out.is_empty() {
            self.note(
                "warn",
                format!(
                    "{LEFT_OUT}: {} entries (links, unreadable files or names that do not work \
                     everywhere). The other PC has an older gannet, which does not name them",
                    thousands(r.sender_skipped)
                ),
            );
        }
    }

    /// Note what a check found.
    fn note_checked(&self, took: &str, elapsed: u64) {
        let Some(check) = &self.check else { return };
        for f in check_problems(check, 50) {
            self.note("error", format!("{}: {}", f.path, f.reason));
        }
        let n = check.note();
        if n.unlisted > 0 {
            self.note(
                "info",
                format!(
                    "Files in the folder that are not in the list: {}{}",
                    if n.unlisted_more { "more than " } else { "" },
                    thousands(n.unlisted)
                ),
            );
        }
        let bytes = self.progress.bytes_done.load(Ordering::Relaxed);
        let mut end = format!(
            "Finished in {took}: {} OK, {} changed, {} missing, {} unreadable, {} not checked",
            thousands(n.ok),
            thousands(n.changed),
            thousands(n.missing),
            thousands(n.unreadable),
            thousands(n.not_checked)
        );
        if bytes > 0 && elapsed >= 1000 {
            end += &format!(
                " · {} at {}/s on average",
                human_bytes(bytes),
                human_bytes(rate(bytes, elapsed))
            );
        }
        self.note(if n.problems() == 0 { "info" } else { "error" }, end);
    }

    /// It broke off because the other PC went away, or one target of several
    /// did or is full, and is to be tried again by itself (unless it was
    /// given up). `None` if not.
    fn was_lost(&self) -> Option<Again> {
        let Some(Outcome::Failed { again, .. }) = &*lock(&self.outcome) else {
            return None;
        };
        let can_help = match again {
            Again::No => false,
            Again::Sender => !self.from.is_empty(),
            // The user sees to the only target of a copy.
            Again::Target | Again::Room(_) => !self.request.group.is_empty(),
        };
        (can_help && self.request.auto_resume != Some(false)).then_some(*again)
    }

    /// Not ended yet: running or queued.
    fn is_running(&self) -> bool {
        lock(&self.outcome).is_none()
    }

    fn is_queued(&self) -> bool {
        self.queued.load(Ordering::Relaxed)
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(lock(&self.started).elapsed().as_millis())
            .unwrap_or(u64::MAX)
            .max(1)
    }

    fn status(&self) -> JobStatus {
        let p = &self.progress;
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        // Taken one after the other: a lock taken inside the struct below
        // is held until all of it is made, and `report` takes them too.
        let report_path = lock(&self.report_path).clone().unwrap_or_default();
        let log = lock(&self.log).iter().cloned().map(Into::into).collect();
        let checksum_list = lock(&self.list).clone().map(Into::into);
        let mut s = JobStatus {
            id: self.id,
            state: JobState::Running as i32,
            from: self.from.clone(),
            source: self.source.clone(),
            dest: self.dest.clone(),
            files_total: get(&p.files_total),
            bytes_total: get(&p.bytes_total),
            files_done: get(&p.files_done),
            bytes_done: get(&p.bytes_done),
            bytes_skipped: get(&p.bytes_skipped),
            files_failed: get(&p.files_failed),
            bytes_to_read_back: get(&p.bytes_to_read_back),
            bytes_read_back: get(&p.bytes_read_back),
            streams: u32::try_from(get(&p.streams)).unwrap_or(u32::MAX),
            sets_pace: self.is_running() && p.sets_pace.load(Ordering::Relaxed),
            elapsed_ms: match self.ended_ms.load(Ordering::Relaxed) {
                0 => self.elapsed_ms(),
                ended => ended,
            },
            report_path,
            started_unix: report::unix_secs(self.started_at),
            request: self.check.is_none().then(|| self.request.clone()),
            log,
            current_files: match self.check.as_ref().map(Checking::live) {
                None => p.current_files(),
                Some(check) => check.map(|c| c.current_files()).unwrap_or_default(),
            },
            check: self.check.as_ref().map(|c| c.note().into()),
            checksum_list,
            ..Default::default()
        };
        match lock(&self.outcome).clone() {
            None if self.is_queued() => {
                s.state = JobState::Queued as i32;
                s.elapsed_ms = 0;
            }
            None => {}
            Some(Outcome::Checked) => {
                s.state = JobState::Done as i32;
                s.failed = lock(&self.check_failed).clone();
            }
            Some(Outcome::Done(r)) => {
                s.state = JobState::Done as i32;
                if let Some(why) = nothing_delivered(&r) {
                    s.state = JobState::Failed as i32;
                    s.error = why;
                }
                s.verified = r.verified;
                s.skipped = r.skipped;
                s.empty_folders = r.empty_dirs.len() as u64;
                s.sender_skipped = r.sender_skipped;
                s.left_out = report::named(&r.issues.left_out);
                s.name_warnings = report::named(&r.issues.warnings);
                s.name_warnings_total = r.issues.warnings_total;
                s.missing_frames = report::named(&r.missing_frames.named);
                s.incomplete_sequences = r.missing_frames.sequences;
                s.missing_frames_total = r.missing_frames.frames;
                s.filtered = r.filtered;
                s.identical = r.identical;
                s.conflict_files = r
                    .conflict_details
                    .iter()
                    .map(|d| crate::report::ConflictNote::from(d).into())
                    .collect();
                s.conflicts = r.conflicts;
                s.compared_by_hash = r.compared_by_hash;
                s.kept = r.kept;
                s.renamed = r
                    .renamed
                    .into_iter()
                    .map(|(path, new_path)| RenamedFile { path, new_path })
                    .collect();
                let files = |v: Vec<(String, String)>| {
                    v.into_iter()
                        .map(|(path, reason)| FailedFile { path, reason })
                        .collect()
                };
                s.failed = files(r.failed);
                s.flagged = files(r.flagged);
            }
            Some(Outcome::Failed { why, .. }) => {
                s.state = JobState::Failed as i32;
                s.error = why;
            }
            Some(Outcome::Cancelled) => s.state = JobState::Cancelled as i32,
            Some(Outcome::Paused) => s.state = JobState::Paused as i32,
        }
        if let Some(m) = &*lock(&self.moved) {
            s.moved = m.deleted;
            s.not_moved = moves::named(m);
        }
        s
    }
}

impl Job {
    /// The report file contents for a job that ended with `outcome`.
    fn report(&self, outcome: &Outcome, elapsed_ms: u64) -> JobReport {
        let notes = |v: &[(String, String)]| {
            v.iter()
                .map(|(path, reason)| FileNote {
                    path: path.clone(),
                    reason: reason.clone(),
                })
                .collect()
        };
        // Before the struct, for the same reason as in `status`.
        let checksum_list = lock(&self.list).clone();
        let log = lock(&self.log).clone();
        let mut r = JobReport {
            version: report::REPORT_VERSION,
            job: self.id,
            from: self.from.clone(),
            source: self.source.clone(),
            dest: self.dest.clone(),
            state: "done",
            error: String::new(),
            started_unix: report::unix_secs(self.started_at),
            elapsed_ms,
            files_done: self.progress.files_done.load(Ordering::Relaxed),
            files_total: self.progress.files_total.load(Ordering::Relaxed),
            verified: 0,
            skipped: 0,
            bytes: 0,
            bytes_total: self.progress.bytes_total.load(Ordering::Relaxed),
            bytes_done: self.progress.bytes_done.load(Ordering::Relaxed),
            flagged: Vec::new(),
            failed: Vec::new(),
            empty_folders: 0,
            sender_skipped: 0,
            left_out: Vec::new(),
            name_warnings: Vec::new(),
            name_warnings_total: 0,
            missing_frames: Vec::new(),
            incomplete_sequences: 0,
            missing_frames_total: 0,
            filtered: 0,
            filter: self.filter.clone(),
            on_conflict: self.on_conflict.name(),
            identical: 0,
            kept: Vec::new(),
            renamed: Vec::new(),
            conflicts: Vec::new(),
            compare: if self.request.compare_hash {
                "hash"
            } else {
                "metadata"
            },
            compared_by_hash: 0,
            resumed: 0,
            verify: if self.request.verify_read_back {
                "read-back"
            } else {
                "stream"
            },
            read_back: 0,
            metadata: [
                (true, "mtime"),
                (self.request.keep_created, "created"),
                (self.request.keep_attributes, "attributes"),
            ]
            .into_iter()
            .filter_map(|(on, name)| on.then_some(name))
            .collect(),
            moved: None,
            not_moved: Vec::new(),
            checksum_list,
            conflict_files: Vec::new(),
            log,
            check: self.check.as_ref().map(Checking::note),
        };
        if let Some(m) = &*lock(&self.moved) {
            r.moved = Some(m.deleted);
            r.not_moved = notes(&m.left);
        }
        match outcome {
            Outcome::Checked => {
                r.failed = lock(&self.check_failed)
                    .iter()
                    .map(|f| FileNote {
                        path: f.path.clone(),
                        reason: f.reason.clone(),
                    })
                    .collect();
            }
            Outcome::Done(d) => {
                if let Some(why) = nothing_delivered(d) {
                    r.state = "failed";
                    r.error = why;
                }
                r.verified = d.verified;
                r.skipped = d.skipped;
                r.bytes = d.bytes;
                r.flagged = notes(&d.flagged);
                r.failed = notes(&d.failed);
                r.empty_folders = d.empty_dirs.len() as u64;
                r.sender_skipped = d.sender_skipped;
                r.left_out = d.issues.left_out.iter().map(Into::into).collect();
                r.name_warnings = d.issues.warnings.iter().map(Into::into).collect();
                r.name_warnings_total = d.issues.warnings_total;
                r.missing_frames = d.missing_frames.named.iter().map(Into::into).collect();
                r.incomplete_sequences = d.missing_frames.sequences;
                r.missing_frames_total = d.missing_frames.frames;
                r.filtered = d.filtered;
                r.identical = d.identical;
                r.conflicts = d.conflicts.clone();
                r.conflict_files = d.conflict_details.iter().map(Into::into).collect();
                r.compared_by_hash = d.compared_by_hash;
                r.resumed = d.resumed;
                r.read_back = d.read_back;
                r.kept = d.kept.clone();
                r.renamed = d
                    .renamed
                    .iter()
                    .map(|(path, new_path)| report::RenamedNote {
                        path: path.clone(),
                        new_path: new_path.clone(),
                    })
                    .collect();
            }
            Outcome::Failed { why, .. } => {
                r.state = "failed";
                r.error = why.clone();
            }
            Outcome::Cancelled => r.state = "cancelled",
            Outcome::Paused => r.state = "paused",
        }
        r
    }
}

/// The first `most` files `check` found something wrong with.
fn check_problems(check: &Checking, most: usize) -> Vec<FailedFile> {
    let rows = check.live().map(|c| c.page(0, most, true).0);
    (rows.unwrap_or_default().into_iter())
        .map(|r| FailedFile {
            path: r.path,
            reason: r.note,
        })
        .collect()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl AgentService {
    /// Service keeping job journals under `state_dir`, with no sender and
    /// the settings file at `state_dir/settings.toml`.
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self::builder(state_dir).build()
    }

    /// Start building a service keeping its state under `state_dir`.
    pub fn builder(state_dir: impl Into<PathBuf>) -> AgentBuilder {
        AgentBuilder {
            state_dir: state_dir.into(),
            settings_path: None,
            settings: Settings::default(),
            sender: None,
            listen: String::new(),
            exports_from_cli: false,
            endpoint: String::new(),
            service: String::new(),
            log_path: None,
            identity: None,
            discovery: None,
            trust: None,
            drops: None,
            access_in_effect: Vec::new(),
            on_error: ErrorSink::default(),
        }
    }

    /// Announce this agent on the LAN while it listens, under its current
    /// name; a no-op without discovery, identity or sender. Returns why it
    /// could not announce, if it tried and failed.
    pub fn announce(&self) -> Option<String> {
        let i = &self.inner;
        let (Some(discovery), Some(identity), Some(_)) = (&i.discovery, &i.identity, &i.sender)
        else {
            return None;
        };
        let listen = self.listen_addr().parse::<SocketAddr>().ok()?;
        let links = links_of(listen);
        (*lock(&i.announced_links)).clone_from(&links);
        let me = Announcement {
            links,
            fingerprint: identity.fingerprint_hex(),
            words: identity.words(),
            name: self.device_name(),
            os: discovery::this_os().to_owned(),
            protocol: gannet_core::proto::PROTO_VERSION,
        };
        discovery.announce(listen, &me).err()
    }

    /// Announce again when an address is new or its link got faster or
    /// slower (another port, another cable). One that went away needs no
    /// word: it is no longer announced as an address either.
    fn announce_changed_links(&self) {
        let discovery = self.inner.discovery.as_ref();
        if !discovery.is_some_and(Discovery::is_announcing) {
            return;
        }
        let Ok(listen) = self.listen_addr().parse() else {
            return;
        };
        let now = links_of(listen);
        let said = lock(&self.inner.announced_links).clone();
        if now.iter().any(|(ip, mbit)| said.get(ip) != Some(mbit)) {
            self.announce();
        }
    }

    /// The ways to the device with this fingerprint, fastest first; `from`
    /// is one of its addresses. Only `from` when no device is given.
    fn ways_to(&self, from: &str, device: &str) -> Result<Vec<route::Way>, String> {
        let known = || {
            let discovery = self.inner.discovery.as_ref()?;
            discovery.devices().into_iter().find(|d| {
                (d.announced.as_ref()).is_some_and(|a| a.fingerprint.eq_ignore_ascii_case(device))
            })
        };
        let found = (!device.is_empty()).then(known).flatten();
        let mut addresses: Vec<SocketAddr> = Vec::new();
        let mut links = route::Links::new();
        if let Some(d) = found {
            addresses.extend(
                d.addresses
                    .iter()
                    .filter_map(|a| a.parse::<SocketAddr>().ok()),
            );
            links = d.announced.map(|a| a.links).unwrap_or_default();
        }
        if addresses.is_empty() {
            // Not there now, as far as known: where it was before.
            addresses.extend(
                (self.inner.trust.iter())
                    .flat_map(|t| t.addresses(device))
                    .filter_map(|a| a.parse::<SocketAddr>().ok()),
            );
        }
        match resolve(from) {
            Ok(addr) => addresses.push(addr),
            Err(why) if addresses.is_empty() => return Err(why),
            Err(_) => {}
        }
        let adapters = gannet_sys::net::adapters().unwrap_or_default();
        let local_to = gannet_sys::net::local_address_to;
        Ok(route::ways(&addresses, &links, &adapters, local_to))
    }

    /// Choose the address to reach a PC at. `device` is its fingerprint
    /// when it was picked from the device list: then its fastest address
    /// where that very PC answers. Without, `from` as it is. `say` hears
    /// what is tried and used; `stop` ends the trying.
    fn reach(
        &self,
        from: &str,
        device: &str,
        say: &dyn Fn(String),
        stop: &dyn Fn() -> bool,
    ) -> Result<SocketAddr, String> {
        let cfg = gannet_core::receiver::browse::BrowseConfig {
            connect_timeout: route::TRY_FOR,
            answer_timeout: route::TRY_FOR * 2,
            ..self.browse_config(device)
        };
        let used = route::first_that_answers(
            self.ways_to(from, device)?,
            |way| {
                if stop() {
                    return Err("stopped".into());
                }
                gannet_core::receiver::browse::identify(way.addr, &cfg)
                    .map(drop)
                    .map_err(|e| e.to_string())
            },
            |way, why| {
                if !stop() {
                    say(format!("Not reached at {way}: {why}"));
                }
            },
        );
        match used {
            Some(way) => {
                say(format!("Connecting to {way}"));
                if !device.is_empty() {
                    let kept = route::Kept {
                        addr: way.addr,
                        at: Instant::now(),
                    };
                    lock(&self.inner.routes).insert(device.to_owned(), kept);
                }
                Ok(way.addr)
            }
            // Nobody answered in the short time: once more with all of it,
            // at the address the copy was started with.
            None => resolve(from),
        }
    }

    /// [`Self::reach`] for a question: the address that worked a moment ago
    /// is taken again. Also says whether it was.
    fn reach_again(&self, from: &str, device: &str) -> Result<(SocketAddr, bool), String> {
        let kept = lock(&self.inner.routes)
            .get(device)
            .filter(|k| k.at.elapsed() < route::KEEP_FOR)
            .map(|k| k.addr);
        match kept {
            Some(addr) => Ok((addr, true)),
            None => Ok((self.reach(from, device, &|_| {}, &|| false)?, false)),
        }
    }

    /// Ask a PC something, at its fastest address. When the one used a
    /// moment ago fails, the choice is made again.
    fn ask_peer<T>(
        &self,
        from: &str,
        device: &str,
        cfg: &gannet_core::receiver::browse::BrowseConfig,
        ask: impl Fn(
            SocketAddr,
            &gannet_core::receiver::browse::BrowseConfig,
        ) -> gannet_core::error::Result<T>,
    ) -> gannet_core::error::Result<T> {
        let net = gannet_core::error::Error::Network;
        let (addr, again) = self.reach_again(from, device).map_err(net)?;
        let answer = ask(addr, cfg);
        if answer.is_err() {
            lock(&self.inner.routes).remove(device);
        }
        match answer {
            Err(_) if again => ask(self.reach_again(from, device).map_err(net)?.0, cfg),
            answer => answer,
        }
    }

    fn device_list(&self) -> Result<DeviceList, Status> {
        let Some(discovery) = &self.inner.discovery else {
            return Ok(DeviceList {
                discovery_error: "this agent does not look for devices".into(),
                ..Default::default()
            });
        };
        self.look_up();
        Ok(DeviceList {
            devices: discovery
                .devices()
                .iter()
                .map(|d| ApiDevice {
                    name: discovery::display_name(d),
                    words: d
                        .announced
                        .as_ref()
                        .map(|a| a.words.clone())
                        .unwrap_or_default(),
                    fingerprint: d
                        .announced
                        .as_ref()
                        .map(|a| a.fingerprint.clone())
                        .unwrap_or_default(),
                    addresses: d.addresses.clone(),
                    protocol_version: d.announced.as_ref().map_or(0, |a| a.protocol),
                    os: d
                        .announced
                        .as_ref()
                        .map(|a| a.os.clone())
                        .unwrap_or_default(),
                    discovered: d.discovered,
                    answers: d.answers,
                    added: d.added.is_some(),
                    added_address: d.added.clone().unwrap_or_default(),
                    last_seen_unix: d.last_seen_unix,
                    trusted: d
                        .announced
                        .as_ref()
                        .and_then(|a| gannet_api::identity::parse_fingerprint(&a.fingerprint))
                        .is_some_and(|fp| self.is_trusted(&fp)),
                    ..Default::default()
                })
                .map(|mut d| {
                    self.fill_exports(&mut d);
                    if !d.fingerprint.is_empty() && d.last_seen_unix > 0 {
                        let mut seen = lock(&self.inner.last_seen);
                        let at = seen.entry(d.fingerprint.clone()).or_default();
                        *at = (*at).max(d.last_seen_unix);
                    }
                    d
                })
                .collect(),
            announcing: discovery.is_announcing(),
            discovery_error: discovery.error().unwrap_or_default(),
        })
    }

    /// What `d` exports to this PC, as last asked; asks again in the
    /// background when that is old (only devices that can be reached).
    fn fill_exports(&self, d: &mut ApiDevice) {
        let Some(address) = d.addresses.first().cloned() else {
            return;
        };
        let key = if d.fingerprint.is_empty() {
            address.clone()
        } else {
            d.fingerprint.clone()
        };
        let mut index = lock(&self.inner.exports_index);
        let entry = index.entry(key.clone()).or_default();
        d.exports = entry.names.clone();
        d.exports_state = entry.state;
        d.exports_error = entry.error.clone();
        let stale = entry.asked.is_none_or(|at| at.elapsed() >= EXPORTS_FRESH);
        if !stale || entry.asking || !(d.discovered || d.answers || d.added) {
            return;
        }
        entry.asking = true;
        drop(index);
        let inner = Arc::clone(&self.inner);
        let cfg = gannet_core::receiver::browse::BrowseConfig {
            connect_timeout: Duration::from_secs(2),
            answer_timeout: Duration::from_secs(5),
            ..self.browse_config(&d.fingerprint)
        };
        let device = d.fingerprint.clone();
        let _ = std::thread::Builder::new()
            .name("gannet-exports".into())
            .spawn(move || {
                let service = AgentService { inner };
                let answer = service
                    .ask_peer(&address, &device, &cfg, |addr, cfg| {
                        gannet_core::receiver::browse::list_exports(addr, cfg)
                    })
                    .map_err(|e| e.to_string());
                let inner = service.inner;
                let mut index = lock(&inner.exports_index);
                let entry = index.entry(key).or_default();
                entry.asking = false;
                entry.asked = Some(Instant::now());
                match answer {
                    Ok(names) => {
                        entry.state = 1;
                        entry.names = names;
                        entry.error.clear();
                    }
                    Err(e) => {
                        entry.state = 2;
                        entry.names.clear();
                        entry.error = e;
                    }
                }
            });
    }

    /// Where this PC listens now; empty while it is not visible.
    pub fn listen_addr(&self) -> String {
        lock(&self.inner.listening)
            .as_ref()
            .map(|l| l.addr.clone())
            .unwrap_or_default()
    }

    /// Start listening for receivers on `addr` (this PC becomes visible
    /// and announces itself). Returns the address bound.
    pub fn start_listening(&self, addr: &str) -> Result<String, String> {
        let Some(sender) = self.inner.sender.clone() else {
            return Err("this agent has no sender".into());
        };
        let listener = TcpListener::bind(addr).map_err(|e| e.to_string())?;
        let bound = listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .to_string();
        let stop = StopListening::default();
        let thread_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name("gannet-sender".into())
            .spawn(move || {
                if let Err(e) = sender.listen_until(listener, &thread_stop) {
                    eprintln!("sender stopped: {e}");
                }
            })
            .map_err(|e| e.to_string())?;
        *lock(&self.inner.listening) = Some(Listening {
            addr: bound.clone(),
            stop,
            thread: Some(thread),
        });
        if let Some(why) = self.announce() {
            eprintln!("not announced on the network: {why}");
        }
        Ok(bound)
    }

    /// Stop listening (this PC is no longer visible). Copies receivers
    /// already started carry on; new ones cannot connect.
    pub fn stop_listening(&self) {
        let stopped = lock(&self.inner.listening).take();
        if let Some(l) = stopped {
            l.stop.stop();
            if let Some(t) = l.thread {
                let _ = t.join();
            }
        }
        if let Some(d) = &self.inner.discovery {
            d.withdraw();
        }
    }

    /// Whether files are copied to or from this PC, or checked, right now.
    /// Copies that wait (queued, paused, or for a PC that went away) are
    /// not.
    pub fn is_copying(&self) -> bool {
        let jobs = lock(&self.inner.jobs);
        jobs.values().any(|j| j.is_running() && !j.is_queued())
            || self.inner.sender.as_ref().is_some_and(|s| s.is_sending())
    }

    /// Whether the PC is kept awake while that is so.
    fn keeps_awake(&self) -> bool {
        lock(&self.inner.settings).keep_awake != Some(false)
    }

    /// Whether this PC trusts `fp`.
    fn is_trusted(&self, fp: &[u8; 32]) -> bool {
        self.inner.trust.as_ref().is_some_and(|t| t.is_trusted(fp))
    }

    /// This agent's key for signing connections.
    fn signing_key(&self) -> Option<Arc<LocalKey>> {
        self.inner.identity.as_ref().map(|i| i.signing_key())
    }

    /// What a preview request lists: files here, or another PC's folder.
    #[allow(clippy::result_large_err)]
    fn preview_source(
        &self,
        sources: &[String],
        from: &str,
        device: &str,
        root: &str,
        sub_path: &str,
    ) -> Result<crate::preview::Source, Status> {
        if from.trim().is_empty() {
            if sources.is_empty() || sources.iter().any(|s| !Path::new(s).is_absolute()) {
                return Err(Status::invalid_argument("give the sources as full paths"));
            }
            return Ok(crate::preview::Source::Local(sources.to_vec()));
        }
        resolve(from).map_err(Status::invalid_argument)?;
        let path = sub_path.trim_matches('/').to_owned();
        if !path.is_empty() {
            gannet_core::scan::validate_rel_path(&path).map_err(|p| {
                Status::invalid_argument(format!("{path:?} is not a valid folder path: {p:?}"))
            })?;
        }
        if root.trim().is_empty() {
            return Err(Status::invalid_argument("give the export"));
        }
        // Weak: the listing is kept inside the service.
        let weak = Arc::downgrade(&self.inner);
        let peer = (from.to_owned(), device.to_owned());
        Ok(crate::preview::Source::Remote {
            peer: format!("{from} {device}"),
            reach: crate::preview::Reach(Arc::new(move || {
                let inner = weak.upgrade().ok_or("the agent is stopping")?;
                let service = AgentService { inner };
                Ok(service.reach_again(&peer.0, &peer.1)?.0)
            })),
            cfg: self.browse_config(device),
            root: root.to_owned(),
            path: (!path.is_empty()).then_some(path),
        })
    }

    /// Browsing as this PC, on the device with this fingerprint only (any
    /// when empty).
    fn browse_config(&self, device: &str) -> gannet_core::receiver::browse::BrowseConfig {
        gannet_core::receiver::browse::BrowseConfig {
            key: self.signing_key(),
            encrypt: self.encrypts(),
            expect: gannet_api::identity::parse_fingerprint(device).map_or(
                gannet_core::auth::Expect::Anyone,
                gannet_core::auth::Expect::Device,
            ),
            ..Default::default()
        }
    }

    /// Whether this PC only uses encrypted connections to others.
    fn encrypts(&self) -> bool {
        lock(&self.inner.settings).encrypt
    }

    /// Tell all that talk to other PCs whether to encrypt.
    fn encrypt_changed(&self) {
        let on = self.encrypts();
        if let Some(s) = &self.inner.sender {
            s.set_encrypt(on);
        }
        if let Some(t) = &self.inner.trust {
            t.set_encrypt(on);
        }
        if let Some(d) = &self.inner.drops {
            d.set_encrypt(on);
        }
    }

    /// Tell pairing the current name.
    fn name_changed(&self) {
        if let Some(t) = &self.inner.trust {
            t.set_name(&self.device_name());
        }
        if let Some(d) = &self.inner.drops {
            d.set_name(&self.device_name());
        }
    }

    /// The name a PC with this fingerprint (hex) goes by: as found on the
    /// network, else as trusted.
    fn name_of(&self, fingerprint: &str) -> Option<String> {
        if fingerprint.is_empty() {
            return None;
        }
        let found = self.inner.discovery.as_ref().and_then(|d| {
            d.devices()
                .into_iter()
                .find(|dev| {
                    dev.announced
                        .as_ref()
                        .is_some_and(|a| a.fingerprint == fingerprint)
                })
                .map(|dev| discovery::display_name(&dev))
        });
        found.or_else(|| {
            self.inner.trust.as_ref().and_then(|t| {
                t.devices()
                    .into_iter()
                    .find(|d| d.fingerprint == fingerprint)
                    .map(|d| d.name)
            })
        })
    }

    /// Accept offer `id` into `dest`, or into its default folder. Returns
    /// the job that copies it.
    fn accept(&self, id: u64, dest: Option<PathBuf>) -> Result<u64, Status> {
        let drops = self.drops()?;
        let o = drops
            .offer(id)
            .ok_or_else(|| Status::not_found(format!("no offer {id}")))?;
        if o.state != OfferState::Waiting {
            return Err(Status::failed_precondition(
                "that offer was already answered",
            ));
        }
        let dest = match dest {
            Some(d) => d,
            None if lock(&self.inner.settings).ask_receive_folder => {
                return Err(Status::invalid_argument(
                    "choose where to put it: the settings say to ask every time",
                ));
            }
            None => self.default_dest(&o),
        };
        let job = self.start_one(SubmitJobRequest {
            from: o.address.to_string(),
            root: gannet_core::proto::drop_root(&o.offer.token),
            dest: dest.display().to_string(),
            expect_fingerprint: gannet_api::identity::fingerprint_hex(&o.peer),
            device: gannet_api::identity::fingerprint_hex(&o.peer),
            auto_resume: Some(true),
            sent_item: o.offer.item.clone(),
            sent_by: o.name.clone(),
            ..Default::default()
        })?;
        drops.accepted(id, job, dest);
        Ok(job)
    }

    /// A new offer: one from a trusted PC is accepted at once into its
    /// default folder, unless the settings or that PC say to ask.
    fn offer_arrived(&self, id: u64) {
        let (Some(drops), Some(trust)) = (&self.inner.drops, &self.inner.trust) else {
            return;
        };
        let Some(o) = drops.offer(id) else {
            return;
        };
        if !trust.is_trusted(&o.peer)
            || trust.asks(&o.peer)
            || lock(&self.inner.settings).ask_receive_folder
        {
            return;
        }
        if let Err(e) = self.accept(id, None) {
            eprintln!("could not take what {} sent: {}", o.name, e.message());
        }
    }

    /// What other PCs copy from this one now, named as this PC knows them.
    fn outbound_list(&self) -> gannet_api::v1::OutboundList {
        let Some(sender) = &self.inner.sender else {
            return Default::default();
        };
        let outbound = sender
            .outbound()
            .into_iter()
            .map(|j| {
                let fingerprint = j
                    .peer
                    .as_ref()
                    .map(gannet_api::identity::fingerprint_hex)
                    .unwrap_or_default();
                let (export, path, drop_token) = match gannet_core::proto::drop_token(&j.root) {
                    Some(token) => (String::new(), String::new(), token.to_owned()),
                    None => (
                        j.root.clone(),
                        j.sub.clone().unwrap_or_default(),
                        String::new(),
                    ),
                };
                gannet_api::v1::Outbound {
                    id: j.id,
                    export,
                    path,
                    drop_token,
                    // A PC this one does not know: its two words.
                    device_name: self
                        .name_of(&fingerprint)
                        .or_else(|| j.peer.as_ref().map(gannet_api::identity::words))
                        .unwrap_or_default(),
                    fingerprint,
                    address: j.from.map(|a| a.to_string()).unwrap_or_default(),
                    files_total: j.files_total,
                    bytes_total: j.bytes_total,
                    files_sent: j.files_sent,
                    bytes_sent: j.bytes_sent,
                    started_unix: j.started_unix,
                    stopped: j.stopped,
                    ended: j.ended,
                    wanted_known: j.wanted_known,
                    tells_end: j.tells_end,
                    end: match j.end {
                        None => ApiCopyEnd::Unspecified,
                        Some(CopyEnd::Done) => ApiCopyEnd::CopyDone,
                        Some(CopyEnd::Problems(_)) => ApiCopyEnd::CopyProblems,
                        Some(CopyEnd::Failed) => ApiCopyEnd::CopyFailed,
                        Some(CopyEnd::Unfinished) => ApiCopyEnd::CopyUnfinished,
                    } as i32,
                    files_bad: match j.end {
                        Some(CopyEnd::Problems(n)) => n,
                        _ => 0,
                    },
                }
            })
            .collect();
        gannet_api::v1::OutboundList { outbound }
    }

    fn drops(&self) -> Result<&Arc<Drops>, Status> {
        self.inner
            .drops
            .as_ref()
            .ok_or_else(|| Status::failed_precondition("this agent does not send or take drops"))
    }

    /// Where an accepted offer goes by default: the receive folder, a
    /// folder per sending PC, and the folder's own name for a folder.
    fn default_dest(&self, o: &crate::drops::Incoming) -> PathBuf {
        let base = lock(&self.inner.settings)
            .receive_folder()
            .join(folder_name(&o.name));
        if o.offer.dir {
            base.join(&o.offer.item)
        } else {
            base
        }
    }

    fn drop_list(&self) -> DropList {
        let Some(drops) = &self.inner.drops else {
            return DropList::default();
        };
        let ask = lock(&self.inner.settings).ask_receive_folder;
        DropList {
            sent: drops
                .sent()
                .into_iter()
                .map(|d| {
                    let mut d = to_api_sent(d);
                    // Sent by address: name it as this PC knows it now.
                    if let Some(name) = self.name_of(&d.fingerprint) {
                        d.device_name = name;
                    }
                    d
                })
                .collect(),
            offers: drops
                .offers()
                .into_iter()
                .map(|o| {
                    let (state, job) = match o.state {
                        OfferState::Waiting => (ApiOfferState::OfferWaiting, 0),
                        OfferState::Accepted(job) => (ApiOfferState::OfferAccepted, job),
                        OfferState::Declined => (ApiOfferState::OfferDeclined, 0),
                    };
                    let dest = match (&o.dest, ask) {
                        (Some(d), _) => display_path(d),
                        (None, true) => String::new(),
                        (None, false) => display_path(&self.default_dest(&o)),
                    };
                    IncomingOffer {
                        id: o.id,
                        words: gannet_api::identity::words(&o.peer),
                        fingerprint: gannet_api::identity::fingerprint_hex(&o.peer),
                        trusted: self.is_trusted(&o.peer),
                        name: o.name,
                        item: o.offer.item,
                        dir: o.offer.dir,
                        files: o.offer.files,
                        bytes: o.offer.bytes,
                        address: o.address.to_string(),
                        received_unix: o.received_unix,
                        state: state as i32,
                        job,
                        dest,
                        error: o.error.unwrap_or_default(),
                    }
                })
                .collect(),
        }
    }

    fn trusted_list(&self) -> TrustedList {
        TrustedList {
            devices: self
                .inner
                .trust
                .as_ref()
                .map(|t| t.devices())
                .unwrap_or_default()
                .into_iter()
                .map(|d| ApiTrusted {
                    words: gannet_api::identity::parse_fingerprint(&d.fingerprint)
                        .map(|fp| gannet_api::identity::words(&fp))
                        .unwrap_or_default(),
                    name: d.name,
                    // Read before `fingerprint` moves out of `d`.
                    last_seen_unix: lock(&self.inner.last_seen)
                        .get(&d.fingerprint)
                        .copied()
                        .unwrap_or(0),
                    fingerprint: d.fingerprint,
                    since_unix: d.since_unix,
                    ask_before_receiving: d.ask,
                })
                .collect(),
        }
    }

    fn pairing_list(&self) -> PairingList {
        PairingList {
            pairings: self
                .inner
                .trust
                .as_ref()
                .map(|t| t.pairings())
                .unwrap_or_default()
                .into_iter()
                .map(to_api_pairing)
                .collect(),
        }
    }

    fn trust(&self) -> Result<&Arc<Trust>, Status> {
        self.inner
            .trust
            .as_ref()
            .ok_or_else(|| Status::failed_precondition("this agent keeps no trusted devices"))
    }

    /// The name people see for this PC: the one set in the settings, else
    /// its two words; empty without an identity.
    fn device_name(&self) -> String {
        let set = lock(&self.inner.settings).name.clone();
        match (set, &self.inner.identity) {
            (Some(name), _) => name,
            (None, Some(id)) => id.words(),
            (None, None) => String::new(),
        }
    }

    /// Exports the sender serves now, sorted by name.
    fn exports_in_effect(&self) -> Vec<Export> {
        let settings = lock(&self.inner.settings).clone();
        let mut list: Vec<Export> = self
            .inner
            .sender
            .as_ref()
            .map(|s| s.exports())
            .unwrap_or_default()
            .into_iter()
            .map(|(name, path)| {
                let audience = if self.inner.exports_from_cli {
                    None
                } else {
                    settings.audiences.get(&name)
                };
                let (audience, devices) = api_audience(audience);
                Export {
                    path: display_path(&path),
                    name,
                    audience,
                    devices,
                }
            })
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    /// Drop the oldest ended jobs beyond [`KEEP_JOBS`].
    fn prune(&self) {
        let mut jobs = lock(&self.inner.jobs);
        let mut history = lock(&self.inner.history);
        while jobs.len() + history.len() > KEEP_JOBS {
            if history.pop_first().is_some() {
                continue;
            }
            let Some(oldest) = jobs
                .iter()
                .find(|(_, j)| !j.is_running())
                .map(|(id, _)| *id)
            else {
                break;
            };
            jobs.remove(&oldest);
        }
    }

    fn job(&self, id: u64) -> Result<Arc<Job>, Status> {
        lock(&self.inner.jobs)
            .get(&id)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("no job {id}")))
    }
}

/// Journal file for a (sender, root, sub-path, destination) combination, so
/// submitting the same copy again resumes it.
fn journal_key(from: &str, root: &str, sub: &str, dest: &str) -> String {
    let h = xxhash_rust::xxh3::xxh3_128(format!("{from}\n{root}\n{sub}\n{dest}").as_bytes());
    format!("{h:032x}")
}

/// How fast the addresses are that an agent listening on `listen` has.
fn links_of(listen: SocketAddr) -> route::Links {
    let only = (!listen.ip().is_unspecified()).then(|| listen.ip());
    route::links(&gannet_sys::net::adapters().unwrap_or_default(), only)
}

fn resolve(from: &str) -> Result<SocketAddr, String> {
    from.to_socket_addrs()
        .map_err(|e| format!("cannot resolve {from:?}: {e}"))?
        .next()
        .ok_or_else(|| format!("{from:?} resolves to no address"))
}

impl AgentService {
    fn decisions_path(inner: &Inner, key: &str) -> PathBuf {
        inner
            .state_dir
            .join("jobs")
            .join(format!("{key}.decisions.json"))
    }

    /// Serve `source` to local jobs; returns where to copy it from, the
    /// drop root and the key to prove.
    fn serve_local(&self, source: &Source) -> Result<(String, String, Arc<LocalKey>), Status> {
        let mut local = lock(&self.inner.local);
        if local.is_none() {
            *local = Some(
                LocalSource::start()
                    .map_err(|e| Status::internal(format!("cannot start local copies: {e}")))?,
            );
        }
        let l = local.as_mut().expect("started above");
        let token = local_token(source);
        let fp = *l.key.fingerprint();
        let entry = l.drops.entry(token.clone()).or_insert_with(|| {
            (
                gannet_core::sender::DropExport {
                    source: source.clone(),
                    // The copying side filters, to count what is left out.
                    filter: Filter::default(),
                    peer: fp,
                    until: SystemTime::now() + Duration::from_secs(100 * 365 * 24 * 3600),
                },
                0,
            )
        });
        entry.1 += 1;
        l.publish();
        Ok((
            l.addr.clone(),
            gannet_core::proto::drop_root(&token),
            Arc::clone(&l.key),
        ))
    }

    /// A local job on `source` ended.
    fn unserve_local(inner: &Inner, source: &Source) {
        if let Some(l) = lock(&inner.local).as_mut() {
            let token = local_token(source);
            if let Some(e) = l.drops.get_mut(&token) {
                e.1 = e.1.saturating_sub(1);
                if e.1 == 0 {
                    l.drops.remove(&token);
                }
            }
            l.publish();
        }
    }

    /// Where `jobs`, the targets of one copy, copy from: chosen anew for each
    /// run, so one that lost its connection goes on over another when the
    /// first one is gone.
    fn reach_sender(&self, jobs: &[Arc<Job>], from: &str) -> Result<SocketAddr, String> {
        let device = &jobs[0].request.device;
        let cancelled = || jobs.iter().all(|j| j.progress.is_cancelled());
        if !device.is_empty() {
            self.wait_to_find(&cancelled, device);
        }
        let note = |text: String| jobs.iter().for_each(|j| j.note("info", text.clone()));
        let addr = self.reach(from, device, &note, &cancelled)?;
        for job in jobs {
            *lock(&job.reached) = Some(addr);
        }
        Ok(addr)
    }

    /// Just after the agent started, give `device` a moment to be found.
    fn wait_to_find(&self, cancelled: &dyn Fn() -> bool, device: &str) {
        let Some(discovery) = &self.inner.discovery else {
            return;
        };
        if discovery.error().is_some() {
            return;
        }
        let found = || {
            (discovery.devices().iter())
                .any(|d| (d.announced.as_ref()).is_some_and(|a| a.fingerprint == device))
        };
        self.look_up();
        let mut waited = false;
        while self.inner.started.elapsed() < FIND_FOR && !cancelled() {
            if found() {
                if waited {
                    // Its other addresses follow the first.
                    std::thread::sleep(Duration::from_millis(500));
                }
                return;
            }
            waited = true;
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Start the copy `r` asks for, to one target. Returns its job.
    fn start_one(&self, r: SubmitJobRequest) -> Result<u64, Status> {
        let ids = self.start_copies(vec![r], false)?;
        ids.first()
            .copied()
            .ok_or_else(|| Status::internal("no job was started"))
    }

    /// Start the copy `r` asks for, to one or several targets. Returns the
    /// job of each, in their order.
    fn submit(&self, mut r: SubmitJobRequest) -> Result<Vec<u64>, Status> {
        let more = std::mem::take(&mut r.more_targets);
        r.r#move |= std::mem::take(&mut r.move_from_all);
        r.group = String::new();
        r.place = 0;
        if !more.is_empty() {
            let now = SystemTime::now().duration_since(std::time::UNIX_EPOCH);
            r.group = format!(
                "{:x}-{:x}",
                now.unwrap_or_default().as_nanos(),
                self.inner.next_id.load(Ordering::Relaxed)
            );
        }
        let mut targets = vec![r.clone()];
        targets.extend(
            more.into_iter()
                .zip(1..)
                .map(|(t, place)| SubmitJobRequest {
                    dest: t.dest,
                    wait_for_free: t.wait_for_free,
                    place,
                    ..r.clone()
                }),
        );
        self.start_copies(targets, true)
    }

    /// Validate `requests`, which differ in their targets only, register a
    /// job for each and start them together. `fresh`: they are all targets of
    /// a new copy, not some of an earlier one.
    fn start_copies(
        &self,
        requests: Vec<SubmitJobRequest>,
        fresh: bool,
    ) -> Result<Vec<u64>, Status> {
        let first = requests
            .first()
            .ok_or_else(|| Status::invalid_argument("no copy to start"))?;
        // A local copy: the source is a path here, read through the
        // private sender.
        let source = local_source_of(first)?;
        let filter = Filter {
            several: matches!(source, Some(Source::Several(_))),
            ..to_filter(first.filter.clone().unwrap_or_default())
                .map_err(Status::invalid_argument)?
        };
        let streams = first.streams as usize;
        let jobs = requests
            .into_iter()
            .map(|r| self.new_job(r, source.clone(), &filter))
            .collect::<Result<Vec<_>, _>>()?;
        if jobs.len() > 1 {
            apart(&jobs, source.as_ref())?;
        }
        {
            let mut known = lock(&self.inner.jobs);
            let running = |key: &str| known.values().any(|j| j.key == key && j.is_running());
            if jobs.iter().any(|j| running(&j.0.key)) {
                return Err(Status::failed_precondition(
                    "the same copy is already running",
                ));
            }
            known.extend(jobs.iter().map(|j| (j.0.id, Arc::clone(&j.0))));
        }
        self.prune();
        let unregister = || {
            let mut known = lock(&self.inner.jobs);
            jobs.iter().for_each(|j| drop(known.remove(&j.0.id)));
        };
        let all: Vec<Arc<Job>> = jobs.iter().map(|j| Arc::clone(&j.0)).collect();
        if let Err(why) = self.inner.move_starts(&all, fresh) {
            unregister();
            return Err(Status::failed_precondition(why));
        }
        let (mut root, mut from) = (jobs[0].0.request.root.clone(), jobs[0].0.from.clone());
        let mut key = self.signing_key();
        let mut expect = None;
        if let Some(source) = &source {
            for _ in &jobs {
                match self.serve_local(source) {
                    Ok((addr, drop_root, local_key)) => {
                        from = addr;
                        root = drop_root;
                        expect = Some(*local_key.fingerprint());
                        key = Some(local_key);
                    }
                    Err(e) => {
                        unregister();
                        return Err(e);
                    }
                }
            }
        }
        let ids = jobs.iter().map(|j| j.0.id).collect();
        let mut start = Vec::with_capacity(jobs.len());
        for (job, need) in jobs {
            self.record_start(&job);
            let free = free_at(&job.folder);
            if free < need {
                let failed = Outcome::Failed {
                    why: format!(
                        "destination I/O error: There is not enough space on the disk: {} is \
                         free, {} is needed",
                        human_bytes(free),
                        human_bytes(need)
                    ),
                    again: Again::Room(need),
                };
                job.note_end(&failed, 0);
                self.end_unrun(&job, failed);
            } else {
                start.push(job);
            }
        }
        if let Some(first) = start.first() {
            let copying = Copying {
                inner: Arc::clone(&self.inner),
                from,
                root,
                sub: match source {
                    Some(_) => String::new(),
                    None => first.request.sub_path.trim_matches('/').to_owned(),
                },
                key,
                expect,
                streams,
                filter,
            };
            self.inner.launch(start, move |jobs| copying.run(jobs));
        }
        Ok(ids)
    }

    /// The job for `r`, which copies `source` if that is on this PC, and how
    /// much room it waits for.
    fn new_job(
        &self,
        mut r: SubmitJobRequest,
        source: Option<Source>,
        filter: &Filter,
    ) -> Result<(Arc<Job>, u64), Status> {
        if source.is_none() && (r.from.is_empty() || r.root.is_empty()) {
            return Err(Status::invalid_argument("from and root are required"));
        }
        if !r.device.is_empty() {
            r.device = gannet_api::identity::fingerprint_hex(&parse_fp(&r.device)?);
            if r.expect_fingerprint.is_empty() {
                r.expect_fingerprint = r.device.clone();
            }
        }
        let mut folder = PathBuf::from(&r.dest);
        if !folder.is_absolute() {
            return Err(Status::invalid_argument(
                "dest must be an absolute path on the agent's machine",
            ));
        }
        // Whoever resumes it wants it to run.
        let need = std::mem::take(&mut r.wait_for_free);
        // The request as submitted: Resolve and Resume run it again, and a
        // local copy must not add the folder's name to dest a second time.
        let request = r.clone();
        // What tells the copy apart from others: where it is resumed from.
        let mut identity = r.root.clone();
        if let Some(source) = &source {
            // A folder lands inside dest under its own name, as Explorer
            // does. Of several, each has its name in the manifest already.
            if let Source::One(path) = source
                && path.is_dir()
                && let Some(name) = path.file_name()
            {
                folder = folder.join(name);
            }
            r.from = "local".into();
            r.root = source_shown(source);
            r.sub_path = String::new();
            r.dest = folder.display().to_string();
            identity = source_text(source, display_path);
        }
        let sub = r.sub_path.trim_matches('/');
        let on_conflict = match ApiConflict::try_from(r.on_conflict) {
            Ok(ApiConflict::Unspecified | ApiConflict::SkipIdentical) => {
                ConflictPolicy::SkipIdentical
            }
            Ok(ApiConflict::Overwrite) => ConflictPolicy::Overwrite,
            Ok(ApiConflict::Skip) => ConflictPolicy::Skip,
            Ok(ApiConflict::Rename) => ConflictPolicy::Rename,
            Ok(ApiConflict::Ask) => ConflictPolicy::Ask,
            Err(_) => return Err(Status::invalid_argument("unknown conflict policy")),
        };
        let job = Job {
            id: self.inner.next_id.fetch_add(1, Ordering::Relaxed),
            key: journal_key(&r.from, &identity, sub, &r.dest),
            source: if sub.is_empty() {
                r.root.clone()
            } else {
                format!("{}/{sub}", r.root)
            },
            from: r.from,
            dest: r.dest,
            started: Mutex::new(Instant::now()),
            started_at: SystemTime::now(),
            progress: Arc::new(Progress::default()),
            disk: source.is_some().then(|| disk_of(&folder)),
            folder,
            served: source,
            check: None,
            check_failed: Mutex::default(),
            queued: Default::default(),
            pausing: Default::default(),
            moved: Mutex::new(None),
            list: Mutex::new(None),
            log: Mutex::new(Vec::new()),
            file_log: Mutex::default(),
            report_path: Mutex::new(None),
            filter: filter.to_string(),
            on_conflict,
            request,
            reached: Mutex::new(None),
            outcome: Mutex::new(None),
            ended_ms: AtomicU64::new(0),
        };
        Ok((Arc::new(job), need))
    }

    /// Record that this run of `job` started; if no report follows, the next
    /// agent run lists the copy as interrupted.
    fn record_start(&self, job: &Job) {
        let r = &job.request;
        let local = job.served.is_some();
        let start = JobStart {
            from: job.from.clone(),
            root: match &job.served {
                Some(source) => source_shown(source),
                None => r.root.clone(),
            },
            sub_path: match local {
                true => String::new(),
                false => r.sub_path.trim_matches('/').to_owned(),
            },
            dest: job.dest.clone(),
            started_unix: report::unix_secs(job.started_at),
            request: history::stored(r),
            auto_resume: r.auto_resume.unwrap_or(true),
            check: None,
        };
        let path = StateFiles::of(&self.inner, &job.key).start;
        let dir = self.inner.state_dir.join("jobs");
        if let Err(e) = std::fs::create_dir_all(dir).and_then(|()| start.save(&path)) {
            eprintln!("cannot record job start in {}: {e}", path.display());
        }
    }

    /// Check the files in `folder` (empty: where the list says) against the
    /// list `manifest`. `again` is the key of an earlier run of the same
    /// check, which this one replaces.
    fn start_check(
        &self,
        manifest: &str,
        folder: &str,
        again: Option<String>,
    ) -> Result<u64, Status> {
        let manifest = read_manifest(manifest)?;
        let folder = if folder.is_empty() {
            manifest.default_folder()
        } else {
            PathBuf::from(folder)
        };
        if !folder.is_absolute() {
            return Err(Status::invalid_argument("give the folder's full path"));
        }
        if let Err(e) = std::fs::read_dir(&folder) {
            return Err(Status::failed_precondition(format!(
                "cannot open {}: {e}",
                folder.display()
            )));
        }
        let checking = Checking::new(manifest, &folder);
        let spec = checking.spec.clone();
        let started_at = SystemTime::now();
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        // Unlike a copy, a check has nothing to resume: each has its own
        // files, so that the results of earlier ones stay.
        let key = again.unwrap_or_else(|| {
            let nanos = started_at
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            journal_key(
                "check",
                &spec.manifest,
                &format!("{nanos} {id}"),
                &spec.folder,
            )
        });
        let job = Arc::new(Job {
            id,
            key: key.clone(),
            from: "local".into(),
            source: spec.manifest.clone(),
            dest: spec.folder.clone(),
            folder: folder.clone(),
            started: Mutex::new(Instant::now()),
            started_at,
            progress: Arc::new(Progress::default()),
            disk: Some(disk_of(&folder)),
            served: None,
            check: Some(checking),
            check_failed: Mutex::default(),
            queued: Default::default(),
            pausing: Default::default(),
            moved: Mutex::new(None),
            list: Mutex::new(None),
            log: Mutex::new(Vec::new()),
            file_log: Mutex::default(),
            report_path: Mutex::new(None),
            filter: String::new(),
            on_conflict: ConflictPolicy::SkipIdentical,
            request: SubmitJobRequest::default(),
            reached: Mutex::new(None),
            outcome: Mutex::new(None),
            ended_ms: AtomicU64::new(0),
        });
        {
            let mut jobs = lock(&self.inner.jobs);
            let same = |j: &Job| j.check.as_ref().is_some_and(|c| c.spec == spec);
            if jobs.values().any(|j| same(j) && j.is_running()) {
                return Err(Status::failed_precondition(
                    "the same check is already running",
                ));
            }
            jobs.insert(id, Arc::clone(&job));
        }
        self.prune();
        let jobs_dir = self.inner.state_dir.join("jobs");
        let start = JobStart {
            from: job.from.clone(),
            root: spec.manifest.clone(),
            sub_path: String::new(),
            dest: spec.folder.clone(),
            started_unix: report::unix_secs(started_at),
            request: String::new(),
            auto_resume: true,
            check: Some(spec),
        };
        let start_path = jobs_dir.join(format!("{key}{}", history::JOB_SUFFIX));
        if let Err(e) = std::fs::create_dir_all(&jobs_dir).and_then(|()| start.save(&start_path)) {
            eprintln!("cannot record job start in {}: {e}", start_path.display());
        }
        let inner = Arc::clone(&self.inner);
        self.inner.launch(vec![job], move |jobs| {
            jobs.iter().for_each(|j| run_check(&inner, j, &jobs_dir));
        });
        Ok(id)
    }

    /// Pause a job: a running one stops and keeps its journal, a queued
    /// one leaves the queue. Either is listed as paused until resumed.
    fn pause_job(&self, id: u64) -> Result<(), Status> {
        let job = self.job(id)?;
        if !job.is_running() {
            return Err(Status::failed_precondition(format!("job {id} has ended")));
        }
        if job.check.is_some() {
            return Err(Status::failed_precondition(
                "a check can't be paused; cancel it, and check again from the start",
            ));
        }
        job.pausing.store(true, Ordering::Relaxed);
        job.note("info", "Pause asked");
        if self.unqueue(&job, Outcome::Paused) {
            return Ok(());
        }
        job.progress.cancel();
        Ok(())
    }

    /// End a queued job with `outcome` without running it; `false` if it
    /// is not queued (it runs, or has ended).
    fn unqueue(&self, job: &Arc<Job>, outcome: Outcome) -> bool {
        if !self.inner.leave_queue(job) {
            return false;
        }
        self.end_unrun(job, outcome);
        true
    }

    /// Give `job`, which never ran, its `outcome`.
    fn end_unrun(&self, job: &Job, outcome: Outcome) {
        // Give back what it held, and record it.
        if let Some(source) = &job.served {
            AgentService::unserve_local(&self.inner, source);
        }
        let jobs_dir = self.inner.state_dir.join("jobs");
        let report_path = jobs_dir.join(format!("{}{}", job.key, history::REPORT_SUFFIX));
        if report::write(&report_path, &job.report(&outcome, 0)).is_ok() {
            *lock(&job.report_path) = Some(report_path.display().to_string());
        }
        job.ended_ms.store(1, Ordering::Relaxed);
        *lock(&job.outcome) = Some(outcome);
        self.inner.launch_next();
    }

    /// Try again the copies that broke off because the other PC went away,
    /// or one target of several did or is full, each at its time; give up
    /// after [`RETRY_LIMIT`] tries.
    fn retry_lost_copies(&self) {
        let now = Instant::now();
        let given_up = lock(&self.inner.given_up).clone();
        let (failed, running) = {
            let jobs = lock(&self.inner.jobs);
            let failed: HashMap<u64, (Arc<Job>, Again)> = jobs
                .values()
                .filter(|j| !given_up.contains_key(&j.id))
                .filter_map(|j| Some((j.id, (Arc::clone(j), j.was_lost()?))))
                .collect();
            let running: Vec<u64> = jobs
                .values()
                .filter(|j| j.is_running())
                .map(|j| j.id)
                .collect();
            (failed, running)
        };
        let due: BTreeMap<u64, u32> = {
            let mut retries = lock(&self.inner.retries);
            // A try that is running keeps its count, in case it fails too.
            retries.retain(|id, _| failed.contains_key(id) || running.contains(id));
            for id in failed.keys() {
                let r = retries.entry(*id).or_insert(Retry {
                    at: now + RETRY_FIRST,
                    tries: 0,
                });
                if r.at < now && r.tries > 0 && r.at + RETRY_MOST < now {
                    // It ran a good while before failing again: the other
                    // PC had come back, so start counting anew.
                    r.at = now + RETRY_FIRST;
                    r.tries = 0;
                }
            }
            retries
                .iter()
                .filter(|(id, r)| failed.contains_key(id) && r.at <= now)
                .map(|(id, r)| (*id, r.tries))
                .collect()
        };
        // The targets of one copy go on together.
        let mut ready: Vec<(&str, Vec<(u64, u32)>)> = Vec::new();
        for (id, tries) in due {
            let (job, again) = &failed[&id];
            lock(&self.inner.retries).remove(&id);
            if tries >= RETRY_LIMIT {
                lock(&self.inner.given_up).insert(id, tries);
                let what = match again {
                    Again::Sender => "the other PC did not come back",
                    _ => "the target did not come back",
                };
                job.note("error", format!("Gave up trying again: {what}"));
                continue;
            }
            // Not before it can work. (The folder was there; making it anew
            // could fill the disk below the place where a drive belongs.)
            let wait = match again {
                Again::Room(need) if free_at(&job.folder) < *need => Some((RETRY_MOST, tries)),
                Again::Target if !job.folder.exists() => Some((retry_wait(tries), tries + 1)),
                _ => None,
            };
            if let Some((wait, tries)) = wait {
                let at = Instant::now() + wait;
                lock(&self.inner.retries).insert(id, Retry { at, tries });
                continue;
            }
            let group = job.request.group.as_str();
            match ready
                .iter_mut()
                .find(|(g, _)| !group.is_empty() && *g == group)
            {
                Some((_, ids)) => ids.push((id, tries)),
                None => ready.push((group, vec![(id, tries)])),
            }
        }
        for (_, batch) in ready {
            let ids: Vec<u64> = batch.iter().map(|(id, _)| *id).collect();
            let most = batch.iter().map(|(_, tries)| *tries).max().unwrap_or(0);
            match self.resume_jobs(&ids) {
                Ok(new) => {
                    let at = Instant::now() + retry_wait(most);
                    for (id, (_, tries)) in new.into_iter().zip(batch) {
                        let tries = tries + 1;
                        if let Ok(job) = self.job(id) {
                            job.note("info", format!("Tried again (try {tries})"));
                        }
                        // Kept for the new job in case it fails the same way.
                        lock(&self.inner.retries).insert(id, Retry { at, tries });
                    }
                }
                Err(e) => eprintln!("cannot try jobs {ids:?} again: {}", e.message()),
            }
        }
    }

    /// The status of `job`. One that just lost its connection says at once
    /// that it is tried again, before [`Self::retry_lost_copies`] sets the
    /// time: it has not failed for good.
    fn status_of(&self, job: &Job) -> JobStatus {
        let mut status = job.status();
        self.inner.tell_move(&job.key, &mut status);
        if job.was_lost().is_some() {
            match lock(&self.inner.given_up).get(&job.id) {
                Some(tries) => status.retries = *tries,
                None => status.retry_in_ms = RETRY_FIRST.as_millis() as u64,
            }
        }
        status
    }

    /// Run an ended copy again (paused, cancelled, failed, interrupted or
    /// done with failures): its journal keeps what was verified, so only
    /// the rest is fetched. The old entry leaves the list; returns the new
    /// job.
    fn resume_job(&self, id: u64) -> Result<u64, Status> {
        if let Some((spec, key)) = self.ended_check(id)? {
            let new = self.start_check(&spec.manifest, &spec.folder, Some(key))?;
            self.forget(&[id]);
            return Ok(new);
        }
        let new = self.resume_jobs(&[id])?;
        new.first()
            .copied()
            .ok_or_else(|| Status::internal("no job was started"))
    }

    /// The same for several targets of one copy, together.
    fn resume_jobs(&self, ids: &[u64]) -> Result<Vec<u64>, Status> {
        let requests = ids
            .iter()
            .map(|id| self.request_of(*id))
            .collect::<Result<Vec<_>, _>>()?;
        if let [first, more @ ..] = &requests[..]
            && !more.is_empty()
            && (first.group.is_empty() || more.iter().any(|r| r.group != first.group))
        {
            return Err(Status::invalid_argument(
                "only the targets of one copy can be resumed together",
            ));
        }
        let new = self.start_copies(requests, false)?;
        self.forget(ids);
        Ok(new)
    }

    /// Take ended jobs that run again out of the list.
    fn forget(&self, ids: &[u64]) {
        for id in ids {
            lock(&self.inner.jobs).remove(id);
            lock(&self.inner.history).remove(id);
        }
    }

    /// The request of `id`, a copy that has ended.
    fn request_of(&self, id: u64) -> Result<SubmitJobRequest, Status> {
        if let Ok(job) = self.job(id) {
            if job.is_running() {
                return Err(Status::failed_precondition(format!("job {id} is running")));
            }
            if job.check.is_some() {
                return Err(Status::invalid_argument(format!("job {id} is a check")));
            }
            return Ok(job.request.clone());
        }
        let history = lock(&self.inner.history);
        let past = history
            .get(&id)
            .ok_or_else(|| Status::not_found(format!("no job {id}")))?;
        past.request().ok_or_else(|| {
            Status::failed_precondition(format!(
                "job {id} was started by an older agent and cannot be resumed; copy it again"
            ))
        })
    }
}

/// How long to wait after `tries` tries.
fn retry_wait(tries: u32) -> Duration {
    (RETRY_FIRST * 2u32.saturating_pow(tries.min(4))).min(RETRY_MOST)
}

/// Bytes free where `folder` is or would be; without limit if unknown.
fn free_at(folder: &Path) -> u64 {
    gannet_sys::direct::disk_space(folder).map_or(u64::MAX, |(free, _)| free)
}

/// Refuse targets of one copy that would get in each other's way: the same
/// folder twice, or one inside a folder that is copied.
fn apart(jobs: &[(Arc<Job>, u64)], source: Option<&Source>) -> Result<(), Status> {
    let mut seen = Vec::with_capacity(jobs.len());
    for (job, _) in jobs {
        let place = real_place(&job.folder);
        if seen.contains(&place) {
            return Err(Status::invalid_argument(format!(
                "{} is given twice as a target",
                job.request.dest
            )));
        }
        let given = real_place(Path::new(&job.request.dest));
        let folders = source.map(Source::paths).unwrap_or_default();
        if let Some(inside) = (folders.into_iter())
            .find(|p| p.is_dir() && Path::new(&given).starts_with(real_place(p)))
        {
            return Err(Status::invalid_argument(format!(
                "the target {} is inside {}, which is copied",
                job.request.dest,
                display_path(inside)
            )));
        }
        seen.push(place);
    }
    Ok(())
}

/// `path` in one spelling, whether it exists or not.
fn real_place(path: &Path) -> String {
    let mut there = path;
    let mut rest = Vec::new();
    let mut real = loop {
        if let Ok(real) = std::fs::canonicalize(there) {
            break real;
        }
        match (there.parent(), there.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                there = parent;
            }
            _ => break there.to_owned(),
        }
    };
    real.extend(rest.into_iter().rev());
    let text = real.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

impl AgentService {
    /// What job `id` checked and its key, if it is a check that has ended.
    fn ended_check(&self, id: u64) -> Result<Option<(CheckSpec, String)>, Status> {
        if let Ok(job) = self.job(id) {
            let Some(check) = &job.check else {
                return Ok(None);
            };
            if job.is_running() {
                return Err(Status::failed_precondition(format!("job {id} is running")));
            }
            return Ok(Some((check.spec.clone(), job.key.clone())));
        }
        let history = lock(&self.inner.history);
        let past = history.get(&id);
        Ok(past.and_then(|p| {
            let check = p.status.check.as_ref()?;
            let spec = CheckSpec {
                manifest: check.manifest.clone(),
                folder: check.folder.clone(),
            };
            Some((spec, p.key.clone()))
        }))
    }

    /// Finished job `id` as a copy whose checksums can be saved.
    fn copied(&self, id: u64) -> Result<Copied, Status> {
        let refuse = |why: String| Err(Status::failed_precondition(why));
        let past = |id: u64| {
            let history = lock(&self.inner.history);
            history
                .get(&id)
                .map(|p| (p.key.clone(), p.status.clone(), p.request()))
        };
        let (key, status, request) = match self.job(id) {
            Ok(job) => (job.key.clone(), job.status(), Some(job.request.clone())),
            Err(e) => past(id).ok_or(e)?,
        };
        if status.check.is_some() {
            return refuse(format!("job {id} is a check and copied nothing"));
        }
        if status.state != JobState::Done as i32 {
            return refuse(format!(
                "job {id} has not finished, so there is nothing complete to list"
            ));
        }
        // The journal is what the latest run of the copy left.
        let later = lock(&self.inner.jobs)
            .values()
            .filter(|j| j.key == key)
            .map(|j| j.id)
            .max()
            .filter(|later| *later > id);
        if let Some(later) = later {
            return refuse(format!(
                "job {later} is a later run of the same copy; save the checksums of that one"
            ));
        }
        let request = request.unwrap_or_default();
        let files = |v: Vec<FailedFile>| v.into_iter().map(|f| (f.path, f.reason));
        let not_copied = checksums::not_copied(
            files(status.failed),
            files(status.flagged),
            status.conflicts,
            status.kept,
        );
        Ok(Copied {
            dest: status.dest.into(),
            journal: self.inner.state_dir.join("jobs").join(format!("{key}.db")),
            not_copied,
            filter: Filter {
                several: !request.local_sources.is_empty(),
                ..to_filter(request.filter.unwrap_or_default()).map_err(Status::internal)?
            },
            by_hash: request.compare_hash,
            started: nanos(status.started_unix),
        })
    }
}

/// Seconds since the Unix epoch as the journal has times.
fn nanos(unix_secs: u64) -> i64 {
    i64::try_from(unix_secs)
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000_000_000)
}

/// Save the checksum list of `job`, whose files are all in place in `dest`.
/// Whatever keeps it from being saved is noted and does not count against
/// the copy. Returns false if the job was cancelled or paused meanwhile.
fn save_list(
    job: &Job,
    report: &ReceiveReport,
    dest: &Path,
    journal: &Path,
    filter: Filter,
) -> bool {
    if nothing_delivered(report).is_some() {
        return true;
    }
    if !report.conflicts.is_empty() {
        job.note(
            "info",
            "The checksum list is saved once it is decided what happens to the files that differ",
        );
        return true;
    }
    let copied = Copied {
        dest: dest.to_owned(),
        journal: journal.to_owned(),
        not_copied: checksums::not_copied(
            report.failed.iter().cloned(),
            report.flagged.iter().cloned(),
            None,
            report.kept.iter().cloned(),
        ),
        filter,
        by_hash: job.request.compare_hash,
        started: nanos(report::unix_secs(job.started_at)),
    };
    let began = Instant::now();
    let mut told = false;
    let mut tell = |p: checksums::Progress| {
        if p.bytes_to_read > 0 && !told {
            told = true;
            job.note(
                "info",
                format!(
                    "Reading files that were already there for the checksum list: {}",
                    human_bytes(p.bytes_to_read)
                ),
            );
        }
        *lock(&job.list) = Some(ListNote {
            saving: Some(p),
            took_ms: u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX),
            ..Default::default()
        });
        !job.progress.is_cancelled()
    };
    let note = match copied.save_beside(&mut tell) {
        Err(SaveError::Stopped) => {
            *lock(&job.list) = None;
            return false;
        }
        // Such as a source with empty folders only.
        Err(SaveError::Nothing(why)) if report.failed.is_empty() && report.flagged.is_empty() => {
            job.note(
                "info",
                format!("No checksum list, as there is no file for it: {why}"),
            );
            None
        }
        Err(e) => {
            let error = e.to_string();
            job.note("warn", format!("No checksum list was saved: {error}"));
            Some(ListNote {
                error,
                ..Default::default()
            })
        }
        Ok((saved, was_there)) => {
            let path = display_path(&saved.plan.path);
            job.note(
                "info",
                if was_there {
                    format!("The checksum list was there already and says the same: {path}")
                } else {
                    format!(
                        "Checksum list saved: {path} ({} {})",
                        thousands(saved.files),
                        if saved.files == 1 { "file" } else { "files" }
                    )
                },
            );
            for (rel, why) in saved.left_out.iter().take(20) {
                job.note("warn", format!("Not in the checksum list: {rel} {why}"));
            }
            let left_out = saved.left_out.len() as u64;
            if left_out > 20 {
                job.note(
                    "warn",
                    format!(
                        "Not in the checksum list: {} more",
                        thousands(left_out - 20)
                    ),
                );
            }
            Some(ListNote {
                path,
                files: saved.files,
                files_read: saved.files_read,
                left_out,
                was_there,
                ..Default::default()
            })
        }
    };
    let took_ms = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
    *lock(&job.list) = note.map(|n| ListNote { took_ms, ..n });
    true
}

/// Read the checksum list at `path`.
fn read_manifest(path: &str) -> Result<Manifest, Status> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(Status::invalid_argument("give the list's full path"));
    }
    Manifest::read(path).map_err(Status::failed_precondition)
}

/// Run the check `job` to its end and leave its report and results in
/// `jobs_dir`.
fn run_check(inner: &Inner, job: &Job, jobs_dir: &Path) {
    let Some(checking) = &job.check else { return };
    *lock(&job.started) = Instant::now();
    job.note(
        "info",
        format!("Started: files in {} against {}", job.dest, job.source),
    );
    let outcome = match checking.live().map(|c| c.run(&job.progress)) {
        Some(Ok(_)) => Outcome::Checked,
        Some(Err(CheckError::Folder(..))) if job.progress.is_cancelled() => Outcome::Cancelled,
        Some(Err(CheckError::Stopped)) | None => Outcome::Cancelled,
        Some(Err(e)) => Outcome::Failed {
            why: e.to_string(),
            again: Again::No,
        },
    };
    let elapsed = job.elapsed_ms();
    *lock(&job.check_failed) = check_problems(checking, CHECK_FAILED_TOLD);
    job.note_end(&outcome, elapsed);
    if let Some(why) = outcome.failure() {
        inner.on_error.report(&format!(
            "gannet job {} (check of {}) failed: {why}",
            job.id, job.dest
        ));
    }
    // As with a copy: one the stopping agent cancelled writes nothing, stays
    // interrupted, and is started again (from the beginning).
    if !(matches!(outcome, Outcome::Cancelled) && inner.stopping.load(Ordering::Relaxed)) {
        let results = jobs_dir.join(format!("{}{}", job.key, check::RESULTS_SUFFIX));
        if let Err(e) = checking.store(&results) {
            eprintln!("cannot keep the results in {}: {e}", results.display());
        }
        let path = jobs_dir.join(format!("{}{}", job.key, history::REPORT_SUFFIX));
        if report::write(&path, &job.report(&outcome, elapsed)).is_ok() {
            *lock(&job.report_path) = Some(path.display().to_string());
        }
    }
    {
        let mut slot = lock(&job.outcome);
        job.ended_ms.store(elapsed, Ordering::Relaxed);
        *slot = Some(outcome);
    }
    inner.launch_next();
}

/// Only what this agent can write.
fn known_format(format: i32) -> Result<(), Status> {
    match ChecksumFormat::try_from(format) {
        Ok(ChecksumFormat::Unspecified | ChecksumFormat::Xxh128) => Ok(()),
        Err(_) => Err(Status::invalid_argument("unknown checksum format")),
    }
}

fn save_status(e: &SaveError) -> Status {
    let text = e.to_string();
    match e {
        SaveError::Stopped => Status::cancelled(text),
        SaveError::Exists(_) => Status::already_exists(text),
        SaveError::Nothing(_) | SaveError::Write { .. } => Status::failed_precondition(text),
        SaveError::Journal(_) => Status::internal(text),
    }
}

/// Files that arrived are listed above the ones just done only while fewer
/// than this many are being copied.
const TOP_ROWS: usize = 4;

/// A page of a job's files from its journal at `journal`, with what the
/// status says about failed, changed, conflicting and kept ones. A job that
/// runs (it has an `activity`) lists what it is doing first.
fn job_files(
    journal: &Path,
    status: &JobStatus,
    activity: Option<&gannet_core::receiver::Activity>,
    r: &gannet_api::v1::JobFilesRequest,
) -> Result<gannet_api::v1::JobFiles, Status> {
    use gannet_api::v1::{JobFile, JobFiles};
    use gannet_core::journal::{Journal, SqliteJournal};
    use gannet_core::lifecycle::FileState;
    if !journal.exists() {
        return Ok(JobFiles::default());
    }
    let mut records = SqliteJournal::open(journal)
        .and_then(|mut j| j.records())
        .map_err(|e| Status::internal(format!("cannot read the job's journal: {e}")))?;
    let copying: std::collections::HashSet<u64> = activity
        .map(|a| a.receiving.iter().chain(&a.arrived).copied().collect())
        .unwrap_or_default();
    if let Some(a) = activity {
        // Small files arrive faster than they are put in place. Only a few
        // of those are at the top, so that the ones just done stay in view.
        let few = TOP_ROWS
            .saturating_sub(a.receiving.len())
            .min(a.arrived.len());
        let (next, later) = a.arrived.split_at(few);
        let order = next.iter().chain(&a.receiving);
        let order = order.chain(a.ended.iter().rev()).chain(later);
        let place: std::collections::HashMap<u64, usize> =
            order.enumerate().map(|(i, f)| (*f, i)).collect();
        // Stable: the rest keep the source's order.
        records.sort_by_key(|rec| {
            let there = u8::from(rec.state == FileState::Committed);
            let rest = (1 + there, 0);
            place.get(&rec.entry.id).map_or(rest, |i| (0, *i))
        });
    }
    let notes: std::collections::HashMap<&str, (&str, &str)> = status
        .failed
        .iter()
        .map(|f| (f.path.as_str(), ("failed", f.reason.as_str())))
        .chain(
            status
                .flagged
                .iter()
                .map(|f| (f.path.as_str(), ("changed", f.reason.as_str()))),
        )
        .chain(
            status
                .conflicts
                .iter()
                .map(|p| (p.as_str(), ("conflict", ""))),
        )
        .chain(
            status
                .kept
                .iter()
                .map(|p| (p.as_str(), ("kept", "already there"))),
        )
        .collect();
    let all = records.iter().map(|rec| {
        let (state, note) = match notes.get(rec.entry.rel_path.as_str()) {
            Some(&(s, n)) => (s, n),
            None => (
                match rec.state {
                    // The journal hears of a file once all of it arrived.
                    FileState::Pending if copying.contains(&rec.entry.id) => "copying",
                    FileState::Pending => "pending",
                    FileState::Sending => "copying",
                    FileState::Written | FileState::Verified | FileState::Committing => "verified",
                    FileState::Committed => "done",
                    FileState::Failed => "failed",
                },
                "",
            ),
        };
        let amount = activity
            .filter(|_| state == "copying")
            .and_then(|a| a.amounts.get(&rec.entry.id));
        JobFile {
            bytes: amount.map(|a| a.read_back.unwrap_or(a.received)),
            reading_back: amount.is_some_and(|a| a.read_back.is_some()),
            path: rec.entry.rel_path.clone(),
            size: rec.entry.size,
            state: state.to_owned(),
            note: note.to_owned(),
            hash: rec
                .expected
                .map(|d| d.0.iter().map(|b| format!("{b:02x}")).collect())
                .unwrap_or_default(),
        }
    });
    let problem =
        |f: &JobFile| matches!(f.state.as_str(), "failed" | "changed" | "conflict" | "kept");
    let matching: Vec<JobFile> = all.filter(|f| !r.problems_only || problem(f)).collect();
    let limit = if r.limit == 0 { 500 } else { r.limit.min(5000) } as usize;
    let total = u32::try_from(matching.len()).unwrap_or(u32::MAX);
    let files = matching
        .into_iter()
        .skip(r.offset as usize)
        .take(limit)
        .collect();
    Ok(JobFiles { files, total })
}

/// Which disk `dest` is on, as far as can be told: the volume on Windows,
/// the device on Unix, from the nearest folder that exists.
fn disk_of(dest: &Path) -> String {
    let mut p = dest;
    while !p.exists() {
        match p.parent() {
            Some(parent) => p = parent,
            None => break,
        }
    }
    #[cfg(windows)]
    if let Some(v) = gannet_sys::direct::volume_of(p) {
        return v.to_lowercase();
    }
    #[cfg(unix)]
    if let Ok(m) = std::fs::metadata(p) {
        return format!("dev:{}", std::os::unix::fs::MetadataExt::dev(&m));
    }
    p.components()
        .next()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

impl AgentService {
    /// Wait until a client asks the agent to stop (`Quit`).
    pub async fn quit_asked(&self) {
        self.inner.quit.notified().await;
    }

    /// Stop: cancel the running jobs and wait (at most `wait`) for them to
    /// end. Their journals keep what was done; they write no report, so
    /// the next start sees them as interrupted and continues those that
    /// allow it. Returns how many jobs were still running.
    pub fn shutdown(&self, wait: Duration) -> usize {
        self.inner.stopping.store(true, Ordering::Relaxed);
        let running: Vec<Arc<Job>> = lock(&self.inner.jobs)
            .values()
            .filter(|j| j.is_running())
            .cloned()
            .collect();
        // Queued copies never start now; with no report they stay
        // interrupted, and the next start continues them in turn.
        for j in &running {
            if self.inner.leave_queue(j) {
                *lock(&j.outcome) = Some(Outcome::Cancelled);
            }
        }
        for j in &running {
            j.progress.cancel();
        }
        let deadline = Instant::now() + wait;
        while running.iter().any(|j| j.is_running()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        running.len()
    }

    /// Start again the copies an earlier run of the agent was doing when it
    /// stopped, unless they were submitted without auto-resume. Returns the
    /// new job IDs; copies that cannot start are logged and left listed as
    /// interrupted.
    pub fn resume_interrupted(&self) -> Vec<u64> {
        let candidates: Vec<(u64, JobStart)> = lock(&self.inner.history)
            .iter()
            .filter_map(|(id, past)| Some((*id, past.resume.clone()?)))
            .filter(|(_, start)| {
                start.auto_resume && (start.check.is_some() || !start.request.is_empty())
            })
            .collect();
        let mut started = Vec::new();
        // The targets of one copy go on together.
        let mut copies: Vec<Vec<(u64, JobStart, SubmitJobRequest)>> = Vec::new();
        for (old_id, start) in candidates {
            if start.check.is_some() {
                match self.resume_job(old_id) {
                    Ok(id) => {
                        if let Ok(job) = self.job(id) {
                            let why = "The agent stopped during this check: started over";
                            job.note("info", why);
                        }
                        started.push(id);
                    }
                    Err(e) => eprintln!("cannot check {} again: {}", start.dest, e.message()),
                }
                continue;
            }
            let Some(request) = start.request() else {
                eprintln!("cannot read the request of interrupted job {old_id}; not resuming it");
                continue;
            };
            let same = |copy: &[(u64, JobStart, SubmitJobRequest)]| {
                !request.group.is_empty() && copy.iter().any(|(.., r)| r.group == request.group)
            };
            match copies.iter_mut().find(|c| same(c)) {
                Some(copy) => copy.push((old_id, start, request)),
                None => copies.push(vec![(old_id, start, request)]),
            }
        }
        for mut copy in copies {
            copy.sort_by_key(|(.., r)| r.place);
            match self.start_copies(copy.iter().map(|(.., r)| r.clone()).collect(), false) {
                Ok(ids) => {
                    for ((old_id, start, _), id) in copy.iter().zip(ids) {
                        eprintln!(
                            "resuming {} -> {} (was job {old_id}) as job {id}",
                            start.source(),
                            start.dest
                        );
                        lock(&self.inner.history).remove(old_id);
                        started.push(id);
                    }
                }
                Err(e) => {
                    for (_, start, _) in &copy {
                        eprintln!(
                            "cannot resume {} -> {}: {}",
                            start.source(),
                            start.dest,
                            e.message()
                        );
                    }
                }
            }
        }
        started
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Conflict decisions of a copy (path → policy name), saved by
/// `ResolveConflicts`. A missing or unreadable file means none.
fn load_decisions(path: &Path) -> BTreeMap<String, String> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_decisions(path: &Path, d: &BTreeMap<String, String>) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_vec_pretty(d).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)
}

#[tonic::async_trait]
impl Agent for AgentService {
    async fn submit_job(
        &self,
        req: Request<SubmitJobRequest>,
    ) -> Result<Response<StartedJobs>, Status> {
        let ids = self.submit(req.into_inner())?;
        let (id, more) = ids
            .split_first()
            .ok_or_else(|| Status::internal("no job was started"))?;
        Ok(Response::new(StartedJobs {
            id: *id,
            more: more.to_vec(),
        }))
    }

    async fn resolve_conflicts(
        &self,
        req: Request<ResolveConflictsRequest>,
    ) -> Result<Response<JobRef>, Status> {
        let r = req.into_inner();
        // A job of this run, or of an earlier one (its report lists the
        // conflicts, its start record holds the request).
        let (key, request, conflicts) = match self.job(r.job) {
            Ok(job) => {
                let conflicts = match lock(&job.outcome).clone() {
                    None => return Err(Status::failed_precondition("the job is still running")),
                    Some(Outcome::Done(rep)) => rep.conflicts,
                    Some(_) => Vec::new(),
                };
                (job.key.clone(), job.request.clone(), conflicts)
            }
            Err(e) => {
                let history = lock(&self.inner.history);
                let past = history.get(&r.job).ok_or(e)?;
                let request = past.request().ok_or_else(|| {
                    Status::failed_precondition(format!(
                        "job {} was started by an older agent; copy it again to decide its conflicts",
                        r.job
                    ))
                })?;
                (past.key.clone(), request, past.status.conflicts.clone())
            }
        };
        let decision = match ApiConflict::try_from(r.decision) {
            Ok(ApiConflict::Overwrite) => ConflictPolicy::Overwrite,
            Ok(ApiConflict::Skip) => ConflictPolicy::Skip,
            Ok(ApiConflict::Rename) => ConflictPolicy::Rename,
            _ => {
                return Err(Status::invalid_argument(
                    "the decision must be overwrite, skip or rename",
                ));
            }
        };
        let paths = if r.paths.is_empty() {
            conflicts
        } else {
            for p in &r.paths {
                if !conflicts.contains(p) {
                    return Err(Status::invalid_argument(format!(
                        "{p} is not a conflict of job {}",
                        r.job
                    )));
                }
            }
            r.paths
        };
        if paths.is_empty() {
            return Err(Status::failed_precondition(format!(
                "job {} has no conflicts to resolve",
                r.job
            )));
        }
        let file = Self::decisions_path(&self.inner, &key);
        let mut decisions = load_decisions(&file);
        for p in paths {
            decisions.insert(p, decision.name().to_string());
        }
        save_decisions(&file, &decisions)
            .map_err(|e| Status::internal(format!("cannot save decisions: {e}")))?;
        let id = self.start_one(request)?;
        Ok(Response::new(JobRef { id }))
    }

    type WatchJobStream = ReceiverStream<Result<JobStatus, Status>>;

    async fn watch_job(
        &self,
        req: Request<JobRef>,
    ) -> Result<Response<Self::WatchJobStream>, Status> {
        let id = req.into_inner().id;
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let job = match self.job(id) {
            Ok(job) => job,
            // An earlier run's job has only its final state.
            Err(e) => {
                let status = lock(&self.inner.history)
                    .get(&id)
                    .map(|p| p.status.clone())
                    .ok_or(e)?;
                let _ = tx.try_send(Ok(status));
                return Ok(Response::new(ReceiverStream::new(rx)));
            }
        };
        let service = self.clone();
        tokio::spawn(async move {
            loop {
                // Read the state before the snapshot, so the last one sent is
                // taken after the job ended.
                let running = job.is_running();
                let status = service.status_of(&job);
                if running {
                    // A reader that has not taken the last snapshots misses
                    // this one; the copy never waits for a watcher.
                    match tx.try_send(Ok(status)) {
                        Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
                        // The client went away: the watch ends, not the job.
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return,
                    }
                } else {
                    // The final state always arrives: wait for room.
                    let _ = tx.send(Ok(status)).await;
                    return;
                }
                tokio::time::sleep(WATCH_INTERVAL).await;
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn list_jobs(
        &self,
        _req: Request<ListJobsRequest>,
    ) -> Result<Response<ListJobsResponse>, Status> {
        let mut jobs: Vec<JobStatus> = lock(&self.inner.history)
            .values()
            .map(|p| {
                let mut status = p.status.clone();
                self.inner.tell_move(&p.key, &mut status);
                status
            })
            .collect();
        jobs.extend(lock(&self.inner.jobs).values().map(|j| self.status_of(j)));
        let now = Instant::now();
        for (id, r) in lock(&self.inner.retries).iter() {
            if let Some(s) = jobs
                .iter_mut()
                .find(|s| s.id == *id && s.state == JobState::Failed as i32)
            {
                s.retry_in_ms = u64::try_from(r.at.saturating_duration_since(now).as_millis())
                    .unwrap_or(0)
                    .max(1);
                s.retries = r.tries;
            }
        }
        let skip = jobs.len().saturating_sub(KEEP_JOBS);
        jobs.drain(..skip);
        Ok(Response::new(ListJobsResponse { jobs }))
    }

    async fn cancel_job(
        &self,
        req: Request<JobRef>,
    ) -> Result<Response<CancelJobResponse>, Status> {
        let job = self.job(req.into_inner().id)?;
        if !job.is_running() {
            // A copy waiting to try again: stop trying.
            lock(&self.inner.retries).remove(&job.id);
            lock(&self.inner.given_up).insert(job.id, 0);
            job.note("info", "Stopped trying again");
            return Ok(Response::new(CancelJobResponse {}));
        }
        job.note("info", "Cancel asked");
        if !self.unqueue(&job, Outcome::Cancelled) {
            job.progress.cancel();
        }
        Ok(Response::new(CancelJobResponse {}))
    }

    async fn list_job_files(
        &self,
        req: Request<gannet_api::v1::JobFilesRequest>,
    ) -> Result<Response<gannet_api::v1::JobFiles>, Status> {
        let r = req.into_inner();
        let (key, status, activity) = match self.job(r.job) {
            Ok(job) => {
                // Taken before the journal is read: a file that ends in
                // between is still at the top, as copied.
                let activity =
                    (job.is_running() && !job.is_queued()).then(|| job.progress.activity());
                (job.key.clone(), job.status(), activity)
            }
            Err(e) => {
                let history = lock(&self.inner.history);
                let past = history.get(&r.job).ok_or(e)?;
                (past.key.clone(), past.status.clone(), None)
            }
        };
        let jobs_dir = self.inner.state_dir.join("jobs");
        if let Some(note) = &status.check {
            // Of one that just ended, the counts are asked again: they have
            // to go with what was stored.
            let job = self.job(r.job).ok();
            let checking = job.as_ref().and_then(|j| j.check.as_ref());
            let live = checking.and_then(Checking::live);
            let counts = checking.map_or_else(|| note.clone().into(), Checking::note);
            let results = jobs_dir.join(format!("{key}{}", check::RESULTS_SUFFIX));
            let files = tokio::task::spawn_blocking(move || match live {
                Some(check) => Ok(check::live_page(&check, &r)),
                None => check::stored_page(&results, &counts, &r),
            })
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .map_err(|e| Status::internal(format!("cannot read the results: {e}")))?;
            return Ok(Response::new(files));
        }
        let journal = jobs_dir.join(format!("{key}.db"));
        let files = tokio::task::spawn_blocking(move || {
            job_files(&journal, &status, activity.as_ref(), &r)
        })
        .await
        .map_err(|e| Status::internal(e.to_string()))??;
        Ok(Response::new(files))
    }

    async fn plan_checksums(
        &self,
        req: Request<PlanChecksumsRequest>,
    ) -> Result<Response<ChecksumsPlan>, Status> {
        let r = req.into_inner();
        known_format(r.format)?;
        let copied = self.copied(r.job)?;
        let folder = Some(PathBuf::from(r.folder)).filter(|f| !f.as_os_str().is_empty());
        if folder.as_ref().is_some_and(|f| !f.is_absolute()) {
            return Err(Status::invalid_argument("give a full path"));
        }
        let plan = tokio::task::spawn_blocking(move || copied.plan(folder.as_deref()))
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .map_err(|e| save_status(&e))?;
        Ok(Response::new(ChecksumsPlan {
            path: display_path(&plan.path),
            base: display_path(&plan.base),
        }))
    }

    type SaveChecksumsStream = ReceiverStream<Result<SaveChecksumsUpdate, Status>>;

    async fn save_checksums(
        &self,
        req: Request<SaveChecksumsRequest>,
    ) -> Result<Response<Self::SaveChecksumsStream>, Status> {
        let r = req.into_inner();
        known_format(r.format)?;
        let copied = self.copied(r.job)?;
        let path = Some(PathBuf::from(r.path)).filter(|p| !p.as_os_str().is_empty());
        if path.as_ref().is_some_and(|p| !p.is_absolute()) {
            return Err(Status::invalid_argument("give a full path"));
        }
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let update = |p: checksums::Progress| SaveChecksumsUpdate {
                files_done: p.files_done,
                files_total: p.files_total,
                bytes_read: p.bytes_read,
                bytes_to_read: p.bytes_to_read,
                saved: None,
            };
            let mut last = checksums::Progress::default();
            let mut told: Option<Instant> = None;
            let mut tell = |p: checksums::Progress| {
                last = p;
                if told.is_none_or(|t| t.elapsed() >= WATCH_INTERVAL) {
                    told = Some(Instant::now());
                    // One who has not read the last ones misses this one.
                    let _ = tx.try_send(Ok(update(p)));
                }
                !tx.is_closed() && !inner.stopping.load(Ordering::Relaxed)
            };
            let saved = match path {
                Some(path) => Ok(path),
                None => copied.plan(None).map(|plan| plan.path),
            }
            .and_then(|path| copied.save(&path, &mut tell));
            let _ = tx.blocking_send(match saved {
                Ok(s) => Ok(SaveChecksumsUpdate {
                    saved: Some(SavedChecksums {
                        path: display_path(&s.plan.path),
                        base: display_path(&s.plan.base),
                        files: s.files,
                        files_read: s.files_read,
                        left_out: s.left_out.len() as u64,
                        left_out_files: s
                            .left_out
                            .into_iter()
                            .take(LEFT_OUT_TOLD)
                            .map(|(path, reason)| FailedFile { path, reason })
                            .collect(),
                    }),
                    ..update(last)
                }),
                Err(e) => Err(save_status(&e)),
            });
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn plan_check(
        &self,
        req: Request<PlanCheckRequest>,
    ) -> Result<Response<CheckPlan>, Status> {
        let path = req.into_inner().manifest;
        let manifest = tokio::task::spawn_blocking(move || read_manifest(&path))
            .await
            .map_err(|e| Status::internal(e.to_string()))??;
        Ok(Response::new(CheckPlan {
            folder: display_path(&manifest.default_folder()),
            files: manifest.list.entries.len() as u64,
            checksum: manifest.checksum(),
            unusable: manifest.list.bad.len() as u64,
        }))
    }

    async fn check_files(
        &self,
        req: Request<CheckFilesRequest>,
    ) -> Result<Response<JobRef>, Status> {
        let r = req.into_inner();
        let agent = self.clone();
        let id =
            tokio::task::spawn_blocking(move || agent.start_check(&r.manifest, &r.folder, None))
                .await
                .map_err(|e| Status::internal(e.to_string()))??;
        Ok(Response::new(JobRef { id }))
    }

    async fn pause_job(&self, req: Request<JobRef>) -> Result<Response<PauseJobResponse>, Status> {
        self.pause_job(req.into_inner().id)?;
        Ok(Response::new(PauseJobResponse {}))
    }

    async fn resume_job(&self, req: Request<JobRef>) -> Result<Response<JobRef>, Status> {
        let id = self.resume_job(req.into_inner().id)?;
        Ok(Response::new(JobRef { id }))
    }

    async fn leave_out_target(&self, req: Request<JobRef>) -> Result<Response<LeftOut>, Status> {
        let id = req.into_inner().id;
        let agent = self.clone();
        let left = tokio::task::spawn_blocking(move || agent.leave_out(id))
            .await
            .map_err(|e| Status::internal(e.to_string()))??;
        Ok(Response::new(left))
    }

    async fn resume_jobs(&self, req: Request<JobRefs>) -> Result<Response<JobRefs>, Status> {
        let ids = self.resume_jobs(&req.into_inner().ids)?;
        Ok(Response::new(JobRefs { ids }))
    }

    async fn get_agent_info(
        &self,
        _req: Request<GetAgentInfoRequest>,
    ) -> Result<Response<AgentInfo>, Status> {
        let i = &self.inner;
        Ok(Response::new(AgentInfo {
            version: gannet_core::VERSION.to_string(),
            protocol_version: gannet_core::proto::PROTO_VERSION,
            hostname: hostname(),
            endpoint: i.endpoint.clone(),
            state_dir: display_path(&i.state_dir),
            settings_path: display_path(&i.settings_path),
            listen: self.listen_addr(),
            exports: self.exports_in_effect(),
            uptime_ms: u64::try_from(i.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            service: i.service.clone(),
            account: i.account.clone(),
            log_path: i.log_path.as_deref().map(display_path).unwrap_or_default(),
            device_name: self.device_name(),
            device_words: i.identity.as_ref().map(|id| id.words()).unwrap_or_default(),
            fingerprint: i
                .identity
                .as_ref()
                .map(|id| id.fingerprint_hex())
                .unwrap_or_default(),
            encrypt: self.encrypts(),
        }))
    }

    async fn get_settings(
        &self,
        _req: Request<GetSettingsRequest>,
    ) -> Result<Response<AgentSettings>, Status> {
        let mut settings = to_api(&lock(&self.inner.settings));
        settings.note = ALLOWED_USERS_NOTE.to_string();
        settings.allowed_users_in_effect = self.inner.access_in_effect.clone();
        Ok(Response::new(settings))
    }

    async fn update_settings(
        &self,
        req: Request<AgentSettings>,
    ) -> Result<Response<UpdateSettingsResponse>, Status> {
        let r = req.into_inner();
        // Each refusal names its field, so a client can show it there.
        let name = gannet_api::identity::check_name(&r.device_name)
            .map_err(|e| SettingField::DeviceName.refuse(e))?;
        let listen = r.listen.trim().to_string();
        if !listen.is_empty() {
            settings::check_listen(&listen)
                .map_err(|e| SettingField::Listen.refuse(e.to_string()))?;
        }
        let mut exports = BTreeMap::new();
        let mut audiences = BTreeMap::new();
        let (old_exports, old_audiences) = {
            let current = lock(&self.inner.settings);
            (current.exports.clone(), current.audiences.clone())
        };
        for (i, e) in r.exports.into_iter().enumerate() {
            let field = SettingField::Export(i);
            let path = PathBuf::from(e.path);
            settings::check_export(&e.name, &path).map_err(|e| field.refuse(e.to_string()))?;
            let audience =
                match ExportAudience::try_from(e.audience).unwrap_or(ExportAudience::Unspecified) {
                    // Unchanged; a new export is for trusted devices only.
                    ExportAudience::Unspecified if old_exports.contains_key(&e.name) => {
                        old_audiences.get(&e.name).cloned()
                    }
                    ExportAudience::Unspecified | ExportAudience::ExportTrusted => {
                        Some(AudienceSetting::Group(AudienceGroup::Trusted))
                    }
                    ExportAudience::ExportAnyone => None,
                    ExportAudience::ExportDevices => {
                        let mut list = Vec::new();
                        for fp in &e.devices {
                            let fp = fp.trim().to_lowercase();
                            if gannet_api::identity::parse_fingerprint(&fp).is_none() {
                                return Err(field.refuse(format!(
                                    "export {}: {fp:?} is not a device fingerprint",
                                    e.name
                                )));
                            }
                            list.push(fp);
                        }
                        Some(AudienceSetting::Devices(list))
                    }
                };
            if let Some(a) = audience {
                audiences.insert(e.name.clone(), a);
            }
            if exports.insert(e.name.clone(), path).is_some() {
                return Err(field.refuse(format!("export name {:?} is used twice", e.name)));
            }
        }
        let resolved = settings::resolve_exports(&exports)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let mut allowed_users = Vec::new();
        for (i, user) in r.allowed_users.iter().enumerate() {
            let user = user.trim();
            if user.is_empty() {
                continue;
            }
            gannet_api::Access::check_entry(user)
                .map_err(|e| SettingField::AllowedUser(i).refuse(e.to_string()))?;
            allowed_users.push(user.to_string());
        }

        let previous_listen = lock(&self.inner.settings).listen.clone();
        let saved = {
            let mut current = lock(&self.inner.settings);
            let next = Settings {
                name: (!name.is_empty()).then_some(name),
                listen: (!listen.is_empty()).then(|| listen.clone()),
                visible: current.visible,
                // On unless the file says otherwise.
                keep_awake: match r.keep_awake {
                    Some(on) => (!on).then_some(false),
                    None => current.keep_awake,
                },
                exports,
                audiences,
                allowed_users,
                receive_folder: (!r.receive_folder.trim().is_empty())
                    .then(|| PathBuf::from(r.receive_folder.trim())),
                ask_receive_folder: r.ask_receive_folder,
                encrypt: r.encrypt.unwrap_or(current.encrypt),
            };
            next.save(&self.inner.settings_path)
                .map_err(|e| Status::internal(e.to_string()))?;
            *current = next.clone();
            next
        };

        let mut notes = Vec::new();
        let mut restart_needed = false;
        if saved.allowed_users != self.inner.allowed_at_start {
            restart_needed = true;
            notes.push("allowed_users takes effect when the agent restarts.".to_string());
        }
        match &self.inner.sender {
            Some(sender) if !self.inner.exports_from_cli => {
                sender.set_audiences(settings::resolve_audiences(
                    &saved.exports,
                    &saved.audiences,
                ));
                sender.set_exports(resolved.into_iter().collect::<HashMap<_, _>>());
                notes.push("Exports apply now.".to_string());
            }
            Some(_) => {
                restart_needed = true;
                notes.push(
                    "This run uses the exports given with --export; the saved ones apply \
                     after a restart without --export."
                        .to_string(),
                );
            }
            None if !saved.exports.is_empty() || !listen.is_empty() => {
                restart_needed = true;
                notes.push(
                    "This agent was started without a sender; restart it to share the exports."
                        .to_string(),
                );
            }
            None => {}
        }
        // The listen address applies at once: start, move or stop listening.
        if self.inner.sender.is_some() {
            let now = self.listen_addr();
            if listen.is_empty() {
                if !now.is_empty() {
                    self.stop_listening();
                    notes.push("This PC stopped listening; it only receives now.".to_string());
                }
            } else if saved.visible == Some(false) {
                notes.push(format!(
                    "This PC is not visible; it listens on {listen} when you make it visible."
                ));
            } else if now.is_empty()
                || (previous_listen.as_deref() != Some(listen.as_str()) && now != listen)
            {
                self.stop_listening();
                match self.start_listening(&listen) {
                    Ok(bound) => notes.push(format!("This PC listens on {bound} now.")),
                    Err(why) => notes.push(format!("Couldn't listen on {listen}: {why}.")),
                }
            }
        }
        // A new name shows on the network at once.
        self.name_changed();
        self.encrypt_changed();
        if let Some(why) = self.announce() {
            notes.push(format!("This PC could not announce its new name: {why}."));
        }
        Ok(Response::new(UpdateSettingsResponse {
            settings: Some(to_api(&saved)),
            exports_in_effect: self.exports_in_effect(),
            restart_needed,
            message: notes.join(" "),
        }))
    }

    async fn quit(&self, _: Request<QuitRequest>) -> Result<Response<QuitResponse>, Status> {
        if !self.inner.service.is_empty() {
            return Err(Status::failed_precondition(format!(
                "the agent runs as the Windows service {}; stop it there",
                self.inner.service
            )));
        }
        self.inner.quit.notify_one();
        Ok(Response::new(QuitResponse {}))
    }

    async fn set_visible(&self, req: Request<Visibility>) -> Result<Response<Visibility>, Status> {
        let visible = req.into_inner().visible;
        if self.inner.sender.is_none() {
            return Err(Status::failed_precondition("this agent has no sender"));
        }
        let mut next = lock(&self.inner.settings).clone();
        if visible {
            if self.listen_addr().is_empty() {
                let addr = next
                    .listen
                    .clone()
                    .unwrap_or_else(|| DEFAULT_LISTEN.to_owned());
                self.start_listening(&addr).map_err(|why| {
                    Status::unavailable(format!("cannot listen on {addr}: {why}"))
                })?;
                next.listen = Some(addr);
            }
            next.visible = None;
        } else {
            self.stop_listening();
            next.visible = Some(false);
        }
        next.save(&self.inner.settings_path)
            .map_err(|e| Status::internal(e.to_string()))?;
        *lock(&self.inner.settings) = next;
        Ok(Response::new(Visibility {
            visible: !self.listen_addr().is_empty(),
            listen: self.listen_addr(),
        }))
    }

    async fn list_devices(
        &self,
        req: Request<ListDevicesRequest>,
    ) -> Result<Response<DeviceList>, Status> {
        if req.into_inner().look {
            self.look_up();
            let until = Instant::now() + lookup::WAIT;
            while self.inner.lookups.asking() && Instant::now() < until {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        Ok(Response::new(self.device_list()?))
    }

    async fn add_device(
        &self,
        req: Request<DeviceAddress>,
    ) -> Result<Response<DeviceList>, Status> {
        let Some(discovery) = &self.inner.discovery else {
            return Err(Status::failed_precondition(
                "this agent does not keep devices",
            ));
        };
        discovery
            .add(&req.into_inner().address)
            .map_err(Status::invalid_argument)?;
        Ok(Response::new(self.device_list()?))
    }

    async fn remove_device(
        &self,
        req: Request<DeviceAddress>,
    ) -> Result<Response<DeviceList>, Status> {
        let Some(discovery) = &self.inner.discovery else {
            return Err(Status::failed_precondition(
                "this agent does not keep devices",
            ));
        };
        discovery
            .remove(&req.into_inner().address)
            .map_err(Status::internal)?;
        Ok(Response::new(self.device_list()?))
    }

    async fn list_trusted(
        &self,
        _: Request<ListTrustedRequest>,
    ) -> Result<Response<TrustedList>, Status> {
        Ok(Response::new(self.trusted_list()))
    }

    async fn untrust(&self, req: Request<DeviceRef>) -> Result<Response<TrustedList>, Status> {
        let fp = parse_fp(&req.into_inner().fingerprint)?;
        if !self
            .trust()?
            .remove(&fp)
            .map_err(|e| Status::internal(e.to_string()))?
        {
            return Err(Status::not_found("this PC does not trust that device"));
        }
        Ok(Response::new(self.trusted_list()))
    }

    async fn start_pairing(
        &self,
        req: Request<PairTarget>,
    ) -> Result<Response<ApiPairing>, Status> {
        let r = req.into_inner();
        let trust = self.trust()?;
        let expect = match r.fingerprint.trim() {
            "" => None,
            fp => Some(parse_fp(fp)?),
        };
        let addr = resolve(r.address.trim()).map_err(Status::invalid_argument)?;
        Ok(Response::new(to_api_pairing(
            trust.start_pairing(addr, expect),
        )))
    }

    async fn set_trusted_ask(
        &self,
        req: Request<gannet_api::v1::TrustedAsk>,
    ) -> Result<Response<TrustedList>, Status> {
        let r = req.into_inner();
        let fp = parse_fp(&r.fingerprint)?;
        if !self
            .trust()?
            .set_ask(&fp, r.ask)
            .map_err(|e| Status::internal(e.to_string()))?
        {
            return Err(Status::not_found("this PC does not trust that device"));
        }
        Ok(Response::new(self.trusted_list()))
    }

    async fn list_pairings(
        &self,
        _: Request<ListPairingsRequest>,
    ) -> Result<Response<PairingList>, Status> {
        Ok(Response::new(self.pairing_list()))
    }

    async fn answer_pairing(
        &self,
        req: Request<PairingAnswer>,
    ) -> Result<Response<PairingList>, Status> {
        let r = req.into_inner();
        let fp = parse_fp(&r.fingerprint)?;
        if !self.trust()?.answer(&fp, r.accept) {
            return Err(Status::not_found(
                "no request to pair from that device (it may have run out)",
            ));
        }
        Ok(Response::new(self.pairing_list()))
    }

    async fn send_drop(&self, req: Request<SendDropRequest>) -> Result<Response<SentDrop>, Status> {
        let r = req.into_inner();
        let drops = self.drops()?;
        let expect = match r.fingerprint.trim() {
            "" => None,
            fp => Some(parse_fp(fp)?),
        };
        let addr = if expect.is_some() {
            let (service, r) = (self.clone(), r.clone());
            tokio::task::spawn_blocking(move || {
                service.reach_again(r.address.trim(), &r.fingerprint.trim().to_lowercase())
            })
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .map(|(addr, _)| addr)
        } else {
            resolve(r.address.trim())
        }
        .map_err(Status::invalid_argument)?;
        let listen = self.listen_addr();
        let Some(port) = listen.parse::<SocketAddr>().ok().map(|a| a.port()) else {
            return Err(Status::failed_precondition(
                "make this PC visible first: the other PC copies the files from it",
            ));
        };
        let path = PathBuf::from(r.path.trim());
        if !path.is_absolute() {
            return Err(Status::invalid_argument(
                "the path must be absolute, on the agent's machine",
            ));
        }
        // The name this PC knows the other one by, for the list.
        let peer_name = expect
            .and_then(|fp| {
                let hex = gannet_api::identity::fingerprint_hex(&fp);
                self.device_list()
                    .ok()?
                    .devices
                    .into_iter()
                    .find(|d| d.fingerprint == hex)
                    .map(|d| d.name)
            })
            .unwrap_or_else(|| r.address.trim().to_owned());
        let sent = drops
            .send(
                &path,
                addr,
                expect,
                &peer_name,
                port,
                r.filter.unwrap_or_default(),
            )
            .map_err(Status::invalid_argument)?;
        Ok(Response::new(to_api_sent(sent)))
    }

    async fn list_drops(&self, _: Request<ListDropsRequest>) -> Result<Response<DropList>, Status> {
        Ok(Response::new(self.drop_list()))
    }

    async fn disk_space(
        &self,
        req: Request<gannet_api::v1::DiskSpaceRequest>,
    ) -> Result<Response<gannet_api::v1::DiskSpaceReply>, Status> {
        let path = PathBuf::from(req.into_inner().path.trim());
        if !path.is_absolute() {
            return Err(Status::invalid_argument("give a full path"));
        }
        let ((free, total), new_folder) = tokio::task::spawn_blocking(move || {
            gannet_sys::direct::disk_space(&path).map(|space| (space, !path.exists()))
        })
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        // Not found: no disk there now, so nothing could be copied to it.
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::PermissionDenied => Status::permission_denied(e.to_string()),
            _ => Status::not_found(e.to_string()),
        })?;
        Ok(Response::new(gannet_api::v1::DiskSpaceReply {
            free,
            total,
            new_folder,
        }))
    }

    async fn preview_files(
        &self,
        req: Request<gannet_api::v1::PreviewRequest>,
    ) -> Result<Response<gannet_api::v1::PreviewPage>, Status> {
        let r = req.into_inner();
        let source = self.preview_source(&r.sources, &r.from, &r.device, &r.root, &r.sub_path)?;
        let filter = to_filter(r.filter.unwrap_or_default()).map_err(Status::invalid_argument)?;
        // Each source has its own ticks; the rest is the same for all.
        let mut filters: Vec<Filter> = r
            .source_picks
            .into_iter()
            .map(|p| Filter {
                picks: gannet_api::copy::picks_of(p.picks),
                ..filter.clone()
            })
            .collect();
        if filters.is_empty() {
            filters.push(filter);
        }
        let listing = self.inner.previews.listing(source);
        let ask = crate::preview::Ask {
            show: r.show,
            offset: r.offset,
            limit: r.limit,
            tree: r.tree,
            folders: r.folders,
        };
        let page = tokio::task::spawn_blocking(move || listing.page(&filters, &ask))
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(page))
    }

    async fn cancel_preview(
        &self,
        req: Request<gannet_api::v1::PreviewCancel>,
    ) -> Result<Response<gannet_api::v1::PreviewCancel>, Status> {
        let r = req.into_inner();
        let source = self.preview_source(&r.sources, &r.from, &r.device, &r.root, &r.sub_path)?;
        self.inner.previews.cancel(&source.key());
        Ok(Response::new(r))
    }

    async fn list_outbound(
        &self,
        _: Request<gannet_api::v1::ListOutboundRequest>,
    ) -> Result<Response<gannet_api::v1::OutboundList>, Status> {
        Ok(Response::new(self.outbound_list()))
    }

    async fn stop_outbound(
        &self,
        req: Request<gannet_api::v1::OutboundRef>,
    ) -> Result<Response<gannet_api::v1::OutboundList>, Status> {
        let id = req.into_inner().id;
        let stopped = self.inner.sender.as_ref().is_some_and(|s| s.stop_job(id));
        if !stopped {
            return Err(Status::not_found(format!(
                "nothing is copying {id} from this PC now"
            )));
        }
        Ok(Response::new(self.outbound_list()))
    }

    async fn cancel_drop(&self, req: Request<DropRef>) -> Result<Response<DropList>, Status> {
        if !self.drops()?.cancel(&req.into_inner().token) {
            return Err(Status::not_found("no such drop in progress"));
        }
        Ok(Response::new(self.drop_list()))
    }

    async fn accept_offer(
        &self,
        req: Request<AcceptOfferRequest>,
    ) -> Result<Response<JobRef>, Status> {
        let r = req.into_inner();
        let dest = (!r.dest.trim().is_empty()).then(|| PathBuf::from(r.dest.trim()));
        let id = self.accept(r.id, dest)?;
        Ok(Response::new(JobRef { id }))
    }

    async fn decline_offer(&self, req: Request<OfferRef>) -> Result<Response<DropList>, Status> {
        let id = req.into_inner().id;
        if !self.drops()?.decline(id) {
            return Err(Status::not_found(format!("no offer {id} waiting")));
        }
        Ok(Response::new(self.drop_list()))
    }

    async fn get_job_report(&self, req: Request<JobRef>) -> Result<Response<ApiJobReport>, Status> {
        let id = req.into_inner().id;
        let path = match self.job(id) {
            Ok(job) if job.is_running() => {
                return Err(Status::failed_precondition(format!(
                    "job {id} is still running; its report is written when it ends"
                )));
            }
            Ok(job) => lock(&job.report_path).clone().map(PathBuf::from),
            Err(e) => {
                let history = lock(&self.inner.history);
                let past = history.get(&id).ok_or(e)?;
                past.report.clone()
            }
        };
        let path = path.ok_or_else(|| Status::not_found(format!("job {id} has no report")))?;
        let json = std::fs::read_to_string(&path)
            .map_err(|e| Status::not_found(format!("cannot read {}: {e}", path.display())))?;
        Ok(Response::new(ApiJobReport {
            job: id,
            path: display_path(&path),
            json,
        }))
    }

    async fn list_peer_exports(
        &self,
        req: Request<gannet_api::v1::PeerRef>,
    ) -> Result<Response<gannet_api::v1::PeerExports>, Status> {
        let gannet_api::v1::PeerRef { from, device } = req.into_inner();
        resolve(&from).map_err(Status::invalid_argument)?;
        let cfg = self.browse_config(&device);
        let (service, at) = (self.clone(), from.clone());
        let names = tokio::task::spawn_blocking(move || {
            service.ask_peer(&at, &device, &cfg, |addr, cfg| {
                gannet_core::receiver::browse::list_exports(addr, cfg)
            })
        })
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .map_err(|e| browse_status(&from, &e))?;
        Ok(Response::new(gannet_api::v1::PeerExports { names }))
    }

    async fn list_peer_dir(
        &self,
        req: Request<gannet_api::v1::PeerDirRequest>,
    ) -> Result<Response<gannet_api::v1::PeerDir>, Status> {
        let r = req.into_inner();
        resolve(&r.from).map_err(Status::invalid_argument)?;
        let path = r.path.trim_matches('/').to_owned();
        if !path.is_empty() {
            gannet_core::scan::validate_rel_path(&path).map_err(|p| {
                Status::invalid_argument(format!("{path:?} is not a valid folder path: {p:?}"))
            })?;
        }
        let cfg = self.browse_config(&r.device);
        let (service, at) = (self.clone(), r.clone());
        let listing = tokio::task::spawn_blocking(move || {
            let path = (!path.is_empty()).then_some(path);
            service.ask_peer(&at.from, &at.device, &cfg, |addr, cfg| {
                gannet_core::receiver::browse::list_dir(addr, cfg, &at.root, path.as_deref())
            })
        })
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .map_err(|e| browse_status(&r.from, &e))?;
        Ok(Response::new(gannet_api::v1::PeerDir {
            entries: listing
                .entries
                .into_iter()
                .map(|e| gannet_api::v1::PeerDirEntry {
                    name: e.name,
                    dir: e.dir,
                    size: e.size,
                    mtime: e.mtime,
                })
                .collect(),
            truncated: listing.truncated,
        }))
    }
}

/// A failed browse: the sender could not be reached, refused, or is too old.
fn browse_status(from: &str, e: &gannet_core::error::Error) -> Status {
    match e {
        gannet_core::error::Error::Network(msg)
            if msg.contains("not exported") || msg.contains("cannot list") =>
        {
            Status::not_found(msg.clone())
        }
        gannet_core::error::Error::Network(msg) if msg.contains("browsing needs") => {
            Status::failed_precondition(msg.clone())
        }
        other => Status::unavailable(format!("cannot reach the sender {from}: {other}")),
    }
}

fn to_api(s: &Settings) -> AgentSettings {
    AgentSettings {
        listen: s.listen.clone().unwrap_or_default(),
        exports: s
            .exports
            .iter()
            .map(|(name, path)| {
                let (audience, devices) = api_audience(s.audiences.get(name));
                Export {
                    name: name.clone(),
                    path: display_path(path),
                    audience,
                    devices,
                }
            })
            .collect(),
        allowed_users: s.allowed_users.clone(),
        device_name: s.name.clone().unwrap_or_default(),
        receive_folder: s
            .receive_folder
            .as_deref()
            .map(display_path)
            .unwrap_or_default(),
        ask_receive_folder: s.ask_receive_folder,
        encrypt: Some(s.encrypt),
        keep_awake: Some(s.keep_awake != Some(false)),
        ..Default::default()
    }
}

/// An export's audience for the API (no entry: anyone).
fn api_audience(a: Option<&AudienceSetting>) -> (i32, Vec<String>) {
    match a {
        None | Some(AudienceSetting::Group(AudienceGroup::Anyone)) => {
            (ExportAudience::ExportAnyone as i32, Vec::new())
        }
        Some(AudienceSetting::Group(AudienceGroup::Trusted)) => {
            (ExportAudience::ExportTrusted as i32, Vec::new())
        }
        Some(AudienceSetting::Devices(list)) => {
            (ExportAudience::ExportDevices as i32, list.clone())
        }
    }
}

fn to_api_pairing(p: crate::trust::Pairing) -> ApiPairing {
    let (state, detail) = match p.state {
        PairState::Waiting => (PairingState::PairingWaiting, String::new()),
        PairState::Accepted => (PairingState::PairingAccepted, String::new()),
        PairState::Declined(why) => (PairingState::PairingDeclined, why),
        PairState::Failed(why) => (PairingState::PairingFailed, why),
    };
    ApiPairing {
        id: p.id,
        incoming: p.incoming,
        name: p.name,
        words: p
            .fingerprint
            .map(|fp| gannet_api::identity::words(&fp))
            .unwrap_or_default(),
        fingerprint: p
            .fingerprint
            .map(|fp| gannet_api::identity::fingerprint_hex(&fp))
            .unwrap_or_default(),
        code: p.code,
        state: state as i32,
        detail,
        address: p.address,
    }
}

fn to_api_sent(d: crate::drops::Sent) -> SentDrop {
    let filter = (d.filter != gannet_api::v1::Filter::default()).then_some(d.filter);
    let (state, detail) = match d.state {
        SentState::Preparing => (DropState::DropPreparing, String::new()),
        SentState::Offered => (DropState::DropOffered, String::new()),
        SentState::Copying => (DropState::DropCopying, String::new()),
        SentState::Done => (DropState::DropDone, String::new()),
        SentState::Declined => (DropState::DropDeclined, String::new()),
        SentState::Failed(why) => (DropState::DropFailed, why),
        SentState::Cancelled => (DropState::DropCancelled, String::new()),
        SentState::Expired => (DropState::DropExpired, String::new()),
    };
    SentDrop {
        token: d.token,
        path: display_path(&d.path),
        item: d.item,
        dir: d.dir,
        files: d.files,
        bytes: d.bytes,
        device_name: d.peer_name,
        fingerprint: d
            .peer
            .map(|fp| gannet_api::identity::fingerprint_hex(&fp))
            .unwrap_or_default(),
        address: d.address,
        state: state as i32,
        detail,
        filter,
        created_unix: d.created_unix,
    }
}

/// A PC's name as a folder name: characters Windows refuses become `_`.
fn folder_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control() || r#"<>:"/\|?*"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_end_matches('.').trim().to_owned();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "unnamed PC".into()
    } else {
        cleaned
    }
}

/// A fingerprint from a client.
fn parse_fp(hex: &str) -> Result<[u8; 32], Status> {
    gannet_api::identity::parse_fingerprint(hex.trim())
        .ok_or_else(|| Status::invalid_argument(format!("{hex:?} is not a device fingerprint")))
}

/// A path as people write it (no `\\?\` prefix from canonicalization).
fn display_path(p: &Path) -> String {
    let s = p.display().to_string();
    s.strip_prefix(r"\\?\").map_or(s.clone(), str::to_string)
}

/// The account this process runs as, for people: `DOMAIN\name`, `SYSTEM`
/// or a Unix user name. Empty when it cannot be told.
fn current_account() -> String {
    let env = |k| std::env::var(k).ok().filter(|v: &String| !v.is_empty());
    #[cfg(windows)]
    {
        // A SYSTEM service's environment names the machine account.
        if gannet_sys::access::current_user().is_ok_and(|sid| sid == "S-1-5-18") {
            return "SYSTEM".into();
        }
        match (env("USERDOMAIN"), env("USERNAME")) {
            (Some(d), Some(u)) => format!("{d}\\{u}"),
            (None, Some(u)) => u,
            _ => String::new(),
        }
    }
    #[cfg(not(windows))]
    {
        env("USER").or_else(|| env("LOGNAME")).unwrap_or_default()
    }
}

/// This machine's name.
fn hostname() -> String {
    let env = |k| std::env::var(k).ok().filter(|v: &String| !v.is_empty());
    env("COMPUTERNAME")
        .or_else(|| env("HOSTNAME"))
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "unknown".into())
}

/// The core filter for an API one; patterns are checked here so that a
/// bad one is refused before the job starts.
pub(crate) fn to_filter(f: gannet_api::v1::Filter) -> Result<Filter, String> {
    let globs = |v: Vec<String>| -> Result<Vec<Glob>, String> {
        v.iter()
            .map(|p| Glob::new(p).map_err(|e| e.to_string()))
            .collect()
    };
    let frames = match (f.frame_first, f.frame_last) {
        (None, None) => None,
        (a, b) => {
            let r = FrameRange {
                first: a.unwrap_or(0),
                last: b.unwrap_or(u64::MAX),
            };
            if r.first > r.last {
                return Err("frame range: first frame is after the last".into());
            }
            Some(r)
        }
    };
    Ok(Filter {
        include: globs(f.include)?,
        exclude: globs(f.exclude)?,
        frames,
        frames_keep_other: f.frames_keep_other,
        min_size: f.min_size,
        max_size: f.max_size,
        newer_than: f.newer_than,
        older_than: f.older_than,
        picks: gannet_api::copy::picks_of(f.picks),
        several: false,
    })
}

/// Tell the PC that `job` copied from how it ended, in the background: only
/// this one knows whether what was sent is in place.
fn tell_the_sender(inner: &Inner, job: &Job, end: CopyEnd) {
    let id = job.progress.sender_job.load(Ordering::Relaxed);
    let (Some(drops), None, true) = (&inner.drops, &job.served, id > 0) else {
        return;
    };
    let Some(addr) = job.sender_addr() else {
        return;
    };
    let peer = gannet_api::identity::parse_fingerprint(&job.request.expect_fingerprint);
    drops.copy_ended(addr, id, peer, end);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_copy_same_journal() {
        let a = journal_key("h:1", "scans", "reel1", "/d");
        assert_eq!(a, journal_key("h:1", "scans", "reel1", "/d"));
        assert_ne!(a, journal_key("h:1", "scans", "reel2", "/d"));
        assert_ne!(a, journal_key("h:1", "scans", "", "/d"));
        assert_eq!(a.len(), 32);
    }

    /// A job is looked at while its report is made at its end, and neither
    /// waits for the other for good.
    #[test]
    fn a_job_is_looked_at_while_its_report_is_made() {
        let tmp = tempfile::tempdir().unwrap();
        let service = AgentService::new(tmp.path().join("state"));
        let request = SubmitJobRequest {
            dest: tmp.path().join("dst").display().to_string(),
            ..Default::default()
        };
        let source = Source::One(tmp.path().join("a.mov"));
        let (job, _) = service
            .new_job(request, Some(source), &Filter::default())
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let looks: [fn(&Job); 2] = [
            |j| drop(j.status()),
            |j| drop(j.report(&Outcome::Cancelled, 1)),
        ];
        for look in looks {
            let (job, tx) = (Arc::clone(&job), tx.clone());
            std::thread::spawn(move || {
                (0..20_000).for_each(|_| look(&job));
                let _ = tx.send(());
            });
        }
        for _ in looks {
            rx.recv_timeout(Duration::from_secs(30))
                .expect("they wait for each other");
        }
    }

    /// While it copies, a job lists the files being copied, then the ones
    /// just done (the latest first), the waiting ones, and those that were
    /// there before; once it ended, in the source's order.
    #[test]
    fn a_running_job_lists_what_it_is_doing_first() {
        use gannet_core::journal::{Journal, SqliteJournal};
        use gannet_core::lifecycle::FileState as S;
        use gannet_core::manifest::{FileMeta, ManifestEntry};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("j.db");
        let mut j = SqliteJournal::open(&path).unwrap();
        let entries: Vec<ManifestEntry> = (0..7)
            .map(|id| ManifestEntry {
                id,
                rel_path: format!("f{id}"),
                size: 1,
                mtime: 0,
                meta: FileMeta::default(),
            })
            .collect();
        j.add_entries(&entries).unwrap();
        let hash = gannet_core::hash::Hasher::default().finish();
        // 0 was there before; 2 and 5 were copied now, 5 last.
        for f in [0, 2, 5] {
            for s in [S::Sending, S::Written, S::Verified, S::Committing] {
                j.set_state(f, s, Some(hash)).unwrap();
            }
            j.set_state(f, S::Committed, None).unwrap();
        }
        let activity = gannet_core::receiver::Activity {
            receiving: vec![6, 3],
            arrived: vec![],
            ended: vec![2, 5],
            ..Default::default()
        };
        let list = |a, offset, limit| {
            let r = gannet_api::v1::JobFilesRequest {
                offset,
                limit,
                ..Default::default()
            };
            job_files(&path, &JobStatus::default(), a, &r)
                .unwrap()
                .files
                .iter()
                .map(|f| format!("{} {}", f.path, f.state))
                .collect::<Vec<_>>()
        };
        let running = [
            "f6 copying",
            "f3 copying",
            "f5 done",
            "f2 done",
            "f1 pending",
            "f4 pending",
            "f0 done",
        ];
        assert_eq!(list(Some(&activity), 0, 0), running);
        assert_eq!(list(Some(&activity), 1, 3), running[1..4]);
        // Many that arrived do not push the ones just done out of view.
        let many = gannet_core::receiver::Activity {
            receiving: vec![6, 3, 1],
            arrived: vec![4, 0],
            ended: vec![2, 5],
            ..Default::default()
        };
        let order: Vec<String> = list(Some(&many), 0, 0);
        assert_eq!(order[0], "f4 copying", "the next to be done");
        assert_eq!(order[1..4], ["f6 copying", "f3 copying", "f1 copying"]);
        assert_eq!(order[4..6], ["f5 done", "f2 done"]);
        // How far each is: received, read back, or not said.
        let amount = |received, read_back| gannet_core::receiver::Amount {
            received,
            read_back,
        };
        let far = gannet_core::receiver::Activity {
            receiving: vec![6, 3],
            arrived: vec![4],
            amounts: [(6, amount(7, None)), (4, amount(9, Some(5)))].into(),
            ..Default::default()
        };
        let r = gannet_api::v1::JobFilesRequest::default();
        let files = job_files(&path, &JobStatus::default(), Some(&far), &r).unwrap();
        let first: Vec<_> = files.files[..4]
            .iter()
            .map(|f| (f.path.as_str(), f.bytes, f.reading_back))
            .collect();
        assert_eq!(first[0], ("f4", Some(5), true));
        assert_eq!(first[1], ("f6", Some(7), false));
        assert_eq!(first[2], ("f3", None, false));
        assert_eq!((first[3].1, first[3].2), (None, false));
        let ended = list(None, 0, 0);
        assert_eq!(ended[0], "f0 done");
        assert_eq!(ended[6], "f6 pending");
    }
}
