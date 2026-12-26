//! Asking the agent, as a program, to stop.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use gannet_api::Endpoint;
use gannet_api::tonic::transport::Channel;
use gannet_api::v1::agent_client::AgentClient;
use gannet_api::v1::{JobRef, JobState, ListJobsRequest, QuitRequest, SubmitJobRequest};

const SIZE: u64 = 512 << 20;

async fn start(state: &Path, ep: &Endpoint) -> (Child, AgentClient<Channel>) {
    let mut agent = Command::new(env!("CARGO_BIN_EXE_gannet-agent"))
        .arg("--state-dir")
        .arg(state)
        .arg("--api")
        .arg(&ep.0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..500 {
        if let Ok(client) = gannet_api::connect(ep).await {
            return (agent, client);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    agent.kill().unwrap();
    agent.wait().unwrap();
    panic!("the agent did not come up");
}

/// It ends by itself, though a client follows the copy, which the next start
/// goes on with.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_stops_in_the_middle_of_a_copy_and_goes_on_later() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    std::fs::create_dir(&src).unwrap();
    let big = std::fs::File::create(src.join("big.mov")).unwrap();
    big.set_len(SIZE).unwrap();
    drop(big);
    let state = tmp.path().join("state");
    let ep = Endpoint(if cfg!(windows) {
        format!(r"\\.\pipe\gannet-quit-test-{}", std::process::id()).into()
    } else {
        tmp.path().join("a.sock")
    });

    let (mut agent, mut client) = start(&state, &ep).await;
    let request = SubmitJobRequest {
        local_source: src.display().to_string(),
        dest: dst.display().to_string(),
        ..Default::default()
    };
    let id = client.submit_job(request).await.unwrap().into_inner().id;
    let mut follows = client.watch_job(JobRef { id }).await.unwrap().into_inner();
    let first = follows.message().await.unwrap().unwrap();
    assert_eq!(first.state, JobState::Running as i32);
    client.quit(QuitRequest {}).await.unwrap();
    let asked = Instant::now();
    let ended = loop {
        if let Some(ended) = agent.try_wait().unwrap() {
            break ended;
        }
        if asked.elapsed() > Duration::from_secs(20) {
            agent.kill().unwrap();
            agent.wait().unwrap();
            panic!("the agent still runs");
        }
        // Read on, as a window does.
        let _ = tokio::time::timeout(Duration::from_millis(20), follows.message()).await;
    };
    assert!(ended.success(), "{ended}");
    assert!(!dst.join("src").join("big.mov").exists(), "it was copied");

    let (mut agent, mut client) = start(&state, &ep).await;
    let until = Instant::now() + Duration::from_secs(120);
    loop {
        let jobs = client.list_jobs(ListJobsRequest {}).await.unwrap();
        let done = |s: i32| s == JobState::Done as i32;
        if jobs.into_inner().jobs.iter().any(|j| done(j.state)) {
            break;
        }
        assert!(Instant::now() < until, "the copy did not go on");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let copy = std::fs::metadata(dst.join("src").join("big.mov")).unwrap();
    assert_eq!(copy.len(), SIZE);
    client.quit(QuitRequest {}).await.unwrap();
    assert!(agent.wait().unwrap().success());
}
