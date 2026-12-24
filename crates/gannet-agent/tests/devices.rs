//! Devices through the local API: those found on the network and those
//! added by address. Real mDNS is tested in the discovery module (opt-in);
//! here the found devices are recorded directly.

use std::path::Path;
use std::time::Duration;

use gannet_agent::AgentService;
use gannet_agent::discovery::{Announcement, Discovery};
use gannet_api::Endpoint;
use gannet_api::tonic::Code;
use gannet_api::tonic::transport::Channel;
use gannet_api::v1::agent_client::AgentClient;
use gannet_api::v1::{DeviceAddress, ListDevicesRequest};

fn endpoint(dir: &Path) -> Endpoint {
    if cfg!(windows) {
        Endpoint(
            format!(
                r"\\.\pipe\gannet-devices-test-{}-{}",
                std::process::id(),
                dir.file_name().unwrap().to_string_lossy()
            )
            .into(),
        )
    } else {
        Endpoint(dir.join("api.sock"))
    }
}

async fn serve(svc: AgentService, ep: &Endpoint) -> AgentClient<Channel> {
    let server_ep = ep.clone();
    tokio::spawn(async move { gannet_api::serve(&server_ep, svc, std::future::pending()).await });
    for _ in 0..200 {
        if let Ok(c) = gannet_api::connect(ep).await {
            return c;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("agent did not come up on {ep}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn found_and_added_devices_are_listed_and_added_ones_kept() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let state = tmp.path().join("state");
    let me = "c".repeat(64);
    let discovery = Discovery::without_mdns(&me, &state);
    discovery.record_seen(
        "gannet-aaaa._gannet._tcp.local.",
        Announcement {
            fingerprint: "a".repeat(64),
            words: "Wise Cherry".into(),
            name: "Scanner room".into(),
            os: "windows".into(),
            protocol: 6,
            links: Default::default(),
        },
        vec!["10.0.0.5:7700".into()],
    );
    let svc = AgentService::builder(&state).discovery(discovery).build();
    let mut client = serve(svc, &endpoint(tmp.path())).await;

    let list = client
        .list_devices(ListDevicesRequest::default())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(list.devices.len(), 1);
    let d = &list.devices[0];
    assert_eq!(
        (d.name.as_str(), d.words.as_str(), d.os.as_str()),
        ("Scanner room", "Wise Cherry", "windows")
    );
    assert!(d.discovered && !d.added);
    assert_eq!(d.addresses, ["10.0.0.5:7700"]);
    assert!(!list.announcing, "this agent does not listen");
    assert!(!list.discovery_error.is_empty(), "mDNS is off in this test");

    // Added by address: listed, and kept for the next start.
    let list = client
        .add_device(DeviceAddress {
            address: "127.0.0.1:7709".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(list.devices.len(), 2);
    let added = list.devices.iter().find(|d| d.added).unwrap();
    assert_eq!(added.name, "127.0.0.1:7709");
    assert!(!added.discovered);
    let err = client
        .add_device(DeviceAddress {
            address: "no port here".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    let again = Discovery::without_mdns(&me, &state);
    assert_eq!(again.devices().len(), 1, "the added device is remembered");

    let list = client
        .remove_device(DeviceAddress {
            address: "127.0.0.1:7709".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(list.devices.len(), 1);
}

/// What a device exports is asked in the background while devices are
/// listed, and listed with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_devices_exports_are_listed() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let state = tmp.path().join("state");
    // Another PC that exports "scans".
    let scans = tmp.path().join("scans");
    std::fs::create_dir_all(&scans).unwrap();
    let mut cfg = gannet_core::sender::SenderConfig::default();
    cfg.exports.insert("scans".into(), scans);
    let sender = gannet_core::sender::Sender::new(cfg);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || sender.listen(listener));

    let discovery = Discovery::without_mdns(&"c".repeat(64), &state);
    let svc = AgentService::builder(&state).discovery(discovery).build();
    let mut client = serve(svc, &endpoint(tmp.path())).await;
    client
        .add_device(DeviceAddress {
            address: addr.clone(),
        })
        .await
        .unwrap();
    let mut seen = None;
    for _ in 0..200 {
        let list = client
            .list_devices(ListDevicesRequest::default())
            .await
            .unwrap()
            .into_inner();
        let d = list
            .devices
            .into_iter()
            .find(|d| d.addresses == [addr.clone()])
            .unwrap();
        if d.exports_state == 1 {
            seen = Some(d);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let d = seen.expect("the exports were never asked");
    assert_eq!(d.exports, ["scans"]);
}

#[tokio::test]
async fn a_devices_folder_is_previewed_with_a_filter() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let state = tmp.path().join("state");
    let scans = tmp.path().join("scans");
    std::fs::create_dir_all(scans.join("reel")).unwrap();
    for f in ["f_0001.dpx", "f_0002.dpx", "f_0003.dpx", "sound.wav"] {
        std::fs::write(scans.join("reel").join(f), b"xy").unwrap();
    }
    let mut cfg = gannet_core::sender::SenderConfig::default();
    cfg.exports.insert("scans".into(), scans);
    let sender = gannet_core::sender::Sender::new(cfg);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || sender.listen(listener));

    let discovery = Discovery::without_mdns(&"c".repeat(64), &state);
    let svc = AgentService::builder(&state).discovery(discovery).build();
    let mut client = serve(svc, &endpoint(tmp.path())).await;
    let request = gannet_api::v1::PreviewRequest {
        from: addr.clone(),
        root: "scans".into(),
        sub_path: "reel".into(),
        filter: Some(gannet_api::v1::Filter {
            frame_first: Some(1),
            frame_last: Some(2),
            frames_keep_other: true,
            ..Default::default()
        }),
        show: 2,
        limit: 10,
        ..Default::default()
    };
    let mut page = None;
    for _ in 0..200 {
        let p = client
            .preview_files(request.clone())
            .await
            .unwrap()
            .into_inner();
        if p.complete {
            page = Some(p);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let p = page.expect("the listing never ended");
    assert_eq!(p.error, "");
    assert_eq!((p.files, p.included, p.bytes), (4, 3, 8));
    assert_eq!(p.entries.len(), 1);
    assert_eq!(p.entries[0].path, "f_0003.dpx");
    assert_eq!(p.entries[0].why, "frame 3 is outside the range");
}

#[tokio::test]
async fn a_copy_whose_sender_went_away_waits_and_tries_again() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let state = tmp.path().join("state");
    // A port nobody listens on.
    let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = gone.local_addr().unwrap().to_string();
    drop(gone);
    waits_and_tries_again(&tmp, &state, addr).await;
}

#[tokio::test]
async fn a_copy_whose_connection_was_closed_waits_and_tries_again() {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let state = tmp.path().join("state");
    // Closes each connection at once, as an agent does that is stopped.
    let closing = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = closing.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for conn in closing.incoming().flatten() {
            let _ = conn.shutdown(std::net::Shutdown::Write);
            // Read what came, so that closing does not reset instead.
            let _ = std::io::copy(&mut &conn, &mut std::io::sink());
        }
    });
    waits_and_tries_again(&tmp, &state, addr).await;
}

async fn waits_and_tries_again(tmp: &tempfile::TempDir, state: &std::path::Path, addr: String) {
    let discovery = Discovery::without_mdns(&"c".repeat(64), state);
    let svc = AgentService::builder(state).discovery(discovery).build();
    let mut client = serve(svc, &endpoint(tmp.path())).await;
    let job = client
        .submit_job(gannet_api::v1::SubmitJobRequest {
            from: addr,
            root: "scans".into(),
            dest: tmp.path().join("dst").to_string_lossy().into_owned(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    // It says so as soon as it has failed, so nobody takes it for the end.
    let mut watch = client
        .watch_job(gannet_api::v1::JobRef { id: job.id })
        .await
        .unwrap()
        .into_inner();
    let mut last = None;
    while let Some(s) = watch.message().await.unwrap() {
        last = Some(s);
    }
    assert!(last.as_ref().unwrap().retry_in_ms > 0, "{last:?}");
    let mut waiting = None;
    for _ in 0..200 {
        let jobs = client
            .list_jobs(gannet_api::v1::ListJobsRequest {})
            .await
            .unwrap()
            .into_inner()
            .jobs;
        if let Some(j) = jobs.into_iter().find(|j| j.retry_in_ms > 0) {
            waiting = Some(j);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let j = waiting.expect("the copy never waited to try again");
    assert_eq!(j.state, gannet_api::v1::JobState::Failed as i32);
    assert!(j.retry_in_ms <= 5_000, "{}", j.retry_in_ms);
    assert_eq!(j.retries, 0);
    // Cancel on a waiting copy stops the tries.
    client
        .cancel_job(gannet_api::v1::JobRef { id: j.id })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let jobs = client
        .list_jobs(gannet_api::v1::ListJobsRequest {})
        .await
        .unwrap()
        .into_inner()
        .jobs;
    let after = jobs.iter().find(|x| x.id == j.id).expect("still listed");
    assert_eq!(after.retry_in_ms, 0);
}
