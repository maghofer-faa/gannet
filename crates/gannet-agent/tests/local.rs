//! Local copies: a file or folder on the agent's own machine, copied by
//! the same engine as a copy from another PC (through the agent's private
//! loopback sender), with resume and verify.

use std::path::Path;
use std::time::Duration;

use gannet_agent::AgentService;
use gannet_api::Endpoint;
use gannet_api::tonic::Code;
use gannet_api::tonic::transport::Channel;
use gannet_api::v1::agent_client::AgentClient;
use gannet_api::v1::{JobRef, JobState, JobStatus, SubmitJobRequest};
use tokio_stream::StreamExt;

fn endpoint(dir: &Path) -> Endpoint {
    if cfg!(windows) {
        Endpoint(
            format!(
                r"\\.\pipe\gannet-local-test-{}-{}",
                std::process::id(),
                dir.file_name().unwrap().to_string_lossy()
            )
            .into(),
        )
    } else {
        Endpoint(dir.join("api.sock"))
    }
}

async fn agent(dir: &Path) -> AgentClient<Channel> {
    agent_on(dir, endpoint(dir)).await
}

/// An agent on `dir`'s state, answering at `ep` (a second agent on the
/// same state stands for the agent after a restart).
async fn agent_on(dir: &Path, ep: Endpoint) -> AgentClient<Channel> {
    let svc = AgentService::new(dir.join("state"));
    let server_ep = ep.clone();
    tokio::spawn(async move { gannet_api::serve(&server_ep, svc, std::future::pending()).await });
    for _ in 0..200 {
        if let Ok(c) = gannet_api::connect(&ep).await {
            return c;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("agent did not come up");
}

async fn run(c: &mut AgentClient<Channel>, source: &Path, dest: &Path) -> JobStatus {
    let id = c
        .submit_job(SubmitJobRequest {
            local_source: source.display().to_string(),
            dest: dest.display().to_string(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    let mut stream = c.watch_job(JobRef { id }).await.unwrap().into_inner();
    let mut last = None;
    while let Some(s) = stream.next().await {
        last = Some(s.unwrap());
    }
    last.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_folder_lands_in_the_destination_under_its_name_and_resumes() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let reel = tmp.path().join("src").join("reel1");
    for i in 0..20 {
        let p = reel.join(format!("sub{}/f_{i:03}.dpx", i % 3));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![i as u8; 50_000 + i * 997]).unwrap();
    }
    let dest = tmp.path().join("dst");
    let mut c = agent(tmp.path()).await;

    let s = run(&mut c, &reel, &dest).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert_eq!(s.verified, 20);
    assert_eq!(s.from, "local");
    for i in 0..20 {
        let rel = format!("sub{}/f_{i:03}.dpx", i % 3);
        assert_eq!(
            std::fs::read(dest.join("reel1").join(&rel)).unwrap(),
            std::fs::read(reel.join(&rel)).unwrap(),
            "{rel}"
        );
    }

    // Its files, a page at a time, and what happened.
    use gannet_api::v1::JobFilesRequest;
    let page = c
        .list_job_files(JobFilesRequest {
            job: s.id,
            offset: 5,
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!((page.total, page.files.len()), (20, 10));
    assert!(
        page.files
            .iter()
            .all(|f| f.state == "done" && f.size >= 50_000),
        "{page:?}"
    );
    // Each with the hash of what is on disk now.
    for f in &page.files {
        let data = std::fs::read(dest.join("reel1").join(&f.path)).unwrap();
        let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&data));
        assert_eq!(f.hash, hash, "{}", f.path);
    }
    let problems = c
        .list_job_files(JobFilesRequest {
            job: s.id,
            problems_only: true,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(problems.total, 0);
    let log: Vec<&str> = s.log.iter().map(|l| l.text.as_str()).collect();
    assert!(log[0].starts_with("Started: "), "{log:?}");
    // The frames together, then the whole run, with the time they took.
    assert_eq!(log.len(), 3, "{log:?}");
    assert!(
        log[1].starts_with("20 files, sub0/f_000.dpx to sub2/f_017.dpx: 1.2 MB in "),
        "{log:?}"
    );
    let end = log.last().unwrap();
    assert!(
        end.starts_with("Finished in ") && end.contains(" s: 20 verified"),
        "{log:?}"
    );
    assert!(s.log.iter().all(|l| l.unix_ms > 1_700_000_000_000));

    // The same copy again: nothing left to fetch.
    let s = run(&mut c, &reel, &dest).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert_eq!((s.verified, s.skipped), (0, 20));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_file_lands_directly_in_the_destination() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let file = tmp.path().join("take_01.mov");
    std::fs::write(&file, vec![9u8; 123_456]).unwrap();
    let dest = tmp.path().join("dst");
    let mut c = agent(tmp.path()).await;
    let s = run(&mut c, &file, &dest).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert!(
        s.log[1].text.starts_with("take_01.mov: 123.5 KB in "),
        "{s:?}"
    );
    assert_eq!(
        std::fs::read(dest.join("take_01.mov")).unwrap().len(),
        123_456
    );
}

/// Files and folders from several places, copied as one job: each lands
/// under its own name, ticks and patterns apply inside each, a second run
/// finds everything there, and a move deletes the originals of all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn several_sources_are_one_job() {
    use gannet_api::v1::{Filter, Pick};
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    let write = |p: std::path::PathBuf, n: usize| {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![n as u8; 10_000 + n]).unwrap();
    };
    write(a.join("reel1/sub/1.dpx"), 1);
    write(a.join("reel1/2.dpx"), 2);
    write(a.join("reel1/old/3.dpx"), 3);
    write(a.join("reel1/sub/notes.txt"), 4);
    write(b.join("take.mov"), 5);
    write(b.join("other.mov"), 6);
    let dest = tmp.path().join("dst");
    let mut c = agent(tmp.path()).await;
    let text = |p: std::path::PathBuf| p.display().to_string();
    let request = SubmitJobRequest {
        local_sources: vec![text(b.join("take.mov")), text(a.join("reel1"))],
        dest: text(dest.clone()),
        filter: Some(Filter {
            // About the path in reel1, as when it is copied alone.
            exclude: vec!["sub/*.txt".into()],
            picks: vec![Pick {
                path: "reel1/old".into(),
                ticked: false,
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    let go = async |c: &mut AgentClient<Channel>, r: &SubmitJobRequest| {
        let id = c.submit_job(r.clone()).await.unwrap().into_inner().id;
        last_status(c, id).await
    };

    let s = go(&mut c, &request).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert_eq!((s.verified, s.filtered), (3, 2), "{s:?}");
    assert!(s.source.ends_with("take.mov +1 more"), "{}", s.source);
    for (rel, from) in [
        ("take.mov", b.join("take.mov")),
        ("reel1/2.dpx", a.join("reel1/2.dpx")),
        ("reel1/sub/1.dpx", a.join("reel1/sub/1.dpx")),
    ] {
        assert_eq!(
            std::fs::read(dest.join(rel)).unwrap(),
            std::fs::read(from).unwrap(),
            "{rel}"
        );
    }
    assert!(!dest.join("reel1/old").exists());
    assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 2);

    // Again, in another order: the same copy, with nothing left to do.
    let mut again = request.clone();
    again.local_sources.reverse();
    let s = go(&mut c, &again).await;
    assert_eq!((s.verified, s.skipped), (0, 3), "{s:?}");

    // Moved elsewhere: what was copied goes, what was left out stays.
    let s = go(
        &mut c,
        &SubmitJobRequest {
            dest: text(tmp.path().join("moved")),
            r#move: true,
            ..request.clone()
        },
    )
    .await;
    assert_eq!((s.moved, s.not_moved.len()), (3, 0), "{s:?}");
    assert!(!b.join("take.mov").exists() && b.join("other.mov").exists());
    assert!(!a.join("reel1/2.dpx").exists() && a.join("reel1/old/3.dpx").exists());

    // Two with one name could not be told apart.
    let refused = SubmitJobRequest {
        local_sources: vec![text(a.join("reel1")), text(a.join("reel1"))],
        ..request
    };
    let e = c.submit_job(refused).await.unwrap_err();
    assert_eq!(e.code(), Code::InvalidArgument);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_or_relative_local_source_is_refused() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let mut c = agent(tmp.path()).await;
    for source in [
        tmp.path().join("nope").display().to_string(),
        "relative/x".into(),
    ] {
        let e = c
            .submit_job(SubmitJobRequest {
                local_source: source,
                dest: tmp.path().join("dst").display().to_string(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::InvalidArgument, "{e:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicts_of_a_local_folder_copy_resolve_into_the_same_folder() {
    use gannet_api::v1::{ConflictPolicy, ResolveConflictsRequest};
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let reel = tmp.path().join("src").join("reel1");
    std::fs::create_dir_all(&reel).unwrap();
    std::fs::write(reel.join("a.dpx"), vec![1u8; 5000]).unwrap();
    let dest = tmp.path().join("dst");
    let mut c = agent(tmp.path()).await;
    // A different file is there already; copying with Ask lists it.
    std::fs::create_dir_all(dest.join("reel1")).unwrap();
    std::fs::write(dest.join("reel1").join("a.dpx"), b"changed").unwrap();
    let id = c
        .submit_job(SubmitJobRequest {
            local_source: reel.display().to_string(),
            dest: dest.display().to_string(),
            on_conflict: ConflictPolicy::Ask as i32,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    let mut stream = c.watch_job(JobRef { id }).await.unwrap().into_inner();
    let mut last = None;
    while let Some(s) = stream.next().await {
        last = Some(s.unwrap());
    }
    let s = last.unwrap();
    assert_eq!(s.conflicts, ["a.dpx"], "{s:?}");
    let problems = c
        .list_job_files(gannet_api::v1::JobFilesRequest {
            job: id,
            problems_only: true,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(problems.files.len(), 1, "{problems:?}");
    assert_eq!(
        (
            problems.files[0].path.as_str(),
            problems.files[0].state.as_str()
        ),
        ("a.dpx", "conflict")
    );
    assert!(
        s.log
            .iter()
            .any(|l| l.level == "warn" && l.text.contains("waiting for a decision")),
        "{:?}",
        s.log
    );

    // Overwrite: the file is copied again in place, not into reel1/reel1.
    let again = c
        .resolve_conflicts(ResolveConflictsRequest {
            job: id,
            decision: ConflictPolicy::Overwrite as i32,
            paths: vec!["a.dpx".into()],
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    let mut stream = c
        .watch_job(JobRef { id: again })
        .await
        .unwrap()
        .into_inner();
    let mut last = None;
    while let Some(s) = stream.next().await {
        last = Some(s.unwrap());
    }
    assert_eq!(last.unwrap().state, JobState::Done as i32);
    assert_eq!(
        std::fs::read(dest.join("reel1").join("a.dpx")).unwrap(),
        vec![1u8; 5000]
    );
    assert!(!dest.join("reel1").join("reel1").exists());

    // Changed at the target since: that is a new question, which the answer
    // from before doesn't settle.
    let there = dest.join("reel1").join("a.dpx");
    std::fs::write(&there, b"edited").unwrap();
    let id = c
        .submit_job(SubmitJobRequest {
            local_source: reel.display().to_string(),
            dest: dest.display().to_string(),
            on_conflict: ConflictPolicy::Ask as i32,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    let s = last_status(&mut c, id).await;
    assert_eq!(s.conflicts, ["a.dpx"], "{s:?}");
    assert_eq!(std::fs::read(&there).unwrap(), b"edited");
    let again = c
        .resolve_conflicts(ResolveConflictsRequest {
            job: id,
            decision: ConflictPolicy::Overwrite as i32,
            paths: vec![],
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    let s = last_status(&mut c, again).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert_eq!(std::fs::read(&there).unwrap(), vec![1u8; 5000]);
}

async fn submit(c: &mut AgentClient<Channel>, source: &Path, dest: &Path) -> u64 {
    c.submit_job(SubmitJobRequest {
        local_source: source.display().to_string(),
        dest: dest.display().to_string(),
        ..Default::default()
    })
    .await
    .unwrap()
    .into_inner()
    .id
}

async fn last_status(c: &mut AgentClient<Channel>, id: u64) -> JobStatus {
    let mut stream = c.watch_job(JobRef { id }).await.unwrap().into_inner();
    let mut last = None;
    while let Some(s) = stream.next().await {
        last = Some(s.unwrap());
    }
    last.unwrap()
}

async fn state_now(c: &mut AgentClient<Channel>, id: u64) -> i32 {
    let mut stream = c.watch_job(JobRef { id }).await.unwrap().into_inner();
    stream.next().await.unwrap().unwrap().state
}

/// Two copies to the same disk run one after another: the second waits
/// as Queued. Pause stops the first and lets the second run; Resume runs
/// the first again from where it stopped, under a new ID.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_to_one_disk_queue_and_a_paused_one_resumes() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    // Large enough to still run while the next copy is submitted; sparse,
    // so it costs no time to make.
    let big = src.join("big.bin");
    std::fs::File::create(&big)
        .unwrap()
        .set_len(256 << 20)
        .unwrap();
    let small = src.join("small.bin");
    std::fs::write(&small, vec![7u8; 4096]).unwrap();
    let dest = tmp.path().join("dst");
    let mut c = agent(tmp.path()).await;

    let first = submit(&mut c, &big, &dest).await;
    let second = submit(&mut c, &small, &dest).await;
    assert_eq!(state_now(&mut c, second).await, JobState::Queued as i32);

    c.pause_job(JobRef { id: first }).await.unwrap();
    let paused = last_status(&mut c, first).await;
    assert_eq!(paused.state, JobState::Paused as i32, "{paused:?}");
    // The queue moves on.
    let done = last_status(&mut c, second).await;
    assert_eq!(done.state, JobState::Done as i32, "{done:?}");
    assert_eq!(
        std::fs::read(dest.join("small.bin")).unwrap(),
        vec![7u8; 4096]
    );

    let again = c
        .resume_job(JobRef { id: first })
        .await
        .unwrap()
        .into_inner()
        .id;
    assert_ne!(again, first);
    let s = last_status(&mut c, again).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert_eq!(
        std::fs::metadata(dest.join("big.bin")).unwrap().len(),
        256 << 20
    );
    // The paused entry gave way to the resumed one.
    let jobs = c
        .list_jobs(gannet_api::v1::ListJobsRequest {})
        .await
        .unwrap()
        .into_inner()
        .jobs;
    assert!(jobs.iter().all(|j| j.id != first));
    // A running job cannot be resumed, an ended one cannot be paused.
    let e = c.pause_job(JobRef { id: again }).await.unwrap_err();
    assert_eq!(e.code(), Code::FailedPrecondition);
}

/// A queued copy can be cancelled or paused before it runs: it never
/// starts, and Resume starts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_copy_is_cancelled_or_paused_without_running() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let big = src.join("big.bin");
    std::fs::File::create(&big)
        .unwrap()
        .set_len(256 << 20)
        .unwrap();
    let (a, b) = (src.join("a.bin"), src.join("b.bin"));
    std::fs::write(&a, b"a").unwrap();
    std::fs::write(&b, b"b").unwrap();
    let dest = tmp.path().join("dst");
    let mut c = agent(tmp.path()).await;

    let first = submit(&mut c, &big, &dest).await;
    let qa = submit(&mut c, &a, &dest).await;
    let qb = submit(&mut c, &b, &dest).await;
    assert_eq!(state_now(&mut c, qa).await, JobState::Queued as i32);
    c.cancel_job(JobRef { id: qa }).await.unwrap();
    c.pause_job(JobRef { id: qb }).await.unwrap();
    assert_eq!(
        last_status(&mut c, qa).await.state,
        JobState::Cancelled as i32
    );
    assert_eq!(last_status(&mut c, qb).await.state, JobState::Paused as i32);
    assert_eq!(
        last_status(&mut c, first).await.state,
        JobState::Done as i32
    );
    assert!(!dest.join("a.bin").exists() && !dest.join("b.bin").exists());

    let again = c
        .resume_job(JobRef { id: qb })
        .await
        .unwrap()
        .into_inner()
        .id;
    assert_eq!(
        last_status(&mut c, again).await.state,
        JobState::Done as i32
    );
    assert_eq!(std::fs::read(dest.join("b.bin")).unwrap(), b"b");
}

/// Conflicts of a copy from before an agent restart can still be decided:
/// the job's saved request is run again with the decisions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicts_are_resolved_after_an_agent_restart() {
    use gannet_api::v1::{ConflictPolicy, ListJobsRequest, ResolveConflictsRequest};
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let file = tmp.path().join("src").join("a.dpx");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, vec![1u8; 5000]).unwrap();
    let dest = tmp.path().join("dst");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("a.dpx"), b"older").unwrap();

    let mut c = agent(tmp.path()).await;
    let id = c
        .submit_job(SubmitJobRequest {
            local_source: file.display().to_string(),
            dest: dest.display().to_string(),
            on_conflict: ConflictPolicy::Ask as i32,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    assert_eq!(last_status(&mut c, id).await.conflicts, ["a.dpx"]);

    // The agent restarts: the job is now one of an earlier run.
    let mut ep = endpoint(tmp.path());
    ep.0 = format!("{}-again", ep.0.display()).into();
    let mut c = agent_on(tmp.path(), ep).await;
    let jobs = c
        .list_jobs(ListJobsRequest {})
        .await
        .unwrap()
        .into_inner()
        .jobs;
    let past = jobs
        .iter()
        .find(|j| j.conflicts == ["a.dpx"])
        .expect("listed");
    assert!(past.request.is_some(), "the request is kept for Copy again");
    let again = c
        .resolve_conflicts(ResolveConflictsRequest {
            job: past.id,
            decision: ConflictPolicy::Overwrite as i32,
            paths: Vec::new(),
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    assert_eq!(
        last_status(&mut c, again).await.state,
        JobState::Done as i32
    );
    assert_eq!(std::fs::read(dest.join("a.dpx")).unwrap(), vec![1u8; 5000]);
}

async fn move_to(c: &mut AgentClient<Channel>, source: &Path, dest: &Path) -> JobStatus {
    let id = c
        .submit_job(SubmitJobRequest {
            local_source: source.display().to_string(),
            dest: dest.display().to_string(),
            r#move: true,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    last_status(c, id).await
}

/// Move: a folder's files land in the destination and the originals,
/// with their folders, are gone; a single file moves too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_deletes_the_originals_once_copied() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let reel = tmp.path().join("src").join("reel1");
    std::fs::create_dir_all(reel.join("sub")).unwrap();
    std::fs::write(reel.join("a.dpx"), vec![1u8; 3000]).unwrap();
    std::fs::write(reel.join("sub").join("b.dpx"), vec![2u8; 3000]).unwrap();
    let single = tmp.path().join("src").join("take.mov");
    std::fs::write(&single, vec![3u8; 9000]).unwrap();
    let dest = tmp.path().join("dst");
    let mut c = agent(tmp.path()).await;

    let s = move_to(&mut c, &reel, &dest).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert_eq!((s.moved, s.not_moved.len()), (2, 0), "{s:?}");
    assert!(!reel.exists(), "the moved folder is gone");
    assert_eq!(
        std::fs::read(dest.join("reel1").join("sub").join("b.dpx")).unwrap(),
        vec![2u8; 3000]
    );

    let s = move_to(&mut c, &single, &dest).await;
    assert_eq!(s.moved, 1, "{s:?}");
    assert!(!single.exists());
    assert_eq!(
        std::fs::read(dest.join("take.mov")).unwrap(),
        vec![3u8; 9000]
    );
}

/// A file the move did not copy (it was already there) keeps its
/// original, and so does its folder; the report says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_keeps_originals_it_did_not_copy() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let reel = tmp.path().join("src").join("reel1");
    std::fs::create_dir_all(&reel).unwrap();
    std::fs::write(reel.join("a.dpx"), vec![1u8; 3000]).unwrap();
    std::fs::write(reel.join("b.dpx"), vec![2u8; 3000]).unwrap();
    let dest = tmp.path().join("dst");
    let mut c = agent(tmp.path()).await;
    // b.dpx is at the destination already, so the move skips it.
    let first = tmp.path().join("first");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::copy(reel.join("b.dpx"), first.join("b.dpx")).unwrap();
    assert_eq!(
        run(&mut c, &first.join("b.dpx"), &dest.join("reel1"))
            .await
            .state,
        JobState::Done as i32
    );

    let s = move_to(&mut c, &reel, &dest).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert_eq!(s.moved, 1, "{s:?}");
    assert_eq!(s.not_moved.len(), 1, "{s:?}");
    assert_eq!(s.not_moved[0].path, "b.dpx");
    assert!(!reel.join("a.dpx").exists());
    assert!(
        reel.join("b.dpx").exists(),
        "not copied by the move, so kept"
    );
}

/// Empty folders are copied and moved with the rest, told in the log, and a
/// moved folder leaves nothing behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_folders_are_copied_and_moved() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    let reel = src.join("reel1");
    for d in ["reel1/later/a", "reel1/later/b", "bare"] {
        std::fs::create_dir_all(src.join(d)).unwrap();
    }
    std::fs::write(reel.join("a.dpx"), vec![1u8; 3000]).unwrap();
    let mut c = agent(tmp.path()).await;

    let copy = tmp.path().join("copy");
    for _ in 0..2 {
        // The second time, all of it is there.
        let s = run(&mut c, &reel, &copy).await;
        assert_eq!(s.state, JobState::Done as i32, "{s:?}");
        assert_eq!((s.empty_folders, s.failed.len()), (2, 0), "{s:?}");
        assert!(
            s.log
                .iter()
                .any(|l| l.text == "Empty folders created or already there: 2"),
            "{s:?}"
        );
        assert!(copy.join("reel1/later/b").is_dir());
    }
    assert!(reel.join("later/a").is_dir(), "a copy leaves the source");

    // Several at once, one of them empty itself.
    let dest = tmp.path().join("moved");
    let id = c
        .submit_job(SubmitJobRequest {
            local_sources: [&reel, &src.join("bare")]
                .map(|p| p.display().to_string())
                .to_vec(),
            dest: dest.display().to_string(),
            r#move: true,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    let s = last_status(&mut c, id).await;
    assert_eq!((s.moved, s.empty_folders), (1, 3), "{s:?}");
    assert!(s.not_moved.is_empty(), "{s:?}");
    for d in ["reel1/later/a", "reel1/later/b", "bare"] {
        assert!(dest.join(d).is_dir(), "{d}");
    }
    assert_eq!(std::fs::read_dir(&src).unwrap().count(), 0);

    // By itself.
    std::fs::create_dir_all(src.join("bare")).unwrap();
    let s = move_to(&mut c, &src.join("bare"), &tmp.path().join("one")).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert!(tmp.path().join("one/bare").is_dir() && !src.join("bare").exists());
}

/// What can't be copied is named in the status, the log and the report, also
/// after the agent starts again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_left_out_is_named() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let reel = tmp.path().join("src/reel1");
    std::fs::create_dir_all(reel.join("sub")).unwrap();
    std::fs::write(reel.join("a.dpx"), vec![1u8; 3000]).unwrap();
    for n in 0..150 {
        std::fs::write(reel.join(format!("sub/b_{n:03}.dpx.partial")), b"x").unwrap();
    }
    let mut c = agent(tmp.path()).await;
    let s = run(&mut c, &reel, &tmp.path().join("copy")).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert_eq!((s.verified, s.sender_skipped), (1, 150), "{s:?}");
    // The status names the first ones, the report more of them.
    assert_eq!((s.left_out.len(), s.name_warnings_total), (100, 0));
    assert_eq!(s.left_out[0].path, "sub/b_000.dpx.partial");
    assert!(s.left_out[0].reason.contains(".partial"), "{s:?}");
    let told: Vec<&str> = (s.log.iter().map(|l| l.text.as_str()))
        .filter(|t| t.starts_with("Left out at the source: "))
        .collect();
    assert_eq!(told.len(), 21, "{told:?}");
    assert!(told[0].contains("sub/b_000.dpx.partial"), "{told:?}");
    assert_eq!(told[20], "Left out at the source: 130 more");
    let report = c.get_job_report(JobRef { id: s.id }).await.unwrap();
    let json: serde_json::Value = serde_json::from_str(&report.into_inner().json).unwrap();
    assert_eq!(json["sender_skipped"], 150);
    assert_eq!(json["left_out"].as_array().unwrap().len(), 150);
    assert_eq!(json["left_out"][149]["path"], "sub/b_149.dpx.partial");
}

/// Frames missing at the source are named, but not those the copy leaves out,
/// and the copy is done as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_frames_are_named_and_stop_nothing() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let src = tmp.path().join("src");
    for reel in ["A001/scan", "A002"] {
        std::fs::create_dir_all(src.join(reel)).unwrap();
        for n in (1000..1060).filter(|n| *n != 1020 && !(1040..1043).contains(n)) {
            let name = format!("{reel}/reel_042.{n:07}.dpx");
            std::fs::write(src.join(name), [7u8; 100]).unwrap();
        }
    }
    let mut c = agent(tmp.path()).await;
    let one = |s: &JobStatus| -> Vec<(String, String)> {
        (s.missing_frames.iter())
            .map(|f| (f.path.clone(), f.reason.clone()))
            .collect()
    };
    let s = run(&mut c, &src.join("A001"), &tmp.path().join("copy")).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert_eq!((s.verified, s.failed.len()), (56, 0), "{s:?}");
    assert_eq!((s.incomplete_sequences, s.missing_frames_total), (1, 4));
    let why = "4 frames missing: 1020, 1040-1042";
    assert_eq!(one(&s), [("scan/reel_042".to_owned(), why.to_owned())]);
    let line = format!("scan/reel_042: {why}");
    assert!(
        s.log.iter().any(|l| l.level == "warn" && l.text == line),
        "{s:?}"
    );
    let report = c.get_job_report(JobRef { id: s.id }).await.unwrap();
    let json: serde_json::Value = serde_json::from_str(&report.into_inner().json).unwrap();
    assert_eq!(json["missing_frames"][0]["path"], "scan/reel_042");
    assert_eq!(json["missing_frames_total"], 4);

    // Two at once, with a range: frames outside it are not missing.
    let id = c
        .submit_job(SubmitJobRequest {
            local_sources: ["A001", "A002"]
                .map(|r| src.join(r).display().to_string())
                .to_vec(),
            dest: tmp.path().join("some").display().to_string(),
            filter: Some(gannet_api::v1::Filter {
                frame_first: Some(1000),
                frame_last: Some(1029),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    let s = last_status(&mut c, id).await;
    assert_eq!((s.verified, s.missing_frames_total), (58, 2), "{s:?}");
    let why = "1 frame missing: 1020".to_owned();
    assert_eq!(
        one(&s),
        [
            ("A001/scan/reel_042".to_owned(), why.clone()),
            ("A002/reel_042".to_owned(), why)
        ]
    );
}
