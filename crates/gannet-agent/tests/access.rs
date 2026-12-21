//! The local API refuses accounts that are not allowed.
//!
//! The Windows test creates a temporary local account, so it needs an
//! administrator: it runs only when `GANNET_ACL_TEST=1` (set in the Windows
//! CI job) and is skipped elsewhere.

use std::time::Duration;

use gannet_agent::AgentService;
use gannet_api::v1::ListJobsRequest;
use gannet_api::{Access, Endpoint};

/// Serve a fresh agent with `access`; returns a handle that stops it.
async fn serve(
    dir: &std::path::Path,
    ep: &Endpoint,
    access: Access,
) -> tokio::sync::oneshot::Sender<()> {
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let svc = AgentService::new(dir.join("state"));
    let ep = ep.clone();
    tokio::spawn(async move {
        gannet_api::serve_with_access(&ep, &access, svc, async {
            let _ = stopped.await;
        })
        .await
        .unwrap();
    });
    stop
}

async fn connect(
    ep: &Endpoint,
) -> gannet_api::v1::agent_client::AgentClient<gannet_api::tonic::transport::Channel> {
    for _ in 0..200 {
        if let Ok(c) = gannet_api::connect(ep).await {
            return c;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("agent did not come up");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_socket_is_private_and_a_refused_client_says_access_denied() {
    use std::os::unix::fs::PermissionsExt as _;
    let tmp = tempfile::tempdir().unwrap();
    let ep = Endpoint(tmp.path().join("api.sock"));
    let stop = serve(tmp.path(), &ep, Access::owner_only().unwrap()).await;
    let mut client = connect(&ep).await;
    client.list_jobs(ListJobsRequest {}).await.unwrap();
    let mode = std::fs::metadata(&ep.0).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // A socket this account may not open reads as access denied, not as an
    // agent that is not running. (Root ignores modes, so skip it there.)
    let uid = std::fs::metadata("/proc/self")
        .ok()
        .map(|m| std::os::unix::fs::MetadataExt::uid(&m));
    if uid != Some(0) {
        std::fs::set_permissions(&ep.0, std::fs::Permissions::from_mode(0o000)).unwrap();
        let err = gannet_api::connect(&ep).await.unwrap_err();
        assert!(gannet_api::is_access_denied(&err), "{err:?}");
    }
    stop.send(()).unwrap();
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pipe_refuses_another_local_account() {
    if std::env::var("GANNET_ACL_TEST").as_deref() != Ok("1") {
        eprintln!("skipped: set GANNET_ACL_TEST=1 (needs an administrator)");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let ep = Endpoint(format!(r"\\.\pipe\gannet-acl-test-{}", std::process::id()).into());
    let stop = serve(tmp.path(), &ep, Access::owner_only().unwrap()).await;
    // The agent's own account gets in.
    let mut client = connect(&ep).await;
    client.list_jobs(ListJobsRequest {}).await.unwrap();

    let user = TempUser::create();
    let pipe = ep.clone();
    let refused = tokio::task::spawn_blocking(move || {
        gannet_sys::access::run_as_local_user(&user.name, &user.password, || {
            // On this thread, as the other account.
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(gannet_api::connect(&pipe)).err()
        })
    })
    .await
    .unwrap()
    .expect("log on as the temporary user");
    let err = refused.expect("the other account must be refused");
    assert!(gannet_api::is_access_denied(&err), "{err:?}");
    stop.send(()).unwrap();
}

/// A temporary local account, deleted on drop.
#[cfg(windows)]
struct TempUser {
    name: String,
    password: String,
}

#[cfg(windows)]
impl TempUser {
    fn create() -> Self {
        let n = std::process::id();
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let user = Self {
            name: format!("gnacl{n}"),
            // At most 14 characters: longer passwords make `net user` ask a
            // question that has nobody to answer it.
            password: format!("Gn!{:06}aQ", t % 1_000_000),
        };
        let out = std::process::Command::new("net")
            .args(["user", &user.name, &user.password, "/add"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "net user /add: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        user
    }
}

#[cfg(windows)]
impl Drop for TempUser {
    fn drop(&mut self) {
        let _ = std::process::Command::new("net")
            .args(["user", &self.name, "/delete"])
            .output();
    }
}
