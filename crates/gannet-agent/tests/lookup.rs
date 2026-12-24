//! PCs the network search does not find, as over a VPN: they are known by
//! the address they were added by, or were at before.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gannet_agent::AgentService;
use gannet_agent::discovery::Discovery;
use gannet_agent::identity::Identity;
use gannet_agent::trust::{PairingRequests, Trust};
use gannet_api::Endpoint;
use gannet_api::tonic::transport::Channel;
use gannet_api::v1::agent_client::AgentClient;
use gannet_api::v1::{
    Device, DeviceAddress, JobRef, JobState, ListDevicesRequest, ListPairingsRequest, PairTarget,
    PairingAnswer, PairingState, SubmitJobRequest,
};
use gannet_core::sender::{Sender, SenderConfig};
use tokio_stream::StreamExt as _;

struct Pc {
    client: AgentClient<Channel>,
    listen: String,
    fingerprint: String,
    words: String,
}

/// An agent that listens, exports `dir/scans` and finds nobody by itself.
/// `run` tells one start of it from the next.
async fn pc(dir: &Path, run: &str) -> Pc {
    let state = dir.join("state");
    let scans = dir.join("scans");
    std::fs::create_dir_all(&scans).unwrap();
    let identity = Arc::new(Identity::load_or_create(&state).unwrap());
    let (fingerprint, words) = (identity.fingerprint_hex(), identity.words());
    let trust = Trust::load(&state, Some(identity.signing_key())).unwrap();
    let mut cfg = SenderConfig {
        key: Some(identity.signing_key()),
        pairing: Some(Arc::new(PairingRequests(Arc::clone(&trust)))),
        ..Default::default()
    };
    cfg.exports.insert("scans".into(), scans);
    let svc = AgentService::builder(&state)
        .discovery(Discovery::without_mdns(&fingerprint, &state))
        .identity(identity)
        .trust(trust)
        .sender(Sender::new(cfg), String::new())
        .build();
    let listen = svc.start_listening("127.0.0.1:0").unwrap();
    let ep = if cfg!(windows) {
        let name = &fingerprint[..16];
        Endpoint(format!(r"\\.\pipe\gannet-lookup-test-{name}-{run}").into())
    } else {
        Endpoint(dir.join(format!("{run}.sock")))
    };
    let server_ep = ep.clone();
    tokio::spawn(async move { gannet_api::serve(&server_ep, svc, std::future::pending()).await });
    for _ in 0..200 {
        if let Ok(client) = gannet_api::connect(&ep).await {
            return Pc {
                client,
                listen,
                fingerprint,
                words,
            };
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("agent did not come up on {ep}");
}

async fn devices(pc: &mut Pc) -> Vec<Device> {
    let look = ListDevicesRequest { look: true };
    pc.client
        .list_devices(look)
        .await
        .unwrap()
        .into_inner()
        .devices
}

/// `a` asks whoever is at `b`'s address to pair, and `b` accepts.
async fn pair(a: &mut Pc, b: &mut Pc) {
    let target = PairTarget {
        address: b.listen.clone(),
        fingerprint: String::new(),
    };
    a.client.start_pairing(target).await.unwrap();
    let answer = PairingAnswer {
        fingerprint: a.fingerprint.clone(),
        accept: true,
    };
    for _ in 0..500 {
        // Until its request is there.
        let _ = b.client.answer_pairing(answer.clone()).await;
        let list = (a.client.list_pairings(ListPairingsRequest {}).await)
            .unwrap()
            .into_inner();
        if list.pairings[0].state == PairingState::PairingAccepted as i32 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("not paired");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pc_added_by_address_is_known_once_it_answers() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let mut a = pc(&tmp.path().join("a"), "1").await;
    let b = pc(&tmp.path().join("b"), "1").await;
    let address = b.listen.clone();
    a.client
        .add_device(DeviceAddress { address })
        .await
        .unwrap();
    let list = devices(&mut a).await;
    assert_eq!(list.len(), 1, "{list:?}");
    let d = &list[0];
    assert_eq!((&d.name, &d.fingerprint), (&b.words, &b.fingerprint));
    assert!(d.answers && d.added && !d.discovered && !d.trusted);
    assert_eq!(d.added_address, b.listen);
    assert_eq!(d.protocol_version, gannet_core::proto::PROTO_VERSION);
    assert!(d.last_seen_unix > 0);

    // Forgotten: gone at once, not only when its answer is old.
    let address = b.listen.clone();
    let list = a.client.remove_device(DeviceAddress { address }).await;
    assert!(list.unwrap().into_inner().devices.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_trusted_pc_is_found_where_it_was_before() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let a_dir = tmp.path().join("a");
    let mut a = pc(&a_dir, "1").await;
    let mut b = pc(&tmp.path().join("b"), "1").await;
    std::fs::write(tmp.path().join("b/scans/a.dpx"), b"right").unwrap();
    pair(&mut a, &mut b).await;

    // Also after a restart of the agent.
    let mut a = pc(&a_dir, "2").await;
    let list = devices(&mut a).await;
    assert_eq!(list.len(), 1, "{list:?}");
    let d = &list[0];
    assert_eq!(d.fingerprint, b.fingerprint);
    assert!(d.answers && d.trusted && !d.added && !d.discovered);
    assert_eq!(d.addresses, [b.listen.clone()]);

    // A copy that was started with an address it no longer has.
    let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let from = gone.local_addr().unwrap().to_string();
    drop(gone);
    let mut a = pc(&a_dir, "3").await;
    let dest = tmp.path().join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    let job = SubmitJobRequest {
        from,
        root: "scans".into(),
        dest: dest.display().to_string(),
        device: b.fingerprint.clone(),
        ..Default::default()
    };
    let id = a.client.submit_job(job).await.unwrap().into_inner().id;
    let mut stream = (a.client.watch_job(JobRef { id }).await)
        .unwrap()
        .into_inner();
    let mut last = None;
    while let Some(s) = stream.next().await {
        last = Some(s.unwrap());
    }
    let last = last.unwrap();
    assert_eq!(last.state, JobState::Done as i32, "{last:?}");
    assert_eq!(std::fs::read(dest.join("a.dpx")).unwrap(), b"right");
}

/// On another network, somebody else may have the trusted PC's address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_pc_at_a_trusted_ones_address_is_not_taken_for_it() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let a_dir = tmp.path().join("a");
    let other = pc(&tmp.path().join("other"), "1").await;
    let state = a_dir.join("state");
    let trust = Trust::load(&state, None).unwrap();
    trust.add(&[7; 32], "Home PC").unwrap();
    let home = "07".repeat(32);
    trust
        .seen_at(&home, std::slice::from_ref(&other.listen))
        .unwrap();
    let mut a = pc(&a_dir, "1").await;
    let list = devices(&mut a).await;
    assert!(list.is_empty(), "{list:?}");
}
