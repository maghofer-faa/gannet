//! Named pipe / Unix socket transport for tonic.

use std::path::PathBuf;

use tonic::transport::{Channel, Server};

use crate::v1::agent_client::AgentClient;
use crate::v1::agent_server::{Agent, AgentServer};

/// Where the agent listens: a Unix socket path or a Windows pipe name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint(pub PathBuf);

impl Endpoint {
    /// Per-user default: `\\.\pipe\gannet-agent` on Windows,
    /// `$XDG_RUNTIME_DIR/gannet-agent.sock` (or `/tmp/gannet-agent-$USER.sock`)
    /// elsewhere.
    pub fn default_for_user() -> Self {
        #[cfg(windows)]
        {
            Self(PathBuf::from(r"\\.\pipe\gannet-agent"))
        }
        #[cfg(not(windows))]
        {
            if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
                return Self(PathBuf::from(dir).join("gannet-agent.sock"));
            }
            let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
            Self(std::env::temp_dir().join(format!("gannet-agent-{user}.sock")))
        }
    }
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.display().fmt(f)
    }
}

/// Serve `svc` on `endpoint` until `shutdown` resolves, for this account
/// (and administrators / root) only.
pub async fn serve<S: Agent>(
    endpoint: &Endpoint,
    svc: S,
    shutdown: impl Future<Output = ()> + Send,
) -> std::io::Result<()> {
    serve_with_access(endpoint, &crate::Access::owner_only()?, svc, shutdown).await
}

/// Serve `svc` on `endpoint` until `shutdown` resolves, for the accounts
/// `access` allows. The endpoint itself refuses everyone else (pipe security
/// descriptor or socket mode), and each connection is checked again.
pub async fn serve_with_access<S: Agent>(
    endpoint: &Endpoint,
    access: &crate::Access,
    svc: S,
    shutdown: impl Future<Output = ()> + Send,
) -> std::io::Result<()> {
    let incoming = imp::incoming(endpoint, access)?;
    Server::builder()
        .add_service(AgentServer::new(svc))
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await
        .map_err(std::io::Error::other)
}

/// Connect a client to the agent at `endpoint`.
pub async fn connect(endpoint: &Endpoint) -> Result<AgentClient<Channel>, tonic::transport::Error> {
    let path = endpoint.0.clone();
    // The URI is required by tonic but unused: the connector picks the pipe.
    let channel = tonic::transport::Endpoint::from_static("http://gannet.local")
        .connect_with_connector(tower::service_fn(move |_| {
            let path = path.clone();
            async move { imp::dial(&path).await.map(hyper_util::rt::TokioIo::new) }
        }))
        .await?;
    Ok(AgentClient::new(channel))
}

#[cfg(unix)]
mod imp {
    use std::path::Path;

    use tokio::net::{UnixListener, UnixStream};
    use tokio_stream::wrappers::UnixListenerStream;
    use tokio_stream::{Stream, StreamExt as _};

    use super::Endpoint;
    use crate::Access;

    /// Accepted connections from allowed users. The socket is `0600`, or
    /// `0660` owned by the allowed group; each peer is checked again by its
    /// credentials.
    pub fn incoming(
        endpoint: &Endpoint,
        access: &Access,
    ) -> std::io::Result<impl Stream<Item = std::io::Result<UnixStream>>> {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let path = &endpoint.0;
        // A stale socket from a previous run blocks bind; only remove it if
        // nobody answers on it.
        if path.exists() && std::os::unix::net::UnixStream::connect(path).is_err() {
            std::fs::remove_file(path)?;
        }
        let listener = UnixListener::bind(path)?;
        let mode = match access.group() {
            Some(group) => {
                std::os::unix::fs::chown(path, None, Some(group.gid))?;
                0o660
            }
            None => 0o600,
        };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        // The socket's owner is the account the agent runs as.
        let owner = std::fs::metadata(path)?.uid();
        let access = access.clone();
        Ok(
            UnixListenerStream::new(listener).filter_map(move |conn| match conn {
                Ok(stream) => match stream.peer_cred() {
                    Ok(cred) if access.allows_peer(owner, cred.uid(), cred.gid()) => {
                        Some(Ok(stream))
                    }
                    Ok(cred) => {
                        eprintln!("refused an API client: uid {} is not allowed", cred.uid());
                        None
                    }
                    Err(e) => {
                        eprintln!("refused an API client: cannot read its credentials: {e}");
                        None
                    }
                },
                Err(e) => Some(Err(e)),
            }),
        )
    }

    pub async fn dial(path: &Path) -> std::io::Result<UnixStream> {
        UnixStream::connect(path).await
    }
}

#[cfg(windows)]
mod imp {
    use std::path::Path;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use tokio_stream::Stream;
    use tonic::transport::server::Connected;

    use super::Endpoint;
    use crate::Access;
    use gannet_sys::access::PipeSecurity;

    /// One accepted pipe connection.
    #[derive(Debug)]
    pub struct PipeConn(NamedPipeServer);

    impl Connected for PipeConn {
        type ConnectInfo = ();
        fn connect_info(&self) -> Self::ConnectInfo {}
    }

    impl AsyncRead for PipeConn {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for PipeConn {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }

    /// Accept loop: one pipe instance waits for a client at any time. Every
    /// instance carries the access descriptor; each client is checked again.
    pub fn incoming(
        endpoint: &Endpoint,
        access: &Access,
    ) -> std::io::Result<impl Stream<Item = std::io::Result<PipeConn>>> {
        let name = endpoint.0.clone();
        let security = std::sync::Arc::new(PipeSecurity::new(access.sids())?);
        // Creating the first instance fails if another process owns the name,
        // so nobody can squat it with a weaker descriptor.
        let first = security.create(
            ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(true),
            &name,
        )?;
        Ok(async_stream(name, first, security, access.clone()))
    }

    fn async_stream(
        name: std::path::PathBuf,
        first: NamedPipeServer,
        security: std::sync::Arc<PipeSecurity>,
        access: Access,
    ) -> impl Stream<Item = std::io::Result<PipeConn>> {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tokio::spawn(async move {
            let mut server = first;
            loop {
                if let Err(e) = server.connect().await {
                    if tx.send(Err(e)).await.is_err() {
                        return;
                    }
                    continue;
                }
                let next = match security
                    .create(ServerOptions::new().reject_remote_clients(true), &name)
                {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        return;
                    }
                };
                let conn = std::mem::replace(&mut server, next);
                // Defence in depth: the descriptor should already have
                // refused anyone else.
                match gannet_sys::access::pipe_client(&conn) {
                    Ok(who) if who.is_allowed(access.sids()) => {}
                    Ok(who) => {
                        eprintln!("refused an API client: {} is not allowed", who.user);
                        continue;
                    }
                    Err(e) => {
                        eprintln!("refused an API client: cannot read its identity: {e}");
                        continue;
                    }
                }
                if tx.send(Ok(PipeConn(conn))).await.is_err() {
                    return;
                }
            }
        });
        tokio_stream::wrappers::ReceiverStream::new(rx)
    }

    pub async fn dial(path: &Path) -> std::io::Result<NamedPipeClient> {
        const ERROR_PIPE_BUSY: i32 = 231;
        for _ in 0..50 {
            match ClientOptions::new().open(path) {
                Ok(c) => return Ok(c),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => return Err(e),
            }
        }
        ClientOptions::new().open(path)
    }
}
