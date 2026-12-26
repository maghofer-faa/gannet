//! Settings, agent info, job history and the watch cap, through the real
//! local API.

use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gannet_agent::AgentService;
use gannet_agent::identity::Identity;
use gannet_agent::settings::{FILE_NAME, Settings};
use gannet_api::tonic::Code;
use gannet_api::tonic::transport::Channel;
use gannet_api::v1::agent_client::AgentClient;
use gannet_api::v1::{
    AgentSettings, Export, GetAgentInfoRequest, GetSettingsRequest, JobRef, JobState, JobStatus,
    ListJobsRequest, QuitRequest, SubmitJobRequest, Visibility,
};
use gannet_api::{Endpoint, SettingField};
use gannet_core::sender::{Sender, SenderConfig};
use tokio_stream::StreamExt;

type Client = AgentClient<Channel>;

fn endpoint(dir: &Path, name: &str) -> Endpoint {
    if cfg!(windows) {
        Endpoint(
            format!(
                r"\\.\pipe\gannet-settings-test-{}-{}-{name}",
                std::process::id(),
                dir.file_name().unwrap().to_string_lossy()
            )
            .into(),
        )
    } else {
        Endpoint(dir.join(format!("{name}.sock")))
    }
}

/// A sender with no exports yet, on loopback.
fn start_sender() -> (Arc<Sender>, String) {
    let sender = Sender::new(SenderConfig::default());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let serving = sender.clone();
    std::thread::spawn(move || serving.listen(listener));
    (sender, addr)
}

/// Serve `svc` on `ep`; returns a client and a handle that stops it.
async fn serve(svc: AgentService, ep: &Endpoint) -> (Client, tokio::sync::oneshot::Sender<()>) {
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server_ep = ep.clone();
    tokio::spawn(async move {
        gannet_api::serve(&server_ep, svc, async {
            let _ = stopped.await;
        })
        .await
    });
    for _ in 0..200 {
        if let Ok(c) = gannet_api::connect(ep).await {
            return (c, stop);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("agent did not come up on {ep}");
}

fn files(dir: &Path, n: usize, size: usize) {
    for i in 0..n {
        let p = dir.join(format!("reel/f_{i:05}.dpx"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![(i % 251) as u8; size]).unwrap();
    }
}

fn copy_req(from: &str, root: &str, dest: &Path) -> SubmitJobRequest {
    SubmitJobRequest {
        from: from.into(),
        root: root.into(),
        dest: dest.to_string_lossy().into_owned(),
        ..Default::default()
    }
}

async fn wait_done(client: &mut Client, id: u64) -> JobStatus {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let jobs = client
            .list_jobs(ListJobsRequest {})
            .await
            .unwrap()
            .into_inner()
            .jobs;
        let s = jobs.into_iter().find(|j| j.id == id).unwrap();
        if s.state != JobState::Running as i32 {
            return s;
        }
        assert!(Instant::now() < deadline, "job {id} did not end");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn export(name: &str, path: &Path) -> Export {
    Export {
        name: name.into(),
        path: path.to_string_lossy().into_owned(),
        // Copied from by agents without a key in these tests.
        audience: gannet_api::v1::ExportAudience::ExportAnyone as i32,
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settings_are_checked_saved_applied_live_and_survive_a_restart() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    files(&src, 5, 3000);
    let state = tmp.path().join("state");
    let (sender, listen) = start_sender();

    let svc = AgentService::builder(&state)
        .sender(sender, listen.clone())
        .endpoint("test-endpoint")
        .build();
    let ep = endpoint(tmp.path(), "a");
    let (mut client, stop) = serve(svc, &ep).await;

    let info = client
        .get_agent_info(GetAgentInfoRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(info.listen, listen);
    assert!(info.exports.is_empty());
    assert_eq!(info.version, gannet_core::VERSION);
    assert_eq!(info.protocol_version, gannet_core::proto::PROTO_VERSION);
    assert!(
        info.settings_path.ends_with(FILE_NAME),
        "{}",
        info.settings_path
    );
    // Not a service: no service name and no log file. (The account comes
    // from the environment on Unix, which a CI runner may leave bare.)
    assert_eq!((info.service.as_str(), info.log_path.as_str()), ("", ""));
    assert!(cfg!(not(windows)) || !info.account.is_empty());

    // Not exported yet: the copy fails.
    let dst = tmp.path().join("dst");
    let id = client
        .submit_job(copy_req(&listen, "src", &dst))
        .await
        .unwrap()
        .into_inner()
        .id;
    let s = wait_done(&mut client, id).await;
    assert_eq!(s.state, JobState::Failed as i32, "{s:?}");

    // Bad settings are refused and nothing is saved.
    let a_file = tmp.path().join("plain.txt");
    std::fs::write(&a_file, "x").unwrap();
    // Each refusal names the field it is about (exports by position).
    let bad = [
        (vec![export("x", &tmp.path().join("missing"))], 0),
        (vec![export("ok", &src), export("x", &a_file)], 1),
        (vec![export("", &src)], 0),
        (vec![export("a", &src), export("a", &src)], 1),
    ];
    for (exports, at) in bad {
        let err = client
            .update_settings(AgentSettings {
                listen: listen.clone(),
                exports: exports.clone(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument, "{exports:?}: {err}");
        assert_eq!(
            SettingField::of(&err),
            Some(SettingField::Export(at)),
            "{exports:?}: {err}"
        );
    }
    let err = client
        .update_settings(AgentSettings {
            listen: "7700".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    assert_eq!(SettingField::of(&err), Some(SettingField::Listen));
    assert!(!state.join(FILE_NAME).exists());

    // A good update is saved and applied to the running sender.
    let r = client
        .update_settings(AgentSettings {
            listen: listen.clone(),
            exports: vec![export("src", &src)],
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert!(!r.restart_needed, "{}", r.message);
    assert_eq!(r.exports_in_effect.len(), 1);
    assert_eq!(r.exports_in_effect[0].name, "src");
    let id = client
        .submit_job(copy_req(&listen, "src", &dst))
        .await
        .unwrap()
        .into_inner()
        .id;
    let s = wait_done(&mut client, id).await;
    assert_eq!((s.state, s.verified), (JobState::Done as i32, 5), "{s:?}");

    // A listen change applies at once: the agent listens on the new address.
    let r = client
        .update_settings(AgentSettings {
            listen: "127.0.0.1:0".into(),
            exports: vec![export("src", &src)],
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert!(!r.restart_needed, "{}", r.message);
    assert!(r.message.contains("listens on 127.0.0.1:"), "{}", r.message);
    let moved = client
        .get_agent_info(GetAgentInfoRequest {})
        .await
        .unwrap()
        .into_inner()
        .listen;
    assert_ne!(moved, listen);
    assert!(moved.starts_with("127.0.0.1:"), "{moved}");
    // allowed_users: each entry must resolve, and it takes a restart.
    let err = client
        .update_settings(AgentSettings {
            listen: "127.0.0.1:0".into(),
            exports: vec![export("src", &src)],
            allowed_users: vec!["".into(), "no-such-account-gannet".into()],
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err}");
    assert_eq!(SettingField::of(&err), Some(SettingField::AllowedUser(1)));
    // Group 0 is "wheel" on macOS, which has no "root" group.
    let users_group = if cfg!(windows) {
        "S-1-5-32-545"
    } else if cfg!(target_os = "macos") {
        "group:wheel"
    } else {
        "group:root"
    };
    let r = client
        .update_settings(AgentSettings {
            listen: "127.0.0.1:0".into(),
            exports: vec![export("src", &src)],
            allowed_users: vec![users_group.into()],
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert!(r.restart_needed);
    assert!(r.message.contains("allowed_users"), "{}", r.message);
    let saved = client
        .get_settings(GetSettingsRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(saved.allowed_users, [users_group]);
    assert!(saved.note.contains("allowed_users"), "{}", saved.note);
    stop.send(()).unwrap();

    // The file holds it, and a new agent reads it.
    let file = Settings::load(&state.join(FILE_NAME)).unwrap();
    assert_eq!(file.listen.as_deref(), Some("127.0.0.1:0"));
    assert_eq!(file.visible, None, "never made invisible");
    assert_eq!(file.exports.len(), 1);
    let svc = AgentService::builder(&state)
        .settings(state.join(FILE_NAME), file)
        .build();
    let (mut client, stop) = serve(svc, &endpoint(tmp.path(), "b")).await;
    let again = client
        .get_settings(GetSettingsRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(again, saved);
    stop.send(()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jobs_and_reports_are_listed_after_a_restart() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    files(&src, 4, 2000);
    let state = tmp.path().join("state");
    let (sender, listen) = start_sender();
    sender.set_exports([("src".to_string(), src.clone())].into());

    let svc = AgentService::builder(&state).build();
    let (mut client, stop) = serve(svc, &endpoint(tmp.path(), "a")).await;
    let dst = tmp.path().join("dst");
    let id = client
        .submit_job(copy_req(&listen, "src", &dst))
        .await
        .unwrap()
        .into_inner()
        .id;
    let done = wait_done(&mut client, id).await;
    assert_eq!(done.state, JobState::Done as i32);
    stop.send(()).unwrap();

    // A copy whose run never ended (the agent was stopped during it).
    let jobs_dir = state.join("jobs");
    let start = gannet_agent::history::JobStart {
        from: listen.clone(),
        root: "src".into(),
        sub_path: "reel".into(),
        dest: tmp.path().join("other").to_string_lossy().into_owned(),
        started_unix: done.started_unix + 5,
        // Like an older agent's file: nothing to resume from.
        request: String::new(),
        auto_resume: true,
        check: None,
    };
    start
        .save(&jobs_dir.join(format!("abc{}", gannet_agent::history::JOB_SUFFIX)))
        .unwrap();

    let svc = AgentService::builder(&state).build();
    let (mut client, stop) = serve(svc, &endpoint(tmp.path(), "b")).await;
    let jobs = client
        .list_jobs(ListJobsRequest {})
        .await
        .unwrap()
        .into_inner()
        .jobs;
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    let (old, cut) = (&jobs[0], &jobs[1]);
    assert_eq!(old.state, JobState::Done as i32);
    assert_eq!((old.source.as_str(), old.verified), ("src", 4));
    assert_eq!(old.dest, done.dest);
    assert_eq!(old.bytes_done, done.bytes_done);
    assert_eq!(cut.state, JobState::Interrupted as i32);
    assert_eq!(cut.source, "src/reel");

    // The report of the earlier run, by its new ID.
    let report = client
        .get_job_report(JobRef { id: old.id })
        .await
        .unwrap()
        .into_inner();
    let json: serde_json::Value = serde_json::from_str(&report.json).unwrap();
    assert_eq!(json["state"], "done");
    assert_eq!(json["verified"], 4);
    let err = client
        .get_job_report(JobRef { id: cut.id })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::NotFound);

    // New jobs take IDs after the history's.
    let id = client
        .submit_job(copy_req(&listen, "src", &dst))
        .await
        .unwrap()
        .into_inner()
        .id;
    assert!(id > cut.id);
    let again = wait_done(&mut client, id).await;
    assert_eq!((again.state, again.skipped), (JobState::Done as i32, 4));
    // Watching a job of an earlier run gives its final state.
    let mut stream = client
        .watch_job(JobRef { id: old.id })
        .await
        .unwrap()
        .into_inner();
    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(first.state, JobState::Done as i32);
    assert!(stream.next().await.is_none());
    stop.send(()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_watcher_that_never_reads_does_not_hold_up_a_copy() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    files(&src, 1500, 4000);
    let state = tmp.path().join("state");
    let (sender, listen) = start_sender();
    sender.set_exports([("src".to_string(), src.clone())].into());
    let svc = AgentService::builder(&state).build();
    let (mut client, stop) = serve(svc, &endpoint(tmp.path(), "a")).await;

    let id = client
        .submit_job(copy_req(&listen, "src", &tmp.path().join("dst")))
        .await
        .unwrap()
        .into_inner()
        .id;
    // Open a watch and never read it while the copy runs.
    let mut stalled = client.watch_job(JobRef { id }).await.unwrap().into_inner();
    let started = Instant::now();
    let done = wait_done(&mut client, id).await;
    let took = started.elapsed();
    assert_eq!((done.state, done.verified), (JobState::Done as i32, 1500));

    // The stream ends with the final state, and never carried more than the
    // ~10-a-second cap (what the transport buffered for the idle reader;
    // the rest were dropped instead of waiting).
    let mut got = Vec::new();
    while let Some(s) = tokio::time::timeout(Duration::from_secs(10), stalled.next())
        .await
        .expect("the watch ends after the job")
    {
        got.push(s.unwrap());
    }
    let last = got.last().unwrap();
    assert_eq!(last.state, JobState::Done as i32);
    assert_eq!(last.verified, 1500);
    let max = 3 + (took.as_millis() / 100) as usize;
    assert!(
        got.len() <= max,
        "{} snapshots kept (at most {max})",
        got.len()
    );

    // A watcher that reads gets at most about 10 a second.
    let id = client
        .submit_job(copy_req(&listen, "src", &tmp.path().join("dst2")))
        .await
        .unwrap()
        .into_inner()
        .id;
    let t0 = Instant::now();
    let mut stream = client.watch_job(JobRef { id }).await.unwrap().into_inner();
    let mut n = 0u128;
    let mut last = None;
    while let Some(s) = stream.next().await {
        n += 1;
        last = Some(s.unwrap());
    }
    let secs = t0.elapsed().as_millis() / 100;
    assert!(
        n <= secs + 3,
        "{n} snapshots in {} ms",
        t0.elapsed().as_millis()
    );
    assert_eq!(last.unwrap().state, JobState::Done as i32);
    stop.send(()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn this_pc_has_a_stable_two_word_name_that_can_be_changed() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let state = tmp.path().join("state");
    let identity = std::sync::Arc::new(Identity::load_or_create(&state).unwrap());
    let words = identity.words();
    let svc = AgentService::builder(&state)
        .identity(identity.clone())
        .build();
    let (mut client, stop) = serve(svc, &endpoint(tmp.path(), "a")).await;

    let info = client
        .get_agent_info(GetAgentInfoRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(info.device_words, words);
    assert_eq!(info.device_name, words, "no name set: the two words");
    assert_eq!(info.fingerprint, identity.fingerprint_hex());

    // A name of its own is saved; the words stay.
    client
        .update_settings(AgentSettings {
            device_name: "  Scanner room ".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let info = client
        .get_agent_info(GetAgentInfoRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(info.device_name, "Scanner room");
    assert_eq!(info.device_words, words);
    let file = Settings::load(&state.join(FILE_NAME)).unwrap();
    assert_eq!(file.name.as_deref(), Some("Scanner room"));

    // A name that is too long is refused on its field.
    let err = client
        .update_settings(AgentSettings {
            device_name: "x".repeat(41),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(SettingField::of(&err), Some(SettingField::DeviceName));
    stop.send(()).unwrap();

    // The next start is the same PC.
    let again = Identity::load_or_create(&state).unwrap();
    assert_eq!(again.fingerprint(), identity.fingerprint());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeping_the_pc_awake_can_be_turned_off_and_on() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let svc = AgentService::builder(tmp.path()).build();
    let (client, stop) = serve(svc, &endpoint(tmp.path(), "a")).await;
    let set = |keep_awake: Option<bool>| {
        let mut client = client.clone();
        async move {
            let settings = AgentSettings {
                keep_awake,
                ..Default::default()
            };
            client.update_settings(settings).await.unwrap();
            let now = client.get_settings(GetSettingsRequest {}).await.unwrap();
            now.into_inner().keep_awake
        }
    };
    let file = || Settings::load(&tmp.path().join(FILE_NAME)).unwrap();

    assert_eq!(set(None).await, Some(true), "on by default");
    assert_eq!(set(Some(false)).await, Some(false));
    assert_eq!(file().keep_awake, Some(false));
    // A client that doesn't know the setting leaves it alone.
    assert_eq!(set(None).await, Some(false));
    assert_eq!(set(Some(true)).await, Some(true));
    assert_eq!(file().keep_awake, None);
    stop.send(()).unwrap();
}

/// Windows stops its services itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_is_not_stopped_by_a_client() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let svc = AgentService::builder(tmp.path())
        .service("gannet-agent", tmp.path().join("agent.log"))
        .build();
    let (mut client, stop) = serve(svc, &endpoint(tmp.path(), "a")).await;
    let err = client.quit(QuitRequest {}).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert!(err.message().contains("gannet-agent"), "{err}");
    stop.send(()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn either_pc_can_ask_for_encrypted_copies() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    files(&src, 5, 3000);
    let state = |name: &str| tmp.path().join(name);
    // One that shares a folder, one that copies from it.
    let (sender, listen) = start_sender();
    let sharing = AgentService::builder(state("sharing"))
        .sender(sender, listen.clone())
        .build();
    let (mut sharing, stop_1) = serve(sharing, &endpoint(tmp.path(), "a")).await;
    let copying = AgentService::builder(state("copying")).build();
    let (mut copying, stop_2) = serve(copying, &endpoint(tmp.path(), "b")).await;

    let set = |c: &mut Client, encrypt: Option<bool>, exports: Vec<Export>| {
        let mut c = c.clone();
        async move {
            let settings = AgentSettings {
                encrypt,
                exports,
                ..Default::default()
            };
            let saved = c.update_settings(settings).await.unwrap().into_inner();
            let info = c.get_agent_info(GetAgentInfoRequest {}).await.unwrap();
            let now = info.into_inner().encrypt;
            assert_eq!(saved.settings.unwrap().encrypt, Some(now));
            now
        }
    };
    let shared = || vec![export("src", &src)];
    let copy = |c: &mut Client, name: &str| {
        let (mut c, request) = (c.clone(), copy_req(&listen, "src", &tmp.path().join(name)));
        async move {
            let id = c.submit_job(request).await.unwrap().into_inner().id;
            let s = wait_done(&mut c, id).await;
            assert_eq!(s.state, JobState::Done as i32, "{s:?}");
            let encrypted = |l: &gannet_api::v1::LogLine| l.text.contains("is encrypted");
            s.log.iter().any(encrypted)
        }
    };

    assert!(!set(&mut sharing, None, shared()).await, "off by default");
    assert!(!copy(&mut copying, "neither").await);
    assert!(set(&mut sharing, Some(true), shared()).await);
    assert!(copy(&mut copying, "the sharing one").await);
    // A client that doesn't know the setting leaves it alone.
    assert!(set(&mut sharing, None, shared()).await);
    let file = Settings::load(&state("sharing").join(FILE_NAME)).unwrap();
    assert!(file.encrypt);
    assert!(!set(&mut sharing, Some(false), shared()).await);
    assert!(set(&mut copying, Some(true), vec![]).await);
    assert!(copy(&mut copying, "the copying one").await);

    // A copy on one PC goes over no network.
    let local = SubmitJobRequest {
        local_source: src.to_string_lossy().into_owned(),
        dest: tmp.path().join("local").to_string_lossy().into_owned(),
        ..Default::default()
    };
    let id = copying.submit_job(local).await.unwrap().into_inner().id;
    let s = wait_done(&mut copying, id).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert!(!s.log.iter().any(|l| l.text.contains("encrypted")));
    stop_1.send(()).unwrap();
    stop_2.send(()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn this_pc_is_made_visible_and_invisible_without_a_restart() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let state = tmp.path().join("state");
    let file = Settings {
        listen: Some("127.0.0.1:0".into()),
        ..Settings::default()
    };
    let svc = AgentService::builder(&state)
        .settings(state.join(FILE_NAME), file)
        .sender(Sender::new(SenderConfig::default()), String::new())
        .build();
    let (mut client, stop) = serve(svc, &endpoint(tmp.path(), "a")).await;
    let info = |c: &mut Client| {
        let mut c = c.clone();
        async move {
            c.get_agent_info(GetAgentInfoRequest {})
                .await
                .unwrap()
                .into_inner()
        }
    };
    assert_eq!(info(&mut client).await.listen, "", "not listening yet");

    // Visible: listens on the saved address.
    let v = client
        .set_visible(Visibility {
            visible: true,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert!(v.visible);
    assert!(v.listen.starts_with("127.0.0.1:"), "{}", v.listen);
    assert_eq!(info(&mut client).await.listen, v.listen);
    assert!(std::net::TcpStream::connect(&v.listen).is_ok());

    // Invisible: stops listening, keeps the address, and says so in the file.
    let off = client
        .set_visible(Visibility {
            visible: false,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert!(!off.visible);
    assert_eq!(off.listen, "");
    assert_eq!(info(&mut client).await.listen, "");
    let saved = Settings::load(&state.join(FILE_NAME)).unwrap();
    assert_eq!(saved.visible, Some(false));
    assert_eq!(saved.listen.as_deref(), Some("127.0.0.1:0"));
    // The port is closed: a receiver can no longer connect.
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::net::TcpStream::connect(&v.listen).is_ok() {
        assert!(Instant::now() < deadline, "still listening");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Visible again; the file forgets "invisible".
    let on = client
        .set_visible(Visibility {
            visible: true,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert!(on.visible);
    assert_eq!(
        Settings::load(&state.join(FILE_NAME)).unwrap().visible,
        None
    );
    stop.send(()).unwrap();
}
