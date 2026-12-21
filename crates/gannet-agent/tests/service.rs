//! The agent as a real Windows service: install, start, copy, stop in the
//! middle, start again (the copy continues), uninstall. Needs an
//! administrator, so it only runs with GANNET_SERVICE_TEST=1 (set in the
//! Windows CI job, whose runner is one).
#![cfg(windows)]

use std::net::TcpListener;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gannet_api::Endpoint;
use gannet_api::v1::{JobState, JobStatus, ListJobsRequest, SubmitJobRequest};
use gannet_core::sender::{Sender, SenderConfig};

const AGENT: &str = env!("CARGO_BIN_EXE_gannet-agent");

/// Removes the service however the test ends.
struct Installed(String);

impl Drop for Installed {
    fn drop(&mut self) {
        let _ = Command::new(AGENT)
            .args(["service", "uninstall", "--name", &self.0])
            .output();
    }
}

fn agent(args: &[&str]) {
    let out = Command::new(AGENT).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "gannet-agent {args:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

async fn jobs(ep: &Endpoint) -> Vec<JobStatus> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(mut c) = gannet_api::connect(ep).await
            && let Ok(r) = c.list_jobs(ListJobsRequest {}).await
        {
            return r.into_inner().jobs;
        }
        assert!(
            Instant::now() < deadline,
            "the service's API did not answer"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_service_runs_stops_and_continues_a_copy() {
    if std::env::var("GANNET_SERVICE_TEST").as_deref() != Ok("1") {
        eprintln!("skipped: set GANNET_SERVICE_TEST=1 (needs an administrator)");
        return;
    }
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..20 {
        std::fs::write(src.join(format!("f_{i:03}.dpx")), vec![i as u8; 5_000]).unwrap();
    }
    // A slow sender in this process: one file every 300 ms.
    let mut cfg = SenderConfig {
        scan_delay: Duration::from_millis(300),
        manifest_batch: 1,
        ..Default::default()
    };
    cfg.exports.insert("src".into(), src.clone());
    let sender = Sender::new(cfg);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let from = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || Arc::clone(&sender).listen(listener));

    let name = format!("gannet-test-{}", std::process::id());
    let pipe = format!(r"\\.\pipe\{name}");
    let state = tmp.path().join("state");
    let dest = tmp.path().join("dest");
    let state_s = state.to_string_lossy().into_owned();
    agent(&[
        "service",
        "install",
        "--local-system",
        "--name",
        &name,
        "--state-dir",
        &state_s,
        "--api",
        &pipe,
    ]);
    let _installed = Installed(name.clone());
    agent(&["service", "start", "--name", &name]);
    let ep = Endpoint(pipe.clone().into());

    // Start a copy and let it get going.
    assert!(jobs(&ep).await.is_empty());
    let mut client = gannet_api::connect(&ep).await.unwrap();
    let id = client
        .submit_job(SubmitJobRequest {
            from: from.clone(),
            root: "src".into(),
            dest: dest.to_string_lossy().into_owned(),
            streams: 1,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let j = jobs(&ep).await.into_iter().find(|j| j.id == id).unwrap();
        if j.files_done >= 3 {
            assert_eq!(j.state, JobState::Running as i32);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the copy did not progress: {j:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Stop the service: the copy stops without a report, resumable.
    drop(client);
    agent(&["service", "stop", "--name", &name]);
    let has = |suffix: &str| {
        std::fs::read_dir(state.join("jobs"))
            .unwrap()
            .any(|e| e.unwrap().file_name().to_string_lossy().ends_with(suffix))
    };
    assert!(has(".job.json") && !has(".report.json"));
    let copied = std::fs::read_dir(&dest).map_or(0, Iterator::count);
    assert!(copied < 20, "the copy was not stopped in the middle");

    // Start again: the copy continues by itself and completes.
    agent(&["service", "start", "--name", &name]);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let all = jobs(&ep).await;
        if let Some(j) = all.iter().find(|j| j.state == JobState::Done as i32) {
            assert_eq!(j.files_total, 20, "{j:?}");
            break;
        }
        assert!(Instant::now() < deadline, "no resumed copy ended: {all:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 20);

    // Its log says so; the service goes away cleanly.
    agent(&["service", "stop", "--name", &name]);
    let log = std::fs::read_to_string(state.join("logs").join("agent.log")).unwrap();
    assert!(log.contains("resuming"), "{log}");
    agent(&["service", "uninstall", "--name", &name]);
    let out = Command::new(AGENT)
        .args(["service", "status", "--name", &name])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("not installed"));
}
