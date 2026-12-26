//! UI integration test: the real window against a fake agent served on the
//! real local API transport (a private pipe or socket).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gannet_api::tonic::{self, Request, Response, Status};
use gannet_api::v1::agent_server::Agent;
use gannet_api::v1::{
    AgentInfo, AgentSettings, CancelJobResponse, ConflictPolicy, Export, FailedFile,
    GetAgentInfoRequest, GetSettingsRequest, JobRef, JobRefs, JobReport, JobState, JobStatus,
    LeftOut, ListJobsRequest, ListJobsResponse, PeerDir, PeerDirEntry, PeerDirRequest, PeerExports,
    PeerRef, ResolveConflictsRequest, StartedJobs, SubmitJobRequest, UpdateSettingsResponse,
};
use gannet_api::{Endpoint, SettingField};
use gannet_gui::agent_link::AgentLink;
use gannet_gui::copy_form::Field;
use gannet_gui::jobs_view::JobsView;
use gannet_gui::model::Connection;
use gannet_gui::new_copy::field_id;
use gannet_gui::recent::RecentPeers;
use gannet_gui::settings_model::SaveError;
use gpui_kit::test::{TestEventExt, TestQueryExt, TestWindowExt};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Entity, MouseButton, Pixels, SharedString,
    TestAppContext, Window, WindowBounds, WindowOptions, px, size,
};

/// One running job; Cancel turns it into a cancelled one. Submits are
/// recorded and get job 2. Settings: one export, receive only; a save with
/// a second export is refused there, any other needs a restart.
#[derive(Clone, Default)]
struct FakeAgent {
    /// Of job 1's 200 files, how many are copied (0: it lists none of them).
    copied: Arc<std::sync::atomic::AtomicUsize>,
    cancelled: Arc<Mutex<Vec<u64>>>,
    submitted: Arc<Mutex<Vec<SubmitJobRequest>>>,
    resolved: Arc<Mutex<Vec<ResolveConflictsRequest>>>,
    saved: Arc<Mutex<Vec<AgentSettings>>>,
    visible: Arc<Mutex<Vec<bool>>>,
    /// Offers answered: (id, accepted, folder).
    answered: Arc<Mutex<Vec<(u64, bool, String)>>>,
    /// Drops taken back, by token.
    unsent: Arc<Mutex<Vec<String>>>,
    /// Requests to pair answered: (fingerprint, accepted).
    paired: Arc<Mutex<Vec<(String, bool)>>>,
    /// Jobs paused, and resumed.
    paused: Arc<Mutex<Vec<u64>>>,
    resumed: Arc<Mutex<Vec<u64>>>,
    /// Files and folders sent to other PCs.
    sends: Arc<Mutex<Vec<gannet_api::v1::SendDropRequest>>>,
    /// Outbound copies stopped.
    stops: Arc<Mutex<Vec<u64>>>,
    /// Files & Filters previews asked for.
    previews: Arc<Mutex<Vec<gannet_api::v1::PreviewRequest>>>,
    /// An agent from before drops had filters.
    old: Arc<std::sync::atomic::AtomicBool>,
    /// Also has a copy that failed: its target drive was gone.
    broken: Arc<std::sync::atomic::AtomicBool>,
    /// A fresh install: no job, offer or sent item yet.
    fresh: Arc<std::sync::atomic::AtomicBool>,
    /// Checksum lists asked for: the folder, or the file.
    planned: Arc<Mutex<Vec<String>>>,
    listed: Arc<Mutex<Vec<String>>>,
    /// Checks started; the last one is job 9, which has ended.
    checks: Arc<Mutex<Vec<gannet_api::v1::CheckFilesRequest>>>,
    /// More jobs it has: the targets of a copy to several.
    more: Arc<Mutex<Vec<JobStatus>>>,
    /// Targets a move goes on without.
    left_out: Arc<Mutex<Vec<u64>>>,
    /// Its version, when it is one started beside a window (else a service).
    version: Arc<Mutex<Option<String>>>,
    /// How often it was asked to stop.
    quits: Arc<std::sync::atomic::AtomicUsize>,
}

/// What the fake agent says about a second export.
const NOT_A_FOLDER: &str = "export scans: /scans is not a folder";
const NO_SUCH_ACCOUNT: &str = "allowed_users[1]: no such account";
/// Why the fake agent's accepted save needs a restart.
const LISTEN_LATER: &str = "Listening on 0.0.0.0:7701 starts after a restart (now none).";

/// Two copies on this PC that have ended: one failed, one done later.
fn ended_jobs() -> [JobStatus; 2] {
    let (source, dest) = if cfg!(windows) {
        (r"C:\in\Documents", r"Q:\Archive\Documents")
    } else {
        ("/in/Documents", "/gone/Documents")
    };
    let failed = JobStatus {
        id: 8,
        state: JobState::Failed as i32,
        from: "local".into(),
        source: source.into(),
        dest: dest.into(),
        started_unix: 1_797_000_000,
        elapsed_ms: 1_000,
        error: format!("{dest}: The system cannot find the path specified. (os error 3)"),
        ..Default::default()
    };
    let done = JobStatus {
        id: 7,
        state: JobState::Done as i32,
        started_unix: 1_797_000_500,
        error: String::new(),
        ..failed.clone()
    };
    [failed, done]
}

/// A check of `r` that found a changed and a missing file.
fn ended_check(r: &gannet_api::v1::CheckFilesRequest) -> JobStatus {
    let bad = |path: &str| FailedFile {
        path: path.into(),
        reason: String::new(),
    };
    JobStatus {
        id: 9,
        state: JobState::Done as i32,
        from: "local".into(),
        source: r.manifest.clone(),
        dest: r.folder.clone(),
        started_unix: 1_797_000_900,
        elapsed_ms: 2_000,
        files_total: 1_200,
        files_done: 1_200,
        bytes_total: 5_000,
        bytes_done: 5_000,
        failed: vec![bad("scan.0003.dpx"), bad("scan.0004.dpx")],
        files_failed: 2,
        check: Some(gannet_api::v1::CheckResult {
            manifest: r.manifest.clone(),
            folder: r.folder.clone(),
            checksum: "XXH128".into(),
            ok: 1_198,
            changed: 1,
            missing: 1,
            ..Default::default()
        }),
        ..Default::default()
    }
}

impl FakeAgent {
    fn is_fresh(&self) -> bool {
        self.fresh.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// One offer from "Edit bay" until it is answered, and one folder sent
    /// to "Scanner room" until it is taken back.
    fn drops(&self) -> gannet_api::v1::DropList {
        if self.is_fresh() {
            return Default::default();
        }
        use gannet_api::v1::{DropState, IncomingOffer, OfferState, SentDrop};
        let answered = !self.answered.lock().unwrap().is_empty();
        let unsent = !self.unsent.lock().unwrap().is_empty();
        gannet_api::v1::DropList {
            offers: vec![IncomingOffer {
                id: 5,
                name: "Edit bay".into(),
                item: "reel1".into(),
                dir: true,
                files: 2,
                bytes: 3_000_000,
                dest: "/in/Edit bay/reel1".into(),
                state: if answered {
                    OfferState::OfferAccepted
                } else {
                    OfferState::OfferWaiting
                } as i32,
                ..Default::default()
            }],
            sent: vec![SentDrop {
                token: "t0k3n".into(),
                item: "grades".into(),
                dir: true,
                files: 3,
                bytes: 1_000,
                device_name: "Scanner room".into(),
                state: if unsent {
                    DropState::DropCancelled
                } else {
                    DropState::DropOffered
                } as i32,
                ..Default::default()
            }],
        }
    }

    /// "Edit bay" asks to pair until answered.
    fn pairing_list(&self) -> gannet_api::v1::PairingList {
        if !self.paired.lock().unwrap().is_empty() {
            return Default::default();
        }
        gannet_api::v1::PairingList {
            pairings: vec![gannet_api::v1::Pairing {
                id: format!("in-{}", "cd".repeat(32)),
                incoming: true,
                name: "Edit bay".into(),
                fingerprint: "cd".repeat(32),
                code: "042917".into(),
                state: gannet_api::v1::PairingState::PairingWaiting as i32,
                ..Default::default()
            }],
        }
    }

    fn job(&self) -> JobStatus {
        let cancelled = !self.cancelled.lock().unwrap().is_empty();
        let paused = !self.paused.lock().unwrap().is_empty();
        JobStatus {
            id: 1,
            state: if cancelled {
                JobState::Cancelled
            } else if paused {
                JobState::Paused
            } else {
                JobState::Running
            } as i32,
            from: "sender:7700".into(),
            source: "reel".into(),
            dest: "/dst".into(),
            files_total: 4,
            files_done: 1,
            bytes_total: 4_000,
            bytes_done: 1_000 + self.copied.load(std::sync::atomic::Ordering::Relaxed) as u64,
            elapsed_ms: 1_000,
            streams: 2,
            ..Default::default()
        }
    }
}

impl FakeAgent {
    /// An ended job that left work: a failed file and two conflicts.
    fn done_job(&self) -> JobStatus {
        JobStatus {
            id: 5,
            state: JobState::Done as i32,
            from: "sender:7700".into(),
            source: "reel".into(),
            dest: "/dst2".into(),
            files_total: 4,
            files_done: 4,
            bytes_total: 4_000,
            bytes_done: 4_000,
            elapsed_ms: 2_000,
            verified: 1,
            failed: vec![FailedFile {
                path: "r/c.dpx".into(),
                reason: "read error".into(),
            }],
            conflicts: vec!["r/a.dpx".into(), "r/b.dpx".into()],
            conflict_files: vec![gannet_api::v1::ConflictFile {
                path: "r/a.dpx".into(),
                source_size: 214_000,
                source_mtime: 1_797_000_000_000_000_000,
                dest_size: 198_000,
                dest_mtime: 1_796_000_000_000_000_000,
            }],
            report_path: "/state/5.report.json".into(),
            log: vec![
                gannet_api::v1::LogLine {
                    unix_ms: 1_797_000_000_000,
                    level: "info".into(),
                    text: "Started: /src to /dst2".into(),
                },
                gannet_api::v1::LogLine {
                    unix_ms: 1_797_000_002_000,
                    level: "warn".into(),
                    text: "2 files exist at the destination and differ".into(),
                },
            ],
            ..Default::default()
        }
    }
}

#[tonic::async_trait]
impl Agent for FakeAgent {
    type WatchJobStream = tokio_stream::Once<Result<JobStatus, Status>>;
    type SaveChecksumsStream =
        tokio_stream::Iter<std::vec::IntoIter<Result<gannet_api::v1::SaveChecksumsUpdate, Status>>>;

    /// Any list but notes.txt has no checksums in it.
    async fn plan_check(
        &self,
        r: Request<gannet_api::v1::PlanCheckRequest>,
    ) -> Result<Response<gannet_api::v1::CheckPlan>, Status> {
        let manifest = std::path::PathBuf::from(r.into_inner().manifest);
        if !manifest.ends_with("notes.txt") {
            return Err(Status::invalid_argument("there are no checksums in it"));
        }
        Ok(Response::new(gannet_api::v1::CheckPlan {
            folder: manifest.parent().unwrap().to_string_lossy().into_owned(),
            files: 1_200,
            checksum: "XXH128".into(),
            unusable: 0,
        }))
    }

    async fn check_files(
        &self,
        r: Request<gannet_api::v1::CheckFilesRequest>,
    ) -> Result<Response<JobRef>, Status> {
        self.checks.lock().unwrap().push(r.into_inner());
        Ok(Response::new(JobRef { id: 9 }))
    }

    async fn plan_checksums(
        &self,
        r: Request<gannet_api::v1::PlanChecksumsRequest>,
    ) -> Result<Response<gannet_api::v1::ChecksumsPlan>, Status> {
        let r = r.into_inner();
        assert_eq!(r.job, 5);
        let folder = if r.folder.is_empty() {
            "/dst2".into()
        } else {
            r.folder.clone()
        };
        self.planned.lock().unwrap().push(r.folder);
        let path = std::path::Path::new(&folder).join("reel.xxh128");
        Ok(Response::new(gannet_api::v1::ChecksumsPlan {
            path: path.to_string_lossy().into_owned(),
            base: folder,
        }))
    }

    /// The first time the name is taken; then two files are left out.
    async fn save_checksums(
        &self,
        r: Request<gannet_api::v1::SaveChecksumsRequest>,
    ) -> Result<Response<Self::SaveChecksumsStream>, Status> {
        use gannet_api::v1::{SaveChecksumsUpdate, SavedChecksums};
        let path = r.into_inner().path;
        let mut listed = self.listed.lock().unwrap();
        listed.push(path.clone());
        if listed.len() == 1 {
            return Err(Status::already_exists("it is there already"));
        }
        let file = |path: &str, reason: &str| FailedFile {
            path: path.into(),
            reason: reason.into(),
        };
        let updates = [
            SaveChecksumsUpdate {
                files_done: 1,
                files_total: 4,
                ..Default::default()
            },
            SaveChecksumsUpdate {
                saved: Some(SavedChecksums {
                    path,
                    base: "/dst2".into(),
                    files: 2,
                    files_read: 1,
                    left_out: 2,
                    left_out_files: vec![
                        file("a.dpx", "has changed since the transfer"),
                        file("b.dpx", "is not in the target folder"),
                    ],
                }),
                ..Default::default()
            },
        ];
        let updates: Vec<_> = updates.into_iter().map(Ok).collect();
        Ok(Response::new(tokio_stream::iter(updates)))
    }

    async fn submit_job(
        &self,
        r: Request<SubmitJobRequest>,
    ) -> Result<Response<StartedJobs>, Status> {
        let r = r.into_inner();
        let more = (3..).take(r.more_targets.len()).collect();
        self.submitted.lock().unwrap().push(r);
        Ok(Response::new(StartedJobs { id: 2, more }))
    }

    async fn watch_job(
        &self,
        r: Request<JobRef>,
    ) -> Result<Response<Self::WatchJobStream>, Status> {
        let job = match r.into_inner().id {
            5 => self.done_job(),
            9 => ended_check(self.checks.lock().unwrap().last().unwrap()),
            id => {
                let more = self.more.lock().unwrap();
                let one = more.iter().find(|j| j.id == id).cloned();
                one.unwrap_or_else(|| self.job())
            }
        };
        Ok(Response::new(tokio_stream::once(Ok(job))))
    }

    async fn list_jobs(
        &self,
        _: Request<ListJobsRequest>,
    ) -> Result<Response<ListJobsResponse>, Status> {
        Ok(Response::new(ListJobsResponse {
            jobs: if self.is_fresh() {
                Vec::new()
            } else {
                let mut jobs = vec![self.job(), self.done_job()];
                if self.broken.load(std::sync::atomic::Ordering::Relaxed) {
                    jobs.extend(ended_jobs());
                }
                jobs.extend(self.checks.lock().unwrap().last().map(ended_check));
                jobs.extend(self.more.lock().unwrap().iter().cloned());
                jobs
            },
        }))
    }

    async fn cancel_job(&self, r: Request<JobRef>) -> Result<Response<CancelJobResponse>, Status> {
        self.cancelled.lock().unwrap().push(r.into_inner().id);
        Ok(Response::new(CancelJobResponse {}))
    }

    async fn pause_job(
        &self,
        r: Request<JobRef>,
    ) -> Result<Response<gannet_api::v1::PauseJobResponse>, Status> {
        self.paused.lock().unwrap().push(r.into_inner().id);
        Ok(Response::new(gannet_api::v1::PauseJobResponse {}))
    }

    async fn resume_job(&self, r: Request<JobRef>) -> Result<Response<JobRef>, Status> {
        self.resumed.lock().unwrap().push(r.into_inner().id);
        Ok(Response::new(JobRef { id: 7 }))
    }

    async fn leave_out_target(&self, r: Request<JobRef>) -> Result<Response<LeftOut>, Status> {
        self.left_out.lock().unwrap().push(r.into_inner().id);
        Ok(Response::new(LeftOut {
            moved: 4,
            ..Default::default()
        }))
    }

    async fn resume_jobs(&self, r: Request<JobRefs>) -> Result<Response<JobRefs>, Status> {
        let ids = r.into_inner().ids;
        self.resumed.lock().unwrap().extend(&ids);
        let ids = ids.iter().map(|id| id + 100).collect();
        Ok(Response::new(JobRefs { ids }))
    }

    async fn resolve_conflicts(
        &self,
        r: Request<ResolveConflictsRequest>,
    ) -> Result<Response<JobRef>, Status> {
        self.resolved.lock().unwrap().push(r.into_inner());
        Ok(Response::new(JobRef { id: 6 }))
    }

    async fn get_agent_info(
        &self,
        _: Request<GetAgentInfoRequest>,
    ) -> Result<Response<AgentInfo>, Status> {
        let version = self.version.lock().unwrap().clone();
        Ok(Response::new(AgentInfo {
            service: match version {
                Some(_) => String::new(),
                None => "gannet-agent".into(),
            },
            version: version.unwrap_or("9.9.9".into()),
            listen: match self.visible.lock().unwrap().last() {
                Some(true) => "0.0.0.0:7700".into(),
                _ => String::new(),
            },
            hostname: "fake-host".into(),
            exports: vec![Export {
                name: "reel".into(),
                path: "/reel".into(),
                ..Default::default()
            }],
            account: "SYSTEM".into(),
            device_name: "Wise Cherry".into(),
            device_words: "Wise Cherry".into(),
            fingerprint: "7f3a".repeat(16),
            log_path: "/state/logs/agent.log".into(),
            ..Default::default()
        }))
    }

    async fn get_settings(
        &self,
        _: Request<GetSettingsRequest>,
    ) -> Result<Response<AgentSettings>, Status> {
        Ok(Response::new(AgentSettings {
            exports: vec![Export {
                name: "reel".into(),
                path: "/reel".into(),
                ..Default::default()
            }],
            encrypt: Some(false),
            keep_awake: Some(true),
            ..Default::default()
        }))
    }

    async fn quit(
        &self,
        _: Request<gannet_api::v1::QuitRequest>,
    ) -> Result<Response<gannet_api::v1::QuitResponse>, Status> {
        self.quits
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Response::new(Default::default()))
    }

    async fn update_settings(
        &self,
        r: Request<AgentSettings>,
    ) -> Result<Response<UpdateSettingsResponse>, Status> {
        let r = r.into_inner();
        self.saved.lock().unwrap().push(r.clone());
        if r.exports.len() > 1 {
            return Err(SettingField::Export(1).refuse(NOT_A_FOLDER));
        }
        if r.allowed_users.len() > 1 {
            return Err(SettingField::AllowedUser(1).refuse(NO_SUCH_ACCOUNT));
        }
        Ok(Response::new(UpdateSettingsResponse {
            exports_in_effect: r.exports.clone(),
            settings: Some(r),
            restart_needed: true,
            message: LISTEN_LATER.into(),
        }))
    }

    async fn list_peer_exports(
        &self,
        r: Request<PeerRef>,
    ) -> Result<Response<PeerExports>, Status> {
        assert_eq!(r.into_inner().from, "scanner1:7700");
        Ok(Response::new(PeerExports {
            names: vec!["reel".into(), "scans".into()],
        }))
    }

    async fn preview_files(
        &self,
        r: Request<gannet_api::v1::PreviewRequest>,
    ) -> Result<Response<gannet_api::v1::PreviewPage>, Status> {
        use gannet_api::v1::{ExtensionCount, PreviewFile, PreviewPage, TreeEntry, TreeFolderPage};
        let r = r.into_inner();
        self.previews.lock().unwrap().push(r.clone());
        let f = r.filter.unwrap_or_default();
        let picks: Vec<_> = r
            .source_picks
            .iter()
            .map(|p| gannet_api::copy::picks_of(p.picks.clone()))
            .collect();
        // Four frames, a sound and notes; *.txt and frames 1-2 are known.
        let files = [
            ("reel/f_0001.dpx", true),
            ("reel/f_0002.dpx", true),
            ("reel/f_0003.dpx", true),
            ("reel/f_0004.dpx", true),
            ("reel/sound.wav", false),
            ("reel/notes.txt", false),
        ];
        let entries: Vec<PreviewFile> = files
            .iter()
            .map(|(path, frame)| {
                let late = path.ends_with("3.dpx") || path.ends_with("4.dpx");
                let name = path.trim_start_matches("reel/");
                let why = if picks.first().is_some_and(|p| !p.ticked(name)) {
                    "not ticked"
                } else if path.ends_with(".txt") && f.exclude.contains(&"*.txt".to_owned()) {
                    "excluded by *.txt"
                } else if f.frame_last == Some(2) && *frame && late {
                    "frame is outside the range"
                } else if f.frame_last.is_some() && !*frame && !f.frames_keep_other {
                    "no frame number"
                } else {
                    ""
                };
                PreviewFile {
                    path: (*path).into(),
                    size: 1_000,
                    included: why.is_empty(),
                    why: why.into(),
                }
            })
            .collect();
        let included = entries.iter().filter(|e| e.included).count() as u64;
        // The first source holds them; the others are empty. An older agent
        // knows no tree.
        let tree = r.tree && !self.old.load(std::sync::atomic::Ordering::Relaxed);
        let sources = (0..r.sources.len().max(1))
            .filter(|_| tree)
            .map(|ix| TreeEntry {
                name: format!("source {ix}"),
                dir: true,
                files: if ix == 0 { 6 } else { 0 },
                included: if ix == 0 { included } else { 0 },
                ..Default::default()
            })
            .collect();
        let folders = r
            .folders
            .iter()
            .filter(|_| tree)
            .map(|folder| TreeFolderPage {
                source: folder.source,
                path: folder.path.clone(),
                entries: entries
                    .iter()
                    .filter(|_| folder.source == 0)
                    .map(|e| TreeEntry {
                        name: e.path.trim_start_matches("reel/").into(),
                        files: 1,
                        bytes: e.size,
                        included: u64::from(e.included),
                        why: e.why.clone(),
                        ..Default::default()
                    })
                    .collect(),
                total: 6,
            })
            .collect();
        let shown: Vec<PreviewFile> = entries
            .into_iter()
            .filter(|e| match r.show {
                1 => e.included,
                2 => !e.included,
                _ => true,
            })
            .collect();
        Ok(Response::new(PreviewPage {
            complete: true,
            files: 6,
            bytes: 6_000,
            included,
            included_bytes: included * 1_000,
            empty_folders: 0,
            included_empty_folders: 0,
            extensions: vec![
                ExtensionCount {
                    extension: "dpx".into(),
                    files: 4,
                    included: 4,
                },
                ExtensionCount {
                    extension: "txt".into(),
                    files: 1,
                    included: 1,
                },
                ExtensionCount {
                    extension: "wav".into(),
                    files: 1,
                    included: 1,
                },
            ],
            shown: shown.len() as u64,
            entries: shown,
            error: String::new(),
            sources,
            folders,
            left_out: vec![FailedFile {
                path: "reel/latest".into(),
                reason: "a link".into(),
            }],
            left_out_total: 3,
            ..Default::default()
        }))
    }

    async fn cancel_preview(
        &self,
        r: Request<gannet_api::v1::PreviewCancel>,
    ) -> Result<Response<gannet_api::v1::PreviewCancel>, Status> {
        Ok(Response::new(r.into_inner()))
    }

    async fn list_peer_dir(&self, r: Request<PeerDirRequest>) -> Result<Response<PeerDir>, Status> {
        let r = r.into_inner();
        let entry = |name: &str, dir: bool| PeerDirEntry {
            name: name.into(),
            dir,
            size: if dir { 0 } else { 1_500 },
            mtime: 0,
        };
        let entries = match (r.root.as_str(), r.path.as_str()) {
            ("scans", "") => vec![entry("r1", true), entry("notes.txt", false)],
            ("scans", "r1") => vec![entry("f_0001.dpx", false)],
            _ => return Err(Status::not_found("no such folder")),
        };
        Ok(Response::new(PeerDir {
            entries,
            truncated: false,
        }))
    }

    async fn list_devices(
        &self,
        _: Request<gannet_api::v1::ListDevicesRequest>,
    ) -> Result<Response<gannet_api::v1::DeviceList>, Status> {
        Ok(Response::new(gannet_api::v1::DeviceList {
            devices: vec![gannet_api::v1::Device {
                name: "Scanner room".into(),
                words: "Able Cherry".into(),
                fingerprint: "ab".repeat(32),
                addresses: vec!["10.0.0.5:7700".into()],
                os: "windows".into(),
                discovered: true,
                protocol_version: 8,
                exports: vec!["scans".into()],
                exports_state: 1,
                ..Default::default()
            }],
            ..Default::default()
        }))
    }

    async fn send_drop(
        &self,
        r: Request<gannet_api::v1::SendDropRequest>,
    ) -> Result<Response<gannet_api::v1::SentDrop>, Status> {
        let r = r.into_inner();
        self.sends.lock().unwrap().push(r.clone());
        Ok(Response::new(gannet_api::v1::SentDrop {
            path: r.path,
            filter: r
                .filter
                .filter(|_| !self.old.load(std::sync::atomic::Ordering::Relaxed)),
            ..Default::default()
        }))
    }

    async fn list_drops(
        &self,
        _: Request<gannet_api::v1::ListDropsRequest>,
    ) -> Result<Response<gannet_api::v1::DropList>, Status> {
        Ok(Response::new(self.drops()))
    }

    async fn disk_space(
        &self,
        r: Request<gannet_api::v1::DiskSpaceRequest>,
    ) -> Result<Response<gannet_api::v1::DiskSpaceReply>, Status> {
        // Folders are told apart by name: on a drive that is gone, on a
        // small disk, not made yet.
        let path = r.into_inner().path;
        if path.contains("gone") {
            return Err(Status::not_found("no such disk"));
        }
        Ok(Response::new(gannet_api::v1::DiskSpaceReply {
            free: if path.contains("small") {
                1_000
            } else {
                1_900_000_000_000
            },
            total: 4_000_000_000_000,
            new_folder: path.contains("new"),
        }))
    }

    async fn list_outbound(
        &self,
        _: Request<gannet_api::v1::ListOutboundRequest>,
    ) -> Result<Response<gannet_api::v1::OutboundList>, Status> {
        let stopped = !self.stops.lock().unwrap().is_empty();
        if self.is_fresh() {
            return Ok(Response::new(Default::default()));
        }
        Ok(Response::new(gannet_api::v1::OutboundList {
            outbound: vec![gannet_api::v1::Outbound {
                id: 9,
                export: "scans".into(),
                path: "r1".into(),
                device_name: "Edit bay".into(),
                address: "10.0.0.7:51234".into(),
                files_total: 4,
                bytes_total: 4_000,
                files_sent: 2,
                bytes_sent: 2_000,
                started_unix: 1_797_000_000,
                stopped,
                ..Default::default()
            }],
        }))
    }

    async fn stop_outbound(
        &self,
        r: Request<gannet_api::v1::OutboundRef>,
    ) -> Result<Response<gannet_api::v1::OutboundList>, Status> {
        self.stops.lock().unwrap().push(r.into_inner().id);
        Ok(Response::new(Default::default()))
    }

    async fn cancel_drop(
        &self,
        r: Request<gannet_api::v1::DropRef>,
    ) -> Result<Response<gannet_api::v1::DropList>, Status> {
        self.unsent.lock().unwrap().push(r.into_inner().token);
        Ok(Response::new(self.drops()))
    }

    async fn accept_offer(
        &self,
        r: Request<gannet_api::v1::AcceptOfferRequest>,
    ) -> Result<Response<JobRef>, Status> {
        let r = r.into_inner();
        self.answered.lock().unwrap().push((r.id, true, r.dest));
        Ok(Response::new(JobRef { id: 2 }))
    }

    async fn decline_offer(
        &self,
        r: Request<gannet_api::v1::OfferRef>,
    ) -> Result<Response<gannet_api::v1::DropList>, Status> {
        self.answered
            .lock()
            .unwrap()
            .push((r.into_inner().id, false, String::new()));
        Ok(Response::new(self.drops()))
    }

    async fn list_trusted(
        &self,
        _: Request<gannet_api::v1::ListTrustedRequest>,
    ) -> Result<Response<gannet_api::v1::TrustedList>, Status> {
        Ok(Response::new(Default::default()))
    }

    async fn untrust(
        &self,
        _: Request<gannet_api::v1::DeviceRef>,
    ) -> Result<Response<gannet_api::v1::TrustedList>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn start_pairing(
        &self,
        _: Request<gannet_api::v1::PairTarget>,
    ) -> Result<Response<gannet_api::v1::Pairing>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn list_pairings(
        &self,
        _: Request<gannet_api::v1::ListPairingsRequest>,
    ) -> Result<Response<gannet_api::v1::PairingList>, Status> {
        Ok(Response::new(self.pairing_list()))
    }

    async fn answer_pairing(
        &self,
        r: Request<gannet_api::v1::PairingAnswer>,
    ) -> Result<Response<gannet_api::v1::PairingList>, Status> {
        let r = r.into_inner();
        self.paired.lock().unwrap().push((r.fingerprint, r.accept));
        Ok(Response::new(self.pairing_list()))
    }

    async fn set_trusted_ask(
        &self,
        _: Request<gannet_api::v1::TrustedAsk>,
    ) -> Result<Response<gannet_api::v1::TrustedList>, Status> {
        Ok(Response::new(Default::default()))
    }

    async fn set_visible(
        &self,
        r: Request<gannet_api::v1::Visibility>,
    ) -> Result<Response<gannet_api::v1::Visibility>, Status> {
        let visible = r.into_inner().visible;
        self.visible.lock().unwrap().push(visible);
        Ok(Response::new(gannet_api::v1::Visibility {
            visible,
            listen: if visible {
                "0.0.0.0:7700".into()
            } else {
                String::new()
            },
        }))
    }

    async fn add_device(
        &self,
        _: Request<gannet_api::v1::DeviceAddress>,
    ) -> Result<Response<gannet_api::v1::DeviceList>, Status> {
        Err(Status::unimplemented("fake agent"))
    }

    async fn remove_device(
        &self,
        _: Request<gannet_api::v1::DeviceAddress>,
    ) -> Result<Response<gannet_api::v1::DeviceList>, Status> {
        Err(Status::unimplemented("fake agent"))
    }

    async fn list_job_files(
        &self,
        r: Request<gannet_api::v1::JobFilesRequest>,
    ) -> Result<Response<gannet_api::v1::JobFiles>, Status> {
        use gannet_api::v1::JobFile;
        let r = r.into_inner();
        let file = |path: &str, state: &str, note: &str| JobFile {
            path: path.into(),
            size: 1_000,
            state: state.into(),
            note: note.into(),
            bytes: None,
            reading_back: false,
            hash: if state == "done" {
                "0123456789abcdef".repeat(2)
            } else {
                String::new()
            },
        };
        let copied = self.copied.load(std::sync::atomic::Ordering::Relaxed);
        if r.job == 1 && copied > 0 {
            // As the agent does: two being copied, the done ones (the
            // latest first), the waiting ones.
            let name = |i: usize| format!("f{i:03}");
            // One arrives, the other is read back; an older agent (once ten
            // are copied) does not say how far they are.
            let copying = (copied..copied + 2).map(|i| JobFile {
                bytes: (copied < 10).then_some(420),
                reading_back: copied < 10 && i > copied,
                ..file(&name(i), "copying", "")
            });
            let done = (0..copied).rev().map(|i| file(&name(i), "done", ""));
            let waiting = (copied + 2..200).map(|i| file(&name(i), "pending", ""));
            return Ok(Response::new(gannet_api::v1::JobFiles {
                files: copying.chain(done).chain(waiting).collect(),
                total: 200,
            }));
        }
        if r.job == 9 {
            let ok = file("scan.0001.dpx", "ok", "");
            let mut files = vec![
                file("scan.0003.dpx", "different", "it is different now"),
                file("scan.0004.dpx", "missing", ""),
            ];
            files.extend((!r.problems_only).then_some(ok));
            return Ok(Response::new(gannet_api::v1::JobFiles {
                total: files.len() as u32,
                files,
            }));
        }
        let all = vec![
            file("r/a.dpx", "conflict", ""),
            file("r/b.dpx", "conflict", ""),
            file("r/c.dpx", "failed", "read error"),
            file("r/d.dpx", "done", ""),
        ];
        let files: Vec<JobFile> = all
            .into_iter()
            .filter(|f| !r.problems_only || f.state != "done")
            .collect();
        Ok(Response::new(gannet_api::v1::JobFiles {
            total: files.len() as u32,
            files,
        }))
    }

    async fn get_job_report(&self, r: Request<JobRef>) -> Result<Response<JobReport>, Status> {
        let job = r.into_inner().id;
        Ok(Response::new(JobReport {
            job,
            path: "/state/5.report.json".into(),
            json: format!("{{\"job\": {job}}}"),
        }))
    }
}

fn test_endpoint(tag: &str) -> Endpoint {
    let name = format!("gannet-gui-test-{tag}-{}", std::process::id());
    #[cfg(windows)]
    {
        Endpoint(format!(r"\\.\pipe\{name}").into())
    }
    #[cfg(not(windows))]
    {
        Endpoint(std::env::temp_dir().join(format!("{name}.sock")))
    }
}

/// Serve `agent` on `endpoint` from a thread of its own.
fn serve(endpoint: Endpoint, agent: FakeAgent) {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(gannet_api::serve(&endpoint, agent, std::future::pending()))
            .unwrap();
    });
}

/// Let real time pass for the link thread while GPUI's clock and tasks keep
/// up, until `done` holds or a deadline passes.
fn pump(cx: &mut TestAppContext, view: &Entity<JobsView>, done: impl Fn(&JobsView) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        if cx.read(|cx| done(view.read(cx))) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the window"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Select job 1. The job that came first is selected by itself, and the
/// pane below the table repeats its progress: a label looked up for job 5
/// would then be there twice.
fn show_running_job(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    wait_until(cx, "job 1's row", |cx| shown(cx, handle, "job-row-1"));
    click(cx, handle, "job-row-1");
}

#[gpui_kit::test]
async fn shows_the_agents_job_and_cancels_it(cx: &mut TestAppContext) {
    let endpoint = test_endpoint("cancel");
    let agent = FakeAgent::default();
    serve(endpoint.clone(), agent.clone());
    // The link runs on its own thread and wakes the window's tasks from
    // there: real concurrency the test scheduler must allow.
    cx.executor().allow_parking();
    let link = AgentLink::start(endpoint).unwrap();

    cx.update(gpui_kit::init);
    let (handle, view) = cx
        .update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(1100.), px(640.)),
                    ))),
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| JobsView::new(link, window, cx)),
            )
        })
        .await
        .expect("open test window");

    pump(cx, &view, |v| {
        *v.connection() == Connection::Connected && v.has_jobs() && v.info().is_some()
    });
    cx.read(|cx| {
        let info = view.read(cx).info().unwrap().to_string();
        assert_eq!(
            info,
            "fake-host · gannet 9.9.9 · receive only · exports: reel"
        );
    });

    show_running_job(cx, handle);
    // Each row names its state; the ended job with conflicts waits for a
    // decision, and its progress says so.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find_by_label("Running").visible());
        assert!(window.find_by_label("Needs decision").visible());
        assert!(
            window
                .find_by_label("2 conflicts · 2 of 4 verified")
                .visible()
        );
    })
    .unwrap();

    // Cancel in the toolbar is about the selected row.
    click(cx, handle, "tool-cancel");
    // It asks first.
    assert!(agent.cancelled.lock().unwrap().is_empty());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let ok = window.find_by_label("Cancel transfer");
        window.click(ok.path().last().unwrap().clone(), cx);
    })
    .unwrap();
    pump(cx, &view, |_| !agent.cancelled.lock().unwrap().is_empty());
    assert_eq!(*agent.cancelled.lock().unwrap(), [1]);

    // Once the agent reports the job cancelled, there is nothing to cancel.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        let gone = cx
            .update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                window.try_find_by_label("Cancelled").is_some()
            })
            .unwrap();
        if gone {
            break;
        }
        assert!(Instant::now() < deadline, "the row does not say it");
        std::thread::sleep(Duration::from_millis(20));
    }
    click(cx, handle, "tool-cancel");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find_by_label("Cancel transfer").is_none());
    })
    .unwrap();
}

/// Pause in the toolbar reaches the agent; the paused job then offers
/// Resume, which runs it again and moves the detail to the new job.
#[gpui_kit::test]
async fn a_job_pauses_and_resumes_from_its_detail(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "pause", RecentPeers::default()).await;
    pump(cx, &view, |v| v.has_jobs());
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| v.open_detail(1, window, cx));
    })
    .unwrap();
    click(cx, handle, "tool-pause");
    wait_until(cx, "the pause to reach the agent", |_| {
        !agent.paused.lock().unwrap().is_empty()
    });
    assert_eq!(*agent.paused.lock().unwrap(), [1]);

    wait_until(cx, "Resume in the pane", |cx| shown(cx, handle, "resume-1"));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find_by_label("Paused").visible());
    })
    .unwrap();
    click(cx, handle, "resume-1");
    wait_until(cx, "the resume to reach the agent", |_| {
        !agent.resumed.lock().unwrap().is_empty()
    });
    assert_eq!(*agent.resumed.lock().unwrap(), [1]);
    wait_until(cx, "the detail to show the new job", |cx| {
        cx.read(|cx| view.read(cx).job_detail().read(cx).id() == Some(7))
    });
}

/// Open the window on a fake agent; returns the window, its view and the
/// agent.
async fn open(
    cx: &mut TestAppContext,
    tag: &str,
    recent: RecentPeers,
) -> (AnyWindowHandle, Entity<JobsView>, FakeAgent) {
    open_on(cx, tag, recent, FakeAgent::default()).await
}

/// [`open`] on this fake agent.
async fn open_on(
    cx: &mut TestAppContext,
    tag: &str,
    recent: RecentPeers,
    agent: FakeAgent,
) -> (AnyWindowHandle, Entity<JobsView>, FakeAgent) {
    let endpoint = test_endpoint(tag);
    serve(endpoint.clone(), agent.clone());
    // The link runs on its own thread and wakes the window's tasks from
    // there: real concurrency the test scheduler must allow.
    cx.executor().allow_parking();
    let link = AgentLink::start(endpoint).unwrap();
    cx.update(gpui_kit::init);
    let (handle, view) = cx
        .update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(1100.), px(1600.)),
                    ))),
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| JobsView::with_recent(link, recent, window, cx)),
            )
        })
        .await
        .expect("open test window");
    pump(cx, &view, |v| *v.connection() == Connection::Connected);
    (handle, view, agent)
}

/// Click the element with `id`, then type `text` into it (after what it
/// holds).
fn type_into(cx: &mut TestAppContext, handle: AnyWindowHandle, id: SharedString, text: &str) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(id, cx);
        window.press("end", cx);
        window.input(text, cx);
    })
    .unwrap();
    cx.run_until_parked();
}

/// Settle until `done` holds, letting real time pass for the link thread.
fn wait_until(cx: &mut TestAppContext, what: &str, done: impl Fn(&mut TestAppContext) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done(cx) {
        assert!(Instant::now() < deadline, "timed out waiting: {what}");
        settle(cx);
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether element `id` is in the last frame and visible.
fn shown(cx: &mut TestAppContext, handle: AnyWindowHandle, id: &str) -> bool {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find(SharedString::from(id.to_owned()))
            .is_some_and(|e| e.visible())
    })
    .unwrap()
}

/// What a part of the window is called for screen readers.
fn label_of(cx: &mut TestAppContext, handle: AnyWindowHandle, id: &str) -> String {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let part = window.find(SharedString::from(id.to_owned()));
        part.label().unwrap_or_default().to_owned()
    })
    .unwrap()
}

fn click(cx: &mut TestAppContext, handle: AnyWindowHandle, id: &str) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(SharedString::from(id.to_owned()), cx);
    })
    .unwrap();
    settle(cx);
}

/// Open Devices & Exports by its tab, once the request to pair it counts
/// has arrived.
fn open_devices_tab(cx: &mut TestAppContext, handle: AnyWindowHandle, view: &Entity<JobsView>) {
    pump(cx, view, |_| true);
    let remote = cx.read(|cx| view.read(cx).remote_view().clone());
    wait_until(cx, "the request to pair", |cx| {
        cx.read(|cx| remote.read(cx).waiting_count() == 1)
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let at = window
            .find_by_label("Devices & Exports (1)")
            .bounds()
            .center();
        window.pointer_down(at, MouseButton::Left, cx);
        window.pointer_up(at, MouseButton::Left, cx);
    })
    .unwrap();
    settle(cx);
}

/// Let animations (the sheet sliding in) finish.
fn settle(cx: &mut TestAppContext) {
    for _ in 0..5 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }
}

/// Made visible behind a firewall that keeps other PCs out, this PC says so
/// and opens the ports once asked to, or gives the commands for it.
#[gpui_kit::test]
async fn a_firewall_that_blocks_other_pcs_can_be_opened(cx: &mut TestAppContext) {
    use gannet_gui::firewall::Firewall;
    use gannet_sys::firewall::{Closed, OpenError};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let (open_now, asked) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let (is_open, opens, asks) = (open_now.clone(), open_now.clone(), asked.clone());
    cx.update(|cx| {
        cx.set_global(Firewall {
            check: Arc::new(move |listen| {
                let open = is_open.load(Ordering::Relaxed);
                Closed::in_firewalld(listen.port(), true, &[("home", open, open)])
            }),
            // The password is given the second time.
            open: Arc::new(move |_| {
                if asks.fetch_add(1, Ordering::Relaxed) == 0 {
                    return Err(OpenError::Declined);
                }
                opens.store(true, Ordering::Relaxed);
                Ok(())
            }),
        });
    });
    let (handle, view, _agent) = open(cx, "firewall", RecentPeers::load(None)).await;
    open_devices_tab(cx, handle, &view);
    let remote = cx.read(|cx| view.read(cx).remote_view().clone());
    settle(cx);
    assert!(!shown(cx, handle, "firewall-notice"), "hidden: no matter");

    click(cx, handle, "visible-switch");
    wait_until(cx, "the look at the firewall", |cx| {
        cx.read(|cx| remote.read(cx).firewall().is_some())
    });
    assert!(shown(cx, handle, "firewall-notice"));
    let state = |cx: &mut TestAppContext| label_of(cx, handle, "this-pc-state");
    assert_eq!(state(cx), "Blocked by the firewall");

    click(cx, handle, "firewall-copy");
    let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|c| c.text()));
    assert_eq!(
        copied.unwrap().lines().next(),
        Some("sudo firewall-cmd --permanent --zone=home --add-port=7700/tcp")
    );

    // A new transfer to another PC says so too.
    let row = cx.read(|cx| remote.read(cx).rows()[0].clone());
    click(cx, handle, &format!("send-{}", row.key));
    assert!(shown(cx, handle, "reach-firewall-notice"));
    click(cx, handle, "reach-firewall-open");
    wait_until(cx, "the refusal", |cx| {
        shown(cx, handle, "reach-firewall-error")
    });
    assert!(shown(cx, handle, "reach-firewall-notice"), "still closed");
    click(cx, handle, "reach-firewall-open");
    wait_until(cx, "the open ports", |cx| {
        cx.read(|cx| remote.read(cx).firewall().is_none())
    });
    assert_eq!(asked.load(Ordering::Relaxed), 2);
    assert!(!shown(cx, handle, "reach-banner"));
    open_devices_tab(cx, handle, &view);
    assert_eq!(state(cx), "Visible");
    assert!(shown(cx, handle, "firewall-opened"));
    assert!(!shown(cx, handle, "firewall-notice"));
}

/// ufw doesn't show its rules, so its notice stays away once it was closed.
#[gpui_kit::test]
async fn a_firewall_left_to_the_user_is_not_mentioned_again(cx: &mut TestAppContext) {
    use gannet_gui::firewall::Firewall;
    use gannet_sys::firewall::Closed;
    cx.update(|cx| {
        cx.set_global(Firewall {
            check: Arc::new(|listen| Some(Closed::in_ufw(listen.port()))),
            open: Arc::new(|_| Ok(())),
        });
    });
    let (handle, view, agent) = open(cx, "ufw", RecentPeers::load(None)).await;
    open_devices_tab(cx, handle, &view);
    let remote = cx.read(|cx| view.read(cx).remote_view().clone());
    click(cx, handle, "visible-switch");
    wait_until(cx, "the look at the firewall", |cx| {
        cx.read(|cx| remote.read(cx).firewall().is_some())
    });
    assert_eq!(label_of(cx, handle, "this-pc-state"), "Visible");
    click(cx, handle, "firewall-dismiss");
    assert!(!shown(cx, handle, "firewall-notice"));
    for visible in [false, true] {
        click(cx, handle, "visible-switch");
        wait_until(cx, "the agent's answer", |cx| {
            cx.read(|cx| remote.read(cx).is_visible()) == visible
        });
    }
    settle(cx);
    assert!(!shown(cx, handle, "firewall-notice"));
    assert_eq!(*agent.visible.lock().unwrap(), [true, false, true]);
}

#[gpui_kit::test]
async fn new_copy_submits_what_gannet_copy_would(cx: &mut TestAppContext) {
    let recent_file = std::env::temp_dir().join(format!(
        "gannet-gui-recent-{}/recent-peers.txt",
        std::process::id()
    ));
    let (handle, view, agent) =
        open(cx, "submit", RecentPeers::load(Some(recent_file.clone()))).await;
    let dest = if cfg!(windows) {
        r"C:\gannet-ui-test\in"
    } else {
        "/tmp/gannet-ui-test/in"
    };

    // An empty form names what is missing and sends nothing. A copy from
    // another PC is the second tab; the options are folded.
    click(cx, handle, "new-copy");
    let form = cx.read(|cx| view.read(cx).new_copy_form().clone());
    cx.read(|cx| assert!(form.read(cx).values().local, "this PC comes first"));
    cx.update(|cx| form.update(cx, |f, cx| f.set_local(false, cx)));
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    // Start waits, saying what is missing.
    assert!(shown(cx, handle, "draft-missing"));
    click(cx, handle, "new-copy-start");
    assert!(agent.submitted.lock().unwrap().is_empty());

    // Fill it in, filters and options included (picking the device's
    // export in the tile has its own test).
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.edit_draft(draft, window, cx, |d| {
                d.set(Field::Peer, "scanner1:7700");
                d.set(Field::Export, "scans");
                d.set(Field::SubPath, "reel1");
            });
        });
    })
    .unwrap();
    settle(cx);
    // The target path: typed after a click on the pencil.
    click(cx, handle, &format!("dest-edit-{draft}"));
    type_into(cx, handle, field_id(Field::Dest), dest);
    // Files & Filters has its own test.
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.edit_draft(draft, window, cx, |d| {
                d.set(Field::Include, "*.dpx; *.wav");
                d.set(Field::Exclude, "*_old*");
                d.set(Field::Frames, "1000-1999");
                d.set(Field::MinSize, "1M");
                // `gannet copy` takes dates as UTC, the form this PC's.
                d.set(Field::OlderThan, "2026-12-01T00:00Z");
                d.frames_only = true;
            });
        });
    })
    .unwrap();
    // The options are on the card; each changes its own setting only.
    click(cx, handle, &format!("opt-created-{draft}"));
    click(cx, handle, &format!("opt-verify-{draft}"));
    click(cx, handle, &format!("opt-resume-{draft}"));
    click(cx, handle, &format!("opt-checksums-{draft}"));
    cx.read(|cx| {
        let v = form.read(cx).values();
        assert!(v.no_auto_resume && v.verify && v.keep_created && !v.keep_attributes);
        assert!(v.save_checksums);
    });
    // If files exist: Rename, one click on the card.
    click(cx, handle, &format!("opt-policy-rename-{draft}"));
    cx.read(|cx| {
        assert_eq!(
            form.read(cx).values().on_conflict,
            gannet_api::copy::ConflictPolicy::Rename
        );
    });
    click(cx, handle, "new-copy-start");
    pump(cx, &view, |_| !agent.submitted.lock().unwrap().is_empty());

    let expected = gannet_cli::parse_copy([
        "gannet",
        "copy",
        "--from",
        "scanner1:7700",
        "--src",
        "scans/reel1",
        "--dest",
        dest,
        "--include",
        "*.dpx",
        "--include",
        "*.wav",
        "--exclude",
        "*_old*",
        "--frames",
        "1000-1999",
        "--min-size",
        "1M",
        "--older-than",
        "2026-12-01",
        "--keep-created",
        "--verify",
        "--no-auto-resume",
        "--save-checksums",
        "--on-conflict",
        "rename",
    ])
    .unwrap()
    .request();
    assert_eq!(agent.submitted.lock().unwrap().as_slice(), [expected]);

    // The sheet closes, the job is remembered, the sender is offered next time.
    pump(cx, &view, |_| true);
    cx.read(|cx| assert_eq!(form.read(cx).last_job(), Some(2)));
    let open_sheet = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.try_find_by_label("Start copy").is_some()
        })
        .unwrap();
    assert!(!open_sheet, "the sheet stayed open");
    assert_eq!(
        RecentPeers::load(Some(recent_file.clone())).peers(),
        ["scanner1:7700"]
    );

    let _ = std::fs::remove_dir_all(recent_file.parent().unwrap());
}

#[gpui_kit::test]
async fn a_click_in_explorers_menu_makes_a_new_transfer(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "menu", RecentPeers::load(None)).await;
    let (send, clicks) = tokio::sync::mpsc::unbounded_channel::<Vec<std::path::PathBuf>>();
    // The first one came while the window was still opening.
    send.send(vec!["/scans/reel1".into(), "/scans/take2.mov".into()])
        .unwrap();
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            // Nothing is set in this draft: it gives way.
            v.new_draft(Default::default(), window, cx);
            v.copy_what_comes(clicks, window, cx);
        });
    })
    .unwrap();
    let sources = |cx: &mut TestAppContext| -> Vec<Vec<String>> {
        settle(cx);
        cx.read(|cx| {
            let drafts = view.read(cx).drafts();
            drafts
                .iter()
                .map(|d| d.values.local_sources.clone())
                .collect()
        })
    };
    assert_eq!(sources(cx), [["/scans/reel1", "/scans/take2.mov"]]);

    // Another one: the first draft stays, and the new one is shown.
    send.send(vec!["/scans/reel3".into()]).unwrap();
    assert_eq!(
        sources(cx),
        [
            vec!["/scans/reel3"],
            vec!["/scans/reel1", "/scans/take2.mov"]
        ]
    );
    cx.read(|cx| {
        let v = view.read(cx);
        assert_eq!(v.shown_draft(), Some(v.drafts()[0].id));
    });
    assert!(shown(cx, handle, "draft-missing"));
    assert!(agent.submitted.lock().unwrap().is_empty());
}

/// Starting gannet again, or a click on the icon of a pasted copy, reaches
/// the window that is open.
#[gpui_kit::test]
async fn another_start_shows_what_it_was_for_in_this_window(cx: &mut TestAppContext) {
    use gannet_gui::one_window::Ask;
    let (handle, view, _agent) = open(cx, "onewindow", RecentPeers::load(None)).await;
    let (send, asks) = tokio::sync::mpsc::unbounded_channel();
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| v.show_what_comes(asks, window, cx));
    })
    .unwrap();
    let drafts = |cx: &mut TestAppContext| cx.read(|cx| view.read(cx).drafts().len());
    let detail = |cx: &mut TestAppContext| cx.read(|cx| view.read(cx).job_detail().read(cx).id());

    // From the start menu: nothing changes but which window is in front.
    send.send(Ask::default()).unwrap();
    settle(cx);
    assert_eq!((drafts(cx), detail(cx)), (0, None));

    let job = Some(1);
    send.send(Ask {
        job,
        ..Ask::default()
    })
    .unwrap();
    settle(cx);
    assert_eq!((drafts(cx), detail(cx)), (0, job));

    let files = vec!["/scans/reel1".to_owned()];
    send.send(Ask { job: None, files }).unwrap();
    settle(cx);
    assert_eq!(drafts(cx), 1);
    cx.read(|cx| {
        let v = view.read(cx);
        assert_eq!(v.shown_draft(), Some(v.drafts()[0].id));
        assert_eq!(v.drafts()[0].values.local_sources, ["/scans/reel1"]);
    });
}

#[gpui_kit::test]
async fn files_dropped_on_the_window_become_one_local_job(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "local", RecentPeers::load(None)).await;
    let (a, b, dest) = if cfg!(windows) {
        (r"C:\scans\reel1", r"C:\scans\take2.mov", r"D:\incoming")
    } else {
        ("/scans/reel1", "/scans/take2.mov", "/incoming")
    };
    // As a drop onto the Local tab does.
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.copy_here(vec![a.into(), b.into()], window, cx)
        });
    })
    .unwrap();
    settle(cx);
    let form = cx.read(|cx| view.read(cx).new_copy_form().clone());
    cx.read(|cx| {
        let v = form.read(cx).values();
        assert!(v.local);
        assert_eq!(v.local_sources, [a, b]);
    });
    // The sender fields are not shown for a copy on this PC.
    assert!(!shown(cx, handle, &field_id(Field::Peer)));
    // Start waits for a destination, and says so.
    assert!(shown(cx, handle, "draft-missing"));

    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    click(cx, handle, &format!("dest-edit-{draft}"));
    type_into(cx, handle, field_id(Field::Dest), dest);
    click(cx, handle, "new-copy-start");
    pump(cx, &view, |_| !agent.submitted.lock().unwrap().is_empty());
    settle(cx);
    let expected = gannet_cli::parse_copy(["gannet", "copy", a, b, "--dest", dest])
        .unwrap()
        .requests();
    assert_eq!(
        agent.submitted.lock().unwrap().as_slice(),
        expected.as_slice()
    );
    assert_eq!(expected.len(), 1);
    assert_eq!(expected[0].local_sources, [a, b]);

    // Removing a source, and back to a copy from another PC.
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| v.copy_here(vec![a.into()], window, cx));
    })
    .unwrap();
    settle(cx);
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    click(cx, handle, &format!("draft-{draft}-source-0"));
    cx.read(|cx| assert!(form.read(cx).values().local_sources.is_empty()));
    // A copy from another PC: its sender and export are set up in the open
    // card.
    cx.update(|cx| form.update(cx, |f, cx| f.set_local(false, cx)));
    settle(cx);
    // The Source tile lists the devices to copy from.
    assert!(shown(cx, handle, &format!("source-pick-{draft}-0")));
}

#[gpui_kit::test]
async fn from_and_to_take_the_room_there_is_with_an_arrow_between(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "tiles", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    let reel = if cfg!(windows) {
        r"C:\scans\reel"
    } else {
        "/scans/reel"
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| v.copy_here(vec![reel.into()], window, cx));
    })
    .unwrap();
    settle(cx);
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    let bounds = |cx: &mut TestAppContext, id: &str| -> Bounds<Pixels> {
        let id = SharedString::from(id.to_owned());
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.find(id).bounds()
        })
        .unwrap()
    };
    let tile = |cx: &mut TestAppContext, name: &'static str| -> Bounds<Pixels> {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.find((name, draft)).bounds()
        })
        .unwrap()
    };
    let mut heights = Vec::new();
    for (width, height) in [(820., 480.), (1100., 700.), (1600., 1000.)] {
        cx.simulate_window_resize(handle, size(px(width), px(height)));
        settle(cx);
        let (from, to) = (tile(cx, "from-tile"), tile(cx, "to-tile"));
        let arrow = bounds(cx, &format!("way-{draft}"));
        assert_eq!((from.top(), from.bottom()), (to.top(), to.bottom()));
        assert!(from.right() <= arrow.left() && arrow.right() <= to.left());
        // Files & Filters is in From, Start below everything.
        let files = bounds(cx, &format!("chip-more-{draft}"));
        assert!(from.contains(&files.center()));
        assert!(bounds(cx, "new-copy-start").top() >= from.bottom());
        heights.push(from.size.height);
    }
    assert!(heights.is_sorted() && heights[2] > px(300.), "{heights:?}");
    assert_eq!(label_of(cx, handle, &format!("way-{draft}")), "Copy");
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.edit_draft(draft, window, cx, |d| d.move_sources = true);
        });
    })
    .unwrap();
    settle(cx);
    assert_eq!(label_of(cx, handle, &format!("way-{draft}")), "Move");
}

#[gpui_kit::test]
async fn files_and_filters_shows_what_a_filter_leaves_out_and_applies_it(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "files", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    let (a, b) = if cfg!(windows) {
        (r"C:\scans\reel", r"C:\scans\reel2")
    } else {
        ("/scans/reel", "/scans/reel2")
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.copy_here(vec![a.into(), b.into()], window, cx)
        });
    })
    .unwrap();
    settle(cx);
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    // The card counts the files without waiting for anything.
    wait_until(cx, "the count on the card", |cx| {
        shown(cx, handle, &format!("draft-count-{draft}"))
    });
    // And says what can't be copied, which the dialog names.
    assert!(shown(cx, handle, &format!("draft-notes-{draft}")));
    click(cx, handle, &format!("chip-more-{draft}"));
    let dialog = cx.read(|cx| view.read(cx).files_dialog().unwrap().clone());
    wait_until(cx, "the files", |cx| {
        cx.read(|cx| dialog.read(cx).page().is_some())
    });
    assert!(shown(cx, handle, "files-tick-0:"));
    assert!(shown(cx, handle, "files-notes"));

    // Leave out .txt with its chip and set a frame range: the sound stays.
    click(cx, handle, "files-type-txt");
    type_into(cx, handle, "files-7".into(), "1-2");
    wait_until(cx, "the filtered counts", |cx| {
        cx.read(|cx| dialog.read(cx).page().is_some_and(|p| p.included == 3))
    });
    let last = agent.previews.lock().unwrap().last().cloned().unwrap();
    let f = last.filter.unwrap();
    assert_eq!(f.exclude, ["*.txt"]);
    assert_eq!((f.frame_first, f.frame_last), (Some(1), Some(2)));
    assert!(f.frames_keep_other);
    // Left out lists those files, with why.
    click(cx, handle, "files-show-2");
    wait_until(cx, "the files left out", |cx| {
        cx.read(|cx| {
            dialog
                .read(cx)
                .page()
                .is_some_and(|p| p.entries.iter().all(|e| !e.why.is_empty()) && p.shown == 3)
        })
    });

    // Apply puts the filters on the draft; the card counts them.
    click(cx, handle, "files-apply");
    settle(cx);
    cx.read(|cx| {
        let d = view.read(cx).new_copy_form().read(cx).values().clone();
        assert_eq!(d.get(Field::Exclude), "*.txt");
        assert_eq!(d.get(Field::Frames), "1-2");
        assert!(!d.frames_only);
        assert_eq!(d.filters_set(), 2);
    });
    assert!(!shown(cx, handle, "files-dialog"), "Apply closes it");
}

#[gpui_kit::test]
async fn files_are_ticked_in_a_tree_and_each_source_goes_with_its_own(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "files-tree", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    let (a, b, dest) = if cfg!(windows) {
        (r"C:\scans\reel", r"C:\scans\reel2", r"D:\incoming")
    } else {
        ("/scans/reel", "/scans/reel2", "/incoming")
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.copy_here(vec![a.into(), b.into()], window, cx);
        });
    })
    .unwrap();
    settle(cx);
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    let open_dialog = |cx: &mut TestAppContext| {
        click(cx, handle, &format!("chip-more-{draft}"));
        let dialog = cx.read(|cx| view.read(cx).files_dialog().unwrap().clone());
        wait_until(cx, "the tree", |cx| shown(cx, handle, "files-tick-0:"));
        dialog
    };
    let dialog = open_dialog(cx);
    // Several sources start closed; the arrow keys open the first.
    assert!(!shown(cx, handle, "files-tick-0:sound.wav"));
    click(cx, handle, "files-tick-0:");
    wait_until(cx, "nothing of the first source", |cx| {
        cx.read(|cx| dialog.read(cx).page().is_some_and(|p| p.included == 0))
    });
    click(cx, handle, "files-tick-0:");
    let tree = cx.read(|cx| dialog.read(cx).tree().clone());
    cx.update_window(handle, |_, window, cx| {
        tree.update(cx, |t, cx| t.focus(window, cx));
        window.render_frame(cx);
        window.press("down", cx);
        window.press("right", cx);
    })
    .unwrap();
    wait_until(cx, "its files", |cx| {
        shown(cx, handle, "files-tick-0:sound.wav")
    });

    // One file is clicked away, the next with Space.
    click(cx, handle, "files-tick-0:notes.txt");
    cx.update_window(handle, |_, window, cx| {
        tree.update(cx, |t, cx| {
            let ix = t.index_of(&"0:f_0001.dpx".into());
            t.set_selected_index(ix, cx);
            t.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("space", cx);
    })
    .unwrap();
    // The other source is not copied at all.
    click(cx, handle, "files-tick-1:");
    wait_until(cx, "the counts without them", |cx| {
        cx.read(|cx| dialog.read(cx).page().is_some_and(|p| p.included == 4))
    });
    // Presets, without typing.
    click(
        cx,
        handle,
        &format!("files-size-{}-10M", Field::MinSize.index()),
    );
    click(cx, handle, "files-age-7d");
    click(cx, handle, "files-apply");
    settle(cx);
    cx.read(|cx| {
        let d = view.read(cx).new_copy_form().read(cx).values().clone();
        assert_eq!(d.get(Field::MinSize), "10M");
        assert_eq!(d.get(Field::NewerThan), "7d");
        assert_eq!(d.filters_set(), 3);
        let picks: Vec<_> = d.source_picks().iter().map(ToString::to_string).collect();
        assert_eq!(picks, ["without f_0001.dpx, notes.txt", "nothing ticked"]);
    });

    // The days a file was changed, on this PC's clock and both included.
    let dialog = open_dialog(cx);
    let day = jiff::civil::date(2026, 12, 20);
    cx.update_window(handle, |_, window, cx| {
        dialog.update(cx, |d, cx| {
            d.set_day(Field::NewerThan, Some(day), window, cx);
            d.set_day(Field::OlderThan, Some(day), window, cx);
        });
    })
    .unwrap();
    click(cx, handle, "files-apply");
    settle(cx);
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.edit_draft(draft, window, cx, |d| d.set(Field::Dest, dest));
        });
    })
    .unwrap();
    settle(cx);
    click(cx, handle, "new-copy-start");
    pump(cx, &view, |_| !agent.submitted.lock().unwrap().is_empty());
    settle(cx);
    let submitted = agent.submitted.lock().unwrap().clone();
    assert_eq!(submitted.len(), 1, "nothing of the second is ticked");
    assert_eq!(submitted[0].local_source, a);
    let f = submitted[0].filter.clone().unwrap();
    assert_eq!(
        gannet_api::copy::picks_of(f.picks).to_string(),
        "without f_0001.dpx, notes.txt"
    );
    assert_eq!(f.min_size, Some(10_000_000));
    let midnight = |d: jiff::civil::Date| {
        let at = d.to_zoned_datetime(jiff::tz::TimeZone::system()).unwrap();
        i64::try_from(at.timestamp().as_nanosecond()).unwrap()
    };
    assert_eq!(f.newer_than, Some(midnight(day)));
    assert_eq!(f.older_than, Some(midnight(day.tomorrow().unwrap())));
}

#[gpui_kit::test]
async fn an_older_agent_lists_the_files_without_a_tree(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "files-old", RecentPeers::load(None)).await;
    agent.old.store(true, std::sync::atomic::Ordering::Relaxed);
    pump(cx, &view, |v| v.has_jobs());
    let a = if cfg!(windows) {
        r"C:\scans\reel"
    } else {
        "/scans/reel"
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| v.copy_here(vec![a.into()], window, cx));
    })
    .unwrap();
    settle(cx);
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    click(cx, handle, &format!("chip-more-{draft}"));
    wait_until(cx, "the files", |cx| shown(cx, handle, "files-row-5"));
    assert!(!shown(cx, handle, "files-tree"));
}

#[gpui_kit::test]
async fn files_and_filters_lists_a_devices_folder(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "files-remote", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    click(cx, handle, "new-copy");
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    // Before a device's folder is chosen there is nothing to list.
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.edit_draft(draft, window, cx, |d| d.local = false)
        });
    })
    .unwrap();
    settle(cx);
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.edit_draft(draft, window, cx, |d| {
                d.set(Field::Peer, "10.0.0.5:7700");
                d.set(Field::Export, "scans");
                d.set(Field::SubPath, "reel");
            });
        });
    })
    .unwrap();
    settle(cx);
    wait_until(cx, "the count on the card", |cx| {
        shown(cx, handle, &format!("draft-count-{draft}"))
    });
    click(cx, handle, &format!("chip-more-{draft}"));
    let dialog = cx.read(|cx| view.read(cx).files_dialog().unwrap().clone());
    wait_until(cx, "the files", |cx| {
        cx.read(|cx| dialog.read(cx).page().is_some())
    });
    let last = agent.previews.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        (
            last.from.as_str(),
            last.root.as_str(),
            last.sub_path.as_str()
        ),
        ("10.0.0.5:7700", "scans", "reel")
    );
    assert!(last.sources.is_empty());
}

#[gpui_kit::test]
async fn a_deleted_draft_comes_back_with_undo_and_ctrl_enter_starts_one(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "undo", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    let (a, dest) = if cfg!(windows) {
        (r"C:\scans\reel1", r"D:\incoming")
    } else {
        ("/scans/reel1", "/incoming")
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| v.copy_here(vec![a.into()], window, cx));
    })
    .unwrap();
    settle(cx);
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    let delete = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window
                .find_all_by_label("Delete")
                .iter()
                .find(|e| e.visible())
                .map(|e| e.bounds().center())
        })
        .unwrap()
        .expect("a Delete button");
    cx.update_window(handle, |_, window, cx| {
        window.pointer_down(delete, MouseButton::Left, cx);
        window.pointer_up(delete, MouseButton::Left, cx);
    })
    .unwrap();
    settle(cx);
    cx.read(|cx| assert!(view.read(cx).drafts().is_empty()));
    click(cx, handle, "undo-delete");
    settle(cx);
    let back = cx.read(|cx| {
        let drafts = view.read(cx).drafts();
        assert_eq!(drafts.len(), 1, "Undo brings it back");
        assert_eq!(drafts[0].values.local_sources, [a]);
        drafts[0].id
    });
    assert_ne!(back, draft);

    // Ctrl+Enter starts the draft in hand.
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.edit_draft(back, window, cx, |d| d.set(Field::Dest, dest));
        });
    })
    .unwrap();
    settle(cx);
    // Select its card (a click on its title), then the shortcut.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let at = row_at(window, back);
        window.pointer_down(at, MouseButton::Left, cx);
        window.pointer_up(at, MouseButton::Left, cx);
    })
    .unwrap();
    settle(cx);
    press(
        cx,
        handle,
        if cfg!(target_os = "macos") {
            "cmd-enter"
        } else {
            "ctrl-enter"
        },
    );
    pump(cx, &view, |_| agent.submitted.lock().unwrap().len() == 1);
}

#[gpui_kit::test]
async fn a_rows_detail_lists_problems_and_resolves_conflicts(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "detail", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());

    // Click job 5's row: the pane below shows it.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let at = row_at(window, 5);
        window.pointer_down(at, MouseButton::Left, cx);
        window.pointer_up(at, MouseButton::Left, cx);
    })
    .unwrap();
    settle(cx);
    let detail = cx.read(|cx| view.read(cx).job_detail().clone());
    cx.read(|cx| {
        assert!(view.read(cx).is_detail_open());
        let d = detail.read(cx);
        assert_eq!(d.id(), Some(5));
        assert_eq!(d.job().unwrap().conflicts.len(), 2);
    });
    // At the default window size the decisions are in view below the table,
    // and so is the table.
    cx.simulate_window_resize(
        handle,
        size(
            px(gannet_gui::prefs::DEFAULT_SIZE.0),
            px(gannet_gui::prefs::DEFAULT_SIZE.1),
        ),
    );
    settle(cx);
    assert!(shown(cx, handle, "resolve-rename"));
    // The detail is titled by the item, and a conflict shows both sides.
    assert!(shown(cx, handle, "conflict-tag-r/a.dpx"));
    assert!(
        !shown(cx, handle, "conflict-tag-r/b.dpx"),
        "no details from the agent"
    );
    assert!(shown(cx, handle, "detail-pane"));
    assert!(shown(cx, handle, "job-row-5"), "the table stays in view");

    // Tick one conflict and rename it: the agent gets exactly that, and the
    // detail moves to the new job.
    click(cx, handle, "conflict-r/b.dpx");
    cx.read(|cx| assert_eq!(detail.read(cx).selected().len(), 1));
    click(cx, handle, "resolve-rename");
    pump(cx, &view, |_| !agent.resolved.lock().unwrap().is_empty());
    let r = agent.resolved.lock().unwrap()[0].clone();
    assert_eq!(
        (r.job, r.decision, r.paths),
        (5, ConflictPolicy::Rename as i32, vec!["r/b.dpx".to_owned()])
    );
    let detail2 = detail.clone();
    let deadline = Instant::now() + Duration::from_secs(20);
    while cx.read(|cx| detail2.read(cx).id()) != Some(6) {
        assert!(
            Instant::now() < deadline,
            "the detail did not move to job 6"
        );
        settle(cx);
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[gpui_kit::test]
async fn the_source_is_picked_by_browsing_the_sender(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "browse", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    click(cx, handle, "new-copy");
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    let values = |cx: &mut TestAppContext| {
        cx.read(|cx| view.read(cx).new_copy_form().read(cx).values().clone())
    };
    // Source on a device: the devices that export something to this PC.
    click(cx, handle, &format!("source-device-{draft}"));
    wait_until(cx, "the device list", |cx| {
        shown(cx, handle, &format!("source-pick-{draft}-0"))
    });
    // The picker opens in its one export.
    click(cx, handle, &format!("source-pick-{draft}-0"));
    let at = |cx: &mut TestAppContext, path: &str, row: &str| {
        wait_until(cx, &format!("the picker in {path}"), |cx| {
            shown(cx, handle, "picker-path")
                && label_of(cx, handle, "picker-path") == path
                && shown(cx, handle, "picker-row-0")
                && label_of(cx, handle, "picker-row-0") == row
        });
    };
    at(cx, "Scanner room/scans", "r1");
    assert!(shown(cx, handle, "picker-device-0"));
    // A device's folder is no favorite of this PC.
    assert!(!shown(cx, handle, "picker-star"));
    press(cx, handle, "down");
    press(cx, handle, "enter");
    at(cx, "Scanner room/scans/r1", "f_0001.dpx");
    // Nothing selected takes the folder.
    assert_eq!(label_of(cx, handle, "picker-summary"), "All of r1");
    click(cx, handle, "picker-accept");
    settle(cx);
    let v = values(cx);
    assert_eq!(
        (v.local, v.get(Field::Peer), v.get(Field::Export)),
        (false, "10.0.0.5:7700", "scans")
    );
    assert_eq!((v.get(Field::SubPath), v.remote_items()), ("r1", None));
    assert_eq!(v.kept_name().as_deref(), Some("r1"));
    assert_eq!(label_of(cx, handle, &format!("from-{draft}-0")), "r1");

    // Browse starts there; up and all of it: two items, a row each.
    click(cx, handle, &format!("source-browse-{draft}"));
    at(cx, "Scanner room/scans/r1", "f_0001.dpx");
    press(cx, handle, "backspace");
    at(cx, "Scanner room/scans", "r1");
    press_main(cx, handle, "a");
    press(cx, handle, "enter");
    settle(cx);
    let v = values(cx);
    assert_eq!(v.get(Field::SubPath), "");
    assert_eq!(v.remote_items().unwrap(), ["notes.txt", "r1"]);
    // Taken out one by one, until none is left.
    click(cx, handle, &format!("draft-{draft}-source-0"));
    assert_eq!(values(cx).remote_items().unwrap(), ["r1"]);
    click(cx, handle, &format!("draft-{draft}-source-0"));
    let v = values(cx);
    assert_eq!(
        (v.get(Field::Peer), v.get(Field::Export)),
        ("10.0.0.5:7700", "")
    );

    // Above its exports there is nothing; the exports are a list.
    click(cx, handle, &format!("source-browse-{draft}"));
    at(cx, "Scanner room/scans", "r1");
    press(cx, handle, "backspace");
    at(cx, "Scanner room", "scans");
    assert_eq!(label_of(cx, handle, "picker-summary"), "");
}

#[gpui_kit::test]
async fn settings_edits_are_saved_and_refusals_and_restarts_shown(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "settings", RecentPeers::load(None)).await;
    let panel = cx.read(|cx| view.read(cx).settings_panel().clone());
    click(cx, handle, "settings");
    wait_until(cx, "the settings to load", |cx| {
        cx.read(|cx| !panel.read(cx).is_loading())
    });
    cx.read(|cx| {
        let v = panel.read(cx).values(cx);
        assert_eq!(v.listen, "");
        assert!(v.allowed_users.is_empty());
        assert!(!panel.read(cx).has_unsaved_changes(cx));
    });
    // The name, received files and exports are in Devices & Exports; the
    // listen address is folded behind its summary.
    assert!(!shown(cx, handle, "settings-device-name"));
    assert!(!shown(cx, handle, "settings-add-export"));
    assert!(!shown(cx, handle, "settings-listen"));
    assert!(shown(cx, handle, "settings-listen-summary"));
    click(cx, handle, "settings-network-change");

    // Add two accounts and start listening.
    click(cx, handle, "settings-add-user");
    type_into(cx, handle, "settings-user-0".into(), r"OFFICE\anna");
    click(cx, handle, "settings-add-user");
    type_into(cx, handle, "settings-user-1".into(), "nobody");
    type_into(cx, handle, "settings-listen".into(), "0.0.0.0:7701");
    cx.read(|cx| assert!(panel.read(cx).has_unsaved_changes(cx), "the footer says so"));

    // Save sends that, and the exports as read; the refusal shows under
    // the second account.
    click(cx, handle, "settings-save");
    wait_until(cx, "the first save", |cx| {
        !agent.saved.lock().unwrap().is_empty() && cx.read(|cx| !panel.read(cx).is_saving())
    });
    let export = |name: &str, path: &str| Export {
        name: name.into(),
        path: path.into(),
        ..Default::default()
    };
    assert_eq!(
        agent.saved.lock().unwrap()[0],
        AgentSettings {
            listen: "0.0.0.0:7701".into(),
            exports: vec![export("reel", "/reel")],
            allowed_users: vec![r"OFFICE\anna".into(), "nobody".into()],
            ..Default::default()
        }
    );
    cx.read(|cx| {
        assert_eq!(
            panel.read(cx).error(),
            Some(&SaveError {
                field: Some(SettingField::AllowedUser(1)),
                message: NO_SUCH_ACCOUNT.into(),
            })
        );
    });
    assert!(shown(cx, handle, "settings-user-error-1"));
    assert!(!shown(cx, handle, "settings-user-error-0"));
    assert!(!shown(cx, handle, "settings-restart"));

    // Remove that account and save again: the agent takes it, and the
    // sheet says how to restart the service for the listen change.
    click(cx, handle, "settings-user-remove-1");
    assert!(!shown(cx, handle, "settings-user-error-1"));
    click(cx, handle, "settings-save");
    wait_until(cx, "the second save", |cx| {
        agent.saved.lock().unwrap().len() == 2 && cx.read(|cx| panel.read(cx).saved().is_some())
    });
    let note = cx
        .read(|cx| panel.read(cx).restart_note())
        .expect("a restart note");
    assert!(note.starts_with(LISTEN_LATER), "{note}");
    assert!(
        note.contains("\"gannet-agent service stop\", then \"gannet-agent service start\""),
        "{note}"
    );
    assert!(shown(cx, handle, "settings-restart"));
    assert!(shown(cx, handle, "settings-save"), "the sheet stays open");
}

#[gpui_kit::test]
async fn this_pc_is_renamed_and_its_exports_changed_in_place(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "exports", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    let remote = cx.read(|cx| view.read(cx).remote_view().clone());
    open_devices_tab(cx, handle, &view);
    wait_until(cx, "the settings", |cx| {
        cx.read(|cx| remote.read(cx).exports().is_some())
    });
    // Rename this PC on its card: Enter saves.
    click(cx, handle, "this-pc-rename");
    type_into(cx, handle, "this-pc-name-input".into(), "Scan desk");
    press(cx, handle, "enter");
    wait_until(cx, "the name saved", |_| {
        !agent.saved.lock().unwrap().is_empty()
    });
    assert_eq!(agent.saved.lock().unwrap()[0].device_name, "Scan desk");
    assert_eq!(
        agent.saved.lock().unwrap()[0].exports.len(),
        1,
        "the rest kept"
    );

    // Sharing another folder adds it, named after the folder, for trusted
    // PCs; the agent's refusal shows on the card.
    cx.update_window(handle, |_, window, cx| {
        remote.update(cx, |r, cx| {
            r.add_export_at("/data/scans".into(), window, cx)
        });
    })
    .unwrap();
    wait_until(cx, "the export sent", |_| {
        agent.saved.lock().unwrap().len() == 2
    });
    let sent = agent.saved.lock().unwrap()[1].exports.clone();
    assert_eq!(
        (
            sent[1].name.as_str(),
            sent[1].path.as_str(),
            sent[1].audience
        ),
        (
            "scans",
            "/data/scans",
            gannet_api::v1::ExportAudience::ExportTrusted as i32
        )
    );
    wait_until(cx, "the refusal", |cx| shown(cx, handle, "exports-note"));

    // Stop sharing the first one.
    cx.update_window(handle, |_, window, cx| {
        remote.update(cx, |r, cx| r.change_export(0, None, window, cx));
    })
    .unwrap();
    wait_until(cx, "the removal", |_| {
        agent.saved.lock().unwrap().len() == 3
    });
    assert!(agent.saved.lock().unwrap()[2].exports.is_empty());
}

#[gpui_kit::test]
async fn at_the_smallest_size_progress_and_cancel_stay(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "narrow", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    let labels_shown = |cx: &mut TestAppContext, labels: &[&str]| -> Vec<bool> {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            labels
                .iter()
                .map(|l| window.find_all_by_label(l).iter().any(|e| e.visible()))
                .collect()
        })
        .unwrap()
    };
    cx.simulate_window_resize(
        handle,
        size(
            px(gannet_gui::prefs::MIN_SIZE.0),
            px(gannet_gui::prefs::MIN_SIZE.1),
        ),
    );
    settle(cx);
    // Narrow: progress and Cancel stay in view.
    assert_eq!(
        labels_shown(cx, &["2 conflicts · 2 of 4 verified", "Cancel"]),
        [true, true]
    );
}

/// The window is dark; Settings changes its accent color, at once.
#[gpui_kit::test]
async fn the_window_is_dark_in_the_accent_chosen(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "theme", RecentPeers::load(None)).await;
    cx.read(|cx| assert!(gpui_kit::component::Theme::global(cx).is_dark()));
    click(cx, handle, "settings");
    let panel = cx.read(|cx| view.read(cx).settings_panel().clone());
    wait_until(cx, "the settings to load", |cx| {
        cx.read(|cx| !panel.read(cx).is_loading())
    });
    let button = |cx: &mut TestAppContext| {
        cx.read(|cx| gpui_kit::component::Theme::global(cx).button_primary)
    };
    let ice = button(cx);
    click(cx, handle, "settings-accent-violet");
    cx.read(|cx| {
        use gannet_gui::{palette::Accent, prefs};
        assert_eq!(prefs::current(cx).accent, Accent::Violet);
        let theme = gpui_kit::component::Theme::global(cx);
        assert_ne!(theme.button_primary, ice);
        assert_eq!(theme.table_active, theme.button_primary);
        assert!(theme.is_dark());
    });
    click(cx, handle, "settings-accent-blue");
    assert_ne!(button(cx), ice);
    click(cx, handle, "settings-accent-ice");
    assert_eq!(button(cx), ice);
    // The graph glides unless that is turned off.
    let glides =
        |cx: &mut TestAppContext| cx.read(|cx| !gannet_gui::prefs::current(cx).no_smooth_graph);
    assert!(glides(cx));
    click(cx, handle, "settings-smooth-graph");
    assert!(!glides(cx));
    click(cx, handle, "settings-smooth-graph");
    assert!(glides(cx));
}

/// Keeping the PC awake is a switch in Settings, and Quit stops the agent,
/// after a question while something is copied.
#[gpui_kit::test]
async fn the_background_agent_is_changed_and_stopped_in_settings(cx: &mut TestAppContext) {
    let agent = FakeAgent::default();
    *agent.version.lock().unwrap() = Some("9.9.9".into());
    let (handle, view, agent) = open_on(cx, "quit", RecentPeers::default(), agent).await;
    pump(cx, &view, |v| v.has_jobs());
    let panel = cx.read(|cx| view.read(cx).settings_panel().clone());
    click(cx, handle, "settings");
    wait_until(cx, "the settings to load", |cx| {
        cx.read(|cx| !panel.read(cx).is_loading())
    });
    click(cx, handle, "settings-keep-awake");
    wait_until(cx, "the change", |_| {
        let saved = agent.saved.lock().unwrap();
        // All else stays as it was.
        saved
            .last()
            .is_some_and(|s| s.keep_awake == Some(false) && s.exports.len() == 1)
    });
    cx.read(|cx| assert!(!panel.read(cx).has_unsaved_changes(cx)));

    let quits = || agent.quits.load(std::sync::atomic::Ordering::Relaxed);
    wait_until(cx, "the button", |cx| {
        shown(cx, handle, "settings-quit") && cx.read(|cx| !panel.read(cx).is_asking_agent())
    });
    click(cx, handle, "settings-quit");
    assert_eq!(quits(), 0, "job 1 still runs: asks first");
    press(cx, handle, "escape");
    settle(cx);
    assert_eq!(quits(), 0);

    agent
        .fresh
        .store(true, std::sync::atomic::Ordering::Relaxed);
    agent.paired.lock().unwrap().push(("7f3a".into(), true));
    let until = Instant::now() + Duration::from_secs(5);
    pump(cx, &view, |_| Instant::now() > until);
    settle(cx);
    if !shown(cx, handle, "settings-quit") {
        click(cx, handle, "settings");
        wait_until(cx, "the settings to load", |cx| {
            cx.read(|cx| !panel.read(cx).is_loading())
        });
    }
    click(cx, handle, "settings-quit");
    wait_until(cx, "the agent to be asked", |_| quits() == 1);
}

#[gpui_kit::test]
async fn the_detail_pane_closes_and_opens_again(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "pane", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let at = row_at(window, 5);
        window.pointer_down(at, MouseButton::Left, cx);
        window.pointer_up(at, MouseButton::Left, cx);
    })
    .unwrap();
    settle(cx);
    // The pane is open; Ctrl+\ closes it, and opens it again.
    assert!(shown(cx, handle, "detail-pane"));
    press(cx, handle, PANEL_KEY);
    cx.read(|cx| {
        assert!(!view.read(cx).is_detail_open());
        assert_eq!(view.read(cx).job_detail().read(cx).id(), None);
    });
    assert!(!shown(cx, handle, "detail-pane"));
    press(cx, handle, PANEL_KEY);
    cx.read(|cx| assert_eq!(view.read(cx).job_detail().read(cx).id(), Some(5)));
}

/// The shortcut that starts the selected draft.
const START_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-enter"
} else {
    "ctrl-enter"
};

/// The shortcut that opens or closes the pane.
const PANEL_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-\\"
} else {
    "ctrl-\\"
};

/// Press `key` with Ctrl, or with Cmd on macOS.
fn press_main(cx: &mut TestAppContext, handle: AnyWindowHandle, key: &str) {
    let main = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };
    press(cx, handle, &format!("{main}-{key}"));
}

/// Press `key` in the window.
fn press(cx: &mut TestAppContext, handle: AnyWindowHandle, key: &str) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press(key, cx);
    })
    .unwrap();
    settle(cx);
}

#[gpui_kit::test]
async fn shortcuts_open_new_copy_and_settings(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "keys", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    press(
        cx,
        handle,
        if cfg!(target_os = "macos") {
            "cmd-n"
        } else {
            "ctrl-n"
        },
    );
    assert!(
        shown(cx, handle, "new-copy-start"),
        "Ctrl+N makes a new transfer"
    );
    // Also on the other tab, after the table had the focus.
    click(cx, handle, "job-row-1");
    click(cx, handle, "tab-devices");
    press(
        cx,
        handle,
        if cfg!(target_os = "macos") {
            "cmd-,"
        } else {
            "ctrl-,"
        },
    );
    assert!(shown(cx, handle, "settings-save"), "Ctrl+, opens Settings");
}

#[gpui_kit::test]
async fn escape_closes_the_detail_and_the_row_menu_copies_again(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "menu", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    let at = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            row_at(window, 5)
        })
        .unwrap();

    // A click shows the job in the pane; Escape closes it, a second one
    // deselects the row.
    cx.update_window(handle, |_, window, cx| {
        window.pointer_down(at, MouseButton::Left, cx);
        window.pointer_up(at, MouseButton::Left, cx);
    })
    .unwrap();
    settle(cx);
    cx.read(|cx| assert!(view.read(cx).is_detail_open()));
    press(cx, handle, "escape");
    cx.read(|cx| {
        assert!(!view.read(cx).is_detail_open());
        assert_eq!(view.read(cx).selected(), Some(5));
    });
    press(cx, handle, "escape");
    cx.read(|cx| assert_eq!(view.read(cx).selected(), None));

    // The row's menu: Copy again… fills New copy in like that job.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.pointer_down(at, MouseButton::Right, cx);
        window.pointer_up(at, MouseButton::Right, cx);
    })
    .unwrap();
    settle(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find_by_label("Open target folder").visible());
        let item = window.find_by_label("Copy again…").bounds().center();
        window.pointer_down(item, MouseButton::Left, cx);
        window.pointer_up(item, MouseButton::Left, cx);
    })
    .unwrap();
    settle(cx);
    assert!(shown(cx, handle, "new-copy-start"));
    let form = cx.read(|cx| view.read(cx).new_copy_form().clone());
    cx.read(|cx| {
        let v = form.read(cx).values();
        assert_eq!(v.get(Field::Peer), "sender:7700");
        assert_eq!(v.get(Field::Export), "reel");
        assert_eq!(v.get(Field::Dest), "/dst2");
    });
}

#[gpui_kit::test]
async fn a_lost_agent_keeps_the_last_list_and_says_how_to_start_it(cx: &mut TestAppContext) {
    let endpoint = test_endpoint("lost");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    {
        let endpoint = endpoint.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(gannet_api::serve(&endpoint, FakeAgent::default(), async {
                let _ = stopped.await;
            }))
            .unwrap();
        });
    }
    cx.executor().allow_parking();
    let link = AgentLink::start(endpoint).unwrap();
    cx.update(gpui_kit::init);
    let (handle, view) = cx
        .update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(1100.), px(700.)),
                    ))),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| JobsView::with_recent(link, RecentPeers::load(None), window, cx))
                },
            )
        })
        .await
        .expect("open test window");
    pump(cx, &view, |v| v.has_jobs());
    assert!(!shown(cx, handle, "agent-lost"));
    show_running_job(cx, handle);

    stop.send(()).unwrap();
    pump(cx, &view, |v| {
        *v.connection() == Connection::AgentNotRunning
    });
    // The last list stays, with the banner above it.
    assert!(shown(cx, handle, "agent-lost"));
    cx.read(|cx| assert!(view.read(cx).has_jobs()));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .find_by_label("2 conflicts · 2 of 4 verified")
                .visible()
        );
    })
    .unwrap();
}

#[gpui_kit::test]
async fn the_remote_tab_lists_nearby_pcs_and_switches_visibility(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "remote", RecentPeers::load(None)).await;
    open_devices_tab(cx, handle, &view);
    settle(cx);
    cx.read(|cx| {
        assert_eq!(
            view.read(cx).tab(),
            gannet_gui::jobs_view::WindowTab::Remote
        )
    });
    let remote = cx.read(|cx| view.read(cx).remote_view().clone());
    // Where received transfers go is read from the agent's settings.
    wait_until(cx, "the receive folder", |cx| {
        cx.read(|cx| remote.read(cx).receive().is_some())
    });
    assert!(shown(cx, handle, "receive-settings"));

    // Encryption is off until it is switched on, which is saved at once.
    assert!(label_of(cx, handle, "encrypt-help").starts_with("Off"));
    click(cx, handle, "encrypt");
    wait_until(cx, "the saved setting", |cx| {
        cx.read(|cx| remote.read(cx).encrypts() == Some(true))
    });
    let saved = agent.saved.lock().unwrap().last().cloned().unwrap();
    assert_eq!(saved.encrypt, Some(true));
    assert_eq!(saved.exports[0].name, "reel", "the rest stays");
    assert!(!shown(cx, handle, "encrypt-help"));

    // The device list arrives with the agent's info.
    wait_until(cx, "the nearby list", |cx| {
        cx.read(|cx| !remote.read(cx).rows().is_empty())
    });
    cx.read(|cx| {
        let rows = remote.read(cx).rows();
        assert_eq!(rows[0].name, "Scanner room");
        assert!(
            !remote.read(cx).is_visible(),
            "the fake agent does not listen"
        );
    });
    // Each part of the page says what it is; this PC's says it is hidden.
    for part in ["this-pc", "devices", "devices-nearby", "this-pc-exports"] {
        assert!(shown(cx, handle, part), "{part}");
    }
    assert!(!shown(cx, handle, "devices-trusted"), "none is trusted yet");
    let state = |cx: &mut TestAppContext| label_of(cx, handle, "this-pc-state");
    assert_eq!(state(cx), "Hidden");

    // The switch asks the agent to make this PC visible.
    click(cx, handle, "visible-switch");
    wait_until(cx, "the agent's answer", |cx| {
        cx.read(|cx| remote.read(cx).is_visible())
    });
    assert_eq!(*agent.visible.lock().unwrap(), [true]);
    assert_ne!(state(cx), "Hidden");

    // What another PC sends waits as a card; what this PC sent is listed.
    wait_until(cx, "the offer", |cx| {
        cx.read(|cx| !remote.read(cx).offers().is_empty())
    });
    cx.read(|cx| {
        let offer = &remote.read(cx).offers()[0];
        assert_eq!(offer.from, "Edit bay");
        assert_eq!(
            offer.what,
            "reel1 \u{b7} folder \u{b7} 2 files \u{b7} 3.0 MB"
        );
        assert_eq!(offer.dest, "/in/Edit bay/reel1");
        let sent = &remote.read(cx).sent()[0];
        assert_eq!(
            (sent.to.as_str(), sent.state.as_str()),
            ("Scanner room", "Waiting for them to accept")
        );
        assert!(sent.live);
    });
    // Sending is possible now that this PC is visible.
    cx.read(|cx| assert_eq!(remote.read(cx).rows()[0].cannot_send, None));

    // A request to pair shows its code; Accept answers it.
    wait_until(cx, "the request to pair", |cx| {
        cx.read(|cx| !remote.read(cx).pairings().is_empty())
    });
    cx.read(|cx| {
        let p = &remote.read(cx).pairings()[0];
        assert_eq!((p.who.as_str(), p.code.as_str()), ("Edit bay", "042 917"));
        assert!(p.incoming && p.waiting);
    });
    click(cx, handle, &format!("pair-accept-in-{}", "cd".repeat(32)));
    wait_until(cx, "the pairing answer", |cx| {
        cx.read(|cx| remote.read(cx).pairings().is_empty())
    });
    assert_eq!(*agent.paired.lock().unwrap(), [("cd".repeat(32), true)]);
    // The PC nearby can be asked to pair, and has more commands.
    cx.read(|cx| assert!(remote.read(cx).rows()[0].can_pair));

    // Offers and what this PC sent are in Transfers.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let at = window.find_by_label("Transfers (2)").bounds().center();
        window.pointer_down(at, MouseButton::Left, cx);
        window.pointer_up(at, MouseButton::Left, cx);
    })
    .unwrap();
    settle(cx);
    // The pane shows the row that came first, whichever that was.
    click(cx, handle, &format!("job-row-{}", (1u64 << 59) + 5));
    click(cx, handle, "offer-accept-5");
    wait_until(cx, "the accept", |cx| {
        cx.read(|cx| remote.read(cx).offers().is_empty())
    });
    assert_eq!(
        *agent.answered.lock().unwrap(),
        [(5, true, String::new())],
        "accepted into the receive folder"
    );
    // The pane went on to the next row; what was sent is one of them.
    let sent = cx
        .read(|cx| view.read(cx).row_ids())
        .into_iter()
        .find(|id| {
            click(cx, handle, &format!("job-row-{id}"));
            shown(cx, handle, &format!("take-back-{id}"))
        });
    click(cx, handle, &format!("take-back-{}", sent.unwrap()));
    wait_until(cx, "the take-back", |cx| {
        cx.read(|cx| remote.read(cx).sent().first().is_some_and(|s| !s.live))
    });
    assert_eq!(*agent.unsent.lock().unwrap(), ["t0k3n"]);
    assert!(cx.read(|cx| remote.read(cx).notice().is_none()));
}

/// The rows can change between a click on one and the table's word of it,
/// which names the row by its place: the job clicked is the one selected.
#[gpui_kit::test]
async fn a_click_keeps_its_job_when_the_rows_change(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "moved", RecentPeers::default()).await;
    wait_until(cx, "all rows", |cx| {
        cx.read(|cx| view.read(cx).row_ids().len() == 5)
    });
    settle(cx);
    let clicked = cx.read(|cx| view.read(cx).row_ids())[2];
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(SharedString::from(format!("job-row-{clicked}")), cx);
        // Fewer rows, before the table's events are out.
        view.update(cx, |v, cx| {
            v.set_filter(gannet_gui::model::JobFilter::Active, window, cx)
        });
    })
    .unwrap();
    settle(cx);
    cx.read(|cx| {
        let v = view.read(cx);
        assert_ne!(v.row_ids().get(2), Some(&clicked), "it moved");
        assert_eq!(v.selected(), Some(clicked));
    });
}

/// The same when the agent's news is there before the click, but not yet in
/// the window.
#[gpui_kit::test]
async fn a_click_keeps_its_job_when_news_is_waiting(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "news", RecentPeers::default()).await;
    let rows = |cx: &mut TestAppContext| cx.read(|cx| view.read(cx).row_ids());
    wait_until(cx, "all rows", |cx| rows(cx).len() == 5);
    settle(cx);
    // The row below job 1, which goes to the end of the list.
    let before = rows(cx);
    assert_eq!(before[3], 1);
    agent.cancelled.lock().unwrap().push(1);
    std::thread::sleep(Duration::from_millis(2500));
    click(cx, handle, &format!("job-row-{}", before[4]));
    wait_until(cx, "the news", |cx| rows(cx)[4] == 1);
    settle(cx);
    assert_eq!(cx.read(|cx| view.read(cx).selected()), Some(before[4]));
}

/// The filter strip counts each kind of job and shows only the chosen
/// kind; while a copy runs it shows the live total.
#[gpui_kit::test]
async fn the_filter_strip_counts_and_filters_the_jobs(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "filters", RecentPeers::default()).await;
    // Jobs and offers arrive one after the other.
    pump(cx, &view, |v| v.row_ids().len() == 5);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        for label in ["All 5", "Active 3", "Needs you 2", "Finished 0"] {
            assert!(window.find_by_label(label).visible(), "{label}");
        }
    })
    .unwrap();
    assert!(shown(cx, handle, "live-summary"));
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.set_filter(gannet_gui::model::JobFilter::NeedsYou, window, cx)
        });
        let v = view.read(cx);
        assert_eq!(v.row_ids().len(), 2, "the running copy is filtered out");
        assert!(v.row_ids().contains(&5));
        assert!(v.selected().is_some_and(|id| v.row_ids().contains(&id)));
    })
    .unwrap();
}

/// A star keeps the target; Favorites lists those kept, and one click picks
/// one and shows the target again. They outlast the window.
#[gpui_kit::test]
async fn favorites_are_starred_picked_and_removed(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("gannet-gui-favorites-{}", std::process::id()));
    let recent = RecentPeers::load(Some(dir.join("recent-peers.txt")));
    let (handle, view, _agent) = open(cx, "favorites", recent).await;
    let (one, two) = if cfg!(windows) {
        (r"D:\in", r"Y:\Exchange")
    } else {
        ("/in", "/mnt/exchange")
    };
    click(cx, handle, "new-copy");
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    let target = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let form = view.read(cx).new_copy_form().read(cx);
            form.values().get(Field::Dest).to_owned()
        })
    };
    // None yet, and Escape goes back without closing the pane.
    click(cx, handle, &format!("dest-favorites-{draft}"));
    cx.read(|cx| assert!(view.read(cx).favorites_shown()));
    press(cx, handle, "escape");
    cx.read(|cx| {
        assert!(!view.read(cx).favorites_shown());
        assert!(view.read(cx).is_detail_open());
    });
    for place in [one, two] {
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.set_target_folder(draft, place.into(), window, cx);
            });
        })
        .unwrap();
        click(cx, handle, &format!("star-{draft}-0"));
    }
    let kept = || std::fs::read_to_string(dir.join("favorites.txt")).unwrap();
    assert_eq!(kept(), format!("{one}\n{two}\n"));

    // All stay in the list, whichever is the target; one click picks.
    click(cx, handle, &format!("dest-favorites-{draft}"));
    assert!(shown(cx, handle, "favorite-0") && shown(cx, handle, "favorite-1"));
    click(cx, handle, "favorite-0");
    assert_eq!(target(cx), one);
    assert!(!shown(cx, handle, "favorite-0"), "the list closes");
    click(cx, handle, &format!("dest-favorites-{draft}"));
    assert!(shown(cx, handle, "favorite-0") && shown(cx, handle, "favorite-1"));

    // The star in the list takes one out, and picks nothing.
    click(cx, handle, "favorite-star-1");
    assert_eq!(kept(), format!("{one}\n"));
    assert!(!shown(cx, handle, "favorite-1"));
    cx.read(|cx| assert!(view.read(cx).favorites_shown()));
    assert_eq!(target(cx), one);
    let _ = std::fs::remove_dir_all(dir);
}

/// A folder of its own with two folders, a sequence of 12 frames and a file.
fn scans(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("gannet-gui-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("reel_1").join("sound")).unwrap();
    std::fs::create_dir_all(dir.join("reel_2")).unwrap();
    for n in 1..=12 {
        std::fs::write(dir.join(format!("scan.{n:04}.dpx")), b"frame").unwrap();
    }
    std::fs::write(dir.join("notes.txt"), b"notes").unwrap();
    dir
}

/// The keys that paste.
const PASTE: &str = if cfg!(target_os = "macos") {
    "cmd-v"
} else {
    "ctrl-v"
};

/// Save checksums… in a finished row's menu and in the pane: where the
/// list goes, a refusal, and what is not in it.
#[gpui_kit::test]
async fn a_finished_transfers_checksums_are_saved(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "checksums", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    // Not for one that runs.
    show_running_job(cx, handle);
    assert!(!shown(cx, handle, "save-checksums-1"));
    click(cx, handle, "job-row-5");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let at = row_at(window, 5);
        window.pointer_down(at, MouseButton::Right, cx);
        window.pointer_up(at, MouseButton::Right, cx);
    })
    .unwrap();
    settle(cx);
    // The pane has it too; the menu's is the one on top.
    press(cx, handle, "escape");
    click(cx, handle, "save-checksums-5");
    let path = |folder: &std::path::Path| folder.join("reel.xxh128").display().to_string();
    let first = path(std::path::Path::new("/dst2"));
    wait_until(cx, "where the list goes", |cx| {
        shown(cx, handle, "checksums-path") && label_of(cx, handle, "checksums-path") == first
    });
    click(cx, handle, "checksums-save");
    wait_until(cx, "why it was not saved", |cx| {
        shown(cx, handle, "checksums-error")
    });

    // Into another folder, picked in the window's own picker.
    let dir = scans("checksums");
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
        dir.display().to_string(),
    ));
    click(cx, handle, "checksums-folder");
    wait_until(cx, "the picker", |cx| shown(cx, handle, "picker-path"));
    press(cx, handle, PASTE);
    picker_at(cx, handle, &dir, Some("reel_1"));
    click(cx, handle, "picker-accept");
    wait_until(cx, "the new place", |cx| {
        shown(cx, handle, "checksums-path") && label_of(cx, handle, "checksums-path") == path(&dir)
    });
    assert!(!shown(cx, handle, "checksums-error"));
    click(cx, handle, "checksums-save");
    wait_until(cx, "the result", |cx| shown(cx, handle, "checksums-result"));
    assert_eq!(
        label_of(cx, handle, "checksums-result"),
        "The list has 2 files. 1 of them was there before the transfer and was read now."
    );
    assert_eq!(
        label_of(cx, handle, "checksums-left-out"),
        "Not in the list: 2 files"
    );
    assert_eq!(*agent.listed.lock().unwrap(), [first, path(&dir)]);
    assert_eq!(agent.planned.lock().unwrap()[1], dir.to_string_lossy());
    click(cx, handle, "checksums-close");
    assert!(!shown(cx, handle, "checksums-result"));
    let _ = std::fs::remove_dir_all(dir);
}

/// Check files…: the list is picked first, its folder is filled in, and the
/// check is a row that offers nothing a copy does.
#[gpui_kit::test]
async fn files_are_checked_against_a_list(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "check", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    let dir = scans("check");
    std::fs::write(dir.join("list.txt"), b"no checksums").unwrap();
    let pick = |cx: &mut TestAppContext, row: &str| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
            dir.display().to_string(),
        ));
        wait_until(cx, "the picker", |cx| shown(cx, handle, "picker-path"));
        press(cx, handle, PASTE);
        picker_at(cx, handle, &dir, Some("reel_1"));
        // A folder is no list.
        click(cx, handle, "picker-row-0");
        click(cx, handle, "picker-accept");
        assert!(shown(cx, handle, "picker-path"));
        click(cx, handle, row);
        click(cx, handle, "picker-accept");
    };
    click(cx, handle, "check-files");
    pick(cx, "picker-row-2");
    wait_until(cx, "why it is no list", |cx| {
        shown(cx, handle, "check-error")
    });
    click(cx, handle, "check-start");
    assert!(agent.checks.lock().unwrap().is_empty());

    click(cx, handle, "check-change-list");
    pick(cx, "picker-row-3");
    wait_until(cx, "what is in the list", |cx| {
        shown(cx, handle, "check-contents")
            && label_of(cx, handle, "check-contents") == "1,200 files, XXH128"
    });
    let list = dir.join("notes.txt").display().to_string();
    let folder = dir.display().to_string();
    assert_eq!(label_of(cx, handle, "check-list"), list);
    assert_eq!(label_of(cx, handle, "check-folder"), folder);
    click(cx, handle, "check-start");
    wait_until(cx, "the check's row", |cx| shown(cx, handle, "job-row-9"));
    wait_until(cx, "its files", |cx| {
        shown(cx, handle, "file-bad-scan.0003.dpx")
    });
    assert!(!shown(cx, handle, "check-start"));
    {
        let checks = agent.checks.lock().unwrap();
        assert_eq!((&checks[0].manifest, &checks[0].folder), (&list, &folder));
    }
    assert_eq!(
        label_of(cx, handle, "job-stats-9"),
        "1 changed, 1 missing, 1,198 OK"
    );
    for of_copies in [
        "save-checksums-9",
        "copy-again-9",
        "resume-9",
        "tab-setup",
        "tab-options",
    ] {
        assert!(!shown(cx, handle, of_copies), "{of_copies}");
    }
    // Nor by another way.
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.copy_again(9, window, cx);
            v.save_checksums(9, window, cx);
        });
    })
    .unwrap();
    settle(cx);
    assert!(cx.read(|cx| view.read(cx).shown_draft().is_none()));
    assert!(!shown(cx, handle, "checksums-path"));

    // Once more, the same.
    click(cx, handle, "check-again-9");
    wait_until(cx, "the list again", |cx| {
        shown(cx, handle, "check-folder") && label_of(cx, handle, "check-folder") == folder
    });
    assert_eq!(label_of(cx, handle, "check-list"), list);
    click(cx, handle, "check-cancel");
    assert!(!shown(cx, handle, "check-folder"));
    assert_eq!(agent.checks.lock().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

/// Wait until the picker shows `folder` with `row` as its first row.
fn picker_at(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    folder: &std::path::Path,
    row: Option<&str>,
) {
    let path = folder.to_string_lossy().into_owned();
    wait_until(cx, &format!("the picker in {path}"), |cx| {
        shown(cx, handle, "picker-path")
            && label_of(cx, handle, "picker-path") == path
            && match row {
                Some(row) => {
                    shown(cx, handle, "picker-row-0") && label_of(cx, handle, "picker-row-0") == row
                }
                None => shown(cx, handle, "picker-empty"),
            }
    });
}

/// Add… picks folders and files together, a sequence as one row, with the
/// keyboard alone or the mouse; From shows the sequence as one row too, and
/// takes it out as one.
#[gpui_kit::test]
async fn sources_are_picked_in_the_windows_own_picker(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "pick-from", RecentPeers::default()).await;
    let dir = scans("pick-from");
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.copy_here(vec![dir.join("reel_1")], window, cx);
        });
    })
    .unwrap();
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    let sources = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let form = view.read(cx).new_copy_form().read(cx);
            form.values().local_sources.clone()
        })
    };
    // It opens beside what is there already.
    click(cx, handle, &format!("draft-add-{draft}"));
    picker_at(cx, handle, &dir, Some("reel_1"));
    assert_eq!(label_of(cx, handle, "picker-row-3"), "scan.[0001-0012].dpx");
    assert!(!shown(cx, handle, "picker-row-4"));

    // Enter goes into a folder, Backspace back up, to where one was.
    press(cx, handle, "down");
    press(cx, handle, "down");
    press(cx, handle, "enter");
    picker_at(cx, handle, &dir.join("reel_2"), None);
    press(cx, handle, "backspace");
    picker_at(cx, handle, &dir, Some("reel_1"));
    assert_eq!(
        label_of(cx, handle, "picker-summary"),
        format!("All of {}", dir.file_name().unwrap().to_string_lossy()),
        "nothing is selected by coming back up"
    );

    // Letters filter, and what fits first is selected.
    for key in ["s", "c", "a"] {
        press(cx, handle, key);
    }
    assert_eq!(label_of(cx, handle, "picker-row-0"), "scan.[0001-0012].dpx");
    assert_eq!(label_of(cx, handle, "picker-summary"), "12 files selected");
    press(cx, handle, "enter");
    settle(cx);
    assert!(!shown(cx, handle, "picker-path"), "the picker closes");
    assert_eq!(sources(cx).len(), 13);

    // The same again adds nothing twice; one row takes them all out.
    click(cx, handle, &format!("draft-add-{draft}"));
    picker_at(cx, handle, &dir, Some("reel_1"));
    press(cx, handle, "end");
    press(cx, handle, "shift-up");
    assert_eq!(label_of(cx, handle, "picker-summary"), "13 files selected");
    press_main(cx, handle, "enter");
    settle(cx);
    assert_eq!(sources(cx).len(), 14);
    assert!(!shown(cx, handle, &format!("draft-{draft}-source-3")));
    click(cx, handle, &format!("draft-{draft}-source-1"));
    assert_eq!(sources(cx).len(), 2);

    // Escape clears the filter first, then closes and adds nothing.
    click(cx, handle, &format!("draft-add-{draft}"));
    picker_at(cx, handle, &dir, Some("reel_1"));
    press(cx, handle, "q");
    assert!(shown(cx, handle, "picker-empty"));
    press(cx, handle, "escape");
    assert!(shown(cx, handle, "picker-row-3"));
    press(cx, handle, "escape");
    settle(cx);
    assert!(!shown(cx, handle, "picker-path"));
    assert_eq!(sources(cx).len(), 2);
    let _ = std::fs::remove_dir_all(dir);
}

/// Browse… picks one folder: files can't be selected, a new folder can be
/// made on the spot, a path typed or pasted, and a star keeps the folder.
#[gpui_kit::test]
async fn a_target_is_picked_or_made_in_the_same_picker(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "pick-to", RecentPeers::default()).await;
    let dir = scans("pick-to");
    click(cx, handle, "new-copy");
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    // A folder that isn't there (yet) gives way to the one above it.
    let missing = dir
        .join("reel_1")
        .join("gone")
        .to_string_lossy()
        .into_owned();
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| v.set_target_folder(draft, missing, window, cx));
    })
    .unwrap();
    click(cx, handle, &format!("dest-browse-{draft}"));
    picker_at(cx, handle, &dir.join("reel_1"), Some("sound"));

    // A path from the clipboard is gone to, and one that is typed.
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(format!(
        "\"{}\"",
        dir.display()
    )));
    press_main(cx, handle, "v");
    picker_at(cx, handle, &dir, Some("reel_1"));
    let to = |folder: &str| format!("Copy to {}", dir.join(folder).display());
    click(cx, handle, "picker-row-2");
    assert_eq!(
        label_of(cx, handle, "picker-summary"),
        format!("Copy to {}", dir.display()),
        "a file is no target"
    );
    click(cx, handle, "picker-row-1");
    assert_eq!(label_of(cx, handle, "picker-summary"), to("reel_2"));

    click(cx, handle, "picker-new-folder");
    press(cx, handle, "enter");
    assert!(shown(cx, handle, "picker-name-error"), "it needs a name");
    for key in ["n", "e", "w"] {
        press(cx, handle, key);
    }
    press(cx, handle, "enter");
    wait_until(cx, "the new folder", |cx| {
        label_of(cx, handle, "picker-summary") == to("new")
    });
    assert!(dir.join("new").is_dir());

    click(cx, handle, "picker-star");
    assert!(shown(cx, handle, "picker-favorite-0"));
    click(cx, handle, "picker-star");
    assert!(!shown(cx, handle, "picker-favorite-0"));

    assert_eq!(label_of(cx, handle, "picker-summary"), to("new"));
    click(cx, handle, "picker-accept");
    settle(cx);
    let target = cx.read(|cx| {
        let form = view.read(cx).new_copy_form().read(cx);
        form.values().get(Field::Dest).to_owned()
    });
    assert_eq!(target, dir.join("new").to_string_lossy());
    let _ = std::fs::remove_dir_all(dir);
}

/// Files dropped onto a favorite are copied there at once, with the form's
/// options; a first run offers New copy… in the empty list.
#[gpui_kit::test]
async fn a_drop_on_a_favorite_copies_at_once(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "dropnow", RecentPeers::default()).await;
    let (a, dest) = if cfg!(windows) {
        (r"C:\scans\reel1", r"D:\in")
    } else {
        ("/scans/reel1", "/in")
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.copy_to(vec![a.into()], dest.to_owned(), window, cx)
        });
    })
    .unwrap();
    pump(cx, &view, |_| agent.submitted.lock().unwrap().len() == 1);
    let sent = agent.submitted.lock().unwrap()[0].clone();
    assert_eq!(sent.local_source, a);
    assert_eq!(sent.dest, dest);
    // No sheet was needed.
    assert!(!shown(cx, handle, "new-copy-start"));
}

/// Dropped files wait in the list as a draft until it is started; Start
/// copy says what is missing, then hands the copy to the agent, and the
/// draft gives way to the job.
#[gpui_kit::test]
async fn a_dropped_draft_waits_until_started(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "drafts", RecentPeers::default()).await;
    let (a, dest) = if cfg!(windows) {
        (r"C:\scans\reel1", r"D:\in")
    } else {
        ("/scans/reel1", "/in")
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| v.copy_here(vec![a.into()], window, cx));
    })
    .unwrap();
    settle(cx);
    let draft = cx.read(|cx| {
        let v = view.read(cx);
        assert_eq!(v.drafts().len(), 1);
        assert!(v.is_detail_open(), "set up in the pane");
        v.shown_draft().expect("the form holds the draft")
    });
    assert!(shown(cx, handle, "draft-missing"), "says what is missing");
    // Closing the pane keeps it.
    press(cx, handle, PANEL_KEY);
    cx.read(|cx| {
        assert!(!view.read(cx).is_detail_open());
        assert_eq!(view.read(cx).drafts().len(), 1);
    });
    press(cx, handle, PANEL_KEY);
    // The destination is typed in the Target tile, after a click.
    click(cx, handle, &format!("dest-edit-{draft}"));
    type_into(cx, handle, field_id(Field::Dest), dest);
    assert!(!shown(cx, handle, "draft-missing"));
    // Enter takes the path and starts nothing.
    press(cx, handle, "enter");
    assert!(!shown(cx, handle, &field_id(Field::Dest)));
    assert!(agent.submitted.lock().unwrap().is_empty());
    cx.read(|cx| {
        let v = view.read(cx);
        assert_eq!((v.shown_draft(), v.drafts().len()), (Some(draft), 1));
        assert_eq!(v.drafts()[0].values.get(Field::Dest), dest);
    });
    click(cx, handle, "new-copy-start");
    pump(cx, &view, |v| v.drafts().is_empty());
    let sent = agent.submitted.lock().unwrap()[0].clone();
    assert_eq!((sent.local_source.as_str(), sent.dest.as_str()), (a, dest));
    cx.read(|cx| {
        let v = view.read(cx);
        assert_eq!(v.shown_draft(), None);
        assert_eq!(v.selected(), Some(2), "the job takes the draft's place");
    });
}

/// The Files tab lists the job's files (all, or the ones that need a
/// look) and the Log tab what happened.
#[gpui_kit::test]
async fn the_files_and_log_tabs_show_the_jobs_files_and_events(cx: &mut TestAppContext) {
    use gannet_gui::job_detail::PanelTab;
    let (handle, view, _agent) = open(cx, "filestab", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| v.open_detail(5, window, cx));
    })
    .unwrap();
    settle(cx);
    let detail = cx.read(|cx| view.read(cx).job_detail().clone());
    cx.update(|cx| detail.update(cx, |d, cx| d.set_tab(PanelTab::Files, cx)));
    wait_until(cx, "the files", |cx| {
        cx.read(|cx| detail.read(cx).files().1 == 4)
    });
    assert!(shown(cx, handle, "files-count"));
    cx.read(|cx| assert_eq!(detail.read(cx).files().0[2].note, "read error"));
    // Only the copied file has the check and its hash.
    assert!(shown(cx, handle, "file-copied-r/d.dpx"));
    assert!(shown(cx, handle, "file-hash-r/d.dpx"));
    assert!(!shown(cx, handle, "file-copied-r/c.dpx"));
    assert!(!shown(cx, handle, "file-hash-r/c.dpx"));
    cx.update_window(handle, |_, window, cx| {
        let at = window.find_by_label("Needs a look").bounds().center();
        window.pointer_down(at, MouseButton::Left, cx);
        window.pointer_up(at, MouseButton::Left, cx);
    })
    .unwrap();
    wait_until(cx, "only problems", |cx| {
        cx.read(|cx| detail.read(cx).files().1 == 3)
    });

    cx.update(|cx| detail.update(cx, |d, cx| d.set_tab(PanelTab::Log, cx)));
    settle(cx);
    assert!(shown(cx, handle, "detail-log"));
    assert!(!shown(cx, handle, "files-count"));
}

/// While a copy runs, the files being copied stay at the top of the Files
/// tab and turn green below as they finish; scrolled down, the rows stay
/// where they are and only their state changes.
#[gpui_kit::test]
async fn the_files_being_copied_are_at_the_top_and_get_ticked_off(cx: &mut TestAppContext) {
    use gannet_gui::job_detail::{JobDetail, PanelTab};
    use std::sync::atomic::Ordering;
    let (handle, view, agent) = open(cx, "activefiles", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.has_jobs());
    agent.copied.store(1, Ordering::Relaxed);
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| v.open_detail(1, window, cx));
    })
    .unwrap();
    settle(cx);
    let detail = cx.read(|cx| view.read(cx).job_detail().clone());
    cx.update(|cx| detail.update(cx, |d, cx| d.set_tab(PanelTab::Files, cx)));
    let top = |d: &JobDetail| -> Vec<String> {
        let rows = d.files().0.iter().take(4);
        rows.map(|f| format!("{} {}", f.path, f.state)).collect()
    };
    let expect = |cx: &mut TestAppContext, rows: [&str; 4]| {
        wait_until(cx, rows[0], |cx| cx.read(|cx| top(detail.read(cx)) == rows));
    };
    expect(
        cx,
        ["f001 copying", "f002 copying", "f000 done", "f003 pending"],
    );
    assert!(shown(cx, handle, "file-copying-f001"));
    assert!(shown(cx, handle, "file-copied-f000"));
    // Each with how far it is, or how far it was read back.
    assert!(shown(cx, handle, "file-bar-f001"));
    assert!(shown(cx, handle, "file-reading-f002"));

    // It is fetched again while the copy goes on.
    agent.copied.store(3, Ordering::Relaxed);
    expect(
        cx,
        ["f003 copying", "f004 copying", "f002 done", "f001 done"],
    );
    assert!(shown(cx, handle, "file-copied-f001"));
    assert!(!shown(cx, handle, "file-copying-f001"));

    // Scrolled down: the same rows, ticked off in place.
    let scroll = cx.read(|cx| detail.read(cx).files_scroll().clone());
    scroll.set_offset(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-100.)));
    agent.copied.store(5, Ordering::Relaxed);
    expect(cx, ["f003 done", "f004 done", "f002 done", "f001 done"]);

    // Back at the top it shows what is being copied again.
    scroll.set_offset(gpui_kit::Point::default());
    agent.copied.store(6, Ordering::Relaxed);
    expect(
        cx,
        ["f006 copying", "f007 copying", "f005 done", "f004 done"],
    );

    // An older agent does not say how far they are: a word, no bar.
    agent.copied.store(10, Ordering::Relaxed);
    expect(
        cx,
        ["f010 copying", "f011 copying", "f009 done", "f008 done"],
    );
    assert!(shown(cx, handle, "file-copying-f010"));
    assert!(!shown(cx, handle, "file-bar-f010"));
    assert!(!shown(cx, handle, "file-reading-f011"));
}

/// The middle of job `id`'s card.
fn row_at(window: &mut gpui_kit::Window, id: u64) -> gpui_kit::Point<gpui_kit::Pixels> {
    window
        .try_find(SharedString::from(format!("job-row-{id}")))
        .expect("the card is shown")
        .bounds()
        .center()
}

/// Click job `id`'s row with modifier keys held.
fn click_with(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    id: u64,
    modifiers: gpui_kit::Modifiers,
) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let row = SharedString::from(format!("job-row-{id}"));
        window.click_with_modifiers(row, modifiers, cx);
    })
    .unwrap();
    settle(cx);
}

/// Click the button called `label`.
fn click_label(cx: &mut TestAppContext, handle: AnyWindowHandle, label: &str) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let at = window.find_by_label(label).bounds().center();
        window.pointer_down(at, MouseButton::Left, cx);
        window.pointer_up(at, MouseButton::Left, cx);
    })
    .unwrap();
    settle(cx);
}

/// Ctrl adds rows to the selection and takes them out, Shift selects a
/// range; Delete takes them out of the list, asks first when one is not
/// finished, and can be undone.
#[gpui_kit::test]
async fn several_rows_are_selected_and_deleted(cx: &mut TestAppContext) {
    let agent = FakeAgent::default();
    agent
        .broken
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let (handle, view, agent) = open_on(cx, "several", RecentPeers::default(), agent).await;
    pump(cx, &view, |v| v.row_ids().len() == 7);
    let ids = cx.read(|cx| view.read(cx).row_ids());
    let selection = |cx: &mut TestAppContext| cx.read(|cx| view.read(cx).selection());
    let join = cx.read(gpui_kit::Modifiers::secondary_key);
    let shift = gpui_kit::Modifiers::shift();

    click(cx, handle, "job-row-8");
    assert_eq!(selection(cx), [8]);
    click_with(cx, handle, 7, join);
    assert_eq!(selection(cx).len(), 2);
    assert!(
        shown(cx, handle, "delete-selected"),
        "the pane is about both"
    );
    click_with(cx, handle, 8, join);
    assert_eq!(selection(cx), [7]);
    click_with(cx, handle, 7, join);
    assert_eq!(selection(cx), [7], "the last one stays");

    // A range, from the row clicked last; another one replaces it, and one
    // with Ctrl held joins it.
    click(cx, handle, &format!("job-row-{}", ids[1]));
    click_with(cx, handle, ids[3], shift);
    assert_eq!(selection(cx), ids[1..=3]);
    click_with(cx, handle, ids[2], shift);
    assert_eq!(selection(cx), ids[1..=2]);
    click_with(cx, handle, ids[5], join);
    click_with(cx, handle, ids[6], shift | join);
    assert_eq!(selection(cx), [ids[1], ids[2], ids[5], ids[6]]);
    // A plain click on one of them selects it alone, an arrow key too.
    click(cx, handle, &format!("job-row-{}", ids[2]));
    assert_eq!(selection(cx), [ids[2]]);

    // Both have ended: they go at once, and come back.
    click(cx, handle, "job-row-8");
    click_with(cx, handle, 7, join);
    press(cx, handle, "delete");
    let left = cx.read(|cx| view.read(cx).row_ids());
    assert_eq!(left.len(), 5);
    assert!(!left.contains(&7) && !left.contains(&8));
    click(cx, handle, "undo-delete");
    cx.read(|cx| assert_eq!(view.read(cx).row_ids(), ids));

    // One that runs is stopped, after a question.
    click(cx, handle, "job-row-8");
    click_with(cx, handle, 1, join);
    press(cx, handle, "delete");
    assert!(agent.cancelled.lock().unwrap().is_empty());
    cx.read(|cx| assert_eq!(view.read(cx).row_ids(), ids, "nothing yet"));
    click_label(cx, handle, "Stop and delete");
    pump(cx, &view, |v| v.row_ids().len() == 5);
    assert_eq!(*agent.cancelled.lock().unwrap(), [1]);
}

/// Clear all empties the list, also of what the filter leaves out; only an
/// offer that waits for an answer stays.
#[gpui_kit::test]
async fn clear_all_empties_the_list(cx: &mut TestAppContext) {
    let agent = FakeAgent::default();
    agent
        .broken
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let (handle, view, agent) = open_on(cx, "clearall", RecentPeers::default(), agent).await;
    pump(cx, &view, |v| v.row_ids().len() == 7);
    let offer = cx.read(|cx| view.read(cx).row_ids()[0]);
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.set_filter(gannet_gui::model::JobFilter::Finished, window, cx)
        });
    })
    .unwrap();
    settle(cx);
    click(cx, handle, "clear-all");
    click_label(cx, handle, "Keep");
    assert!(agent.cancelled.lock().unwrap().is_empty());
    click(cx, handle, "clear-all");
    click_label(cx, handle, "Stop and delete");
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.set_filter(gannet_gui::model::JobFilter::All, window, cx)
        });
    })
    .unwrap();
    wait_until(cx, "the copy from this PC to be stopped", |_| {
        !agent.stops.lock().unwrap().is_empty()
    });
    assert_eq!(*agent.cancelled.lock().unwrap(), [1]);
    assert_eq!(*agent.unsent.lock().unwrap(), ["t0k3n"]);
    pump(cx, &view, |v| !v.row_ids().contains(&1));
    cx.read(|cx| assert_eq!(view.read(cx).row_ids()[0], offer));
}

/// Arrow keys move the selection and Enter opens the pane; a decision is
/// taken there; a draft started from the keyboard gives way to its job
/// without opening the pane.
#[gpui_kit::test]
async fn rows_are_selected_decided_and_started(cx: &mut TestAppContext) {
    use gannet_api::v1::ConflictPolicy;
    let (handle, view, agent) = open(cx, "cards", RecentPeers::default()).await;
    // Jobs and offers arrive one after the other.
    pump(cx, &view, |v| v.row_ids().len() == 5);
    // What waits for a decision (the offer, then job 5's conflicts) comes
    // before what is under way: what is copied from this PC and the running
    // job, then what it sent and nobody has taken yet.
    let ids = cx.read(|cx| view.read(cx).row_ids());
    assert_eq!(ids.len(), 5);
    assert_eq!((ids[1], ids[3]), (5, 1));
    // The pane is open and shows a row from the start.
    wait_until(cx, "a row", |cx| {
        cx.read(|cx| view.read(cx).selected().is_some())
    });
    for _ in 0..5 {
        press(cx, handle, "up");
    }
    cx.read(|cx| assert_eq!(view.read(cx).selected(), Some(ids[0])));
    press(cx, handle, "down");
    cx.read(|cx| assert_eq!(view.read(cx).selected(), Some(5)));
    for _ in 0..4 {
        press(cx, handle, "down");
    }
    cx.read(|cx| assert_eq!(view.read(cx).selected(), Some(ids[4]), "stays on the last"));
    press(cx, handle, "up");
    cx.read(|cx| assert_eq!(view.read(cx).selected(), Some(1)));
    press(cx, handle, "escape");
    cx.read(|cx| assert!(!view.read(cx).is_detail_open()));
    press(cx, handle, "enter");
    cx.read(|cx| {
        assert!(view.read(cx).is_detail_open());
        assert_eq!(view.read(cx).job_detail().read(cx).id(), Some(1));
    });

    // Replace in the pane decides all of job 5's conflicts.
    click(cx, handle, "job-row-5");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let at = window.find_by_label("Replace").bounds().center();
        window.pointer_down(at, MouseButton::Left, cx);
        window.pointer_up(at, MouseButton::Left, cx);
    })
    .unwrap();
    wait_until(cx, "the decision to reach the agent", |_| {
        !agent.resolved.lock().unwrap().is_empty()
    });
    let decided = agent.resolved.lock().unwrap()[0].clone();
    assert_eq!(decided.job, 5);
    assert_eq!(decided.decision, ConflictPolicy::Overwrite as i32);
    assert!(decided.paths.is_empty(), "all of them");

    // A draft from dropped files, started while the pane is closed.
    let (a, dest) = if cfg!(windows) {
        (r"C:\scans\reel1", r"D:\in")
    } else {
        ("/scans/reel1", "/in")
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.copy_here(vec![a.into()], window, cx);
            v.close_detail(window, cx);
        });
    })
    .unwrap();
    settle(cx);
    let draft = cx.read(|cx| view.read(cx).drafts()[0].id);
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.edit_draft(draft, window, cx, |d| {
                d.set(Field::Dest, dest);
                d.move_sources = true;
            });
        });
    })
    .unwrap();
    settle(cx);
    press(cx, handle, START_KEY);
    pump(cx, &view, |v| v.drafts().is_empty());
    let sent = agent.submitted.lock().unwrap()[0].clone();
    assert_eq!((sent.local_source.as_str(), sent.dest.as_str()), (a, dest));
    assert!(sent.r#move);
    cx.read(|cx| {
        assert!(!view.read(cx).is_detail_open(), "the pane stays closed");
        assert_eq!(view.read(cx).selected(), Some(2));
    });
}

/// A new transfer to another device sends each file or folder to it, and
/// the draft goes.
#[gpui_kit::test]
async fn a_transfer_to_a_device_is_sent(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "send", RecentPeers::default()).await;
    pump(cx, &view, |v| v.has_jobs());
    let (a, b) = if cfg!(windows) {
        (r"C:\scans\reel1", r"C:\scans\take2.mov")
    } else {
        ("/scans/reel1", "/scans/take2.mov")
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.copy_here(vec![a.into(), b.into()], window, cx)
        });
    })
    .unwrap();
    settle(cx);
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.edit_draft(draft, window, cx, |d| {
                d.send_to = Some(gannet_gui::copy_form::SendTarget {
                    name: "Scanner room".into(),
                    address: "10.0.0.5:7700".into(),
                    fingerprint: "abc".into(),
                });
                d.set(Field::Exclude, "*.txt");
            });
        });
    })
    .unwrap();
    settle(cx);
    // Nothing else is needed: the other PC decides where it lands. What
    // goes can still be chosen here.
    assert!(!shown(cx, handle, "draft-missing"));
    click(cx, handle, &format!("chip-more-{draft}"));
    settle(cx);
    cx.read(|cx| assert!(view.read(cx).files_dialog().is_some()));
    press(cx, handle, "escape");
    settle(cx);

    // An agent that does not know filters would send everything: the drop
    // is taken back, and the draft stays.
    agent.old.store(true, std::sync::atomic::Ordering::Relaxed);
    click(cx, handle, "new-copy-start");
    wait_until(cx, "the drops taken back", |_| {
        agent.unsent.lock().unwrap().len() == 2
    });
    settle(cx);
    cx.read(|cx| assert_eq!(view.read(cx).drafts().len(), 1));
    // It says why, also after the next news from the agent.
    let says_why = |cx: &mut TestAppContext| shown(cx, handle, "problem");
    wait_until(cx, "the reason", |cx| says_why(cx));
    std::thread::sleep(Duration::from_millis(300));
    settle(cx);
    assert!(says_why(cx));
    agent.old.store(false, std::sync::atomic::Ordering::Relaxed);
    agent.sends.lock().unwrap().clear();

    click(cx, handle, "new-copy-start");
    pump(cx, &view, |v| v.drafts().is_empty());
    assert!(!shown(cx, handle, "problem"));
    // It was sent, not deleted: nothing to undo.
    assert!(!shown(cx, handle, "undo-delete"));
    for r in agent.sends.lock().unwrap().iter() {
        assert_eq!(r.filter.as_ref().unwrap().exclude, ["*.txt"]);
    }
    let sent: Vec<(String, String, String)> = agent
        .sends
        .lock()
        .unwrap()
        .iter()
        .map(|r| (r.path.clone(), r.address.clone(), r.fingerprint.clone()))
        .collect();
    assert_eq!(
        sent,
        [
            (a.to_owned(), "10.0.0.5:7700".to_owned(), "abc".to_owned()),
            (b.to_owned(), "10.0.0.5:7700".to_owned(), "abc".to_owned()),
        ]
    );
    assert!(agent.submitted.lock().unwrap().is_empty(), "no copy here");
}

/// What another PC copies from this one shows as a row, and
/// Stop reaches the agent.
#[gpui_kit::test]
async fn an_outbound_copy_shows_and_stops(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "outbound", RecentPeers::default()).await;
    pump(cx, &view, |v| v.has_jobs());
    let id = (1u64 << 60) | 9;
    let row = format!("job-row-{id}");
    wait_until(cx, "the outbound row", |cx| shown(cx, handle, &row));
    click(cx, handle, &row);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find_by_label("Sending").visible());
    })
    .unwrap();
    click(cx, handle, &format!("stop-out-{id}"));
    wait_until(cx, "the stop", |_| !agent.stops.lock().unwrap().is_empty());
    assert_eq!(*agent.stops.lock().unwrap(), [9]);
}

/// The New transfer card: This PC | Device on each tile (a device on one
/// side sends the other back to this PC), a path pasted with Ctrl+V as the
/// target, Move turning on read back, and the target never inside the
/// source.
#[gpui_kit::test]
async fn the_composer_tiles_and_options_follow_their_rules(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "composer", RecentPeers::default()).await;
    pump(cx, &view, |v| v.has_jobs());
    let src = if cfg!(windows) {
        r"C:\scans\reel1"
    } else {
        "/scans/reel1"
    };
    let dest = if cfg!(windows) {
        r"D:\ingest"
    } else {
        "/ingest"
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| v.copy_here(vec![src.into()], window, cx));
    })
    .unwrap();
    settle(cx);
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    let values = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            view.read(cx)
                .drafts()
                .iter()
                .find(|d| d.id == draft)
                .unwrap()
                .values
                .clone()
        })
    };
    // Target on a device, then Source on a device: Target goes back to
    // this PC (nothing was picked there).
    click(cx, handle, &format!("target-device-{draft}"));
    // This PC is not visible: sending needs it, and the tile says so.
    assert!(shown(cx, handle, "reach-banner"));
    click(cx, handle, &format!("source-device-{draft}"));
    assert!(!values(cx).local, "the source is a device");
    assert!(shown(cx, handle, &format!("target-here-{draft}")));
    click(cx, handle, &format!("source-here-{draft}"));
    assert!(values(cx).local);

    // A path on the clipboard: Ctrl+V makes it the target.
    cx.update(|cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(dest.into())));
    press(
        cx,
        handle,
        if cfg!(target_os = "macos") {
            "cmd-v"
        } else {
            "ctrl-v"
        },
    );
    assert_eq!(values(cx).get(Field::Dest), dest);

    // Move turns on read back.
    click(cx, handle, &format!("opt-move-{draft}"));
    let v = values(cx);
    assert!(v.move_sources && v.verify);

    // A target inside the source is refused.
    let inside = if cfg!(windows) {
        r"C:\scans\reel1\sub"
    } else {
        "/scans/reel1/sub"
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.set_target_folder(draft, inside.into(), window, cx)
        });
    })
    .unwrap();
    assert_eq!(values(cx).get(Field::Dest), dest, "unchanged");
}

/// Files dragged over the window: without a draft a frame takes them; with
/// one, its tiles stay free and take them, and a frame over the table takes
/// them to a new transfer.
#[gpui_kit::test]
async fn dragged_files_reach_the_tiles_of_a_draft(cx: &mut TestAppContext) {
    use gpui_kit::{FileDropEvent, InputEvent as _};
    let (handle, view, _agent) = open(cx, "dragtiles", RecentPeers::default()).await;
    pump(cx, &view, |v| v.has_jobs());
    let dir = std::env::temp_dir().join(format!("gannet-gui-drag-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let send = |cx: &mut TestAppContext, event: FileDropEvent| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.dispatch_event(event.to_platform_input(), cx);
        })
        .unwrap();
        settle(cx);
    };
    let paths = || gpui_kit::ExternalPaths(vec![dir.clone()].into());
    let middle = gpui_kit::point(px(500.), px(700.));

    send(
        cx,
        FileDropEvent::Entered {
            position: middle,
            paths: paths(),
        },
    );
    send(cx, FileDropEvent::Pending { position: middle });
    assert!(shown(cx, handle, "drop-overlay"));
    send(cx, FileDropEvent::Exited);
    assert!(!shown(cx, handle, "drop-overlay"));

    click(cx, handle, "new-copy");
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    for tile in ["from-tile", "to-tile"] {
        let position = cx
            .update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                window.find((tile, draft)).bounds().center()
            })
            .unwrap();
        send(
            cx,
            FileDropEvent::Entered {
                position,
                paths: paths(),
            },
        );
        send(cx, FileDropEvent::Pending { position });
        // The frame lies over the table only: the tile stays free.
        assert!(shown(cx, handle, "drop-overlay"));
        send(cx, FileDropEvent::Submit { position });
        assert!(!shown(cx, handle, "drop-overlay"));
        if tile == "from-tile" {
            // The folder cannot go into itself: the target is another one.
            cx.read(|cx| {
                let v = &view.read(cx).drafts()[0].values;
                assert_eq!(v.local_sources, [dir.to_string_lossy()]);
            });
            cx.update_window(handle, |_, window, cx| {
                view.update(cx, |v, cx| {
                    v.edit_draft(draft, window, cx, |d| d.local_sources.clear());
                });
            })
            .unwrap();
        }
    }
    cx.read(|cx| {
        let drafts = view.read(cx).drafts();
        assert_eq!(drafts.len(), 1, "no other draft was made");
        assert_eq!(drafts[0].values.get(Field::Dest), dir.to_string_lossy());
    });

    // Onto the frame over the table: a new transfer. The draft that was
    // open stays, but one in which nothing was set gives way.
    let drop_on_table = |cx: &mut TestAppContext| {
        send(
            cx,
            FileDropEvent::Entered {
                position: middle,
                paths: paths(),
            },
        );
        let position = cx
            .update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                window.find("drop-new-copy").bounds().center()
            })
            .unwrap();
        send(cx, FileDropEvent::Pending { position });
        send(cx, FileDropEvent::Submit { position });
        cx.read(|cx| {
            let v = view.read(cx);
            let shown = v.shown_draft().unwrap();
            let values = &v.drafts().iter().find(|d| d.id == shown).unwrap().values;
            assert_eq!(values.local_sources, [dir.to_string_lossy()]);
            v.drafts().len()
        })
    };
    assert_eq!(drop_on_table(cx), 2);
    cx.read(|cx| assert!(view.read(cx).drafts().iter().any(|d| d.id == draft)));
    click(cx, handle, "new-copy");
    assert_eq!(cx.read(|cx| view.read(cx).drafts().len()), 3);
    assert_eq!(drop_on_table(cx), 3);
    std::fs::remove_dir(&dir).unwrap();
}

/// COSMIC makes the window higher by a title bar that it then does not draw:
/// that is not remembered, or the window would grow at every start.
#[cfg(target_os = "linux")]
#[gpui_kit::test]
async fn a_title_bar_the_desktop_added_is_not_remembered(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "added", RecentPeers::default()).await;
    pump(cx, &view, |v| v.has_jobs());
    let height = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            cx.global::<gannet_gui::prefs::Prefs>()
                .window
                .unwrap()
                .height
        })
    };
    view.update(cx, |v, _| v.opened_at(size(px(1100.), px(700.))));
    cx.simulate_window_resize(handle, size(px(1100.), px(736.)));
    settle(cx);
    assert_eq!(height(cx), 700.);
    // What the user changes later counts.
    cx.simulate_window_resize(handle, size(px(1100.), px(936.)));
    settle(cx);
    assert_eq!(height(cx), 900.);
}

/// Everything in the title bar and the toolbar is between `start` and `end`,
/// side by side.
fn bars_fit(window: &mut Window, cx: &mut App, start: Pixels, end: Pixels) {
    window.render_frame(cx);
    let mut left = start;
    for id in ["settings", "pin", "minimize", "maximize", "close"] {
        // Not every system has them all.
        let Some(e) = window.try_find(id) else {
            assert_ne!(id, "settings", "{id} is missing");
            continue;
        };
        let b = e.bounds();
        assert!(b.left() >= left, "{id} is covered: {b:?}");
        assert!(b.right() <= end, "{id} is cut off: {b:?}");
        left = b.right();
    }
    // No gap before the window's own buttons, or the end without them.
    let edge = |id: &str| {
        window
            .try_find(SharedString::from(id.to_owned()))
            .map(|e| e.bounds())
    };
    let last = edge("pin").or(edge("settings")).unwrap().right();
    let next = (["minimize", "maximize", "close"]
        .iter()
        .find_map(|id| edge(id)))
    .map_or(end, |b| b.left());
    assert!(next - last <= px(24.), "a gap of {:?}", next - last);
    // So does the toolbar.
    let mut left = start;
    for id in [
        "new-copy",
        "check-files",
        "tool-pause",
        "tool-resume",
        "tool-cancel",
        "tool-open-folder",
        "clear-finished",
        "clear-all",
    ] {
        let b = window.find(id).bounds();
        assert!(b.left() >= left, "{id} is covered: {b:?}");
        assert!(b.right() <= end, "{id} is cut off: {b:?}");
        left = b.right();
    }
}

/// At the smallest window everything in the title bar is inside it, the
/// window's own buttons too.
#[gpui_kit::test]
async fn the_title_bar_fits_the_smallest_window(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "smallest", RecentPeers::default()).await;
    pump(cx, &view, |v| v.has_jobs());
    let (width, height) = gannet_gui::prefs::MIN_SIZE;
    cx.simulate_window_resize(handle, size(px(width), px(height)));
    settle(cx);
    cx.update_window(handle, |_, window, cx| {
        bars_fit(window, cx, px(0.), px(width));
    })
    .unwrap();
    // Where gannet draws the window's frame itself (Linux), the shadow around
    // it takes some of the width.
    let framed = gpui_kit::Decorations::Client {
        tiling: gpui_kit::Tiling::default(),
    };
    cx.simulate_window_decorations_change(handle, framed);
    settle(cx);
    cx.update_window(handle, |_, window, cx| {
        let around = gpui_kit::component::window_paddings(window);
        bars_fit(window, cx, around.left, px(width) - around.right);
        #[cfg(target_os = "linux")]
        for id in ["minimize", "maximize", "close"] {
            assert!(window.try_find(id).is_some(), "{id} is missing");
        }
    })
    .unwrap();
}

/// The notice after deleting a draft can undo it, and goes by itself.
#[gpui_kit::test]
async fn the_undo_notice_goes_by_itself(cx: &mut TestAppContext) {
    let (handle, view, _agent) = open(cx, "undodelete", RecentPeers::default()).await;
    let new_then_delete = |cx: &mut TestAppContext, target: &'static str| {
        click(cx, handle, "new-copy");
        let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.edit_draft(draft, window, cx, |d| d.set(Field::Dest, target));
            });
            window.render_frame(cx);
            window.click(("draft-delete", draft), cx);
        })
        .unwrap();
        settle(cx);
        cx.read(|cx| assert!(view.read(cx).drafts().is_empty()));
    };
    // Nothing was set: nothing to bring back.
    new_then_delete(cx, "");
    assert!(!shown(cx, handle, "undo-delete"));
    new_then_delete(cx, "/out");
    assert!(shown(cx, handle, "undo-delete"));
    for _ in 0..70 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
    }
    assert!(!shown(cx, handle, "undo-delete"));
}

/// A first run offers three ways to start; each is a new transfer with the
/// right side already set to a device, and sending offers to make this PC
/// visible right there.
#[gpui_kit::test]
async fn the_first_screen_starts_a_transfer_of_each_kind(cx: &mut TestAppContext) {
    let agent = FakeAgent::default();
    agent
        .fresh
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let (handle, view, _agent) = open_on(cx, "firstrun", RecentPeers::load(None), agent).await;
    settle(cx);
    for (choice, local, banner) in [
        ("start-copy", true, false),
        ("start-send", true, true),
        ("start-get", false, false),
    ] {
        click(cx, handle, choice);
        settle(cx);
        assert!(!shown(cx, handle, choice), "{choice}: the card replaces it");
        let id = cx.read(|cx| {
            let drafts = view.read(cx).drafts();
            assert_eq!(drafts.len(), 1, "{choice}");
            assert_eq!(drafts[0].values.local, local, "{choice}");
            drafts[0].id
        });
        assert_eq!(shown(cx, handle, "reach-banner"), banner, "{choice}");
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |v, cx| v.delete_draft(id, window, cx));
        })
        .unwrap();
        settle(cx);
        assert!(shown(cx, handle, choice), "{choice}: back without a card");
    }
}

/// Each device in Devices & Exports starts a transfer to it or from it, and
/// the address field shows only once asked for.
#[gpui_kit::test]
async fn a_device_row_sends_and_copies_from(cx: &mut TestAppContext) {
    use gannet_gui::jobs_view::WindowTab;
    let (handle, view, _agent) = open(cx, "devicerow", RecentPeers::load(None)).await;
    let remote = cx.read(|cx| view.read(cx).remote_view().clone());
    wait_until(cx, "the nearby list", |cx| {
        cx.read(|cx| !remote.read(cx).rows().is_empty())
    });
    let row = cx.read(|cx| remote.read(cx).rows()[0].clone());
    let to_devices = |cx: &mut TestAppContext| open_devices_tab(cx, handle, &view);

    to_devices(cx);
    click(cx, handle, &format!("send-{}", row.key));
    settle(cx);
    let sent = cx.read(|cx| {
        let v = view.read(cx);
        assert_eq!(v.tab(), WindowTab::Local);
        v.drafts()[0].clone()
    });
    let to = sent.values.send_to.as_ref().unwrap();
    assert_eq!(to.name, row.name);
    assert_eq!(Some(&to.address), row.send_to.as_ref());
    // This PC is still hidden: the card offers to change that.
    assert!(shown(cx, handle, "reach-banner"));

    to_devices(cx);
    click(cx, handle, &format!("copy-from-{}", row.key));
    settle(cx);
    cx.read(|cx| {
        let v = view.read(cx);
        assert_eq!(v.tab(), WindowTab::Local);
        let from = v.drafts().iter().find(|d| d.id != sent.id).unwrap();
        assert!(!from.values.local);
        assert_eq!(from.values.get(Field::Peer), row.send_to.clone().unwrap());
        assert_eq!(from.values.peer_device, row.fingerprint);
    });
    // What to copy is picked at once; Escape leaves that for later.
    assert_eq!(
        label_of(cx, handle, "picker-path"),
        format!("{}/scans", row.name)
    );
    press(cx, handle, "escape");
    settle(cx);
    assert!(!shown(cx, handle, "picker-path"));

    to_devices(cx);
    assert!(!shown(cx, handle, "add-address"));
    click(cx, handle, "add-device-open");
    settle(cx);
    assert!(shown(cx, handle, "add-address"));
    click(cx, handle, "add-device-cancel");
    settle(cx);
    assert!(!shown(cx, handle, "add-address"));
}

/// The Target tile says where the files will be, and what is wrong with the
/// target before Start: a drive that is gone stops it, too little room only
/// warns.
#[gpui_kit::test]
async fn the_target_is_checked_before_start(cx: &mut TestAppContext) {
    let (handle, view, agent) = open(cx, "target", RecentPeers::default()).await;
    let (source, base) = if cfg!(windows) {
        (r"C:\scans\reel1", r"D:\")
    } else {
        ("/scans/reel1", "/")
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| v.copy_here(vec![source.into()], window, cx));
    })
    .unwrap();
    settle(cx);
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    let aim = |cx: &mut TestAppContext, folder: &str| {
        let dest = format!("{base}{folder}");
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |v, cx| v.set_target_folder(draft, dest, window, cx));
        })
        .unwrap();
        settle(cx);
    };
    let problem = format!("target-problem-{draft}");
    let landing = format!("target-landing-{draft}");

    aim(cx, "gone");
    wait_until(cx, "the missing drive", |cx| shown(cx, handle, &problem));
    assert!(shown(cx, handle, "draft-missing"));
    assert!(!shown(cx, handle, &landing));
    // Neither the button nor Ctrl+Enter starts it.
    click(cx, handle, "new-copy-start");
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| v.start_draft(draft, window, cx));
    })
    .unwrap();
    settle(cx);
    assert!(agent.submitted.lock().unwrap().is_empty());

    aim(cx, "small");
    wait_until(cx, "too little room", |cx| shown(cx, handle, &problem));
    assert!(!shown(cx, handle, "draft-missing"), "it only warns");

    aim(cx, "new");
    wait_until(cx, "where it lands", |cx| shown(cx, handle, &landing));
    assert!(!shown(cx, handle, &problem));
    click(cx, handle, "new-copy-start");
    pump(cx, &view, |v| v.drafts().is_empty());
    assert_eq!(agent.submitted.lock().unwrap().len(), 1);
}

/// To is a list: folders are added and taken out one by one, or ticked in
/// Favorites. One that is too full is left out, once asked.
#[gpui_kit::test]
async fn a_draft_copies_to_several_targets(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("gannet-gui-targets-{}", std::process::id()));
    let recent = RecentPeers::load(Some(dir.join("recent-peers.txt")));
    let (handle, view, agent) = open(cx, "targets", recent).await;
    let (source, disks) = if cfg!(windows) {
        (r"C:\scans\reel1", [r"D:\", r"E:\", r"E:\"])
    } else {
        ("/scans/reel1", ["/d/", "/e/", "/e/"])
    };
    let [a, small, b] = [("a", 0), ("small", 1), ("b", 2)].map(|(n, d)| format!("{}{n}", disks[d]));
    let gone = format!("{}gone", disks[0]);
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.copy_here(vec![source.into()], window, cx);
            for place in [&a, &b, &gone] {
                v.toggle_favorite(place, cx);
            }
        });
    })
    .unwrap();
    settle(cx);
    let draft = cx.read(|cx| view.read(cx).shown_draft().unwrap());
    let dests = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let form = view.read(cx).new_copy_form().read(cx);
            let dests = form.values().dests().into_iter().map(str::to_owned);
            dests.collect::<Vec<_>>()
        })
    };
    let add = |cx: &mut TestAppContext, folders: &[String]| {
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |v, cx| v.add_targets(draft, folders, window, cx));
        })
        .unwrap();
        settle(cx);
    };
    let problem = format!("target-problem-{draft}");
    let same_disk = format!("target-same-disk-{draft}");

    // Two at once, one of them again, and none inside the source.
    add(cx, &[a.clone(), b.clone()]);
    add(cx, std::slice::from_ref(&a));
    add(cx, &[format!("{source}/sub")]);
    assert_eq!(dests(cx), [a.clone(), b.clone()]);
    let landing = label_of(cx, handle, &format!("target-landing-{draft}"));
    assert_eq!(landing, "Arrives as reel1 in 2 folders");
    cx.read(|cx| {
        let v = view.read(cx);
        let row = gannet_gui::drafts::row(&v.drafts()[0]);
        assert_eq!(row.dest_short, "2 targets");
    });

    // A tick in Favorites adds and takes out, and the list stays.
    click(cx, handle, &format!("dest-favorites-{draft}"));
    wait_until(cx, "the drive that is gone", |cx| {
        click(cx, handle, "favorite-tick-2");
        let there = dests(cx).contains(&gone);
        if there {
            click(cx, handle, "favorite-tick-2");
        }
        !there
    });
    click(cx, handle, "favorite-tick-1");
    assert_eq!(dests(cx), std::slice::from_ref(&a));
    click(cx, handle, "favorite-tick-1");
    assert!(shown(cx, handle, "favorite-0"));
    press(cx, handle, "escape");

    // Two on one disk are allowed, with a word about it.
    assert!(!shown(cx, handle, &same_disk));
    add(cx, &[format!("{}c", disks[2])]);
    if cfg!(windows) {
        wait_until(cx, "the note", |cx| shown(cx, handle, &same_disk));
    }
    click(cx, handle, &format!("dest-remove-{draft}-1"));
    assert_eq!(dests(cx), [a.clone(), format!("{}c", disks[2])]);
    click(cx, handle, &format!("dest-remove-{draft}-1"));

    // One that can't be reached stops it, until it is taken out.
    add(cx, std::slice::from_ref(&gone));
    wait_until(cx, "the missing drive", |cx| shown(cx, handle, &problem));
    assert!(shown(cx, handle, "draft-missing"));
    click(cx, handle, &format!("dest-remove-{draft}-1"));
    assert!(!shown(cx, handle, "draft-missing"));

    // Too little room on one: it waits, if that is wanted.
    add(cx, std::slice::from_ref(&small));
    wait_until(cx, "too little room", |cx| shown(cx, handle, &problem));
    click(cx, handle, "new-copy-start");
    settle(cx);
    assert!(agent.submitted.lock().unwrap().is_empty(), "it asks");
    press(cx, handle, "escape");
    settle(cx);
    assert!(agent.submitted.lock().unwrap().is_empty());
    click(cx, handle, "new-copy-start");
    settle(cx);
    press(cx, handle, "enter");
    pump(cx, &view, |v| v.drafts().is_empty());
    let sent = agent.submitted.lock().unwrap()[0].clone();
    assert_eq!((sent.dest, sent.wait_for_free), (a, 0));
    assert_eq!(sent.more_targets.len(), 1);
    assert_eq!(sent.more_targets[0].dest, small);
    assert!(sent.more_targets[0].wait_for_free > 1_000);
    let _ = std::fs::remove_dir_all(dir);
}

/// What has ended comes last, the latest first and with its time; the pane
/// shows the draft that is selected; a copy that failed for its target
/// offers another one.
#[gpui_kit::test]
async fn the_list_is_ordered_by_what_needs_you(cx: &mut TestAppContext) {
    let agent = FakeAgent::default();
    agent
        .broken
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let (handle, view, _agent) = open_on(cx, "order", RecentPeers::default(), agent).await;
    pump(cx, &view, |v| v.has_jobs());
    let new_draft = |cx: &mut TestAppContext| {
        click(cx, handle, "new-copy");
        cx.read(|cx| view.read(cx).shown_draft().unwrap())
    };
    let first = new_draft(cx);
    let second = new_draft(cx);
    let ids = cx.read(|cx| view.read(cx).row_ids());
    assert_eq!(ids[1], 5, "a decision");
    assert_eq!(ids[3], 1, "under way");
    assert_eq!(ids[5..], [second, first, 7, 8]);
    assert!(shown(cx, handle, "ended-7"));
    assert!(!shown(cx, handle, "ended-1"), "still running");

    // The newest is in the pane; a click on the other shows that instead.
    click(cx, handle, &format!("job-row-{first}"));
    cx.read(|cx| {
        assert_eq!(view.read(cx).shown_draft(), Some(first));
        assert_eq!(view.read(cx).row_ids(), ids, "nothing moves");
    });

    // Why it failed, in words, and Change target… beside Retry.
    click(cx, handle, "job-row-7");
    assert!(!shown(cx, handle, "change-target-7"));
    click(cx, handle, "job-row-8");
    assert!(shown(cx, handle, "failure-8"));
    assert!(shown(cx, handle, "resume-8"));
    click(cx, handle, "change-target-8");
    settle(cx);
    cx.read(|cx| {
        let v = view.read(cx);
        let draft = v.drafts().iter().find(|d| Some(d.id) == v.shown_draft());
        let sources = &draft.unwrap().values.local_sources;
        assert!(sources[0].ends_with("Documents"), "{sources:?}");
    });
}

/// With an agent that can be started from here, its button does it.
#[gpui_kit::test]
async fn a_stopped_agent_is_started_with_a_button(cx: &mut TestAppContext) {
    let endpoint = test_endpoint("startagent");
    cx.executor().allow_parking();
    let link = AgentLink::start(endpoint.clone()).unwrap();
    cx.update(gpui_kit::init);
    let (handle, view) = cx
        .update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
                cx.new(|cx| JobsView::with_recent(link, RecentPeers::load(None), window, cx))
            })
        })
        .await
        .expect("open test window");
    pump(cx, &view, |v| {
        *v.connection() == Connection::AgentNotRunning
    });
    assert!(
        !shown(cx, handle, "start-agent"),
        "nothing to start it with"
    );
    cx.update(|cx| {
        view.update(cx, |v, cx| {
            v.set_agent_starter(Arc::new(move || {
                serve(endpoint.clone(), FakeAgent::default());
                true
            }));
            cx.notify();
        });
    });
    click(cx, handle, "start-agent");
    pump(cx, &view, |v| v.has_jobs());
    assert!(!shown(cx, handle, "start-agent"));
}

/// An older agent is replaced by itself, but not while it copies or another
/// PC is connected to it.
#[gpui_kit::test]
async fn an_older_agent_is_replaced_once_nothing_is_copied(cx: &mut TestAppContext) {
    use gannet_gui::agent_update::Outcome;
    let agent = FakeAgent::default();
    *agent.version.lock().unwrap() = Some("0.0.1".into());
    let (handle, view, agent) = open_on(cx, "oldagent", RecentPeers::default(), agent).await;
    let tries = Arc::new(Mutex::new(Vec::<Instant>::new()));
    cx.update(|cx| {
        view.update(cx, |v, _| {
            let (tries, version) = (tries.clone(), agent.version.clone());
            v.set_agent_updater(Arc::new(move |_| {
                let mut tries = tries.lock().unwrap();
                tries.push(Instant::now());
                if tries.len() == 1 {
                    return Outcome::Busy;
                }
                *version.lock().unwrap() = Some("9.9.9".into());
                Outcome::Updated
            }));
        });
    });
    pump(cx, &view, |v| v.has_jobs());
    let until = Instant::now() + Duration::from_secs(5);
    pump(cx, &view, |_| Instant::now() > until);
    assert!(shown(cx, handle, "old-agent"));
    assert!(tries.lock().unwrap().is_empty(), "job 1 still runs");

    // Nothing runs or waits any more, the request to pair included.
    agent
        .fresh
        .store(true, std::sync::atomic::Ordering::Relaxed);
    agent.paired.lock().unwrap().push(("7f3a".into(), true));
    pump(cx, &view, |_| tries.lock().unwrap().len() == 2);
    pump(cx, &view, |v| v.agent_is_current());
    settle(cx);
    assert!(!shown(cx, handle, "old-agent"));
}

/// Without a way to replace it (here a service), the window says so and
/// leaves it alone.
#[gpui_kit::test]
async fn an_older_agent_started_elsewhere_is_left_alone(cx: &mut TestAppContext) {
    let agent = FakeAgent::default();
    agent
        .fresh
        .store(true, std::sync::atomic::Ordering::Relaxed);
    *agent.version.lock().unwrap() = Some("0.0.1".into());
    let (handle, view, _agent) = open_on(cx, "oldother", RecentPeers::default(), agent).await;
    pump(cx, &view, |v| !v.agent_is_current());
    settle(cx);
    assert!(shown(cx, handle, "old-agent"));
}

/// A window looks when it opens, however recent the last look, and then once
/// a day; not at all when that is switched off.
#[gpui_kit::test]
async fn every_window_looks_for_a_newer_version(cx: &mut TestAppContext) {
    use gannet_gui::prefs;
    use gannet_update::{Release, Version};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let this = Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let v99 = Version::parse("99.0.0").unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (handle, view, _agent) = open(cx, "looks", RecentPeers::load(None)).await;
    let looks = Arc::new(AtomicUsize::new(0));
    let start = |cx: &mut TestAppContext, off: bool| {
        looks.store(0, Ordering::Relaxed);
        cx.update(|cx| {
            prefs::update(cx, |p| {
                p.no_update_check = off;
                p.update_checked = Some((now, this));
            });
            view.update(cx, |v, cx| {
                let looks = looks.clone();
                let finder = Arc::new(move || {
                    looks.fetch_add(1, Ordering::Relaxed);
                    Ok(Release::bare(v99))
                });
                v.look_for_updates(finder, Err("Replace its files."), cx);
            });
        });
    };
    start(cx, true);
    cx.executor().advance_clock(Duration::from_secs(31 * 60));
    settle(cx);
    assert_eq!(looks.load(Ordering::Relaxed), 0, "switched off");
    assert!(!shown(cx, handle, "update-notice"));

    start(cx, false);
    wait_until(cx, "the notice", |cx| shown(cx, handle, "update-notice"));
    cx.executor().advance_clock(Duration::from_secs(31 * 60));
    settle(cx);
    assert_eq!(looks.load(Ordering::Relaxed), 1, "known for today");
}

/// A newer version is announced until its notice is closed; Settings looks
/// at once, says what came of it, and switches the daily look off.
#[gpui_kit::test]
async fn a_newer_version_is_announced_quietly(cx: &mut TestAppContext) {
    use gannet_gui::prefs;
    use gannet_update::{Release, Version};
    type Answer = Result<Release, String>;
    let newest = |v: &str| -> Answer { Ok(Release::bare(Version::parse(v).unwrap())) };
    let (handle, view, _agent) = open(cx, "updates", RecentPeers::load(None)).await;
    let answer = Arc::new(Mutex::new(Answer::Err(
        "github.com can't be reached".into(),
    )));
    let looks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = || looks.load(std::sync::atomic::Ordering::Relaxed);
    cx.update(|cx| {
        view.update(cx, |v, cx| {
            let (answer, looks) = (answer.clone(), looks.clone());
            let finder = Arc::new(move || {
                looks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                answer.lock().unwrap().clone()
            });
            v.look_for_updates(finder, Err("Replace its files."), cx);
        });
    });
    // Offline: nothing is said, and it is tried again later.
    wait_until(cx, "the first look", |_| count() == 1);
    settle(cx);
    assert!(!shown(cx, handle, "update-notice"));
    *answer.lock().unwrap() = newest("99.0.0");
    cx.executor().advance_clock(Duration::from_secs(31 * 60));
    wait_until(cx, "the notice", |cx| shown(cx, handle, "update-notice"));
    let label = label_of(cx, handle, "update-notice");
    assert!(label.starts_with("gannet 99.0.0 is available"), "{label}");
    // Not a gannet that updates itself: only the way to its page.
    assert!(shown(cx, handle, "update-page"));
    assert!(!shown(cx, handle, "update-start"));

    // Known for today.
    cx.executor().advance_clock(Duration::from_secs(31 * 60));
    settle(cx);
    assert_eq!(count(), 2);

    // Closed, it stays away; another version is announced again.
    click(cx, handle, "update-dismiss");
    assert!(!shown(cx, handle, "update-notice"));
    click(cx, handle, "settings");
    wait_until(cx, "the settings", |cx| {
        shown(cx, handle, "settings-check-now")
    });
    let state = |cx: &mut TestAppContext| label_of(cx, handle, "settings-update-state");
    assert!(state(cx).starts_with("gannet 99.0.0 is available"));
    *answer.lock().unwrap() = newest("99.1.0");
    click(cx, handle, "settings-check-now");
    wait_until(cx, "the next version", |cx| {
        shown(cx, handle, "update-notice") && state(cx).starts_with("gannet 99.1.0")
    });

    // Asked for, a failure is shown.
    *answer.lock().unwrap() = Err("github.com can't be reached".into());
    click(cx, handle, "settings-check-now");
    wait_until(cx, "the failure", |cx| {
        state(cx) == "Couldn't look for a new version: github.com can't be reached."
    });

    // Up to date.
    *answer.lock().unwrap() = newest(env!("CARGO_PKG_VERSION"));
    click(cx, handle, "settings-check-now");
    wait_until(cx, "up to date", |cx| {
        state(cx).contains("is the newest version. Checked today")
    });
    assert!(!shown(cx, handle, "update-notice"));

    // Switched off, it no longer looks by itself.
    let looked = count();
    click(cx, handle, "settings-check-updates");
    cx.update(|cx| prefs::update(cx, |p| p.update_checked = None));
    assert!(cx.read(|cx| prefs::current(cx).no_update_check));
    cx.executor().advance_clock(Duration::from_secs(31 * 60));
    settle(cx);
    assert_eq!(count(), looked);
}

/// Stands in for Setup: busy as told, and noting down what it is asked.
#[derive(Default)]
struct FakeInstaller {
    busy: Mutex<Option<String>>,
    /// What came of each install, in order; done after that.
    went: Mutex<Vec<gannet_update::Installed>>,
    fetched: Mutex<Vec<gannet_update::Version>>,
    installed: Mutex<Vec<std::path::PathBuf>>,
}

impl gannet_update::Installer for FakeInstaller {
    fn fetch(
        &self,
        release: &gannet_update::Release,
        _: &gannet_update::Progress,
    ) -> Result<std::path::PathBuf, String> {
        self.fetched.lock().unwrap().push(release.version);
        if self.fetched.lock().unwrap().len() == 1 {
            return Err("the download does not match its checksum".into());
        }
        Ok("no-such-setup.exe".into())
    }

    fn busy(&self) -> Result<Option<String>, String> {
        Ok(self.busy.lock().unwrap().clone())
    }

    fn install(&self, file: &std::path::Path) -> gannet_update::Installed {
        self.installed.lock().unwrap().push(file.to_owned());
        let mut went = self.went.lock().unwrap();
        if went.is_empty() {
            gannet_update::Installed::Done
        } else {
            went.remove(0)
        }
    }

    fn replaces_agent(&self) -> bool {
        true
    }
}

/// Update downloads at once, but installs only when that interrupts nothing,
/// also when a copy starts at the last moment.
#[gpui_kit::test]
async fn an_update_waits_for_copies(cx: &mut TestAppContext) {
    use gannet_gui::prefs;
    use gannet_update::{Installed, Release, Version};
    let v99 = Version::parse("99.0.0").unwrap();
    let agent = FakeAgent::default();
    *agent.version.lock().unwrap() = Some("9.9.9".into());
    let (handle, view, _agent) = open_on(cx, "updateinstall", RecentPeers::load(None), agent).await;
    let installer = Arc::new(FakeInstaller::default());
    *installer.busy.lock().unwrap() = Some("gannet is copying files.".into());
    cx.update(|cx| {
        // Known since an earlier look.
        prefs::update(cx, |p| p.update_checked = Some((1, v99)));
        view.update(cx, |v, cx| {
            let finder = Arc::new(move || Ok(Release::bare(v99)));
            v.look_for_updates(finder, Ok(installer.clone()), cx);
        });
    });
    let begun = |cx: &mut TestAppContext| cx.read(|cx| prefs::current(cx).update_begun);
    let notice = |cx: &mut TestAppContext| label_of(cx, handle, "update-notice");

    // What was downloaded is not used, and said so.
    click(cx, handle, "update-start");
    wait_until(cx, "the failure", |cx| {
        notice(cx)
            == "gannet 99.0.0 could not be installed: the download does not match its checksum."
    });

    // It waits for the copy, and can be cancelled meanwhile.
    click(cx, handle, "update-start");
    wait_until(cx, "waiting", |cx| {
        notice(cx).starts_with("gannet is copying files. gannet 99.0.0 is installed as soon as")
    });
    cx.executor().advance_clock(Duration::from_secs(60));
    settle(cx);
    assert!(installer.installed.lock().unwrap().is_empty());
    click(cx, handle, "update-cancel");
    wait_until(cx, "the offer again", |cx| {
        shown(cx, handle, "update-start")
    });
    *installer.busy.lock().unwrap() = None;
    cx.executor().advance_clock(Duration::from_secs(60));
    settle(cx);
    assert!(installer.installed.lock().unwrap().is_empty(), "cancelled");

    // A copy that starts just before Setup looks: it refuses, and is asked
    // again. Then it fails.
    *installer.went.lock().unwrap() = vec![
        Installed::Busy("gannet is busy again.".into()),
        Installed::Failed("Setup ended with exit code 5".into()),
    ];
    click(cx, handle, "update-start");
    wait_until(cx, "Setup's failure", |cx| {
        notice(cx) == "gannet 99.0.0 could not be installed: Setup ended with exit code 5."
    });
    assert_eq!(installer.installed.lock().unwrap().len(), 2);
    assert_eq!(begun(cx), None, "this window is still there and says so");

    // It works; the next window learns of it.
    click(cx, handle, "update-start");
    wait_until(cx, "the installation", |_| {
        installer.installed.lock().unwrap().len() == 3
    });
    settle(cx);
    assert_eq!(begun(cx), Some(v99));
}

/// The window after an update says how it went. One whose agent is a service
/// does not update it.
#[gpui_kit::test]
async fn the_next_window_says_how_the_update_went(cx: &mut TestAppContext) {
    use gannet_gui::prefs;
    use gannet_update::{Release, Version};
    let v99 = Version::parse("99.0.0").unwrap();
    let this = Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
    // This fake agent is a service.
    let (handle, view, _agent) = open(cx, "updatenext", RecentPeers::load(None)).await;
    pump(cx, &view, |v| v.info().is_some());
    let start = |cx: &mut TestAppContext, begun: Version| {
        cx.update(|cx| {
            prefs::update(cx, |p| {
                p.update_begun = Some(begun);
                p.update_checked = Some((1, v99));
            });
            view.update(cx, |v, cx| {
                let finder = Arc::new(move || Ok(Release::bare(v99)));
                v.look_for_updates(finder, Ok(Arc::new(FakeInstaller::default())), cx);
            });
        });
        assert!(cx.read(|cx| prefs::current(cx).update_begun.is_none()));
        settle(cx);
    };
    start(cx, v99);
    let label = label_of(cx, handle, "update-notice");
    assert!(label.contains("could not be installed"), "{label}");
    assert!(!shown(cx, handle, "update-start"), "the agent is a service");
    click(cx, handle, "update-dismiss");

    start(cx, this);
    let label = label_of(cx, handle, "update-notice");
    assert_eq!(label, format!("gannet was updated to {this}."));
    click(cx, handle, "update-dismiss");
    let label = label_of(cx, handle, "update-notice");
    assert!(label.starts_with("gannet 99.0.0 is available"), "{label}");
    assert!(shown(cx, handle, "update-page"));
    assert!(!shown(cx, handle, "update-start"));
}

/// One target of a move to three.
fn target_job(id: u64, place: u32, state: JobState) -> JobStatus {
    JobStatus {
        id,
        state: state as i32,
        from: "local".into(),
        source: "/scans/reel9".into(),
        dest: format!("/t{place}/reel9"),
        files_total: 4,
        bytes_total: 4_000,
        files_done: 2,
        bytes_done: 2_000,
        elapsed_ms: 2_000,
        sets_pace: place == 1,
        error: match state {
            JobState::Failed => "destination I/O error: it is gone".into(),
            _ => String::new(),
        },
        request: Some(SubmitJobRequest {
            local_source: "/scans/reel9".into(),
            dest: format!("/t{place}"),
            r#move: true,
            group: "g".into(),
            place,
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A transfer to three targets is one row. The pane lists them, its tabs
/// follow the one selected, and commands are for one of them or for all.
#[gpui_kit::test]
async fn a_transfer_to_several_targets_is_one_row(cx: &mut TestAppContext) {
    let agent = FakeAgent::default();
    let jobs = |first, second, third| {
        vec![
            target_job(21, 0, first),
            target_job(22, 1, second),
            target_job(23, 2, third),
        ]
    };
    *agent.more.lock().unwrap() = jobs(JobState::Running, JobState::Running, JobState::Failed);
    let (handle, view, agent) = open_on(cx, "row", RecentPeers::default(), agent).await;
    pump(cx, &view, |v| v.has_jobs());
    let ids = cx.read(|cx| view.read(cx).row_ids());
    assert!(![21, 22, 23].iter().any(|id| ids.contains(id)), "{ids:?}");
    let several = 1 << 58..1 << 59;
    let row = (ids.into_iter().find(|id| several.contains(id))).expect("one for all");
    let tabs = |cx: &mut TestAppContext| {
        cx.read(|cx| view.read(cx).job_detail().read(cx).id().unwrap_or(0))
    };

    // The one that needs you is shown first.
    click(cx, handle, &format!("job-row-{row}"));
    assert_eq!(tabs(cx), 23);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find_by_label("3 targets, 1 failed").visible());
        assert!(
            window
                .find_by_label("Running 50% \u{b7} 1 failed")
                .visible()
        );
    })
    .unwrap();
    assert!(shown(cx, handle, "target-pace-22") && !shown(cx, handle, "target-pace-21"));
    click(cx, handle, "target-21");
    assert_eq!(tabs(cx), 21);
    press(cx, handle, "alt-down");
    assert_eq!(tabs(cx), 22);

    // One of them, then all.
    click(cx, handle, "target-pause-22");
    wait_until(cx, "one to pause", |_| {
        *agent.paused.lock().unwrap() == [22]
    });
    click(cx, handle, "tool-pause");
    wait_until(cx, "both that run to pause", |_| {
        *agent.paused.lock().unwrap() == [22, 21, 22]
    });
    click(cx, handle, "target-cancel-21");
    assert!(agent.cancelled.lock().unwrap().is_empty(), "it asks");
    click_label(cx, handle, "Cancel transfer");
    wait_until(cx, "one to stop", |_| {
        *agent.cancelled.lock().unwrap() == [21]
    });

    // Resume is for all that lack something, together. The tabs stay with
    // the target, which is a new job now.
    *agent.more.lock().unwrap() = jobs(JobState::Done, JobState::Paused, JobState::Failed);
    wait_until(cx, "the news", |cx| shown(cx, handle, "target-resume-22"));
    click(cx, handle, "tool-resume");
    wait_until(cx, "both to resume", |_| {
        *agent.resumed.lock().unwrap() == [22, 23]
    });
    *agent.more.lock().unwrap() = vec![
        target_job(21, 0, JobState::Done),
        target_job(122, 1, JobState::Running),
        target_job(123, 2, JobState::Failed),
    ];
    wait_until(cx, "the tabs to follow", |cx| tabs(cx) == 122);
    cx.read(|cx| assert_eq!(view.read(cx).selected(), Some(row), "the same row"));

    // The move goes on without one, after a question.
    assert!(!shown(cx, handle, "leave-out-122"), "it still copies");
    click(cx, handle, "target-123");
    click(cx, handle, "leave-out-123");
    assert!(agent.left_out.lock().unwrap().is_empty(), "it asks");
    click_label(cx, handle, "Move without it");
    wait_until(cx, "the agent to hear", |_| {
        *agent.left_out.lock().unwrap() == [123]
    });

    // Again, to the same three.
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |v, cx| v.copy_again(row, window, cx));
    })
    .unwrap();
    settle(cx);
    cx.read(|cx| {
        let form = view.read(cx).new_copy_form().read(cx);
        assert_eq!(form.values().dests(), ["/t0", "/t1", "/t2"]);
    });

    // Deleting it takes all three out of the list.
    *agent.more.lock().unwrap() = jobs(JobState::Done, JobState::Done, JobState::Done);
    wait_until(cx, "all to end", |cx| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.try_find_by_label("Verified").is_some()
        })
        .unwrap()
    });
    click(cx, handle, &format!("job-row-{row}"));
    press(cx, handle, "delete");
    let left = cx.read(|cx| view.read(cx).row_ids());
    assert!(![row, 21, 22, 23].iter().any(|id| left.contains(id)));
    click(cx, handle, "undo-delete");
    cx.read(|cx| assert!(view.read(cx).row_ids().contains(&row)));
}
