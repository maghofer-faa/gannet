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

/// Names and contents of the lists in `dir`.
fn lists(dir: &Path) -> Vec<(String, String)> {
    let mut found: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_name().to_string_lossy().contains(".xxh128"))
        .map(|e| {
            (
                e.file_name().into_string().unwrap(),
                std::fs::read_to_string(e.path()).unwrap(),
            )
        })
        .collect();
    found.sort();
    found
}

/// The list is saved at the end by itself; the same one is not saved twice,
/// and another one that is there is left alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_saves_its_list_by_itself() {
    let tmp = tempfile::tempdir().unwrap();
    let reel = tmp.path().join("Reel");
    std::fs::create_dir_all(&reel).unwrap();
    std::fs::write(reel.join("a.mov"), vec![1; 5000]).unwrap();
    std::fs::write(reel.join("b.mov"), vec![2; 5000]).unwrap();
    let landed = tmp.path().join("Archive").join("Reel");
    std::fs::create_dir_all(&landed).unwrap();
    let old = "00000000000000000000000000000000  z.mov\n";
    std::fs::write(landed.join("Reel.xxh128"), old).unwrap();
    let mut c = agent(tmp.path(), 1).await;
    let request = SubmitJobRequest {
        local_source: text(&reel),
        dest: text(&tmp.path().join("Archive")),
        save_checksums: true,
        ..Default::default()
    };
    let s = run(&mut c, request.clone()).await;
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    let list = s.checksum_list.clone().unwrap();
    assert!(list.path.ends_with("Reel (2).xxh128"), "{list:?}");
    assert_eq!(
        (list.saving, list.files, list.files_read, list.was_there),
        (false, 2, 0, false)
    );
    let ours = format!(
        "{}  a.mov\n{}  b.mov\n",
        xxh128(&[1; 5000]),
        xxh128(&[2; 5000])
    );
    let both = vec![
        ("Reel (2).xxh128".to_owned(), ours),
        ("Reel.xxh128".to_owned(), old.to_owned()),
    ];
    assert_eq!(lists(&landed), both);

    // Once more: nothing changed, so there is no third list.
    let again = run(&mut c, request.clone()).await;
    let list = again.checksum_list.unwrap();
    assert!(list.was_there && list.path.ends_with("Reel (2).xxh128"));
    assert_eq!(lists(&landed), both);

    // The next run of the agent knows about it.
    let mut c = agent(tmp.path(), 2).await;
    let jobs = c.list_jobs(ListJobsRequest {}).await.unwrap().into_inner();
    let list = jobs.jobs[0].checksum_list.clone().unwrap();
    assert!(list.was_there && list.files == 2, "{list:?}");

    // Not asked for, not saved.
    let s = run(
        &mut c,
        SubmitJobRequest {
            save_checksums: false,
            dest: text(&tmp.path().join("Plain")),
            ..request
        },
    )
    .await;
    assert_eq!(s.checksum_list, None);
    assert_eq!(lists(&tmp.path().join("Plain").join("Reel")), []);
}

/// A list saved by itself has the files that were there before, not those
/// kept as they were, and a move deletes only after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_saves_its_list_and_reads_what_was_there() {
    let tmp = tempfile::tempdir().unwrap();
    let reel = tmp.path().join("Reel");
    let there = tmp.path().join("Archive").join("Reel");
    for (dir, kept) in [(&reel, "new"), (&there, "older one")] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("same.mov"), vec![5; 5000]).unwrap();
        std::fs::write(dir.join("kept.txt"), kept).unwrap();
    }
    std::fs::write(reel.join("moved.mov"), vec![6; 5000]).unwrap();
    let mut c = agent(tmp.path(), 1).await;
    let s = run(
        &mut c,
        SubmitJobRequest {
            local_source: text(&reel),
            dest: text(&tmp.path().join("Archive")),
            on_conflict: ConflictPolicy::Skip as i32,
            save_checksums: true,
            r#move: true,
            ..Default::default()
        },
    )
    .await;
    let list = s.checksum_list.clone().unwrap();
    assert_eq!((list.files, list.files_read, list.left_out), (2, 1, 1));
    let text = &lists(&there)[0].1;
    assert!(text.contains("same.mov") && text.contains("moved.mov"));
    assert!(!text.contains("kept.txt"), "{text}");
    assert_eq!(s.moved, 1);
    assert!(!reel.join("moved.mov").exists());
    let at = |what: &str| s.log.iter().position(|l| l.text.contains(what));
    assert!(at("Checksum list saved") < at("originals deleted"));
    assert!(at("Not in the checksum list: kept.txt").is_some());
}

/// While files wait for a decision there is no list yet; the run that
/// carries it out saves it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_waits_for_a_decision() {
    let tmp = tempfile::tempdir().unwrap();
    let reel = tmp.path().join("Reel");
    let there = tmp.path().join("Archive").join("Reel");
    for (dir, data) in [(&reel, "new"), (&there, "older one")] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("a.txt"), data).unwrap();
    }
    std::fs::write(reel.join("b.txt"), "b").unwrap();
    let mut c = agent(tmp.path(), 1).await;
    let s = run(
        &mut c,
        SubmitJobRequest {
            local_source: text(&reel),
            dest: text(&tmp.path().join("Archive")),
            on_conflict: ConflictPolicy::Ask as i32,
            save_checksums: true,
            ..Default::default()
        },
    )
    .await;
    assert_eq!((s.conflicts.len(), s.checksum_list), (1, None));
    assert_eq!(lists(&there), []);
    let id = c
        .resolve_conflicts(gannet_api::v1::ResolveConflictsRequest {
            job: s.id,
            decision: ConflictPolicy::Overwrite as i32,
            paths: vec![],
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
    assert_eq!(last.unwrap().checksum_list.unwrap().files, 2);
    assert_eq!(lists(&there).len(), 1);
}

/// A copy whose list can't be written is complete all the same. (The name
/// of the folder is so long that the list's is too long.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_that_cannot_be_written_is_only_a_warning() {
    let tmp = tempfile::tempdir().unwrap();
    let reel = tmp.path().join("r".repeat(251));
    std::fs::create_dir_all(&reel).unwrap();
    // One file alone would give the list its own name.
    for name in ["a.mov", "b.mov"] {
        std::fs::write(reel.join(name), b"x").unwrap();
    }
    let mut c = agent(tmp.path(), 1).await;
    let s = run(
        &mut c,
        SubmitJobRequest {
            local_source: text(&reel),
            dest: text(&tmp.path().join("in")),
            save_checksums: true,
            ..Default::default()
        },
    )
    .await;
    assert_eq!((s.state, s.verified), (JobState::Done as i32, 2), "{s:?}");
    assert!(s.failed.is_empty() && s.error.is_empty(), "{s:?}");
    assert!(!s.checksum_list.unwrap().error.is_empty());
    assert!(s.log.iter().any(|l| l.level == "warn"));
}
