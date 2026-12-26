//! The window's connection to the local agent.
//!
//! All gRPC runs on a tokio runtime on its own thread, never on the UI
//! thread: a missing or slow agent must not freeze the window. The link
//! writes what it learns into a shared [`Snapshot`]; the window reads it on a
//! timer and redraws when its revision changed.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use gannet_api::Endpoint;
use gannet_api::SettingField;
use gannet_api::tonic::transport::Channel;
use gannet_api::v1::agent_client::AgentClient;
use gannet_api::v1::{
    AcceptOfferRequest, DeviceRef, DropRef, ListDropsRequest, ListPairingsRequest,
    ListTrustedRequest, OfferRef, PairTarget, PairingAnswer, SendDropRequest, TrustedAsk,
};
use gannet_api::v1::{
    AgentSettings, ConflictPolicy, DeviceAddress, DeviceList, GetAgentInfoRequest,
    GetSettingsRequest, JobFiles, JobFilesRequest, JobRef, JobRefs, LeftOut, ListDevicesRequest,
    ListJobsRequest, PeerDir, PeerDirRequest, PeerRef, QuitRequest, ResolveConflictsRequest,
    SubmitJobRequest, UpdateSettingsResponse, Visibility,
};
use gannet_api::v1::{
    CheckFilesRequest, CheckPlan, ChecksumsPlan, PlanCheckRequest, PlanChecksumsRequest,
    SaveChecksumsRequest, SaveChecksumsUpdate,
};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::StreamExt;

use crate::model::{Connection, Snapshot, is_running};
use crate::settings_model::{SaveError, SaveResult};

/// How often the job list is asked for.
const LIST_EVERY: Duration = Duration::from_millis(250);
/// Wait before trying to reach the agent again.
const RETRY_EVERY: Duration = Duration::from_secs(1);
/// How often the agent's info is asked for (exports can change).
const INFO_EVERY: Duration = Duration::from_secs(2);
/// Longest wait for one connect or one ListJobs answer.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// Longest wait for SubmitJob (the agent first reaches the sender).
const SUBMIT_TIMEOUT: Duration = Duration::from_secs(30);

/// How far saving checksums is, until what was saved or why it was not.
pub type SavingNews = mpsc::UnboundedReceiver<Result<SaveChecksumsUpdate, String>>;

/// What a submit came to: the new job's ID, or why there is none.
pub type SubmitResult = Result<u64, String>;

/// What the agent says about a target folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetSpace {
    /// It can be reached.
    There {
        /// Bytes this account may still write there.
        free: u64,
        /// The disk's size.
        total: u64,
        /// The folder does not exist yet.
        new_folder: bool,
    },
    /// Its drive or share is not there now.
    Gone,
}

/// A request from the window.
#[derive(Debug)]
pub enum Command {
    /// Stop a running job.
    Cancel(u64),
    /// Stop what another PC copies from this one.
    StopOutbound(u64),
    /// Pause a running or queued job.
    Pause(u64),
    /// Run an ended job again; the new job's ID goes back on the channel.
    Resume(u64, oneshot::Sender<SubmitResult>),
    /// Run ended targets of one copy again, together.
    ResumeTogether(Vec<u64>, oneshot::Sender<SubmitResult>),
    /// Go on with a move without this target.
    LeaveOut(u64, oneshot::Sender<Result<LeftOut, String>>),
    /// Start a copy; the answer goes back on the channel.
    Submit(Box<SubmitJobRequest>, oneshot::Sender<SubmitResult>),
    /// Run an ended job again with decisions for its conflicts; the new
    /// job's ID goes back on the channel.
    Resolve(ResolveConflictsRequest, oneshot::Sender<SubmitResult>),
    /// Free and total space where a folder on this PC is.
    DiskSpace(String, oneshot::Sender<Result<TargetSpace, String>>),
    /// What a copy of files on this PC would take with a filter.
    Preview(
        Box<gannet_api::v1::PreviewRequest>,
        oneshot::Sender<Result<gannet_api::v1::PreviewPage, String>>,
    ),
    /// Stop listing those sources.
    CancelPreview(gannet_api::v1::PreviewCancel),
    /// Fetch a page of a job's files.
    Files(JobFilesRequest, oneshot::Sender<Result<JobFiles, String>>),
    /// Where a job's checksum list would go.
    /// Read a checksum list for a check.
    PlanCheck(PlanCheckRequest, oneshot::Sender<Result<CheckPlan, String>>),
    /// Start a check.
    CheckFiles(CheckFilesRequest, oneshot::Sender<SubmitResult>),
    PlanChecksums(
        PlanChecksumsRequest,
        oneshot::Sender<Result<ChecksumsPlan, String>>,
    ),
    /// Write a job's checksum list; stops when nobody listens any more.
    SaveChecksums(
        SaveChecksumsRequest,
        mpsc::UnboundedSender<Result<SaveChecksumsUpdate, String>>,
    ),
    /// Ask a sender for its exports.
    PeerExports(String, oneshot::Sender<Result<Vec<String>, String>>),
    /// Ask a sender for one folder of an export.
    PeerDir(PeerDirRequest, oneshot::Sender<Result<PeerDir, String>>),
    /// Read the agent's settings file.
    GetSettings(oneshot::Sender<Result<AgentSettings, String>>),
    /// Save settings; the answer says what took effect, or which field the
    /// agent refused.
    UpdateSettings(Box<AgentSettings>, oneshot::Sender<SaveResult>),
    /// Make this PC visible or not; the answer is where it listens now.
    SetVisible(bool, oneshot::Sender<Result<String, String>>),
    /// Stop the agent.
    Quit(oneshot::Sender<Result<(), String>>),
    /// Add (true) or forget (false) a device by address.
    Device(bool, String, oneshot::Sender<Result<DeviceList, String>>),
    /// Send, accept, decline or take back a drop; the answer is the job
    /// that copies an accepted offer (0 otherwise).
    Drop(DropCommand, oneshot::Sender<SubmitResult>),
    /// Pair, answer a pairing, stop trusting, or ask before receiving.
    Trust(TrustCommand, oneshot::Sender<Result<(), String>>),
}

/// What to do about trust.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustCommand {
    /// Ask the PC at an address (with its fingerprint) to pair.
    Pair(String, String),
    /// Accept (true) or decline a request to pair from a fingerprint.
    Answer(String, bool),
    /// Stop trusting a fingerprint.
    Untrust(String),
    /// Ask (true) or not before taking what a trusted PC sends.
    Ask(String, bool),
}

/// What to do with a drop.
#[derive(Debug, Clone, PartialEq)]
pub enum DropCommand {
    /// Send a file or folder to a PC.
    Send(Box<SendDropRequest>),
    /// Accept an offer, into a folder (empty: the receive folder).
    Accept(u64, String),
    /// Decline an offer.
    Decline(u64),
    /// Take back a drop this PC sent.
    Cancel(String),
}

/// Why a request could not be sent at all.
const LINK_ENDED: &str = "the connection to the agent has ended";

/// Handle to the link thread, held by the window.
#[derive(Debug, Clone)]
pub struct AgentLink {
    endpoint: Endpoint,
    snapshot: Arc<Mutex<Snapshot>>,
    commands: mpsc::UnboundedSender<Command>,
}

impl AgentLink {
    /// Start the link thread for `endpoint`. It runs until the process ends;
    /// closing the window does not touch the agent's jobs.
    pub fn start(endpoint: Endpoint) -> std::io::Result<Self> {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let (commands, rx) = mpsc::unbounded_channel();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("gannet-gui-agent")
            .enable_all()
            .build()?;
        let (ep, shared) = (endpoint.clone(), snapshot.clone());
        std::thread::Builder::new()
            .name("gannet-gui-agent".into())
            .spawn(move || runtime.block_on(run(ep, shared, rx)))?;
        Ok(Self {
            endpoint,
            snapshot,
            commands,
        })
    }

    /// The agent endpoint this link talks to.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The current state (cheap to call on every timer tick).
    pub fn revision(&self) -> u64 {
        lock(&self.snapshot).revision
    }

    /// A copy of the current state.
    pub fn snapshot(&self) -> Snapshot {
        lock(&self.snapshot).clone()
    }

    /// Ask the agent to cancel `id`. Returns at once; the result shows in
    /// the snapshot.
    /// Stop outbound copy `id` (another PC copying from this one).
    pub fn stop_outbound(&self, id: u64) {
        let _ = self.commands.send(Command::StopOutbound(id));
    }

    pub fn cancel(&self, id: u64) {
        {
            let mut s = lock(&self.snapshot);
            if s.cancelling.insert(id) {
                s.revision += 1;
            }
        }
        let _ = self.commands.send(Command::Cancel(id));
    }

    /// Another agent has taken over: what is known is the old one's.
    pub fn forget_info(&self) {
        let mut s = lock(&self.snapshot);
        s.info = None;
        s.revision += 1;
    }

    /// Show `message` where the link's own errors show, until the next one.
    pub fn set_error(&self, message: String) {
        let mut s = lock(&self.snapshot);
        s.error = Some(message);
        s.revision += 1;
    }

    /// The error shown was read.
    pub fn clear_error(&self) {
        lock(&self.snapshot).error = None;
    }

    /// Ask the agent to pause `id`. Returns at once; the result shows in
    /// the snapshot.
    pub fn pause(&self, id: u64) {
        let _ = self.commands.send(Command::Pause(id));
    }

    /// Ask the agent to run ended job `id` again. The channel gets the new
    /// job's ID or an error.
    pub fn resume(&self, id: u64) -> oneshot::Receiver<SubmitResult> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::Resume(_, tx))) =
            self.commands.send(Command::Resume(id, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Run ended targets `ids` of one copy again, together. The channel gets
    /// the first new job's ID or an error.
    pub fn resume_together(&self, ids: Vec<u64>) -> oneshot::Receiver<SubmitResult> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::ResumeTogether(_, tx))) =
            self.commands.send(Command::ResumeTogether(ids, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Go on with a move without target `id`: once the others have their
    /// copies, the originals are deleted. The channel gets what was deleted
    /// now, or an error.
    pub fn leave_out(&self, id: u64) -> oneshot::Receiver<Result<LeftOut, String>> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::LeaveOut(_, tx))) =
            self.commands.send(Command::LeaveOut(id, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Ask the agent to start a copy. The returned channel gets the new
    /// job's ID or an error; awaiting it does not need a tokio runtime.
    pub fn submit(&self, request: SubmitJobRequest) -> oneshot::Receiver<SubmitResult> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::Submit(_, tx))) =
            self.commands.send(Command::Submit(Box::new(request), tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Ask the agent to run ended job `job` again with `decision` for the
    /// conflicts at `paths` (all of them when empty). The channel gets the
    /// new job's ID or an error.
    pub fn resolve(
        &self,
        job: u64,
        decision: ConflictPolicy,
        paths: Vec<String>,
    ) -> oneshot::Receiver<SubmitResult> {
        let (tx, rx) = oneshot::channel();
        let request = ResolveConflictsRequest {
            job,
            decision: decision as i32,
            paths,
        };
        if let Err(mpsc::error::SendError(Command::Resolve(_, tx))) =
            self.commands.send(Command::Resolve(request, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Ask the sender `from` (through the agent) for its export names.
    pub fn peer_exports(&self, from: String) -> oneshot::Receiver<Result<Vec<String>, String>> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::PeerExports(_, tx))) =
            self.commands.send(Command::PeerExports(from, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Ask the sender `from` (through the agent) for folder `path` of export
    /// `root` (`""`: the export itself). `device` is its fingerprint, if
    /// known.
    pub fn peer_dir(
        &self,
        from: String,
        device: String,
        root: String,
        path: String,
    ) -> oneshot::Receiver<Result<PeerDir, String>> {
        let (tx, rx) = oneshot::channel();
        let request = PeerDirRequest {
            from,
            root,
            path,
            device,
        };
        if let Err(mpsc::error::SendError(Command::PeerDir(_, tx))) =
            self.commands.send(Command::PeerDir(request, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Read the agent's settings file.
    pub fn settings(&self) -> oneshot::Receiver<Result<AgentSettings, String>> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::GetSettings(tx))) =
            self.commands.send(Command::GetSettings(tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Ask the agent to check and save `settings`.
    pub fn update_settings(&self, settings: AgentSettings) -> oneshot::Receiver<SaveResult> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::UpdateSettings(_, tx))) = self
            .commands
            .send(Command::UpdateSettings(Box::new(settings), tx))
        {
            let _ = tx.send(Err(SaveError::general(LINK_ENDED)));
        }
        rx
    }

    /// Change the agent's settings file: read it fresh (another part of the
    /// window may have saved since), apply `change`, save. The answer has the
    /// settings as saved.
    pub fn change_settings(
        &self,
        change: impl FnOnce(&mut AgentSettings) + 'static,
    ) -> impl Future<Output = Result<UpdateSettingsResponse, String>> + 'static {
        const NO_ANSWER: &str = "the agent did not answer";
        let (fresh, link) = (self.settings(), self.clone());
        async move {
            let mut settings = fresh.await.map_err(|_| NO_ANSWER)??;
            change(&mut settings);
            let mut saved = link
                .update_settings(settings.clone())
                .await
                .map_err(|_| NO_ANSWER)?
                .map_err(|e| e.message)?;
            saved.settings.get_or_insert(settings);
            Ok(saved)
        }
    }

    /// Stop the agent. The channel gets why it doesn't, or that it does: its
    /// copies wind down first.
    pub fn quit_agent(&self) -> oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::Quit(tx))) =
            self.commands.send(Command::Quit(tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Make this PC visible on the network or not. The channel gets where it
    /// listens now (empty: not visible) or why it could not.
    pub fn set_visible(&self, visible: bool) -> oneshot::Receiver<Result<String, String>> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::SetVisible(_, tx))) =
            self.commands.send(Command::SetVisible(visible, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Add a device by `host:port` (`add`), or forget one added before.
    pub fn change_device(
        &self,
        add: bool,
        address: String,
    ) -> oneshot::Receiver<Result<DeviceList, String>> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::Device(_, _, tx))) =
            self.commands.send(Command::Device(add, address, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Pair, answer a pairing, stop trusting, or ask before receiving.
    pub fn trust_command(&self, command: TrustCommand) -> oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::Trust(_, tx))) =
            self.commands.send(Command::Trust(command, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Send, accept, decline or take back a drop.
    pub fn drop_command(&self, command: DropCommand) -> oneshot::Receiver<SubmitResult> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::Drop(_, tx))) =
            self.commands.send(Command::Drop(command, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Whether `path` (a folder on this PC) can be copied to, and the space
    /// there.
    pub fn disk_space(&self, path: String) -> oneshot::Receiver<Result<TargetSpace, String>> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::DiskSpace(_, tx))) =
            self.commands.send(Command::DiskSpace(path, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// What copying `request.sources` with its filter would take.
    pub fn preview(
        &self,
        request: gannet_api::v1::PreviewRequest,
    ) -> oneshot::Receiver<Result<gannet_api::v1::PreviewPage, String>> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::Preview(_, tx))) =
            self.commands.send(Command::Preview(Box::new(request), tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Stop listing what `cancel` names for previews.
    pub fn cancel_preview(&self, cancel: gannet_api::v1::PreviewCancel) {
        let _ = self.commands.send(Command::CancelPreview(cancel));
    }

    /// Read the checksum list `manifest`: what is in it, and where its files
    /// are looked for.
    pub fn plan_check(&self, manifest: String) -> oneshot::Receiver<Result<CheckPlan, String>> {
        let (tx, rx) = oneshot::channel();
        let request = PlanCheckRequest { manifest };
        if let Err(mpsc::error::SendError(Command::PlanCheck(_, tx))) =
            self.commands.send(Command::PlanCheck(request, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Start checking the files in a folder. The channel gets the new job's
    /// ID or an error.
    pub fn check_files(&self, request: CheckFilesRequest) -> oneshot::Receiver<SubmitResult> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::CheckFiles(_, tx))) =
            self.commands.send(Command::CheckFiles(request, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Ask where a job's checksum list would go.
    pub fn plan_checksums(
        &self,
        request: PlanChecksumsRequest,
    ) -> oneshot::Receiver<Result<ChecksumsPlan, String>> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::PlanChecksums(_, tx))) =
            self.commands.send(Command::PlanChecksums(request, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Have a job's checksum list written. Dropping what is returned stops
    /// it.
    pub fn save_checksums(&self, request: SaveChecksumsRequest) -> SavingNews {
        let (tx, rx) = mpsc::unbounded_channel();
        if let Err(mpsc::error::SendError(Command::SaveChecksums(_, tx))) =
            self.commands.send(Command::SaveChecksums(request, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }

    /// Fetch a page of a job's files and their state.
    pub fn files(&self, request: JobFilesRequest) -> oneshot::Receiver<Result<JobFiles, String>> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::Files(_, tx))) =
            self.commands.send(Command::Files(request, tx))
        {
            let _ = tx.send(Err(LINK_ENDED.into()));
        }
        rx
    }
}

/// What the agent answered about a check, or why there is no answer.
fn check_answer<T>(
    answer: Result<
        Result<gannet_api::tonic::Response<T>, gannet_api::tonic::Status>,
        tokio::time::error::Elapsed,
    >,
) -> Result<T, String> {
    match answer {
        Ok(Ok(r)) => Ok(r.into_inner()),
        Ok(Err(status)) if status.code() == gannet_api::tonic::Code::Unimplemented => {
            Err("this agent is too old to check files; update it".into())
        }
        Ok(Err(status)) => Err(gannet_api::status_text(&status)),
        Err(_) => Err("the agent did not answer in time".into()),
    }
}

/// Have a checksum list written and pass on what the agent says, until it
/// is through or nobody listens any more: then the agent stops too.
async fn save_checksums(
    mut client: AgentClient<Channel>,
    request: SaveChecksumsRequest,
    tell: mpsc::UnboundedSender<Result<SaveChecksumsUpdate, String>>,
) {
    let mut stream = match client.save_checksums(request).await {
        Ok(answer) => answer.into_inner(),
        Err(status) => {
            let _ = tell.send(Err(gannet_api::status_text(&status)));
            return;
        }
    };
    loop {
        let update = tokio::select! {
            update = stream.next() => update,
            () = tell.closed() => return,
        };
        let Some(update) = update else { return };
        let _ = tell.send(update.map_err(|status| gannet_api::status_text(&status)));
    }
}

/// Read the pairings and the trusted PCs into the snapshot (an agent from
/// before pairing has neither).
async fn refresh_trust(c: &mut AgentClient<Channel>, snapshot: &Arc<Mutex<Snapshot>>) {
    let pairings =
        tokio::time::timeout(CALL_TIMEOUT, c.list_pairings(ListPairingsRequest {})).await;
    let trusted = tokio::time::timeout(CALL_TIMEOUT, c.list_trusted(ListTrustedRequest {})).await;
    if let (Ok(Ok(p)), Ok(Ok(t))) = (pairings, trusted) {
        lock(snapshot).set_trust(p.into_inner(), t.into_inner());
    }
}

fn lock(m: &Mutex<Snapshot>) -> MutexGuard<'_, Snapshot> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Connect, poll and watch until the process ends.
async fn run(
    endpoint: Endpoint,
    snapshot: Arc<Mutex<Snapshot>>,
    mut commands: mpsc::UnboundedReceiver<Command>,
) {
    loop {
        lock(&snapshot).set_connection(Connection::Connecting);
        let client = match tokio::time::timeout(CALL_TIMEOUT, gannet_api::connect(&endpoint)).await
        {
            Ok(Ok(c)) => c,
            Ok(Err(e)) if gannet_api::is_access_denied(&e) => {
                lock(&snapshot).set_connection(Connection::AccessDenied);
                drain(
                    &mut commands,
                    &snapshot,
                    "this account may not use the agent",
                );
                tokio::time::sleep(RETRY_EVERY).await;
                continue;
            }
            _ => {
                lock(&snapshot).set_connection(Connection::AgentNotRunning);
                // Commands sent while nobody answers have nothing to act on.
                drain(&mut commands, &snapshot, "the agent is not running");
                tokio::time::sleep(RETRY_EVERY).await;
                continue;
            }
        };
        serve(client, &snapshot, &mut commands).await;
        lock(&snapshot).set_connection(Connection::AgentNotRunning);
        tokio::time::sleep(RETRY_EVERY).await;
    }
}

/// While connected: poll ListJobs, follow running jobs, run commands.
/// Returns when the agent stops answering.
async fn serve(
    client: AgentClient<Channel>,
    snapshot: &Arc<Mutex<Snapshot>>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) {
    // A restarted agent numbers its jobs from 1 again: start from its list,
    // not from what an earlier agent reported (the first tick is immediate).
    {
        let mut s = lock(snapshot);
        s.jobs.clear();
        s.cancelling.clear();
        s.session += 1;
        s.outbound_heard = false;
        s.drops_heard = false;
        // It may also be another version.
        s.info = None;
        s.revision += 1;
    }
    let watched = Arc::new(Mutex::new(BTreeSet::<u64>::new()));
    let mut tick = tokio::time::interval(LIST_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut info_tick = tokio::time::interval(INFO_EVERY);
    info_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = info_tick.tick() => {
                let mut c = client.clone();
                // An older agent has no GetAgentInfo: the header just omits it.
                if let Ok(Ok(info)) =
                    tokio::time::timeout(CALL_TIMEOUT, c.get_agent_info(GetAgentInfoRequest {})).await
                {
                    lock(snapshot).set_info(info.into_inner());
                }
                // An agent from before discovery has no devices to list.
                if let Ok(Ok(list)) =
                    tokio::time::timeout(CALL_TIMEOUT, c.list_devices(ListDevicesRequest::default())).await
                {
                    lock(snapshot).set_devices(list.into_inner());
                }
                // An agent from before drops has none.
                if let Ok(Ok(list)) =
                    tokio::time::timeout(CALL_TIMEOUT, c.list_drops(ListDropsRequest {})).await
                {
                    lock(snapshot).set_drops(list.into_inner());
                }
                refresh_trust(&mut c, snapshot).await;
            }
            _ = tick.tick() => {
                let mut c = client.clone();
                let answer =
                    tokio::time::timeout(CALL_TIMEOUT, c.list_jobs(ListJobsRequest {})).await;
                let Ok(Ok(answer)) = answer else { return };
                let jobs = answer.into_inner().jobs;
                let running: Vec<u64> =
                    jobs.iter().filter(|j| is_running(j)).map(|j| j.id).collect();
                {
                    let mut s = lock(snapshot);
                    s.set_connection(Connection::Connected);
                    s.apply_list(jobs);
                }
                // What other PCs copy from this one (an older agent: none).
                if let Ok(Ok(list)) = tokio::time::timeout(
                    CALL_TIMEOUT,
                    c.list_outbound(gannet_api::v1::ListOutboundRequest {}),
                )
                .await
                {
                    lock(snapshot).set_outbound(list.into_inner().outbound);
                }
                for id in running {
                    if watched.lock().unwrap_or_else(|p| p.into_inner()).insert(id) {
                        tokio::spawn(watch(client.clone(), id, snapshot.clone(), watched.clone()));
                    }
                }
            }
            // One branch for all commands: a pattern that does not match
            // would drop the command.
            Some(cmd) = commands.recv() => match cmd {
                Command::Submit(request, reply) => {
                    let mut c = client.clone();
                    let more = request.more_targets.len();
                    let answer =
                        tokio::time::timeout(SUBMIT_TIMEOUT, c.submit_job(*request)).await;
                    let _ = reply.send(match answer {
                        // An older agent knows the first target only.
                        Ok(Ok(job)) if job.get_ref().more.len() < more => {
                            Err("the agent is older than this window and copies to the \
                                 first target only; restart the agent, then start this again"
                                .into())
                        }
                        Ok(Ok(job)) => Ok(job.into_inner().id),
                        Ok(Err(status)) => Err(status.message().to_owned()),
                        Err(_) => Err("the agent did not answer in time".into()),
                    });
                    // Show the new job at once rather than at the next tick.
                    tick.reset_immediately();
                }
                Command::Resume(id, reply) => {
                    let mut c = client.clone();
                    let answer =
                        tokio::time::timeout(SUBMIT_TIMEOUT, c.resume_job(JobRef { id })).await;
                    let _ = reply.send(match answer {
                        Ok(Ok(job)) => Ok(job.into_inner().id),
                        Ok(Err(status)) => Err(status.message().to_owned()),
                        Err(_) => Err("the agent did not answer in time".into()),
                    });
                    tick.reset_immediately();
                }
                Command::ResumeTogether(ids, reply) => {
                    let mut c = client.clone();
                    let answer =
                        tokio::time::timeout(SUBMIT_TIMEOUT, c.resume_jobs(JobRefs { ids })).await;
                    let _ = reply.send(match answer {
                        Ok(Ok(jobs)) => (jobs.into_inner().ids.first().copied())
                            .ok_or_else(|| "the agent started nothing".to_owned()),
                        Ok(Err(status)) => Err(status.message().to_owned()),
                        Err(_) => Err("the agent did not answer in time".into()),
                    });
                    tick.reset_immediately();
                }
                Command::LeaveOut(id, reply) => {
                    // It may delete many originals: the list goes on meanwhile.
                    let mut c = client.clone();
                    tokio::spawn(async move {
                        let answer = c.leave_out_target(JobRef { id }).await;
                        let _ = reply.send(match answer {
                            Ok(left) => Ok(left.into_inner()),
                            Err(status) => Err(status.message().to_owned()),
                        });
                    });
                }
                Command::Pause(id) => {
                    let mut c = client.clone();
                    let result = c.pause_job(JobRef { id }).await;
                    let mut s = lock(snapshot);
                    match result {
                        Ok(_) => s.error = None,
                        Err(e) => {
                            s.error = Some(format!("Couldn't pause job {id}: {}", e.message()));
                        }
                    }
                    s.revision += 1;
                    drop(s);
                    tick.reset_immediately();
                }
                Command::Resolve(request, reply) => {
                    let mut c = client.clone();
                    let answer =
                        tokio::time::timeout(SUBMIT_TIMEOUT, c.resolve_conflicts(request)).await;
                    let _ = reply.send(match answer {
                        Ok(Ok(job)) => Ok(job.into_inner().id),
                        Ok(Err(status)) => Err(status.message().to_owned()),
                        Err(_) => Err("the agent did not answer in time".into()),
                    });
                    tick.reset_immediately();
                }
                // Browsing waits on the sender: answer from a task of its
                // own so the job list keeps updating meanwhile.
                Command::PeerExports(from, reply) => {
                    let mut c = client.clone();
                    tokio::spawn(async move {
                        let answer = tokio::time::timeout(
                            SUBMIT_TIMEOUT,
                            c.list_peer_exports(PeerRef {
                                from,
                                ..Default::default()
                            }),
                        )
                        .await;
                        let _ = reply.send(match answer {
                            Ok(Ok(r)) => Ok(r.into_inner().names),
                            Ok(Err(status)) => Err(gannet_api::status_text(&status)),
                            Err(_) => Err("the agent did not answer in time".into()),
                        });
                    });
                }
                Command::PeerDir(request, reply) => {
                    let mut c = client.clone();
                    tokio::spawn(async move {
                        let answer =
                            tokio::time::timeout(SUBMIT_TIMEOUT, c.list_peer_dir(request)).await;
                        let _ = reply.send(match answer {
                            Ok(Ok(r)) => Ok(r.into_inner()),
                            Ok(Err(status)) => Err(gannet_api::status_text(&status)),
                            Err(_) => Err("the agent did not answer in time".into()),
                        });
                    });
                }
                Command::GetSettings(reply) => {
                    let mut c = client.clone();
                    let answer =
                        tokio::time::timeout(CALL_TIMEOUT, c.get_settings(GetSettingsRequest {}))
                            .await;
                    let _ = reply.send(match answer {
                        Ok(Ok(r)) => Ok(r.into_inner()),
                        Ok(Err(status)) => Err(gannet_api::status_text(&status)),
                        Err(_) => Err("the agent did not answer in time".into()),
                    });
                }
                // Checking exports touches their folders (maybe on a share):
                // the job list keeps updating meanwhile.
                Command::UpdateSettings(request, reply) => {
                    let mut c = client.clone();
                    tokio::spawn(async move {
                        let answer =
                            tokio::time::timeout(SUBMIT_TIMEOUT, c.update_settings(*request)).await;
                        let _ = reply.send(match answer {
                            Ok(Ok(r)) => Ok(r.into_inner()),
                            Ok(Err(status)) => Err(SaveError {
                                field: SettingField::of(&status),
                                message: gannet_api::status_text(&status),
                            }),
                            Err(_) => Err(SaveError::general("the agent did not answer in time")),
                        });
                    });
                }
                Command::SetVisible(visible, reply) => {
                    let mut c = client.clone();
                    let answer = tokio::time::timeout(
                        SUBMIT_TIMEOUT,
                        c.set_visible(Visibility { visible, ..Default::default() }),
                    )
                    .await;
                    let _ = reply.send(match answer {
                        Ok(Ok(v)) => Ok(v.into_inner().listen),
                        Ok(Err(status)) => Err(gannet_api::status_text(&status)),
                        Err(_) => Err("the agent did not answer in time".into()),
                    });
                    // The header and Remote show the change at once.
                    info_tick.reset_immediately();
                }
                Command::Quit(reply) => {
                    let mut c = client.clone();
                    let answer =
                        tokio::time::timeout(CALL_TIMEOUT, c.quit(QuitRequest {})).await;
                    let _ = reply.send(match answer {
                        Ok(Ok(_)) => Ok(()),
                        Ok(Err(status)) => Err(gannet_api::status_text(&status)),
                        Err(_) => Err("the agent did not answer in time".into()),
                    });
                }
                Command::Device(add, address, reply) => {
                    let mut c = client.clone();
                    let request = DeviceAddress { address };
                    let answer = if add {
                        tokio::time::timeout(CALL_TIMEOUT, c.add_device(request)).await
                    } else {
                        tokio::time::timeout(CALL_TIMEOUT, c.remove_device(request)).await
                    };
                    let result = match answer {
                        Ok(Ok(list)) => Ok(list.into_inner()),
                        Ok(Err(status)) => Err(gannet_api::status_text(&status)),
                        Err(_) => Err("the agent did not answer in time".into()),
                    };
                    if let Ok(list) = &result {
                        lock(snapshot).set_devices(list.clone());
                    }
                    let _ = reply.send(result);
                }
                Command::Drop(command, reply) => {
                    let mut c = client.clone();
                    let answer: Result<Result<u64, gannet_api::tonic::Status>, _> =
                        match command {
                            DropCommand::Send(r) => {
                                let filter = r.filter.clone();
                                match tokio::time::timeout(CALL_TIMEOUT, c.send_drop(*r)).await {
                                    // An older agent would offer every file.
                                    Ok(Ok(sent)) if sent.get_ref().filter != filter => {
                                        let token = sent.into_inner().token;
                                        let _ = tokio::time::timeout(
                                            CALL_TIMEOUT,
                                            c.cancel_drop(DropRef { token }),
                                        )
                                        .await;
                                        Ok(Err(gannet_api::tonic::Status::failed_precondition(
                                            "the agent is an older version that can't leave \
                                             files out when sending; restart it, or clear \
                                             Files & Filters",
                                        )))
                                    }
                                    a => a.map(|a| a.map(|_| 0)),
                                }
                            }
                            DropCommand::Accept(id, dest) => tokio::time::timeout(
                                SUBMIT_TIMEOUT,
                                c.accept_offer(AcceptOfferRequest { id, dest }),
                            )
                            .await
                            .map(|a| a.map(|j| j.into_inner().id)),
                            DropCommand::Decline(id) => {
                                tokio::time::timeout(CALL_TIMEOUT, c.decline_offer(OfferRef { id }))
                                    .await
                                    .map(|a| a.map(|_| 0))
                            }
                            DropCommand::Cancel(token) => {
                                tokio::time::timeout(CALL_TIMEOUT, c.cancel_drop(DropRef { token }))
                                    .await
                                    .map(|a| a.map(|_| 0))
                            }
                        };
                    let result = match answer {
                        Ok(Ok(id)) => Ok(id),
                        Ok(Err(status)) => Err(gannet_api::status_text(&status)),
                        Err(_) => Err("the agent did not answer in time".into()),
                    };
                    // Show the new state at once.
                    if let Ok(Ok(list)) =
                        tokio::time::timeout(CALL_TIMEOUT, c.list_drops(ListDropsRequest {})).await
                    {
                        lock(snapshot).set_drops(list.into_inner());
                    }
                    let _ = reply.send(result);
                }
                Command::Trust(command, reply) => {
                    let mut c = client.clone();
                    let answer = match command {
                        TrustCommand::Pair(address, fingerprint) => tokio::time::timeout(
                            CALL_TIMEOUT,
                            c.start_pairing(PairTarget { address, fingerprint }),
                        )
                        .await
                        .map(|a| a.map(|_| ())),
                        TrustCommand::Answer(fingerprint, accept) => tokio::time::timeout(
                            CALL_TIMEOUT,
                            c.answer_pairing(PairingAnswer { fingerprint, accept }),
                        )
                        .await
                        .map(|a| a.map(|_| ())),
                        TrustCommand::Untrust(fingerprint) => {
                            tokio::time::timeout(CALL_TIMEOUT, c.untrust(DeviceRef { fingerprint }))
                                .await
                                .map(|a| a.map(|_| ()))
                        }
                        TrustCommand::Ask(fingerprint, ask) => tokio::time::timeout(
                            CALL_TIMEOUT,
                            c.set_trusted_ask(TrustedAsk { fingerprint, ask }),
                        )
                        .await
                        .map(|a| a.map(|_| ())),
                    };
                    let result = match answer {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(status)) => Err(gannet_api::status_text(&status)),
                        Err(_) => Err("the agent did not answer in time".into()),
                    };
                    refresh_trust(&mut c, snapshot).await;
                    // Trust shows in the device list too.
                    if let Ok(Ok(list)) =
                        tokio::time::timeout(CALL_TIMEOUT, c.list_devices(ListDevicesRequest::default())).await
                    {
                        lock(snapshot).set_devices(list.into_inner());
                    }
                    let _ = reply.send(result);
                }
                Command::Preview(request, reply) => {
                    let mut c = client.clone();
                    let answer = tokio::time::timeout(CALL_TIMEOUT, c.preview_files(*request)).await;
                    let _ = reply.send(match answer {
                        Ok(Ok(r)) => Ok(r.into_inner()),
                        Ok(Err(status)) => Err(status.message().to_owned()),
                        Err(_) => Err("the agent did not answer in time".into()),
                    });
                }
                Command::CancelPreview(cancel) => {
                    let mut c = client.clone();
                    let _ = tokio::time::timeout(CALL_TIMEOUT, c.cancel_preview(cancel)).await;
                }
                Command::DiskSpace(path, reply) => {
                    let mut c = client.clone();
                    let answer = tokio::time::timeout(
                        CALL_TIMEOUT,
                        c.disk_space(gannet_api::v1::DiskSpaceRequest { path }),
                    )
                    .await;
                    let _ = reply.send(match answer {
                        Ok(Ok(r)) => {
                            let r = r.into_inner();
                            Ok(TargetSpace::There {
                                free: r.free,
                                total: r.total,
                                new_folder: r.new_folder,
                            })
                        }
                        Ok(Err(status)) if status.code() == gannet_api::tonic::Code::NotFound => {
                            Ok(TargetSpace::Gone)
                        }
                        Ok(Err(status)) => Err(status.message().to_owned()),
                        Err(_) => Err("the agent did not answer in time".into()),
                    });
                }
                // Reading a large journal takes a moment, writing the list
                // can take long: each in a task of its own.
                Command::PlanCheck(request, reply) => {
                    let mut c = client.clone();
                    tokio::spawn(async move {
                        let answer =
                            tokio::time::timeout(SUBMIT_TIMEOUT, c.plan_check(request)).await;
                        let _ = reply.send(check_answer(answer));
                    });
                }
                Command::CheckFiles(request, reply) => {
                    let mut c = client.clone();
                    tokio::spawn(async move {
                        let answer =
                            tokio::time::timeout(SUBMIT_TIMEOUT, c.check_files(request)).await;
                        let _ = reply.send(check_answer(answer).map(|job| job.id));
                    });
                }
                Command::PlanChecksums(request, reply) => {
                    let mut c = client.clone();
                    tokio::spawn(async move {
                        let answer =
                            tokio::time::timeout(SUBMIT_TIMEOUT, c.plan_checksums(request)).await;
                        let _ = reply.send(match answer {
                            Ok(Ok(r)) => Ok(r.into_inner()),
                            Ok(Err(status)) => Err(gannet_api::status_text(&status)),
                            Err(_) => Err("the agent did not answer in time".into()),
                        });
                    });
                }
                Command::SaveChecksums(request, tell) => {
                    tokio::spawn(save_checksums(client.clone(), request, tell));
                }
                Command::Files(request, reply) => {
                    let mut c = client.clone();
                    let answer =
                        tokio::time::timeout(CALL_TIMEOUT, c.list_job_files(request)).await;
                    let _ = reply.send(match answer {
                        Ok(Ok(r)) => Ok(r.into_inner()),
                        Ok(Err(status)) if status.code() == gannet_api::tonic::Code::Unimplemented => {
                            Err("this agent is too old to list a job's files; update it".into())
                        }
                        Ok(Err(status)) => Err(status.message().to_owned()),
                        Err(_) => Err("the agent did not answer in time".into()),
                    });
                }
                Command::Cancel(id) => {
                    let mut c = client.clone();
                    let result = c.cancel_job(JobRef { id }).await;
                    let mut s = lock(snapshot);
                    match result {
                        Ok(_) => s.error = None,
                        Err(e) => {
                            s.cancelling.remove(&id);
                            s.error = Some(format!("Couldn't cancel job {id}: {}", e.message()));
                        }
                    }
                    s.revision += 1;
                }
                Command::StopOutbound(id) => {
                    let mut c = client.clone();
                    let result = c
                        .stop_outbound(gannet_api::v1::OutboundRef { id })
                        .await;
                    let mut s = lock(snapshot);
                    match result {
                        Ok(list) => {
                            s.error = None;
                            s.set_outbound(list.into_inner().outbound);
                        }
                        Err(e) => s.error = Some(format!("Couldn't stop it: {}", e.message())),
                    }
                    s.revision += 1;
                }
            },
        }
    }
}

/// Follow one running job until its stream ends.
async fn watch(
    mut client: AgentClient<Channel>,
    id: u64,
    snapshot: Arc<Mutex<Snapshot>>,
    watched: Arc<Mutex<BTreeSet<u64>>>,
) {
    if let Ok(answer) = client.watch_job(JobRef { id }).await {
        let mut stream = answer.into_inner();
        while let Some(Ok(status)) = stream.next().await {
            let mut s = lock(&snapshot);
            if s.merge(status) {
                s.revision += 1;
            }
        }
    }
    watched
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&id);
}

/// Answer queued commands while the agent is unreachable.
fn drain(
    commands: &mut mpsc::UnboundedReceiver<Command>,
    snapshot: &Arc<Mutex<Snapshot>>,
    why: &str,
) {
    while let Ok(cmd) = commands.try_recv() {
        match cmd {
            Command::Cancel(id) => {
                let mut s = lock(snapshot);
                s.cancelling.remove(&id);
                s.error = Some(format!("Couldn't cancel job {id}: {why}"));
                s.revision += 1;
            }
            Command::StopOutbound(_) => {
                let mut s = lock(snapshot);
                s.error = Some(format!("Couldn't stop it: {why}"));
                s.revision += 1;
            }
            Command::PlanCheck(_, reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
            Command::CheckFiles(_, reply)
            | Command::Submit(_, reply)
            | Command::Resolve(_, reply)
            | Command::ResumeTogether(_, reply)
            | Command::Resume(_, reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
            Command::LeaveOut(_, reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
            Command::Pause(id) => {
                let mut s = lock(snapshot);
                s.error = Some(format!("Couldn't pause job {id}: {why}"));
                s.revision += 1;
            }
            Command::Files(_, reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
            Command::PlanChecksums(_, reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
            Command::SaveChecksums(_, tell) => {
                let _ = tell.send(Err(why.to_owned()));
            }
            Command::DiskSpace(_, reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
            Command::Preview(_, reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
            Command::CancelPreview(_) => {}
            Command::PeerExports(_, reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
            Command::PeerDir(_, reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
            Command::GetSettings(reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
            Command::UpdateSettings(_, reply) => {
                let _ = reply.send(Err(SaveError::general(why)));
            }
            Command::SetVisible(_, reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
            Command::Quit(reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
            Command::Device(_, _, reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
            Command::Drop(_, reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
            Command::Trust(_, reply) => {
                let _ = reply.send(Err(why.to_owned()));
            }
        }
    }
}
