//! Sending a folder from one agent to another through their local APIs:
//! the offer, accepting it (a normal, verified copy), declining it, and
//! the receive folder setting.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gannet_agent::AgentService;
use gannet_agent::drops::{DropRequests, Drops};
use gannet_agent::identity::Identity;
use gannet_agent::trust::{PairingRequests, Trust};
use gannet_api::Endpoint;
use gannet_api::tonic::Code;
use gannet_api::tonic::transport::Channel;
use gannet_api::v1::agent_client::AgentClient;
use gannet_api::v1::{
    AcceptOfferRequest, AgentSettings, CopyEnd, DropList, DropState, Filter, GetAgentInfoRequest,
    IncomingOffer, JobRef, JobState, ListDropsRequest, ListOutboundRequest, OfferRef, OfferState,
    SendDropRequest, SentDrop,
};
use gannet_core::sender::{Sender, SenderConfig};

fn endpoint(dir: &Path) -> Endpoint {
    if cfg!(windows) {
        Endpoint(
            format!(
                r"\\.\pipe\gannet-drops-test-{}-{}-{}",
                std::process::id(),
                dir.parent().unwrap().file_name().unwrap().to_string_lossy(),
                dir.file_name().unwrap().to_string_lossy()
            )
            .into(),
        )
    } else {
        Endpoint(dir.join("api.sock"))
    }
}

/// One agent as `gannet-agent` sets it up, visible on a free port, with
/// its receive folder under `dir`.
async fn agent(dir: &Path) -> (AgentClient<Channel>, String) {
    let state = dir.join("state");
    let identity = Arc::new(Identity::load_or_create(&state).unwrap());
    let trust = Trust::load(&state, Some(identity.signing_key())).unwrap();
    let drops = Drops::load(&state, Some(identity.signing_key()));
    let sender = Sender::new(SenderConfig {
        key: Some(identity.signing_key()),
        pairing: Some(Arc::new(PairingRequests(Arc::clone(&trust)))),
        drops: Some(Arc::new(DropRequests(Arc::clone(&drops)))),
        ..Default::default()
    });
    let svc = AgentService::builder(&state)
        .identity(identity)
        .trust(trust)
        .drops(drops)
        .sender(sender, String::new())
        .build();
    let listen = svc.start_listening("127.0.0.1:0").unwrap();
    let ep = endpoint(dir);
    let server_ep = ep.clone();
    tokio::spawn(async move { gannet_api::serve(&server_ep, svc, std::future::pending()).await });
    let mut client = None;
    for _ in 0..200 {
        if let Ok(c) = gannet_api::connect(&ep).await {
            client = Some(c);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut client = client.expect("agent came up");
    client
        .update_settings(AgentSettings {
            listen: listen.clone(),
            receive_folder: dir.join("incoming").display().to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    (client, listen)
}

async fn drops(c: &mut AgentClient<Channel>) -> DropList {
    c.list_drops(ListDropsRequest {})
        .await
        .unwrap()
        .into_inner()
}

async fn wait_offer(c: &mut AgentClient<Channel>) -> IncomingOffer {
    for _ in 0..500 {
        if let Some(o) = drops(c).await.offers.into_iter().next() {
            return o;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no offer arrived");
}

async fn wait_sent(c: &mut AgentClient<Channel>, until: impl Fn(&SentDrop) -> bool) -> SentDrop {
    let mut last = None;
    for _ in 0..500 {
        if let Some(d) = drops(c).await.sent.into_iter().next() {
            if until(&d) {
                return d;
            }
            last = Some(d);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the drop did not get there: {last:?}");
}

async fn wait_job(c: &mut AgentClient<Channel>, id: u64) {
    let mut watch = c.watch_job(JobRef { id }).await.unwrap().into_inner();
    let mut last = None;
    while let Some(s) = watch.message().await.unwrap() {
        last = Some(s);
    }
    let s = last.unwrap();
    assert_eq!(s.state, JobState::Done as i32, "{s:?}");
    assert!(s.failed.is_empty(), "{:?}", s.failed);
}

/// Wait until the other PC has told how each copy it made from `c` ended,
/// and how many files failed.
async fn ends(c: &mut AgentClient<Channel>, want: &[(CopyEnd, u64)]) {
    let mut got = Vec::new();
    for _ in 0..200 {
        let list = c.list_outbound(ListOutboundRequest {}).await.unwrap();
        let list = list.into_inner().outbound;
        assert!(list.iter().all(|o| o.tells_end), "{list:?}");
        got = list.iter().map(|o| (o.end(), o.files_bad)).collect();
        if got == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{got:?} is not {want:?}");
}

async fn fingerprint(c: &mut AgentClient<Channel>) -> String {
    c.get_agent_info(GetAgentInfoRequest {})
        .await
        .unwrap()
        .into_inner()
        .fingerprint
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_sent_to_another_pc_lands_in_its_receive_folder() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (a_dir, b_dir) = (tmp.path().join("a"), tmp.path().join("b"));
    let (mut a, _) = agent(&a_dir).await;
    let (mut b, b_addr) = agent(&b_dir).await;
    let b_fp = fingerprint(&mut b).await;
    let a_fp = fingerprint(&mut a).await;

    let reel = a_dir.join("reel1");
    std::fs::create_dir_all(reel.join("sub")).unwrap();
    std::fs::write(reel.join("a.dpx"), vec![7u8; 10_000]).unwrap();
    std::fs::write(reel.join("sub").join("b.dpx"), b"bee").unwrap();

    let started = a
        .send_drop(SendDropRequest {
            path: reel.display().to_string(),
            address: b_addr.clone(),
            fingerprint: b_fp.clone(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(started.item, "reel1");
    assert_eq!(started.state, DropState::DropPreparing as i32);

    // B sees the offer with what comes.
    let o = wait_offer(&mut b).await;
    assert_eq!(o.state, OfferState::OfferWaiting as i32);
    assert_eq!(
        (o.item.as_str(), o.dir, o.files, o.bytes),
        ("reel1", true, 2, 10_003)
    );
    assert_eq!(o.fingerprint, a_fp);
    let name = o.name.clone();
    assert!(!o.trusted);
    let want = b_dir.join("incoming").join(&name).join("reel1");
    assert_eq!(Path::new(&o.dest), want);
    let sent = wait_sent(&mut a, |d| d.state == DropState::DropOffered as i32).await;
    assert_eq!((sent.files, sent.bytes), (2, 10_003));

    // Accepting copies it like any job; A hears it was copied.
    let job = b
        .accept_offer(AcceptOfferRequest {
            id: o.id,
            dest: String::new(),
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    wait_job(&mut b, job).await;
    assert_eq!(
        std::fs::read(want.join("sub").join("b.dpx")).unwrap(),
        b"bee"
    );
    assert_eq!(std::fs::read(want.join("a.dpx")).unwrap().len(), 10_000);
    let done = wait_sent(&mut a, |d| d.state == DropState::DropDone as i32).await;
    assert_eq!(done.token, started.token);
    let o = drops(&mut b).await.offers.remove(0);
    assert_eq!(o.state, OfferState::OfferAccepted as i32);
    assert_eq!(o.job, job);

    ends(&mut a, &[(CopyEnd::CopyDone, 0)]).await;

    // A copied drop cannot be opened again.
    let again = b
        .submit_job(gannet_api::v1::SubmitJobRequest {
            from: o.address.clone(),
            root: format!("drop/{}", started.token),
            dest: b_dir.join("again").display().to_string(),
            expect_fingerprint: a_fp,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    let mut watch = b
        .watch_job(JobRef { id: again })
        .await
        .unwrap()
        .into_inner();
    let mut last = None;
    while let Some(s) = watch.message().await.unwrap() {
        last = Some(s);
    }
    let last = last.unwrap();
    assert_eq!(last.state, JobState::Failed as i32);
    assert!(last.error.contains("no longer offers"), "{}", last.error);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_declined_offer_is_reported_to_the_sending_pc() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (a_dir, b_dir) = (tmp.path().join("a"), tmp.path().join("b"));
    let (mut a, _) = agent(&a_dir).await;
    let (mut b, b_addr) = agent(&b_dir).await;
    let file = a_dir.join("notes.txt");
    std::fs::write(&file, b"hi").unwrap();
    // By address only: the sending PC asks who is there first.
    a.send_drop(SendDropRequest {
        path: file.display().to_string(),
        address: b_addr,
        fingerprint: String::new(),
        ..Default::default()
    })
    .await
    .unwrap();
    let o = wait_offer(&mut b).await;
    assert!(!o.dir);
    // A file goes straight into the sending PC's folder.
    assert_eq!(Path::new(&o.dest), b_dir.join("incoming").join(&o.name));
    b.decline_offer(OfferRef { id: o.id }).await.unwrap();
    wait_sent(&mut a, |d| d.state == DropState::DropDeclined as i32).await;
    // Answered once only.
    let e = b
        .accept_offer(AcceptOfferRequest {
            id: o.id,
            dest: String::new(),
        })
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::FailedPrecondition);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asking_every_time_needs_a_folder_and_an_invisible_pc_cannot_send() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (a_dir, b_dir) = (tmp.path().join("a"), tmp.path().join("b"));
    let (mut a, a_addr) = agent(&a_dir).await;
    let (mut b, b_addr) = agent(&b_dir).await;
    b.update_settings(AgentSettings {
        listen: b_addr.clone(),
        ask_receive_folder: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let file = a_dir.join("notes.txt");
    std::fs::write(&file, b"hi").unwrap();
    a.send_drop(SendDropRequest {
        path: file.display().to_string(),
        address: b_addr.clone(),
        fingerprint: String::new(),
        ..Default::default()
    })
    .await
    .unwrap();
    let o = wait_offer(&mut b).await;
    assert!(o.dest.is_empty(), "no default when asking: {}", o.dest);
    let e = b
        .accept_offer(AcceptOfferRequest {
            id: o.id,
            dest: String::new(),
        })
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::InvalidArgument);
    let dest = b_dir.join("chosen");
    let job = b
        .accept_offer(AcceptOfferRequest {
            id: o.id,
            dest: dest.display().to_string(),
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    wait_job(&mut b, job).await;
    assert_eq!(std::fs::read(dest.join("notes.txt")).unwrap(), b"hi");

    // Not visible: the other PC could not copy from it.
    a.update_settings(AgentSettings::default()).await.unwrap();
    let e = a
        .send_drop(SendDropRequest {
            path: file.display().to_string(),
            address: b_addr,
            fingerprint: String::new(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::FailedPrecondition, "{e:?}");
    let _ = a_addr;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_offer_whose_copy_failed_can_be_accepted_again() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (a_dir, b_dir) = (tmp.path().join("a"), tmp.path().join("b"));
    let (mut a, a_addr) = agent(&a_dir).await;
    let (mut b, b_addr) = agent(&b_dir).await;
    let file = a_dir.join("notes.txt");
    std::fs::write(&file, b"hi").unwrap();
    a.send_drop(SendDropRequest {
        path: file.display().to_string(),
        address: b_addr,
        fingerprint: String::new(),
        ..Default::default()
    })
    .await
    .unwrap();
    let o = wait_offer(&mut b).await;

    // The sending PC cannot be reached (as behind a firewall): the copy
    // fails and says why, and the offer waits again.
    a.update_settings(AgentSettings::default()).await.unwrap();
    let job = b
        .accept_offer(AcceptOfferRequest {
            id: o.id,
            dest: String::new(),
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    let mut watch = b.watch_job(JobRef { id: job }).await.unwrap().into_inner();
    let mut last = None;
    while let Some(s) = watch.message().await.unwrap() {
        last = Some(s);
    }
    let last = last.unwrap();
    assert_eq!(last.state, JobState::Failed as i32);
    assert!(last.error.contains("cannot connect to"), "{}", last.error);
    let mut again = drops(&mut b).await.offers.remove(0);
    for _ in 0..100 {
        if again.state == OfferState::OfferWaiting as i32 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        again = drops(&mut b).await.offers.remove(0);
    }
    assert_eq!(again.state, OfferState::OfferWaiting as i32);
    assert!(again.error.contains("cannot connect to"), "{}", again.error);

    // Reachable again: accepting once more copies it.
    a.update_settings(AgentSettings {
        listen: a_addr,
        ..Default::default()
    })
    .await
    .unwrap();
    let job = b
        .accept_offer(AcceptOfferRequest {
            id: o.id,
            dest: String::new(),
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    wait_job(&mut b, job).await;
    let o = drops(&mut b).await.offers.remove(0);
    assert!(o.error.is_empty());
    assert_eq!(
        std::fs::read(Path::new(&o.dest).join("notes.txt")).unwrap(),
        b"hi"
    );
}

/// A file nobody can read until this is dropped.
struct Unreadable {
    #[cfg(windows)]
    _open: std::fs::File,
    #[cfg(unix)]
    path: std::path::PathBuf,
}

impl Unreadable {
    #[cfg(windows)]
    fn new(path: &Path) -> Self {
        use std::os::windows::fs::OpenOptionsExt;
        let open = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path);
        Self {
            _open: open.unwrap(),
        }
    }

    #[cfg(unix)]
    fn new(path: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        Self {
            path: path.to_owned(),
        }
    }
}

#[cfg(unix)]
impl Drop for Unreadable {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o644));
    }
}

/// A copy that ran but could not deliver a single file did not work: it is
/// not "done", it says why, and the offer can be accepted again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_that_delivers_nothing_is_a_failed_one() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (a_dir, b_dir) = (tmp.path().join("a"), tmp.path().join("b"));
    let (mut a, _) = agent(&a_dir).await;
    let (mut b, b_addr) = agent(&b_dir).await;
    let reel = a_dir.join("reel1");
    std::fs::create_dir_all(&reel).unwrap();
    std::fs::write(reel.join("one.dpx"), b"1").unwrap();
    std::fs::write(reel.join("two.dpx"), b"2").unwrap();
    a.send_drop(SendDropRequest {
        path: reel.display().to_string(),
        address: b_addr,
        ..Default::default()
    })
    .await
    .unwrap();
    let o = wait_offer(&mut b).await;
    // The sending PC cannot read either file.
    let locked = [
        Unreadable::new(&reel.join("one.dpx")),
        Unreadable::new(&reel.join("two.dpx")),
    ];
    let accept = AcceptOfferRequest {
        id: o.id,
        dest: String::new(),
    };
    let job = b
        .accept_offer(accept.clone())
        .await
        .unwrap()
        .into_inner()
        .id;
    let mut watch = b.watch_job(JobRef { id: job }).await.unwrap().into_inner();
    let mut last = None;
    while let Some(s) = watch.message().await.unwrap() {
        last = Some(s);
    }
    let last = last.unwrap();
    assert_eq!(last.state, JobState::Failed as i32, "{last:?}");
    assert_eq!(last.failed.len(), 2, "still names each file");
    assert!(last.error.contains("none of the 2 files"), "{}", last.error);
    let o = drops(&mut b).await.offers.remove(0);
    assert_eq!(o.state, OfferState::OfferWaiting as i32);
    assert!(o.error.contains("none of the 2 files"), "{}", o.error);

    // With one of them readable, that file arrives: the job is done, with
    // the other one failed.
    let [one, _two] = locked;
    drop(one);
    let job = b.accept_offer(accept).await.unwrap().into_inner().id;
    let mut watch = b.watch_job(JobRef { id: job }).await.unwrap().into_inner();
    let mut last = None;
    while let Some(s) = watch.message().await.unwrap() {
        last = Some(s);
    }
    let last = last.unwrap();
    assert_eq!(last.state, JobState::Done as i32, "{last:?}");
    assert_eq!((last.verified, last.failed.len()), (1, 1), "{last:?}");
    // The sending PC hears of both.
    ends(
        &mut a,
        &[(CopyEnd::CopyFailed, 0), (CopyEnd::CopyProblems, 1)],
    )
    .await;
}

/// Pair `a` with `b` (b accepts); returns a's fingerprint.
async fn pair(a: &mut AgentClient<Channel>, b: &mut AgentClient<Channel>, b_addr: &str) -> String {
    use gannet_api::v1::{ListPairingsRequest, PairTarget, PairingAnswer};
    a.start_pairing(PairTarget {
        address: b_addr.into(),
        fingerprint: String::new(),
    })
    .await
    .unwrap();
    for _ in 0..500 {
        let list = b
            .list_pairings(ListPairingsRequest {})
            .await
            .unwrap()
            .into_inner();
        if let Some(p) = list.pairings.into_iter().find(|p| p.incoming) {
            b.answer_pairing(PairingAnswer {
                fingerprint: p.fingerprint.clone(),
                accept: true,
            })
            .await
            .unwrap();
            // Wait until a has heard the answer too.
            for _ in 0..500 {
                let t = a
                    .list_trusted(gannet_api::v1::ListTrustedRequest {})
                    .await
                    .unwrap()
                    .into_inner();
                if !t.devices.is_empty() {
                    return p.fingerprint;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("pairing did not happen");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_trusted_pc_sends_lands_without_asking_unless_told_to_ask() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (a_dir, b_dir) = (tmp.path().join("a"), tmp.path().join("b"));
    let (mut a, _) = agent(&a_dir).await;
    let (mut b, b_addr) = agent(&b_dir).await;
    let a_fp = pair(&mut a, &mut b, &b_addr).await;
    let file = a_dir.join("notes.txt");
    std::fs::write(&file, b"hi").unwrap();

    a.send_drop(SendDropRequest {
        path: file.display().to_string(),
        address: b_addr.clone(),
        fingerprint: String::new(),
        ..Default::default()
    })
    .await
    .unwrap();
    // Copied without anyone accepting.
    wait_sent(&mut a, |d| d.state == DropState::DropDone as i32).await;
    let o = drops(&mut b).await.offers.remove(0);
    assert!(o.trusted);
    assert_eq!(o.state, OfferState::OfferAccepted as i32);
    assert_eq!(
        std::fs::read(Path::new(&o.dest).join("notes.txt")).unwrap(),
        b"hi"
    );

    // Asking turned back on for that PC: the next one waits.
    b.set_trusted_ask(gannet_api::v1::TrustedAsk {
        fingerprint: a_fp,
        ask: true,
    })
    .await
    .unwrap();
    let other = a_dir.join("more.txt");
    std::fs::write(&other, b"ho").unwrap();
    a.send_drop(SendDropRequest {
        path: other.display().to_string(),
        address: b_addr,
        fingerprint: String::new(),
        ..Default::default()
    })
    .await
    .unwrap();
    for _ in 0..500 {
        if drops(&mut b)
            .await
            .offers
            .iter()
            .any(|o| o.item == "more.txt")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let o = drops(&mut b)
        .await
        .offers
        .into_iter()
        .find(|o| o.item == "more.txt")
        .unwrap();
    assert_eq!(o.state, OfferState::OfferWaiting as i32);
}

/// Files unticked at the start and in the middle of the list stay here, and
/// every other one arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unticked_files_are_not_sent_and_the_others_arrive() {
    use gannet_api::v1::Pick;
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (a_dir, b_dir) = (tmp.path().join("a"), tmp.path().join("b"));
    let (mut a, _) = agent(&a_dir).await;
    let (mut b, b_addr) = agent(&b_dir).await;
    let reel = a_dir.join("reel1");
    std::fs::create_dir_all(reel.join("d")).unwrap();
    for f in ["a", "b", "c", "d/one", "d/two", "e"] {
        std::fs::write(reel.join(f), f).unwrap();
    }
    let pick = |path: &str, ticked| Pick {
        path: path.into(),
        ticked,
    };
    a.send_drop(SendDropRequest {
        path: reel.display().to_string(),
        address: b_addr,
        filter: Some(Filter {
            picks: vec![pick("a", false), pick("d", false), pick("d/two", true)],
            ..Default::default()
        }),
        ..Default::default()
    })
    .await
    .unwrap();
    let o = wait_offer(&mut b).await;
    assert_eq!(o.files, 4);
    let job = b
        .accept_offer(AcceptOfferRequest {
            id: o.id,
            dest: String::new(),
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    wait_job(&mut b, job).await;
    let got = b_dir.join("incoming").join(&o.name).join("reel1");
    for f in ["b", "c", "d/two", "e"] {
        assert_eq!(std::fs::read(got.join(f)).unwrap(), f.as_bytes(), "{f}");
    }
    for f in ["a", "d/one"] {
        assert!(!got.join(f).exists(), "{f}");
    }
}

/// A filter leaves files out of what is offered: the other PC is told the
/// smaller count, and never learns of or copies the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_a_filter_leaves_out_are_not_sent() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (a_dir, b_dir) = (tmp.path().join("a"), tmp.path().join("b"));
    let (mut a, _) = agent(&a_dir).await;
    let (mut b, b_addr) = agent(&b_dir).await;
    let reel = a_dir.join("reel1");
    std::fs::create_dir_all(reel.join("proxy")).unwrap();
    // What is left out comes first, between the others and last.
    let sent_files = ["b.dpx", "c.dpx", "sound/e.wav", "x.dpx"];
    let left_out = ["a.txt", "bb.txt", "notes.txt", "proxy/b.dpx", "z.txt"];
    std::fs::create_dir_all(reel.join("sound")).unwrap();
    for (n, f) in sent_files.iter().enumerate() {
        std::fs::write(reel.join(f), vec![n as u8 + 1; 10_000]).unwrap();
    }
    for f in left_out {
        std::fs::write(reel.join(f), b"private").unwrap();
    }
    std::fs::create_dir_all(reel.join("later")).unwrap();
    std::fs::create_dir_all(reel.join("proxy/later")).unwrap();
    let filter = Filter {
        exclude: vec!["*.txt".into(), "proxy/**".into()],
        ..Default::default()
    };
    let send = SendDropRequest {
        path: reel.display().to_string(),
        address: b_addr.clone(),
        filter: Some(filter.clone()),
        ..Default::default()
    };

    // A filter that cannot be read is refused at once.
    let e = a
        .send_drop(SendDropRequest {
            filter: Some(Filter {
                include: vec!["[".into()],
                ..Default::default()
            }),
            ..send.clone()
        })
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::InvalidArgument, "{e:?}");

    let sent = a.send_drop(send.clone()).await.unwrap().into_inner();
    assert_eq!(sent.filter, Some(filter), "the answer has the filter");
    let o = wait_offer(&mut b).await;
    assert_eq!((o.files, o.bytes), (4, 40_000));
    let job = b
        .accept_offer(AcceptOfferRequest {
            id: o.id,
            dest: String::new(),
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    wait_job(&mut b, job).await;
    // The job keeps what it is and who sent it, for lists.
    let mut watch = b.watch_job(JobRef { id: job }).await.unwrap().into_inner();
    let request = watch.message().await.unwrap().unwrap().request.unwrap();
    assert_eq!(
        (&request.sent_item, &request.sent_by),
        (&"reel1".to_owned(), &o.name)
    );
    assert_eq!(
        request.filter, None,
        "what is left out stays with the sender"
    );
    let got = b_dir.join("incoming").join(&o.name).join("reel1");
    for (n, f) in sent_files.iter().enumerate() {
        assert_eq!(
            std::fs::read(got.join(f)).unwrap(),
            vec![n as u8 + 1; 10_000],
            "{f}"
        );
    }
    for f in left_out {
        assert!(!got.join(f).exists(), "{f}");
    }
    assert!(!got.join("proxy").exists());
    assert!(got.join("later").is_dir(), "an empty folder goes along");

    // Nothing left to send: say so instead of offering an empty folder.
    a.send_drop(SendDropRequest {
        filter: Some(Filter {
            include: vec!["*.mov".into()],
            ..Default::default()
        }),
        ..send
    })
    .await
    .unwrap();
    for _ in 0..500 {
        let failed = drops(&mut a)
            .await
            .sent
            .into_iter()
            .find(|d| d.state == DropState::DropFailed as i32);
        if let Some(d) = failed {
            assert!(d.detail.contains("leave out every file"), "{}", d.detail);
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the empty drop did not fail");
}

/// The receiver of a drop names the frames its source lacks, and not those
/// the sender left out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn frames_a_sent_folder_lacks_are_named_where_it_arrives() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (a_dir, b_dir) = (tmp.path().join("a"), tmp.path().join("b"));
    let (mut a, _) = agent(&a_dir).await;
    let (mut b, b_addr) = agent(&b_dir).await;
    let reel = a_dir.join("reel1");
    std::fs::create_dir_all(&reel).unwrap();
    for n in (1..=20).filter(|n| *n != 5) {
        std::fs::write(reel.join(format!("f_{n:04}.dpx")), b"frame").unwrap();
    }
    a.send_drop(SendDropRequest {
        path: reel.display().to_string(),
        address: b_addr,
        filter: Some(Filter {
            exclude: vec!["f_0010.dpx".into()],
            ..Default::default()
        }),
        ..Default::default()
    })
    .await
    .unwrap();
    let o = wait_offer(&mut b).await;
    let job = b
        .accept_offer(AcceptOfferRequest {
            id: o.id,
            dest: String::new(),
        })
        .await
        .unwrap()
        .into_inner()
        .id;
    wait_job(&mut b, job).await;
    let mut watch = b.watch_job(JobRef { id: job }).await.unwrap().into_inner();
    let s = watch.message().await.unwrap().unwrap();
    assert_eq!((s.verified, s.incomplete_sequences), (18, 1), "{s:?}");
    assert_eq!(s.missing_frames[0].path, "f");
    assert_eq!(s.missing_frames[0].reason, "1 frame missing: 5");
}
