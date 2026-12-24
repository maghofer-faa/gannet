//! Kill the agent, as a program, at random moments of a move to two targets.
//! At every moment each file is whole at the source or at both targets.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use gannet_api::Endpoint;
use gannet_api::v1::{JobState, ListJobsRequest, MoreTarget, SubmitJobRequest};

const FILES: usize = 120;

fn content(i: usize) -> Vec<u8> {
    let len = if i.is_multiple_of(10) { 900_000 } else { 9_000 };
    (0..len).map(|n| (n * 31 + i * 7) as u8).collect()
}

fn rel(i: usize) -> String {
    format!("part{}/f_{i:04}.dpx", i % 7)
}

fn start(state: &Path, ep: &Endpoint) -> Child {
    Command::new(env!("CARGO_BIN_EXE_gannet-agent"))
        .arg("--state-dir")
        .arg(state)
        .arg("--api")
        .arg(&ep.0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// Files that are in place at the source, checking that each is there or at
/// both targets.
fn check(reel: &Path, dests: &[PathBuf], when: &str) -> usize {
    let whole = |dir: &Path, i: usize| {
        let data = std::fs::read(dir.join(rel(i)));
        // Under its real name a file is always complete.
        data.is_ok_and(|d| {
            assert!(d == content(i), "{when}: {} in {dir:?} is damaged", rel(i));
            true
        })
    };
    let mut left = 0;
    for i in 0..FILES {
        if whole(reel, i) {
            left += 1;
        } else {
            let both = dests.iter().all(|d| whole(&d.join("reel"), i));
            assert!(both, "{when}: {} is gone and not at both targets", rel(i));
        }
    }
    left
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_original_is_gone_before_both_targets_have_it() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let reel = tmp.path().join("src").join("reel");
    for i in 0..FILES {
        let path = reel.join(rel(i));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content(i)).unwrap();
    }
    let dests = ["a", "b"].map(|d| tmp.path().join(d));
    let state = tmp.path().join("state");
    let ep = if cfg!(windows) {
        Endpoint(format!(r"\\.\pipe\gannet-move-kill-{}", std::process::id()).into())
    } else {
        Endpoint(tmp.path().join("api.sock"))
    };
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
        | 1;
    eprintln!("seed {seed}");
    let mut random = move |most: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % most
    };
    let deadline = Instant::now() + Duration::from_secs(120);
    let (mut killed, mut submitted, mut during) = (0, false, 0);
    loop {
        assert!(Instant::now() < deadline, "it never ended");
        let mut agent = start(&state, &ep);
        let mut client = loop {
            match gannet_api::connect(&ep).await {
                Ok(c) => break c,
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
            assert!(Instant::now() < deadline, "the agent did not come up");
        };
        if !submitted {
            let r = SubmitJobRequest {
                local_source: reel.display().to_string(),
                dest: dests[0].display().to_string(),
                more_targets: vec![MoreTarget {
                    dest: dests[1].display().to_string(),
                    ..Default::default()
                }],
                move_from_all: true,
                ..Default::default()
            };
            client.submit_job(r).await.unwrap();
            submitted = true;
        }
        // Give up killing at some point, so that it ends.
        let run_for = match killed {
            0..25 => Duration::from_millis(random(120)),
            _ => Duration::from_secs(60),
        };
        let began = Instant::now();
        let mut done = false;
        while began.elapsed() < run_for && !done {
            tokio::time::sleep(Duration::from_millis(1)).await;
            let jobs = client.list_jobs(ListJobsRequest {}).await.unwrap();
            let jobs = jobs.into_inner().jobs;
            done = jobs.iter().all(|j| j.state == JobState::Done as i32)
                && jobs.iter().any(|j| j.moved > 0);
        }
        agent.kill().unwrap();
        agent.wait().unwrap();
        let left = check(&reel, &dests, &format!("after {killed} kills"));
        // Also if it was killed when only its report was missing.
        if done || !reel.exists() {
            assert_eq!(left, 0);
            break;
        }
        during += usize::from(left > 0 && left < FILES);
        killed += 1;
    }
    assert!(killed > 0, "it was never killed");
    eprintln!("killed {killed} times, {during} times while originals were being deleted");
    assert!(!reel.exists(), "the folders are gone too");
}
