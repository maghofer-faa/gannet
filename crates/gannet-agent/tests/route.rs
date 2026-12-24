//! A PC with several addresses: a copy and a browse use one where that very
//! PC answers, and go on over the next when one is gone.

use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gannet_agent::AgentService;
use gannet_agent::discovery::{Announcement, Discovery};
use gannet_agent::identity::Identity;
use gannet_api::Endpoint;
use gannet_api::tonic::transport::Channel;
use gannet_api::v1::agent_client::AgentClient;
use gannet_api::v1::{
    JobRef, JobState, JobStatus, PeerDirRequest, PeerRef, PreviewRequest, SubmitJobRequest,
};
use gannet_core::auth::LocalKey;
use gannet_core::sender::{Sender, SenderConfig, StopListening};
use tokio_stream::StreamExt as _;

fn endpoint(dir: &Path) -> Endpoint {
    if cfg!(windows) {
        let name = dir.file_name().unwrap().to_string_lossy();
        Endpoint(format!(r"\\.\pipe\gannet-route-test-{}-{name}", std::process::id()).into())
    } else {
        Endpoint(dir.join("api.sock"))
    }
}

/// One address of a PC.
struct At {
    addr: SocketAddr,
    stop: StopListening,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl At {
    fn gone(&mut self) {
        self.stop.stop();
        self.thread.take().unwrap().join().unwrap();
    }
}

/// A PC with `key` that exports `folder` as "scans", at `n` addresses.
fn pc(key: &Arc<LocalKey>, folder: &Path, n: usize) -> Vec<At> {
    let mut cfg = SenderConfig {
        key: Some(Arc::clone(key)),
        ..Default::default()
    };
    cfg.exports.insert("scans".into(), folder.into());
    let sender = Sender::new(cfg);
    (0..n)
        .map(|_| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = StopListening::default();
            let (sender, stopped) = (Arc::clone(&sender), stop.clone());
            let thread = std::thread::spawn(move || {
                let _ = sender.listen_until(listener, &stopped);
            });
            At {
                addr,
                stop,
                thread: Some(thread),
            }
        })
        .collect()
}

async fn finished(client: &mut AgentClient<Channel>, r: &SubmitJobRequest) -> JobStatus {
    let id = client.submit_job(r.clone()).await.unwrap().into_inner().id;
    let mut stream = client.watch_job(JobRef { id }).await.unwrap().into_inner();
    let mut last = None;
    while let Some(s) = stream.next().await {
        last = Some(s.unwrap());
    }
    last.unwrap()
}

/// How often the job's log says that an address did not do, and the line
/// with the one used.
fn tried(job: &JobStatus) -> (usize, String) {
    let lines = || job.log.iter().map(|l| l.text.as_str());
    let used: Vec<&str> = lines().filter(|l| l.starts_with("Connecting")).collect();
    assert_eq!(used.len(), 1, "{:?}", job.log);
    (
        lines().filter(|l| l.starts_with("Not reached at")).count(),
        used[0].to_owned(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_picked_pc_is_reached_at_whichever_address_it_answers() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let dir = |name: &str| {
        let dir = tmp.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    };
    let (theirs, wrong) = (dir("theirs"), dir("wrong"));
    std::fs::write(theirs.join("a.dpx"), b"right").unwrap();
    std::fs::write(wrong.join("a.dpx"), b"WRONG").unwrap();
    let key = |name: &str| {
        let id = Identity::load_or_create(&dir(name)).unwrap();
        (id.fingerprint_hex(), id.signing_key())
    };
    let (device, their_key) = key("their-state");
    let (_, other_key) = key("other-state");
    let mut them = pc(&their_key, &theirs, 2);
    // Another PC answers at the first address known for that one.
    let other = pc(&other_key, &wrong, 1);

    let state = tmp.path().join("state");
    let me = Arc::new(Identity::load_or_create(&state).unwrap());
    let discovery = Discovery::without_mdns(&me.fingerprint_hex(), &state);
    let known = [other[0].addr, them[0].addr, them[1].addr];
    discovery.record_seen(
        "gannet-them._gannet._tcp.local.",
        Announcement {
            fingerprint: device.clone(),
            words: "Wise Cherry".into(),
            name: "Scanner room".into(),
            os: "linux".into(),
            protocol: 7,
            links: Default::default(),
        },
        known.iter().map(SocketAddr::to_string).collect(),
    );
    let svc = AgentService::builder(&state)
        .identity(me)
        .discovery(discovery)
        .build();
    let ep = endpoint(tmp.path());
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
    let mut client = client.expect("agent API reachable");

    let dest = dir("dest");
    let picked = SubmitJobRequest {
        from: known[0].to_string(),
        root: "scans".into(),
        dest: dest.display().to_string(),
        device: device.to_uppercase(),
        ..Default::default()
    };
    let job = finished(&mut client, &picked).await;
    assert_eq!(job.state, JobState::Done as i32, "{job:?}");
    assert_eq!(std::fs::read(dest.join("a.dpx")).unwrap(), b"right");
    let (failed, used) = tried(&job);
    assert_eq!(failed, 1, "the wrong PC is not used: {:?}", job.log);
    assert!(used.contains(&them[0].addr.to_string()), "{used}");
    // It is known by the address it was started with, as before.
    assert_eq!(job.from, picked.from);

    // Browsing goes the same way.
    let place = PeerRef {
        from: picked.from.clone(),
        device: device.clone(),
    };
    let names = client.list_peer_exports(place.clone()).await.unwrap();
    assert_eq!(names.into_inner().names, ["scans"]);

    // That address goes away: browsing and the next run take the other.
    them[0].gone();
    let listing = client
        .list_peer_dir(PeerDirRequest {
            from: picked.from.clone(),
            root: "scans".into(),
            path: String::new(),
            device: device.clone(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listing.entries.len(), 1);
    let preview = PreviewRequest {
        from: picked.from.clone(),
        root: "scans".into(),
        device: device.clone(),
        ..Default::default()
    };
    let mut page = Default::default();
    for _ in 0..200 {
        page = client
            .preview_files(preview.clone())
            .await
            .unwrap()
            .into_inner();
        if page.complete {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!((page.files, page.error.as_str()), (1, ""));
    std::fs::write(theirs.join("b.dpx"), b"more").unwrap();
    let job = finished(&mut client, &picked).await;
    assert_eq!(job.state, JobState::Done as i32, "{job:?}");
    assert_eq!(std::fs::read(dest.join("b.dpx")).unwrap(), b"more");
    let (failed, used) = tried(&job);
    assert_eq!(failed, 2, "{:?}", job.log);
    assert!(used.contains(&them[1].addr.to_string()), "{used}");

    // An address without a device is used as it is, whoever answers.
    let typed = SubmitJobRequest {
        device: String::new(),
        dest: dir("typed").display().to_string(),
        ..picked.clone()
    };
    let job = finished(&mut client, &typed).await;
    assert_eq!(job.state, JobState::Done as i32, "{job:?}");
    let copied = std::fs::read(tmp.path().join("typed").join("a.dpx")).unwrap();
    assert_eq!(copied, b"WRONG");
    let (failed, used) = tried(&job);
    assert_eq!(failed, 0);
    assert!(used.contains(&typed.from), "{used}");

    // The PC is gone altogether: the copy fails, and takes nothing from the
    // PC that does answer.
    them[1].gone();
    let last = SubmitJobRequest {
        dest: dir("last").display().to_string(),
        ..picked
    };
    let job = finished(&mut client, &last).await;
    assert_eq!(job.state, JobState::Failed as i32, "{job:?}");
    assert!(!tmp.path().join("last").join("a.dpx").exists());
    assert!(client.list_peer_exports(place).await.is_err());
}
