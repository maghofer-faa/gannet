//! Pairing two agents through their local APIs, and what trust changes:
//! exports for trusted devices show only to trusted devices.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gannet_agent::AgentService;
use gannet_agent::identity::Identity;
use gannet_agent::trust::{PairingRequests, Trust};
use gannet_api::Endpoint;
use gannet_api::tonic::transport::Channel;
use gannet_api::v1::agent_client::AgentClient;
use gannet_api::v1::{
    AgentSettings, DeviceRef, Export, ExportAudience, GetSettingsRequest, ListPairingsRequest,
    ListTrustedRequest, PairTarget, Pairing, PairingAnswer, PairingState, PeerRef,
};
use gannet_core::sender::{Sender, SenderConfig};

fn endpoint(dir: &Path) -> Endpoint {
    if cfg!(windows) {
        Endpoint(
            format!(
                r"\\.\pipe\gannet-trust-test-{}-{}-{}",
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

/// One agent as `gannet-agent` sets it up: identity, trusted devices, a
/// sender that pairs, listening on a free port. Returns its client and
/// where it listens.
async fn agent(dir: &Path) -> (AgentClient<Channel>, String) {
    let state = dir.join("state");
    let identity = Arc::new(Identity::load_or_create(&state).unwrap());
    let trust = Trust::load(&state, Some(identity.signing_key())).unwrap();
    let sender = Sender::new(SenderConfig {
        key: Some(identity.signing_key()),
        pairing: Some(Arc::new(PairingRequests(Arc::clone(&trust)))),
        ..Default::default()
    });
    let svc = AgentService::builder(&state)
        .identity(identity)
        .trust(trust)
        .sender(sender, String::new())
        .build();
    let listen = svc.start_listening("127.0.0.1:0").unwrap();
    let ep = endpoint(dir);
    let server_ep = ep.clone();
    tokio::spawn(async move { gannet_api::serve(&server_ep, svc, std::future::pending()).await });
    for _ in 0..200 {
        if let Ok(c) = gannet_api::connect(&ep).await {
            return (c, listen);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("agent did not come up on {ep}");
}

async fn peer_exports(client: &mut AgentClient<Channel>, from: &str) -> Vec<String> {
    client
        .list_peer_exports(PeerRef {
            from: from.into(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner()
        .names
}

/// Wait until `pick` finds a pairing that matches.
async fn wait_for(client: &mut AgentClient<Channel>, pick: impl Fn(&Pairing) -> bool) -> Pairing {
    for _ in 0..500 {
        let list = client
            .list_pairings(ListPairingsRequest {})
            .await
            .unwrap()
            .into_inner();
        if let Some(p) = list.pairings.into_iter().find(&pick) {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no such pairing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_pcs_pair_and_then_see_the_exports_for_trusted_devices() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (a_dir, b_dir) = (tmp.path().join("a"), tmp.path().join("b"));
    let (mut a, _) = agent(&a_dir).await;
    let (mut b, b_addr) = agent(&b_dir).await;

    // B exports two folders: one it had (open to anyone, as before) and
    // one added now, which is for trusted devices only.
    let open = b_dir.join("open");
    let private = b_dir.join("private");
    std::fs::create_dir_all(&open).unwrap();
    std::fs::create_dir_all(&private).unwrap();
    b.update_settings(AgentSettings {
        exports: vec![Export {
            name: "open".into(),
            path: open.display().to_string(),
            audience: ExportAudience::ExportAnyone as i32,
            ..Default::default()
        }],
        // Saving settings applies the listen address: keep it.
        listen: b_addr.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let saved = b
        .update_settings(AgentSettings {
            exports: vec![
                // Unchanged: keeps "anyone".
                Export {
                    name: "open".into(),
                    path: open.display().to_string(),
                    ..Default::default()
                },
                Export {
                    name: "private".into(),
                    path: private.display().to_string(),
                    ..Default::default()
                },
            ],
            listen: b_addr.clone(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    let audiences: Vec<(String, i32)> = saved
        .exports_in_effect
        .iter()
        .map(|e| (e.name.clone(), e.audience))
        .collect();
    assert_eq!(
        audiences,
        [
            ("open".to_string(), ExportAudience::ExportAnyone as i32),
            ("private".to_string(), ExportAudience::ExportTrusted as i32),
        ]
    );
    let file = b
        .get_settings(GetSettingsRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        file.exports[1].audience,
        ExportAudience::ExportTrusted as i32
    );

    assert_eq!(peer_exports(&mut a, &b_addr).await, ["open"]);

    // A asks; B sees the request with the same code and accepts.
    let started = a
        .start_pairing(PairTarget {
            address: b_addr.clone(),
            fingerprint: String::new(),
        })
        .await
        .unwrap()
        .into_inner();
    let asked = wait_for(&mut b, |p| p.incoming).await;
    assert_eq!(asked.state, PairingState::PairingWaiting as i32);
    let waiting = wait_for(&mut a, |p| p.id == started.id && !p.code.is_empty()).await;
    assert_eq!(waiting.code, asked.code);
    assert_eq!(waiting.code.len(), 6);
    b.answer_pairing(PairingAnswer {
        fingerprint: asked.fingerprint.clone(),
        accept: true,
    })
    .await
    .unwrap();
    let done = wait_for(&mut a, |p| {
        p.id == started.id && p.state != PairingState::PairingWaiting as i32
    })
    .await;
    assert_eq!(done.state, PairingState::PairingAccepted as i32, "{done:?}");

    // Both keep each other.
    let a_trusts = a
        .list_trusted(ListTrustedRequest {})
        .await
        .unwrap()
        .into_inner();
    let b_trusts = b
        .list_trusted(ListTrustedRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(a_trusts.devices.len(), 1);
    assert_eq!(b_trusts.devices.len(), 1);
    assert_eq!(a_trusts.devices[0].fingerprint, waiting.fingerprint);
    assert_eq!(b_trusts.devices[0].fingerprint, asked.fingerprint);
    assert!(a_dir.join("state").join("trusted.toml").exists());

    // Now A sees the private export too; untrusted again, it does not.
    assert_eq!(peer_exports(&mut a, &b_addr).await, ["open", "private"]);
    b.untrust(DeviceRef {
        fingerprint: asked.fingerprint.clone(),
    })
    .await
    .unwrap();
    assert_eq!(peer_exports(&mut a, &b_addr).await, ["open"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_declined_request_leaves_both_pcs_untrusted() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (mut a, _) = agent(&tmp.path().join("a")).await;
    let (mut b, b_addr) = agent(&tmp.path().join("b")).await;
    let started = a
        .start_pairing(PairTarget {
            address: b_addr,
            fingerprint: String::new(),
        })
        .await
        .unwrap()
        .into_inner();
    let asked = wait_for(&mut b, |p| p.incoming).await;
    b.answer_pairing(PairingAnswer {
        fingerprint: asked.fingerprint,
        accept: false,
    })
    .await
    .unwrap();
    let done = wait_for(&mut a, |p| {
        p.id == started.id && p.state != PairingState::PairingWaiting as i32
    })
    .await;
    assert_eq!(done.state, PairingState::PairingDeclined as i32);
    assert_eq!(done.detail, "declined");
    for c in [&mut a, &mut b] {
        let t = c
            .list_trusted(ListTrustedRequest {})
            .await
            .unwrap()
            .into_inner();
        assert!(t.devices.is_empty());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pairing_with_a_picked_device_refuses_any_other() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (mut a, _) = agent(&tmp.path().join("a")).await;
    let (_b, b_addr) = agent(&tmp.path().join("b")).await;
    let started = a
        .start_pairing(PairTarget {
            address: b_addr,
            fingerprint: "ab".repeat(32),
        })
        .await
        .unwrap()
        .into_inner();
    // The code shows at once, from the picked device's key.
    assert_eq!(started.code.len(), 6);
    let done = wait_for(&mut a, |p| {
        p.id == started.id && p.state != PairingState::PairingWaiting as i32
    })
    .await;
    assert_eq!(done.state, PairingState::PairingFailed as i32);
    assert!(
        done.detail.contains("not the device that was picked"),
        "{}",
        done.detail
    );
}
