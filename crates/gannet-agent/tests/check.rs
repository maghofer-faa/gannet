//! Checking files against a checksum list through the local API: what comes
//! out, that it stays after a restart, and that an ended check is never
//! taken for a copy.

use std::path::Path;
use std::time::Duration;

use gannet_agent::AgentService;
use gannet_api::Endpoint;
use gannet_api::tonic::Code;
use gannet_api::tonic::transport::Channel;
use gannet_api::v1::agent_client::AgentClient;
use gannet_api::v1::{
    CheckFilesRequest, CheckResult, ConflictPolicy, JobFilesRequest, JobRef, JobState, JobStatus,
    ListJobsRequest, PlanCheckRequest, PlanChecksumsRequest, ResolveConflictsRequest,
    SaveChecksumsRequest, SubmitJobRequest,
};
use tokio_stream::StreamExt;

async fn agent(dir: &Path, n: u32) -> (AgentClient<Channel>, AgentService) {
    let ep = if cfg!(windows) {
        let name = dir.file_name().unwrap().to_string_lossy();
        let pid = std::process::id();
        Endpoint(format!(r"\\.\pipe\gannet-check-test-{pid}-{name}-{n}").into())
    } else {
        Endpoint(dir.join(format!("api{n}.sock")))
    };
    let svc = AgentService::new(dir.join("state"));
    let (served, server_ep) = (svc.clone(), ep.clone());
    tokio::spawn(
        async move { gannet_api::serve(&server_ep, served, std::future::pending()).await },
    );
    for _ in 0..200 {
        if let Ok(c) = gannet_api::connect(&ep).await {
            return (c, svc);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("agent did not come up");
}

async fn ended(c: &mut AgentClient<Channel>, id: u64) -> JobStatus {
    let mut stream = c.watch_job(JobRef { id }).await.unwrap().into_inner();
    let mut last = None;
    while let Some(s) = stream.next().await {
        last = Some(s.unwrap());
    }
    last.unwrap()
}

async fn check(c: &mut AgentClient<Channel>, manifest: &Path, folder: &str) -> JobStatus {
    let request = CheckFilesRequest {
        manifest: text(manifest),
        folder: folder.into(),
    };
    let id = c.check_files(request).await.unwrap().into_inner().id;
    ended(c, id).await
}

async fn states(c: &mut AgentClient<Channel>, job: u64, problems_only: bool) -> Vec<String> {
    let request = JobFilesRequest {
        job,
        problems_only,
        ..Default::default()
    };
    let files = c.list_job_files(request).await.unwrap().into_inner();
    assert_eq!(files.total as usize, files.files.len());
    (files.files.iter())
        .map(|f| format!("{} {}", f.state, f.path))
        .collect()
}

fn text(p: &Path) -> String {
    p.display().to_string()
}

/// A copied folder with the list gannet saved for it, whose path is returned.
async fn copied(c: &mut AgentClient<Channel>, tmp: &Path) -> (JobStatus, std::path::PathBuf) {
    let reel = tmp.join("src").join("Reel_014");
    std::fs::create_dir_all(reel.join("Clips")).unwrap();
    for (name, data) in [
        ("Clips/a ö.mov", vec![1; 70_000]),
        ("Clips/b.mov", vec![2; 70_000]),
        ("notes.txt", b"hello".to_vec()),
    ] {
        std::fs::write(reel.join(name), data).unwrap();
    }
    let request = SubmitJobRequest {
        local_source: text(&reel),
        dest: text(&tmp.join("Archive")),
        ..Default::default()
    };
    let id = c.submit_job(request).await.unwrap().into_inner().id;
    let status = ended(c, id).await;
    let request = SaveChecksumsRequest {
        job: id,
        ..Default::default()
    };
    let mut stream = c.save_checksums(request).await.unwrap().into_inner();
    let mut saved = None;
    while let Some(u) = stream.next().await {
        saved = u.unwrap().saved;
    }
    (status, saved.unwrap().path.into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_list_checks_the_copy_and_finds_what_changed() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, _) = agent(tmp.path(), 1).await;
    let (_, list) = copied(&mut c, tmp.path()).await;
    let folder = list.parent().unwrap().to_owned();

    let request = PlanCheckRequest {
        manifest: text(&list),
    };
    let plan = c.plan_check(request).await.unwrap().into_inner();
    assert_eq!(
        (plan.folder.as_str(), plan.files, plan.checksum.as_str()),
        (text(&folder).as_str(), 3, "XXH128")
    );

    let good = check(&mut c, &list, "").await;
    assert_eq!(good.state, JobState::Done as i32);
    assert_eq!(good.request, None, "nothing to copy again");
    let result = CheckResult {
        manifest: text(&list),
        folder: text(&folder),
        checksum: "XXH128".into(),
        ok: 3,
        ..Default::default()
    };
    assert_eq!(good.check, Some(result.clone()));
    assert!(good.failed.is_empty());

    // Same size and time, other contents.
    let b = folder.join("Clips/b.mov");
    let time = std::fs::metadata(&b).unwrap().modified().unwrap();
    std::fs::write(&b, vec![3; 70_000]).unwrap();
    let file = std::fs::File::options().write(true).open(&b).unwrap();
    file.set_modified(time).unwrap();
    drop(file);
    std::fs::remove_file(folder.join("notes.txt")).unwrap();
    std::fs::write(folder.join("new.txt"), b"x").unwrap();
    let bad = check(&mut c, &list, &text(&folder)).await;
    let worse = CheckResult {
        ok: 1,
        changed: 1,
        missing: 1,
        unlisted: 1,
        ..result
    };
    assert_eq!(bad.check, Some(worse.clone()));
    assert_eq!((bad.files_done, bad.files_failed), (3, 2));
    let problems = ["different Clips/b.mov", "missing notes.txt"];
    assert_eq!(states(&mut c, bad.id, true).await, problems);
    let all = [
        problems[0],
        problems[1],
        "unlisted new.txt",
        "ok Clips/a ö.mov",
    ];
    assert_eq!(states(&mut c, bad.id, false).await, all);
    // The earlier one keeps its own.
    assert_eq!(states(&mut c, good.id, false).await.len(), 3);

    // Another agent on the same state still has both.
    let (mut c, _) = agent(tmp.path(), 2).await;
    let jobs = c.list_jobs(ListJobsRequest {}).await.unwrap().into_inner();
    let past: Vec<_> = (jobs.jobs.iter()).filter(|j| j.check.is_some()).collect();
    assert_eq!(past.len(), 2);
    let past = past
        .iter()
        .find(|j| j.check == Some(worse.clone()))
        .unwrap();
    assert_eq!(past.failed.len(), 2);
    assert_eq!(states(&mut c, past.id, false).await, all);
    assert!(past.log.iter().any(|l| l.text.contains("1 OK, 1 changed")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ended_check_is_not_a_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, svc) = agent(tmp.path(), 1).await;
    let (copy, list) = copied(&mut c, tmp.path()).await;
    let folder = list.parent().unwrap().to_owned();
    std::fs::write(folder.join("notes.txt"), b"HELLO").unwrap();
    let id = check(&mut c, &list, "").await.id;

    let plan = PlanChecksumsRequest {
        job: id,
        ..Default::default()
    };
    let e = c.plan_checksums(plan).await.unwrap_err();
    assert_eq!(e.code(), Code::FailedPrecondition);
    let resolve = ResolveConflictsRequest {
        job: id,
        decision: ConflictPolicy::Overwrite as i32,
        ..Default::default()
    };
    c.resolve_conflicts(resolve).await.unwrap_err();
    c.pause_job(JobRef { id }).await.unwrap_err();

    // Resume checks again; the source is not even there any more.
    std::fs::remove_dir_all(tmp.path().join("src")).unwrap();
    let again = c.resume_job(JobRef { id }).await.unwrap().into_inner().id;
    let again = ended(&mut c, again).await;
    let counts = |s: &JobStatus| s.check.as_ref().map(|r| (r.ok, r.changed)).unwrap();
    assert_eq!(counts(&again), (2, 1));
    assert_eq!(std::fs::read(folder.join("notes.txt")).unwrap(), b"HELLO");
    let jobs = c.list_jobs(ListJobsRequest {}).await.unwrap().into_inner();
    let ids: Vec<u64> = jobs.jobs.iter().map(|j| j.id).collect();
    assert_eq!(ids, [copy.id, again.id], "the old entry gave way");

    // One the agent stopped in: interrupted, never finished, and the next
    // agent starts it over by itself.
    svc.shutdown(Duration::from_secs(5));
    let jobs_dir = tmp.path().join("state").join("jobs");
    for f in std::fs::read_dir(&jobs_dir).unwrap() {
        let path = f.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let of_check = jobs_dir.join(format!("{}.check.jsonl", name.split('.').next().unwrap()));
        if name.ends_with(".report.json") && of_check.exists() {
            std::fs::remove_file(path).unwrap();
        }
    }
    let (mut c, svc) = agent(tmp.path(), 2).await;
    let jobs = c.list_jobs(ListJobsRequest {}).await.unwrap().into_inner();
    let job = jobs.jobs.iter().find(|j| j.check.is_some()).unwrap();
    assert_eq!(job.state, JobState::Interrupted as i32);
    assert!(job.error.contains("check again from the start"), "{job:?}");
    assert_eq!(counts(job), (0, 0));
    let started = svc.resume_interrupted();
    assert_eq!(started.len(), 1);
    let job = ended(&mut c, started[0]).await;
    assert_eq!(counts(&job), (2, 1));
    assert!(job.log.iter().any(|l| l.text.contains("started over")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_no_list_is_refused_at_once() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, _) = agent(tmp.path(), 1).await;
    let file = |name: &str, data: &[u8]| {
        let path = tmp.path().join(name);
        std::fs::write(&path, data).unwrap();
        text(&path)
    };
    let list = file("l.md5", b"5d41402abc4b2a76b9719d911017c592  f\n");
    for (manifest, folder, why) in [
        ("l.md5".to_owned(), String::new(), "full path"),
        (file("empty.md5", b""), String::new(), "is empty"),
        (
            file("a.txt", b"Dear all,\n"),
            String::new(),
            "not a checksum list",
        ),
        (
            text(&tmp.path().join("gone.md5")),
            String::new(),
            "cannot open",
        ),
        (text(tmp.path()), String::new(), ""),
        (list.clone(), "sub".into(), "full path"),
        (list, text(&tmp.path().join("gone")), "cannot open"),
    ] {
        let request = CheckFilesRequest {
            manifest: manifest.clone(),
            folder,
        };
        let e = c.check_files(request).await.unwrap_err();
        assert!(e.message().contains(why), "{manifest}: {e}");
    }
    let jobs = c.list_jobs(ListJobsRequest {}).await.unwrap().into_inner();
    assert!(jobs.jobs.is_empty());
}
