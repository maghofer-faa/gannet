//! End-to-end: sender on loopback TCP, agent API on a private socket/pipe,
//! a client submitting and watching a copy job.

use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;

use gannet_agent::AgentService;
use gannet_api::Endpoint;
use gannet_api::v1::{Filter, JobRef, JobState, JobStatus, ListJobsRequest, SubmitJobRequest};
use gannet_core::sender::{Sender, SenderConfig};
use tokio_stream::StreamExt;

fn endpoint(dir: &Path) -> Endpoint {
    if cfg!(windows) {
        let unique = format!(
            r"\\.\pipe\gannet-test-{}-{}",
            std::process::id(),
            dir.file_name().unwrap().to_string_lossy()
        );
        Endpoint(unique.into())
    } else {
        Endpoint(dir.join("api.sock"))
    }
}

fn start_sender(src: &Path) -> String {
    let mut cfg = SenderConfig::default();
    cfg.exports.insert("src".into(), src.to_path_buf());
    let sender = Sender::new(cfg);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || Arc::clone(&sender).listen(listener));
    addr
}

async fn watch_to_end(
    client: &mut gannet_api::v1::agent_client::AgentClient<gannet_api::tonic::transport::Channel>,
    id: u64,
) -> JobStatus {
    let mut stream = client.watch_job(JobRef { id }).await.unwrap().into_inner();
    let mut last = None;
    while let Some(s) = stream.next().await {
        last = Some(s.unwrap());
    }
    last.expect("at least one status")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn submit_watch_list_and_resume() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    for i in 0..12 {
        let p = src.join(format!("reel/f_{i:03}.dpx"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![i as u8; 10_000 + i * 1000]).unwrap();
    }
    let from = start_sender(&src);

    let ep = endpoint(tmp.path());
    let svc = AgentService::new(tmp.path().join("state"));
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server_ep = ep.clone();
    let server = tokio::spawn(async move {
        gannet_api::serve(&server_ep, svc, async {
            let _ = stop_rx.await;
        })
        .await
    });

    // The server needs a moment to create the socket/pipe.
    let mut client = None;
    for _ in 0..100 {
        if let Ok(c) = gannet_api::connect(&ep).await {
            client = Some(c);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let mut client = client.expect("agent API reachable");

    let req = SubmitJobRequest {
        from: from.clone(),
        root: "src".into(),
        sub_path: String::new(),
        dest: dst.to_string_lossy().into_owned(),
        streams: 3,
        filter: None,
        on_conflict: 0,
        compare_hash: false,
        keep_created: false,
        keep_attributes: false,
        verify_read_back: false,
        auto_resume: None,
        expect_fingerprint: String::new(),
        local_source: String::new(),
        local_sources: Vec::new(),
        r#move: false,
        sent_item: String::new(),
        sent_by: String::new(),
        save_checksums: false,
        device: String::new(),
        more_targets: Vec::new(),
        group: String::new(),
        place: 0,
        wait_for_free: 0,
        move_from_all: false,
    };
    // First only frames 0-5: the rest is left alone and counted.
    let filtered = SubmitJobRequest {
        filter: Some(Filter {
            frame_first: Some(0),
            frame_last: Some(5),
            ..Default::default()
        }),
        ..req.clone()
    };
    let id0 = client.submit_job(filtered).await.unwrap().into_inner().id;
    let s = watch_to_end(&mut client, id0).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert_eq!((s.verified, s.filtered, s.files_total), (6, 6, 6));
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&s.report_path).unwrap()).unwrap();
    assert_eq!(report["filtered"], 6);
    assert_eq!(report["filter"], "frames 0-5");
    assert!(!dst.join("reel/f_006.dpx").exists());

    // Then everything: only the frames left out before are fetched.
    let id = client
        .submit_job(req.clone())
        .await
        .unwrap()
        .into_inner()
        .id;
    let s = watch_to_end(&mut client, id).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert_eq!((s.verified, s.skipped, s.files_total), (6, 6, 12));
    assert_eq!(s.files_done, 12);
    assert_eq!(s.bytes_done, s.bytes_total);
    assert!(s.failed.is_empty() && s.flagged.is_empty());
    // The report file is written before the job shows as done.
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&s.report_path).unwrap()).unwrap();
    assert_eq!(report["state"], "done");
    assert_eq!(report["verified"], 6);
    assert_eq!(report["filtered"], 0);
    assert!(report.get("filter").is_none());
    assert_eq!(report["files_done"], 12);
    for i in 0..12 {
        let rel = format!("reel/f_{i:03}.dpx");
        assert_eq!(
            std::fs::read(dst.join(&rel)).unwrap(),
            std::fs::read(src.join(&rel)).unwrap()
        );
    }

    // Same copy again: resumes from the same journal, nothing to do.
    let id2 = client
        .submit_job(req.clone())
        .await
        .unwrap()
        .into_inner()
        .id;
    let s = watch_to_end(&mut client, id2).await;
    assert_eq!(
        (s.state, s.verified, s.skipped),
        (JobState::Done as i32, 0, 12)
    );

    let jobs = client
        .list_jobs(ListJobsRequest {})
        .await
        .unwrap()
        .into_inner()
        .jobs;
    assert_eq!(
        jobs.iter().map(|j| j.id).collect::<Vec<_>>(),
        [id0, id, id2]
    );

    // A destination that already has a different f_000.dpx: rename keeps it.
    let dst2 = tmp.path().join("dst2");
    std::fs::create_dir_all(dst2.join("reel")).unwrap();
    std::fs::write(dst2.join("reel/f_000.dpx"), b"mine").unwrap();
    let renaming = SubmitJobRequest {
        dest: dst2.to_string_lossy().into_owned(),
        on_conflict: gannet_api::v1::ConflictPolicy::Rename as i32,
        ..req.clone()
    };
    let id3 = client.submit_job(renaming).await.unwrap().into_inner().id;
    let s = watch_to_end(&mut client, id3).await;
    assert_eq!((s.state, s.verified), (JobState::Done as i32, 12), "{s:?}");
    assert_eq!(s.renamed.len(), 1);
    assert_eq!(s.renamed[0].new_path, "reel/f_000 (old).dpx");
    assert_eq!(
        std::fs::read(dst2.join("reel/f_000 (old).dpx")).unwrap(),
        b"mine"
    );
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&s.report_path).unwrap()).unwrap();
    assert_eq!(report["on_conflict"], "rename");
    assert_eq!(report["renamed"][0]["path"], "reel/f_000.dpx");

    // Ask: the differing file waits; resolve overwrites it in a new run.
    let dst3 = tmp.path().join("dst3");
    std::fs::create_dir_all(dst3.join("reel")).unwrap();
    std::fs::write(dst3.join("reel/f_001.dpx"), b"mine").unwrap();
    let asking = SubmitJobRequest {
        dest: dst3.to_string_lossy().into_owned(),
        on_conflict: gannet_api::v1::ConflictPolicy::Ask as i32,
        ..req.clone()
    };
    let id4 = client.submit_job(asking).await.unwrap().into_inner().id;
    let s = watch_to_end(&mut client, id4).await;
    assert_eq!((s.state, s.verified), (JobState::Done as i32, 11), "{s:?}");
    assert_eq!(s.conflicts, ["reel/f_001.dpx"]);
    // Both sides of the conflict, to decide by: the sender's file and the
    // 4-byte one already there.
    assert_eq!(s.conflict_files.len(), 1);
    let c = &s.conflict_files[0];
    assert_eq!(c.path, "reel/f_001.dpx");
    assert_eq!(c.dest_size, 4);
    assert!(
        c.source_size > 4 && c.source_mtime > 0 && c.dest_mtime > 0,
        "{c:?}"
    );
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&s.report_path).unwrap()).unwrap();
    assert_eq!(report["conflict_files"][0]["dest_size"], 4);
    assert_eq!(std::fs::read(dst3.join("reel/f_001.dpx")).unwrap(), b"mine");
    let resolve = |paths: Vec<String>, decision: gannet_api::v1::ConflictPolicy| {
        gannet_api::v1::ResolveConflictsRequest {
            job: id4,
            decision: decision as i32,
            paths,
        }
    };
    let err = client
        .resolve_conflicts(resolve(
            vec!["reel/f_002.dpx".into()],
            gannet_api::v1::ConflictPolicy::Overwrite,
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), gannet_api::tonic::Code::InvalidArgument);
    let err = client
        .resolve_conflicts(resolve(vec![], gannet_api::v1::ConflictPolicy::Ask))
        .await
        .unwrap_err();
    assert_eq!(err.code(), gannet_api::tonic::Code::InvalidArgument);
    let id5 = client
        .resolve_conflicts(resolve(vec![], gannet_api::v1::ConflictPolicy::Overwrite))
        .await
        .unwrap()
        .into_inner()
        .id;
    let s = watch_to_end(&mut client, id5).await;
    assert_eq!(
        (s.state, s.verified, s.skipped),
        (JobState::Done as i32, 1, 11),
        "{s:?}"
    );
    assert!(s.conflicts.is_empty());
    assert_eq!(
        std::fs::read(dst3.join("reel/f_001.dpx")).unwrap(),
        std::fs::read(src.join("reel/f_001.dpx")).unwrap()
    );

    // Hash comparison: same bytes under a fresh time count as identical.
    let dst4 = tmp.path().join("dst4");
    std::fs::create_dir_all(dst4.join("reel")).unwrap();
    std::fs::copy(src.join("reel/f_002.dpx"), dst4.join("reel/f_002.dpx")).unwrap();
    let hashing = SubmitJobRequest {
        dest: dst4.to_string_lossy().into_owned(),
        compare_hash: true,
        keep_created: false,
        keep_attributes: true,
        verify_read_back: true,
        auto_resume: None,
        expect_fingerprint: String::new(),
        local_source: String::new(),
        local_sources: Vec::new(),
        r#move: false,
        sent_item: String::new(),
        sent_by: String::new(),
        save_checksums: false,
        device: String::new(),
        more_targets: Vec::new(),
        group: String::new(),
        place: 0,
        wait_for_free: 0,
        move_from_all: false,
        ..req.clone()
    };
    let id6 = client.submit_job(hashing).await.unwrap().into_inner().id;
    let s = watch_to_end(&mut client, id6).await;
    assert_eq!(
        (s.state, s.verified, s.identical, s.compared_by_hash),
        (JobState::Done as i32, 11, 1, 1),
        "{s:?}"
    );
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&s.report_path).unwrap()).unwrap();
    assert_eq!(report["compare"], "hash");
    assert_eq!(
        report["metadata"],
        serde_json::json!(["mtime", "attributes"])
    );
    assert_eq!(report["verify"], "read-back");
    assert_eq!(report["read_back"], report["verified"]);

    // Bad requests are refused up front.
    let bad = SubmitJobRequest {
        from,
        root: "src".into(),
        sub_path: String::new(),
        dest: "relative/path".into(),
        streams: 0,
        filter: None,
        on_conflict: 0,
        compare_hash: false,
        keep_created: false,
        keep_attributes: false,
        verify_read_back: false,
        auto_resume: None,
        expect_fingerprint: String::new(),
        local_source: String::new(),
        local_sources: Vec::new(),
        r#move: false,
        sent_item: String::new(),
        sent_by: String::new(),
        save_checksums: false,
        device: String::new(),
        more_targets: Vec::new(),
        group: String::new(),
        place: 0,
        wait_for_free: 0,
        move_from_all: false,
    };
    let err = client.submit_job(bad).await.unwrap_err();
    assert_eq!(err.code(), gannet_api::tonic::Code::InvalidArgument);
    let bad_filter = SubmitJobRequest {
        filter: Some(Filter {
            include: vec!["f_[0-9.dpx".into()],
            ..Default::default()
        }),
        ..req.clone()
    };
    let err = client.submit_job(bad_filter).await.unwrap_err();
    assert_eq!(err.code(), gannet_api::tonic::Code::InvalidArgument);
    assert!(err.message().contains("unclosed"), "{}", err.message());
    let err = client.watch_job(JobRef { id: 999 }).await.unwrap_err();
    assert_eq!(err.code(), gannet_api::tonic::Code::NotFound);

    // A job against an unreachable sender fails with a reason.
    let id3 = client
        .submit_job(SubmitJobRequest {
            from: "127.0.0.1:1".into(),
            root: "src".into(),
            sub_path: String::new(),
            dest: dst.to_string_lossy().into_owned(),
            streams: 0,
            filter: None,
            on_conflict: 0,
            compare_hash: false,
            keep_created: false,
            keep_attributes: false,
            verify_read_back: false,
            auto_resume: None,
            expect_fingerprint: String::new(),
            local_source: String::new(),
            local_sources: Vec::new(),
            r#move: false,
            sent_item: String::new(),
            sent_by: String::new(),
            save_checksums: false,
            device: String::new(),
            more_targets: Vec::new(),
            group: String::new(),
            place: 0,
            wait_for_free: 0,
            move_from_all: false,
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    let s = watch_to_end(&mut client, id3).await;
    assert_eq!(s.state, JobState::Failed as i32);
    assert!(!s.error.is_empty());
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&s.report_path).unwrap()).unwrap();
    assert_eq!(report["state"], "failed");
    assert_eq!(report["error"], s.error.as_str());

    stop_tx.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sender_is_browsed_through_the_agent() {
    use gannet_api::tonic::Code;
    use gannet_api::v1::{PeerDirRequest, PeerRef};
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(src.join("reel1")).unwrap();
    std::fs::write(src.join("reel1/f_001.dpx"), [7u8; 1234]).unwrap();
    let from = start_sender(&src);

    let ep = endpoint(tmp.path());
    let svc = AgentService::new(tmp.path().join("state"));
    let server_ep = ep.clone();
    tokio::spawn(async move { gannet_api::serve(&server_ep, svc, std::future::pending()).await });
    let mut client = None;
    for _ in 0..100 {
        if let Ok(c) = gannet_api::connect(&ep).await {
            client = Some(c);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let mut client = client.expect("agent API reachable");

    let exports = client
        .list_peer_exports(PeerRef {
            from: from.clone(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(exports.names, ["src"]);
    let dir = |path: &str, root: &str| PeerDirRequest {
        from: from.clone(),
        root: root.into(),
        path: path.into(),
        device: String::new(),
    };
    let top = client
        .list_peer_dir(dir("", "src"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(top.entries.len(), 1);
    assert!(top.entries[0].dir && top.entries[0].name == "reel1");
    let reel = client
        .list_peer_dir(dir("reel1", "src"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        (reel.entries[0].name.as_str(), reel.entries[0].size),
        ("f_001.dpx", 1234)
    );

    let missing = client.list_peer_dir(dir("", "nope")).await.unwrap_err();
    assert_eq!(missing.code(), Code::NotFound, "{missing:?}");
    let bad = client.list_peer_dir(dir("../x", "src")).await.unwrap_err();
    assert_eq!(bad.code(), Code::InvalidArgument, "{bad:?}");
    // Nothing listens on port 1.
    let down = client
        .list_peer_exports(PeerRef {
            from: "127.0.0.1:1".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(down.code(), Code::Unavailable, "{down:?}");
}

/// A sender that lists one file every `delay`, so a copy takes a while.
fn start_slow_sender(src: &Path, delay: std::time::Duration) -> String {
    let mut cfg = SenderConfig {
        scan_delay: delay,
        manifest_batch: 1,
        ..Default::default()
    };
    cfg.exports.insert("src".into(), src.to_path_buf());
    let sender = Sender::new(cfg);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || Arc::clone(&sender).listen(listener));
    addr
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_agent_continues_its_copies_at_the_next_start() {
    use gannet_api::tonic::Request;
    use gannet_api::v1::agent_server::Agent;
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..20 {
        std::fs::write(src.join(format!("f_{i:03}.dpx")), vec![i as u8; 5_000]).unwrap();
    }
    let from = start_slow_sender(&src, std::time::Duration::from_millis(150));
    let state = tmp.path().join("state");
    let request = |dest: &str, auto_resume: Option<bool>| SubmitJobRequest {
        from: from.clone(),
        root: "src".into(),
        dest: tmp.path().join(dest).to_string_lossy().into_owned(),
        streams: 1,
        auto_resume,
        ..Default::default()
    };

    // Two copies; the second opts out of auto-resume.
    let svc = AgentService::new(&state);
    let a = svc
        .submit_job(Request::new(request("a", None)))
        .await
        .unwrap()
        .into_inner()
        .id;
    svc.submit_job(Request::new(request("b", Some(false))))
        .await
        .unwrap();
    let status = |svc: &AgentService, id| {
        let svc = svc.clone();
        async move {
            svc.list_jobs(Request::new(ListJobsRequest {}))
                .await
                .unwrap()
                .into_inner()
                .jobs
                .into_iter()
                .find(|j| j.id == id)
                .unwrap()
        }
    };
    while status(&svc, a).await.files_done < 3 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // Stopping cancels both without a report: they read as interrupted.
    let stopping = svc.clone();
    let left =
        tokio::task::spawn_blocking(move || stopping.shutdown(std::time::Duration::from_secs(20)))
            .await
            .unwrap();
    assert_eq!(left, 2);
    drop(svc);
    let reports = std::fs::read_dir(state.join("jobs"))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".report.json")
        })
        .count();
    assert_eq!(reports, 0, "a stopped copy must not look finished");

    // The next start continues the first copy only, and it completes.
    let svc = AgentService::new(&state);
    let resumed = svc.resume_interrupted();
    assert_eq!(resumed.len(), 1, "only the copy that allows it");
    let id = resumed[0];
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let s = status(&svc, id).await;
        if s.state != JobState::Running as i32 {
            assert_eq!(s.state, JobState::Done as i32, "{s:?}");
            assert_eq!(s.files_total, 20);
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the resumed copy did not end"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(std::fs::read_dir(tmp.path().join("a")).unwrap().count(), 20);
    // The copy that opted out is still listed as interrupted.
    let jobs = svc
        .list_jobs(Request::new(ListJobsRequest {}))
        .await
        .unwrap()
        .into_inner()
        .jobs;
    assert!(
        jobs.iter()
            .any(|j| j.state == JobState::Interrupted as i32 && j.dest.ends_with('b')),
        "{jobs:?}"
    );
}
