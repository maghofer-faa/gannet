//! Save checksums through the local API: of finished copies of this run and
//! of earlier ones, also read files that were there before, and refused
//! where there is no complete copy.

use std::path::Path;
use std::time::Duration;

use gannet_agent::AgentService;
use gannet_api::Endpoint;
use gannet_api::tonic::transport::Channel;
use gannet_api::tonic::{Code, Status};
use gannet_api::v1::agent_client::AgentClient;
use gannet_api::v1::{
    ConflictPolicy, JobRef, JobState, JobStatus, ListJobsRequest, PlanChecksumsRequest,
    SaveChecksumsRequest, SavedChecksums, SubmitJobRequest,
};
use tokio_stream::StreamExt;

/// An agent on `dir`'s state; `n` tells several on the same one apart.
async fn agent(dir: &Path, n: u32) -> AgentClient<Channel> {
    let ep = if cfg!(windows) {
        let name = dir.file_name().unwrap().to_string_lossy();
        let pid = std::process::id();
        Endpoint(format!(r"\\.\pipe\gannet-sums-test-{pid}-{name}-{n}").into())
    } else {
        Endpoint(dir.join(format!("api{n}.sock")))
    };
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

async fn run(c: &mut AgentClient<Channel>, r: SubmitJobRequest) -> JobStatus {
    let id = c.submit_job(r).await.unwrap().into_inner().id;
    let mut stream = c.watch_job(JobRef { id }).await.unwrap().into_inner();
    let mut last = None;
    while let Some(s) = stream.next().await {
        last = Some(s.unwrap());
    }
    last.unwrap()
}

async fn save(
    c: &mut AgentClient<Channel>,
    job: u64,
    path: &str,
) -> Result<SavedChecksums, Status> {
    let request = SaveChecksumsRequest {
        job,
        path: path.into(),
        ..Default::default()
    };
    let mut stream = c.save_checksums(request).await?.into_inner();
    let mut last = None;
    while let Some(u) = stream.next().await {
        last = Some(u?);
    }
    let last = last.unwrap();
    assert_eq!(last.files_done, last.files_total);
    assert_eq!(last.bytes_read, last.bytes_to_read);
    Ok(last.saved.expect("the last message says what was saved"))
}

fn text(p: &Path) -> String {
    p.display().to_string()
}

fn xxh128(data: &[u8]) -> String {
    format!("{:032x}", xxhash_rust::xxh3::xxh3_128(data))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_copys_checksums_are_saved_also_after_a_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let reel = tmp.path().join("src").join("Reel_014");
    std::fs::create_dir_all(reel.join("Clips")).unwrap();
    std::fs::write(reel.join("Clips/a ö.mov"), vec![1; 70_000]).unwrap();
    std::fs::write(reel.join("notes.txt"), b"hello").unwrap();
    let dest = tmp.path().join("Archive");
    let mut c = agent(tmp.path(), 1).await;
    let request = SubmitJobRequest {
        local_source: text(&reel),
        dest: text(&dest),
        ..Default::default()
    };
    let s = run(&mut c, request.clone()).await;

    let plan = c
        .plan_checksums(PlanChecksumsRequest {
            job: s.id,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    let landed = dest.join("Reel_014");
    assert!(
        Path::new(&plan.path).ends_with("Archive/Reel_014/Reel_014.xxh128"),
        "{plan:?}"
    );
    let saved = save(&mut c, s.id, "").await.unwrap();
    assert_eq!(
        (saved.path.clone(), saved.base.clone()),
        (plan.path, plan.base)
    );
    assert_eq!((saved.files, saved.files_read, saved.left_out), (2, 0, 0));
    let list = std::fs::read_to_string(landed.join("Reel_014.xxh128")).unwrap();
    let expected = format!(
        "{}  Clips/a ö.mov\n{}  notes.txt\n",
        xxh128(&[1; 70_000]),
        xxh128(b"hello")
    );
    assert_eq!(list, expected);
    let e = save(&mut c, s.id, &saved.path).await.unwrap_err();
    assert_eq!(e.code(), Code::AlreadyExists, "{e:?}");
    let e = save(&mut c, s.id, "rel.xxh128").await.unwrap_err();
    assert_eq!(e.code(), Code::InvalidArgument, "{e:?}");

    // The same copy once more: the later run has the journal now.
    let again = run(&mut c, request).await;
    let e = save(&mut c, s.id, "").await.unwrap_err();
    assert_eq!(e.code(), Code::FailedPrecondition, "{e:?}");
    assert_eq!(save(&mut c, again.id, "").await.unwrap().files, 2);

    // Another run of the agent knows the copy from its report.
    let mut c = agent(tmp.path(), 2).await;
    let jobs = c.list_jobs(ListJobsRequest {}).await.unwrap().into_inner();
    let elsewhere = tmp.path().join("sums.xxh128");
    std::fs::write(landed.join("notes.txt"), b"other text").unwrap();
    let saved = save(&mut c, jobs.jobs[0].id, &text(&elsewhere))
        .await
        .unwrap();
    assert_eq!((saved.files, saved.left_out), (1, 1));
    assert_eq!(saved.left_out_files[0].path, "notes.txt");
    assert_eq!(
        std::fs::read_to_string(&elsewhere).unwrap(),
        format!("{}  Archive/Reel_014/Clips/a ö.mov\n", xxh128(&[1; 70_000]))
    );
}

/// What was there before the copy: identical files are read for the list,
/// one that differs and was kept is not in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_that_were_there_are_read_and_kept_ones_left_out() {
    let tmp = tempfile::tempdir().unwrap();
    let reel = tmp.path().join("Reel");
    let there = tmp.path().join("Archive").join("Reel");
    for (dir, kept) in [(&reel, "new"), (&there, "older one")] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("same.mov"), vec![5; 5000]).unwrap();
        std::fs::write(dir.join("kept.txt"), kept).unwrap();
    }
    std::fs::write(reel.join("copied.mov"), vec![6; 5000]).unwrap();
    let mut c = agent(tmp.path(), 1).await;
    let s = run(
        &mut c,
        SubmitJobRequest {
            local_source: text(&reel),
            dest: text(&tmp.path().join("Archive")),
            on_conflict: ConflictPolicy::Skip as i32,
            ..Default::default()
        },
    )
    .await;
    assert_eq!((s.verified, s.identical, s.kept.len()), (1, 1, 1), "{s:?}");
    let saved = save(&mut c, s.id, "").await.unwrap();
    assert_eq!((saved.files, saved.files_read, saved.left_out), (2, 1, 1));
    assert_eq!(saved.left_out_files[0].path, "kept.txt");
    let list = std::fs::read_to_string(&saved.path).unwrap();
    assert!(list.contains(&format!("{}  same.mov\n", xxh128(&[5; 5000]))));
    assert!(!list.contains("kept.txt"), "{list}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_did_not_finish_has_no_checksums_to_save() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("a.mov"), b"x").unwrap();
    // The target can't be made: a file is in its place.
    std::fs::write(tmp.path().join("taken"), b"x").unwrap();
    let mut c = agent(tmp.path(), 1).await;
    let s = run(
        &mut c,
        SubmitJobRequest {
            local_source: text(&tmp.path().join("a.mov")),
            dest: text(&tmp.path().join("taken").join("dst")),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(s.state, JobState::Failed as i32, "{s:?}");
    let e = save(&mut c, s.id, "").await.unwrap_err();
    assert_eq!(e.code(), Code::FailedPrecondition, "{e:?}");
    let e = save(&mut c, 999, "").await.unwrap_err();
    assert_eq!(e.code(), Code::NotFound, "{e:?}");
}
