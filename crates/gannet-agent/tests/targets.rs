//! Copies to several targets at once: every target is a job of its own, one
//! that stops, fails or waits does not keep the others from going on, and
//! what was interrupted continues together.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gannet_agent::AgentService;
use gannet_api::tonic::{Code, Request};
use gannet_api::v1::agent_server::Agent;
use gannet_api::v1::{
    ConflictPolicy, JobRef, JobRefs, JobState, JobStatus, ListJobsRequest, MoreTarget,
    ResolveConflictsRequest, SubmitJobRequest,
};
use gannet_core::sender::{Sender, SenderConfig};

/// A folder for a test, beside this crate: on a disk that is not a RAM disk.
fn temp() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap()
}

fn text(p: &Path) -> String {
    p.display().to_string()
}

/// A folder `reel` with 20 files in `dir`.
fn reel(dir: &Path) -> PathBuf {
    let reel = dir.join("src").join("reel");
    std::fs::create_dir_all(&reel).unwrap();
    for i in 0..20u8 {
        std::fs::write(reel.join(format!("f_{i:03}.dpx")), vec![i; 5_000]).unwrap();
    }
    reel
}

/// Whether `dir` has the 20 files of [`reel`], and no other.
fn complete(dir: &Path) -> bool {
    let whole = |i: u8| {
        let file = dir.join(format!("f_{i:03}.dpx"));
        std::fs::read(file).is_ok_and(|d| d == vec![i; 5_000])
    };
    (0..20).all(whole) && std::fs::read_dir(dir).unwrap().count() == 20
}

/// Another PC that lists the 20 files slowly, `delay` for each: a copy that
/// is sure to run for a while. Returns its address.
fn slow_sender(src: &Path, delay: Duration) -> (String, Arc<Sender>) {
    let mut cfg = SenderConfig {
        scan_delay: delay,
        manifest_batch: 1,
        ..Default::default()
    };
    cfg.exports.insert("src".into(), src.to_path_buf());
    let sender = Sender::new(cfg);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let serving = Arc::clone(&sender);
    std::thread::spawn(move || serving.listen(listener));
    (addr, sender)
}

fn to(dests: &[PathBuf], r: SubmitJobRequest) -> SubmitJobRequest {
    SubmitJobRequest {
        dest: text(&dests[0]),
        more_targets: dests[1..]
            .iter()
            .map(|d| MoreTarget {
                dest: text(d),
                ..Default::default()
            })
            .collect(),
        ..r
    }
}

fn local(source: &Path) -> SubmitJobRequest {
    SubmitJobRequest {
        local_source: text(source),
        ..Default::default()
    }
}

async fn submit(svc: &AgentService, r: SubmitJobRequest) -> Vec<u64> {
    let r = svc.submit_job(Request::new(r)).await.unwrap().into_inner();
    std::iter::once(r.id).chain(r.more).collect()
}

async fn jobs(svc: &AgentService) -> Vec<JobStatus> {
    let list = svc.list_jobs(Request::new(ListJobsRequest {})).await;
    list.unwrap().into_inner().jobs
}

/// Job `id` once it is as `until` says.
async fn when(svc: &AgentService, id: u64, until: impl Fn(&JobStatus) -> bool) -> JobStatus {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let job = jobs(svc).await.into_iter().find(|j| j.id == id);
        let job = job.unwrap_or_else(|| panic!("no job {id}"));
        if until(&job) {
            return job;
        }
        assert!(Instant::now() < deadline, "{job:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn ended(svc: &AgentService, id: u64) -> JobStatus {
    let goes_on = [JobState::Running as i32, JobState::Queued as i32];
    when(svc, id, |j| !goes_on.contains(&j.state)).await
}

async fn stop(svc: AgentService) {
    let wait = Duration::from_secs(20);
    tokio::task::spawn_blocking(move || svc.shutdown(wait))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_is_copied_to_two_targets_as_two_jobs() {
    let tmp = temp();
    let reel = reel(tmp.path());
    let dests = [tmp.path().join("a"), tmp.path().join("b")];
    let svc = AgentService::new(tmp.path().join("state"));
    let r = SubmitJobRequest {
        save_checksums: true,
        ..to(&dests, local(&reel))
    };
    let ids = submit(&svc, r.clone()).await;
    assert_eq!(ids.len(), 2);
    let mut groups = Vec::new();
    for (id, dest) in ids.iter().zip(&dests) {
        let s = ended(&svc, *id).await;
        assert_eq!((s.state, s.verified), (JobState::Done as i32, 20), "{s:?}");
        assert_eq!(s.dest, text(&dest.join("reel")));
        // Each has its own list and report.
        let list = dest.join("reel").join("reel.xxh128");
        assert_eq!(s.checksum_list.unwrap().files, 20);
        std::fs::remove_file(list).unwrap();
        assert!(complete(&dest.join("reel")));
        assert!(Path::new(&s.report_path).exists());
        let request = s.request.unwrap();
        assert_eq!((request.dest, request.more_targets), (text(dest), vec![]));
        groups.push(request.group);
    }
    assert!(
        !groups[0].is_empty() && groups[0] == groups[1],
        "{groups:?}"
    );

    // Once more, with a file gone at one of them: only that one lacks it.
    std::fs::remove_file(dests[1].join("reel/f_003.dpx")).unwrap();
    let again = submit(&svc, to(&dests, local(&reel))).await;
    for (id, copied) in again.into_iter().zip([0, 1]) {
        let s = ended(&svc, id).await;
        assert_eq!((s.verified, s.skipped), (copied, 20 - copied), "{s:?}");
    }
    assert!(complete(&dests[1].join("reel")));
}

/// Pausing one target stops only that one; it continues alone, and so does
/// one that was cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_target_leaves_the_others_and_resumes_alone() {
    let tmp = temp();
    let (from, _sender) = slow_sender(&reel(tmp.path()), Duration::from_millis(50));
    let dests = ["a", "b", "c"].map(|d| tmp.path().join(d));
    let svc = AgentService::new(tmp.path().join("state"));
    let r = SubmitJobRequest {
        from,
        root: "src".into(),
        ..Default::default()
    };
    let ids = submit(&svc, to(&dests, r)).await;
    when(&svc, ids[1], |j| j.files_done >= 2).await;
    let job = |id| Request::new(JobRef { id });
    svc.pause_job(job(ids[1])).await.unwrap();
    svc.cancel_job(job(ids[2])).await.unwrap();
    let paused = ended(&svc, ids[1]).await;
    assert_eq!(paused.state, JobState::Paused as i32, "{paused:?}");
    let cancelled = ended(&svc, ids[2]).await;
    assert_eq!(cancelled.state, JobState::Cancelled as i32, "{cancelled:?}");
    // Known at once, not only when the others are done.
    let a = when(&svc, ids[0], |_| true).await;
    assert_eq!(a.state, JobState::Running as i32, "{a:?}");

    // It goes on while the first still runs.
    let resumed = svc.resume_job(job(ids[1])).await.unwrap().into_inner().id;
    let a = ended(&svc, ids[0]).await;
    assert_eq!((a.state, a.verified), (JobState::Done as i32, 20), "{a:?}");
    let b = ended(&svc, resumed).await;
    assert_eq!(b.state, JobState::Done as i32, "{b:?}");
    assert!(b.skipped >= 2 && b.skipped + b.verified == 20, "{b:?}");
    assert!(complete(&dests[0]) && complete(&dests[1]) && !complete(&dests[2]));
    // Still a target of the same copy.
    assert_eq!(a.request.unwrap().group, b.request.unwrap().group);
}

/// The others go on, and it is copied to later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_target_that_cannot_be_opened_fails_alone() {
    let tmp = temp();
    let reel = reel(tmp.path());
    // A file where the folder should be.
    std::fs::write(tmp.path().join("a"), b"x").unwrap();
    let dests = [tmp.path().join("a"), tmp.path().join("b")];
    let svc = AgentService::new(tmp.path().join("state"));
    let ids = submit(&svc, to(&dests, local(&reel))).await;
    let a = ended(&svc, ids[0]).await;
    assert_eq!(a.state, JobState::Failed as i32, "{a:?}");
    assert!(a.error.contains("cannot create"), "{a:?}");
    assert_eq!(a.retry_in_ms, 0, "nothing to wait for: {a:?}");
    let b = ended(&svc, ids[1]).await;
    assert_eq!((b.state, b.verified), (JobState::Done as i32, 20), "{b:?}");

    // Once the way is free, both given together: one has nothing to do.
    std::fs::remove_file(tmp.path().join("a")).unwrap();
    let both = Request::new(JobRefs { ids });
    let ids = svc.resume_jobs(both).await.unwrap().into_inner().ids;
    for (id, copied) in ids.into_iter().zip([20, 0]) {
        let s = ended(&svc, id).await;
        assert_eq!((s.verified, s.skipped), (copied, 20 - copied), "{s:?}");
    }
    assert!(complete(&dests[0].join("reel")));
}

/// A target without the room that the copy waits for is left out, waits for
/// it, and can be started by hand all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_target_without_room_waits_and_the_others_start() {
    let tmp = temp();
    let reel = reel(tmp.path());
    let dests = [tmp.path().join("a"), tmp.path().join("b")];
    let svc = AgentService::new(tmp.path().join("state"));
    let mut r = to(&dests, local(&reel));
    r.more_targets[0].wait_for_free = u64::MAX / 2;
    let ids = submit(&svc, r).await;
    let b = when(&svc, ids[1], |_| true).await;
    assert_eq!(b.state, JobState::Failed as i32, "{b:?}");
    assert!(b.error.contains("not enough space"), "{b:?}");
    assert!(b.retry_in_ms > 0, "{b:?}");
    assert_eq!(ended(&svc, ids[0]).await.verified, 20);
    // The agent does not try while there is no room.
    tokio::time::sleep(Duration::from_secs(7)).await;
    let b = when(&svc, ids[1], |_| true).await;
    assert!(b.retry_in_ms > 10_000 && b.retries == 0, "{b:?}");
    assert!(!dests[1].exists());

    let resume = Request::new(JobRef { id: ids[1] });
    let id = svc.resume_job(resume).await.unwrap().into_inner().id;
    assert_eq!(ended(&svc, id).await.verified, 20);
}

/// The targets of one copy wait together for their disk. One that is taken
/// out of the queue does not keep the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn targets_wait_together_for_their_disk() {
    let tmp = temp();
    let reel = reel(tmp.path());
    // Large enough to still run while the others are started; sparse.
    let big = tmp.path().join("big.bin");
    let file = std::fs::File::create(&big).unwrap();
    file.set_len(512 << 20).unwrap();
    drop(file);
    let svc = AgentService::new(tmp.path().join("state"));
    let first = submit(&svc, to(&[tmp.path().join("x")], local(&big))).await[0];
    let dests = [tmp.path().join("a"), tmp.path().join("b")];
    let ids = submit(&svc, to(&dests, local(&reel))).await;
    for id in &ids {
        let s = when(&svc, *id, |_| true).await;
        assert_eq!(s.state, JobState::Queued as i32, "{s:?}");
    }
    let job = |id| Request::new(JobRef { id });
    svc.pause_job(job(ids[0])).await.unwrap();
    let a = when(&svc, ids[0], |_| true).await;
    assert_eq!(a.state, JobState::Paused as i32, "{a:?}");
    svc.cancel_job(job(first)).await.unwrap();
    assert_eq!(ended(&svc, ids[1]).await.verified, 20);
    assert!(!dests[0].exists() && complete(&dests[1].join("reel")));
}

/// An agent that stops during a copy to two targets continues both, as one
/// copy; a target that was paused stays so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_agent_continues_all_targets_together() {
    let tmp = temp();
    let (from, sender) = slow_sender(&reel(tmp.path()), Duration::from_millis(60));
    let dests = ["a", "b", "c"].map(|d| tmp.path().join(d));
    let state = tmp.path().join("state");
    let svc = AgentService::new(&state);
    let r = SubmitJobRequest {
        from,
        root: "src".into(),
        ..Default::default()
    };
    let ids = submit(&svc, to(&dests, r)).await;
    when(&svc, ids[2], |j| j.files_done >= 2).await;
    let pause = Request::new(JobRef { id: ids[2] });
    svc.pause_job(pause).await.unwrap();
    ended(&svc, ids[2]).await;
    when(&svc, ids[0], |j| j.files_done >= 4).await;
    stop(svc).await;
    let before = sender.outbound().len();

    let svc = AgentService::new(&state);
    let resumed = svc.resume_interrupted();
    assert_eq!(resumed.len(), 2);
    let mut groups = Vec::new();
    for (id, dest) in resumed.into_iter().zip(&dests) {
        let s = ended(&svc, id).await;
        assert_eq!(s.dest, text(dest), "in the order they were given");
        assert_eq!(s.state, JobState::Done as i32, "{s:?}");
        assert!(s.skipped >= 3 && s.skipped + s.verified == 20, "{s:?}");
        groups.push(s.request.unwrap().group);
    }
    assert_eq!(sender.outbound().len(), before + 1, "read once for both");
    let paused = jobs(&svc).await;
    let paused = paused.iter().find(|j| j.state == JobState::Paused as i32);
    let paused = paused.expect("the paused target is listed").clone();
    groups.push(paused.request.unwrap().group);
    assert!(groups.iter().all(|g| *g == groups[0]), "{groups:?}");
    assert!(complete(&dests[0]) && complete(&dests[1]) && !complete(&dests[2]));

    let resume = Request::new(JobRef { id: paused.id });
    let id = svc.resume_job(resume).await.unwrap().into_inner().id;
    assert_eq!(ended(&svc, id).await.state, JobState::Done as i32);
    assert!(complete(&dests[2]));
}

/// What to do with a file that differs is asked, and decided, per target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicts_are_those_of_one_target() {
    let tmp = temp();
    let reel = reel(tmp.path());
    let dests = [tmp.path().join("a"), tmp.path().join("b")];
    std::fs::create_dir_all(dests[1].join("reel")).unwrap();
    let there = dests[1].join("reel/f_004.dpx");
    std::fs::write(&there, b"mine").unwrap();
    let svc = AgentService::new(tmp.path().join("state"));
    let r = SubmitJobRequest {
        on_conflict: ConflictPolicy::Ask as i32,
        ..to(&dests, local(&reel))
    };
    let ids = submit(&svc, r).await;
    assert!(ended(&svc, ids[0]).await.conflicts.is_empty());
    let b = ended(&svc, ids[1]).await;
    assert_eq!(b.conflicts, ["f_004.dpx"], "{b:?}");
    assert_eq!(std::fs::read(&there).unwrap(), b"mine");
    let decide = ResolveConflictsRequest {
        job: ids[1],
        decision: ConflictPolicy::Overwrite as i32,
        paths: Vec::new(),
    };
    let id = svc.resolve_conflicts(Request::new(decide)).await.unwrap();
    assert_eq!(ended(&svc, id.into_inner().id).await.verified, 1);
    assert!(complete(&dests[1].join("reel")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn targets_in_each_others_way_are_refused() {
    let tmp = temp();
    let reel = reel(tmp.path());
    let svc = AgentService::new(tmp.path().join("state"));
    let a = tmp.path().join("a");
    let same = tmp.path().join("src").join("..").join("a");
    let inside = reel.join("backup");
    let refused = [
        (to(&[a.clone(), same], local(&reel)), "given twice"),
        (to(&[a.clone(), inside], local(&reel)), "is inside"),
    ];
    for (r, why) in refused {
        let e = svc.submit_job(Request::new(r)).await.unwrap_err();
        assert_eq!(e.code(), Code::InvalidArgument, "{e:?}");
        assert!(e.message().contains(why), "{e:?}");
    }
    assert!(jobs(&svc).await.is_empty());
    // Two folders of one disk are fine, as is one inside the other.
    let ids = submit(&svc, to(&[a.clone(), a.join("second")], local(&reel))).await;
    for id in &ids {
        assert_eq!(ended(&svc, *id).await.verified, 20);
    }
    // Two copies are not one.
    let other = submit(&svc, to(&[tmp.path().join("c")], local(&reel))).await;
    ended(&svc, other[0]).await;
    let both = JobRefs {
        ids: vec![ids[0], other[0]],
    };
    let e = svc.resume_jobs(Request::new(both)).await.unwrap_err();
    assert_eq!(e.code(), Code::InvalidArgument, "{e:?}");
}

/// When the PC that is copied from goes away, all targets wait for it and go
/// on together.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_targets_try_again_together_once_the_sender_is_back() {
    let tmp = temp();
    let reel = reel(tmp.path());
    // Nobody listens there yet.
    let addr = {
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        free.local_addr().unwrap()
    };
    let dests = [tmp.path().join("a"), tmp.path().join("b")];
    let svc = AgentService::new(tmp.path().join("state"));
    let r = SubmitJobRequest {
        from: addr.to_string(),
        root: "src".into(),
        ..Default::default()
    };
    for id in submit(&svc, to(&dests, r)).await {
        let s = ended(&svc, id).await;
        assert_eq!(s.state, JobState::Failed as i32, "{s:?}");
        assert!(s.retry_in_ms > 0, "{s:?}");
    }
    let mut cfg = SenderConfig::default();
    cfg.exports.insert("src".into(), reel);
    let sender = Sender::new(cfg);
    let serving = Arc::clone(&sender);
    let listener = TcpListener::bind(addr).unwrap();
    std::thread::spawn(move || serving.listen(listener));
    let deadline = Instant::now() + Duration::from_secs(30);
    while !(complete_if_there(&dests[0]) && complete_if_there(&dests[1])) {
        assert!(Instant::now() < deadline, "{:?}", jobs(&svc).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        jobs(&svc).await.len(),
        2,
        "the tries replace the first jobs"
    );
    assert_eq!(sender.outbound().len(), 1, "read once for both");
}

fn complete_if_there(dir: &Path) -> bool {
    dir.exists() && complete(dir)
}

fn moving(dests: &[PathBuf], source: &Path) -> SubmitJobRequest {
    SubmitJobRequest {
        move_from_all: true,
        ..to(dests, local(source))
    }
}

/// How the job says its move stands: it waits for others, it was left out.
fn stands(s: &JobStatus) -> (bool, bool) {
    let m = s.move_state.expect("it is a move to several targets");
    (m.waits, m.left_out)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_to_two_targets_deletes_the_originals_once() {
    let tmp = temp();
    let reel = reel(tmp.path());
    let dests = [tmp.path().join("a"), tmp.path().join("b")];
    let svc = AgentService::new(tmp.path().join("state"));
    let mut moved = 0;
    for id in submit(&svc, moving(&dests, &reel)).await {
        let s = ended(&svc, id).await;
        assert_eq!((s.state, s.verified), (JobState::Done as i32, 20), "{s:?}");
        assert!(s.not_moved.is_empty(), "{s:?}");
        moved += s.moved;
    }
    assert_eq!(moved, 20);
    assert!(!reel.exists());
    assert!(dests.iter().all(|d| complete(&d.join("reel"))));
}

/// While one target failed, all originals stay, also after a restart; they
/// go once it has its copies.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_waits_for_a_failed_target_also_after_a_restart() {
    let tmp = temp();
    let reel = reel(tmp.path());
    std::fs::write(tmp.path().join("b"), b"in the way").unwrap();
    let dests = [tmp.path().join("a"), tmp.path().join("b")];
    let state = tmp.path().join("state");
    let svc = AgentService::new(&state);
    let ids = submit(&svc, moving(&dests, &reel)).await;
    let a = ended(&svc, ids[0]).await;
    assert_eq!((a.state, a.moved), (JobState::Done as i32, 0), "{a:?}");
    assert!(stands(&a).0, "{a:?}");
    let b = ended(&svc, ids[1]).await;
    assert_eq!((b.state, stands(&b).0), (JobState::Failed as i32, false));
    assert!(complete(&reel));
    // Trying again without a change changes nothing.
    let resume = |id| Request::new(JobRef { id });
    let again = svc.resume_job(resume(b.id)).await.unwrap().into_inner().id;
    ended(&svc, again).await;
    assert!(complete(&reel));
    stop(svc).await;

    let svc = AgentService::new(&state);
    let list = jobs(&svc).await;
    let find = |d: &Path| list.iter().find(|j| Path::new(&j.dest).starts_with(d));
    assert!(stands(find(&dests[0]).unwrap()).0);
    let b = find(&dests[1]).unwrap().id;
    std::fs::remove_file(&dests[1]).unwrap();
    let b = svc.resume_job(resume(b)).await.unwrap().into_inner().id;
    let b = ended(&svc, b).await;
    assert_eq!((b.state, b.moved), (JobState::Done as i32, 20), "{b:?}");
    assert!(!reel.exists());
    assert!(dests.iter().all(|d| complete(&d.join("reel"))));
    assert!(jobs(&svc).await.iter().all(|j| !stands(j).0));
}

/// A target that was paused, or that lacks room, keeps the originals until
/// the user leaves it out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_goes_on_without_a_target_only_when_told() {
    let tmp = temp();
    let reel = reel(tmp.path());
    let dests = ["a", "b", "c"].map(|d| tmp.path().join(d));
    let svc = AgentService::new(tmp.path().join("state"));
    let mut r = moving(&dests, &reel);
    r.more_targets[0].wait_for_free = u64::MAX / 2;
    r.more_targets[1].wait_for_free = u64::MAX / 2;
    let ids = submit(&svc, r).await;
    let a = ended(&svc, ids[0]).await;
    assert!(stands(&a).0 && complete(&reel), "{a:?}");
    let leave = |id| svc.leave_out_target(Request::new(JobRef { id }));
    // The one that has its copy can't be left out, nor can an unknown job.
    leave(ids[0]).await.unwrap_err();
    leave(999).await.unwrap_err();
    let first = leave(ids[1]).await.unwrap().into_inner();
    assert_eq!((first.waits, first.moved), (true, 0));
    assert!(complete(&reel), "one is still missing");
    let b = when(&svc, ids[1], |_| true).await;
    assert_eq!((stands(&b).1, b.retry_in_ms), (true, 0), "{b:?}");
    let second = leave(ids[2]).await.unwrap().into_inner();
    assert_eq!((second.waits, second.moved), (false, 20), "{second:?}");
    assert!(!reel.exists() && complete(&dests[0].join("reel")));
    let c = when(&svc, ids[2], |_| true).await;
    assert_eq!(c.moved, 20, "{c:?}");
    leave(ids[2]).await.unwrap_err();
}

/// A paused target keeps the originals. Resumed after it was left out, it
/// counts again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_target_that_is_resumed_counts_again() {
    let tmp = temp();
    let reel = reel(tmp.path());
    // Keeps the disk busy, so that the move waits in the queue.
    let big = tmp.path().join("big.bin");
    let file = std::fs::File::create(&big).unwrap();
    file.set_len(512 << 20).unwrap();
    drop(file);
    let dests = ["a", "b"].map(|d| tmp.path().join(d));
    let svc = AgentService::new(tmp.path().join("state"));
    let first = submit(&svc, to(&[tmp.path().join("x")], local(&big))).await[0];
    let ids = submit(&svc, moving(&dests, &reel)).await;
    let job = |id| Request::new(JobRef { id });
    svc.leave_out_target(job(ids[1])).await.unwrap_err();
    svc.pause_job(job(ids[1])).await.unwrap();
    // Left out before the other one is done, and then taken in again.
    let left = svc.leave_out_target(job(ids[1])).await.unwrap();
    assert!(left.into_inner().waits);
    // Nobody is left who would have a copy.
    svc.pause_job(job(ids[0])).await.unwrap();
    svc.leave_out_target(job(ids[0])).await.unwrap_err();
    let b = svc.resume_job(job(ids[1])).await.unwrap().into_inner().id;
    svc.cancel_job(job(first)).await.unwrap();
    let b = ended(&svc, b).await;
    assert_eq!((b.verified, stands(&b)), (20, (true, false)), "{b:?}");
    assert!(complete(&reel));
    let a = svc.resume_job(job(ids[0])).await.unwrap().into_inner().id;
    assert_eq!(ended(&svc, a).await.moved, 20);
    assert!(!reel.exists());
    assert!(dests.iter().all(|d| complete(&d.join("reel"))));
}

/// A file that waits for a decision at one target keeps all originals.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_waits_for_a_decision() {
    let tmp = temp();
    let reel = reel(tmp.path());
    let dests = [tmp.path().join("a"), tmp.path().join("b")];
    std::fs::create_dir_all(dests[1].join("reel")).unwrap();
    std::fs::write(dests[1].join("reel/f_004.dpx"), b"mine").unwrap();
    let svc = AgentService::new(tmp.path().join("state"));
    let r = SubmitJobRequest {
        on_conflict: ConflictPolicy::Ask as i32,
        ..moving(&dests, &reel)
    };
    let ids = submit(&svc, r).await;
    assert!(stands(&ended(&svc, ids[0]).await).0);
    assert_eq!(ended(&svc, ids[1]).await.conflicts, ["f_004.dpx"]);
    assert!(complete(&reel));
    let decide = ResolveConflictsRequest {
        job: ids[1],
        decision: ConflictPolicy::Overwrite as i32,
        paths: Vec::new(),
    };
    let id = svc.resolve_conflicts(Request::new(decide)).await.unwrap();
    assert_eq!(ended(&svc, id.into_inner().id).await.moved, 20);
    assert!(!reel.exists() && complete(&dests[1].join("reel")));
}

/// If it is not known any more which targets there are, nothing is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_without_its_list_of_targets_is_not_continued() {
    let tmp = temp();
    let reel = reel(tmp.path());
    std::fs::write(tmp.path().join("b"), b"in the way").unwrap();
    let dests = [tmp.path().join("a"), tmp.path().join("b")];
    let state = tmp.path().join("state");
    let svc = AgentService::new(&state);
    let ids = submit(&svc, moving(&dests, &reel)).await;
    for id in &ids {
        ended(&svc, *id).await;
    }
    stop(svc).await;
    std::fs::remove_file(&dests[1]).unwrap();
    let lists = std::fs::read_dir(state.join("jobs")).unwrap();
    let lists = lists.map(|e| e.unwrap().path());
    let lists: Vec<_> = lists.filter(|p| text(p).ends_with(".move.json")).collect();
    assert_eq!(lists.len(), 1);
    std::fs::remove_file(&lists[0]).unwrap();
    let svc = AgentService::new(&state);
    for id in [1, 2] {
        let e = svc.resume_job(Request::new(JobRef { id })).await;
        assert_eq!(e.unwrap_err().code(), Code::FailedPrecondition);
    }
    assert!(complete(&reel));
}
