//! When the agent counts as copying, which is when it keeps the PC awake.

use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

use gannet_agent::AgentService;
use gannet_api::tonic::Request;
use gannet_api::v1::agent_server::Agent as _;
use gannet_api::v1::{JobState, JobStatus, ListJobsRequest, SubmitJobRequest};
use gannet_core::sender::{Sender, SenderConfig};

async fn until(what: &str, mut there: impl AsyncFnMut() -> bool) {
    for _ in 0..1000 {
        if there().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} did not happen");
}

async fn only_job(svc: &AgentService) -> JobStatus {
    let jobs = svc.list_jobs(Request::new(ListJobsRequest {})).await;
    jobs.unwrap().into_inner().jobs.remove(0)
}

/// Both PCs of a copy are copying until it is done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_between_two_pcs_counts_on_both() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..50 {
        std::fs::write(src.join(format!("{i}.txt")), b"x").unwrap();
    }
    let sender = Sender::new(SenderConfig {
        exports: [("src".to_string(), src)].into(),
        // Slow, so that it can be seen.
        scan_delay: Duration::from_millis(20),
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let from = listener.local_addr().unwrap().to_string();
    let serving = Arc::clone(&sender);
    std::thread::spawn(move || serving.listen(listener));
    let sending = AgentService::builder(tmp.path().join("a"))
        .sender(sender, from.clone())
        .build();
    let receiving = AgentService::new(tmp.path().join("b"));
    assert!(!sending.is_copying() && !receiving.is_copying());

    let request = SubmitJobRequest {
        from,
        root: "src".into(),
        dest: tmp.path().join("dst").display().to_string(),
        ..Default::default()
    };
    receiving.submit_job(Request::new(request)).await.unwrap();
    assert!(receiving.is_copying());
    until("sending", async || sending.is_copying()).await;
    assert!(receiving.is_copying());
    until("the end of both", async || {
        !sending.is_copying() && !receiving.is_copying()
    })
    .await;
    assert_eq!(only_job(&receiving).await.state, JobState::Done as i32);
}

/// A copy that lost the other PC waits to try again, and does not count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_waits_does_not_count() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    // Takes the connection and says nothing.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let from = listener.local_addr().unwrap().to_string();
    let svc = AgentService::new(tmp.path().join("state"));
    let request = SubmitJobRequest {
        from,
        root: "src".into(),
        dest: tmp.path().join("dst").display().to_string(),
        ..Default::default()
    };
    svc.submit_job(Request::new(request)).await.unwrap();
    let (conn, _) = listener.accept().unwrap();
    assert!(svc.is_copying());
    drop((conn, listener));
    until("waiting for the other PC", async || {
        only_job(&svc).await.retry_in_ms > 0
    })
    .await;
    assert!(!svc.is_copying());
}
