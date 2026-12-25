//! Browsing a sender before a copy (protocol 6): its export names and the
//! folders inside them. One short connection per question; nothing is
//! copied or opened as a job. Also asking a sender to pair (protocol 7).

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use crate::auth::{self, Expect, Fingerprint, LocalKey};
use crate::error::{Error, Result};
use crate::issues::Issues;
use crate::proto::{self, BROWSE_VERSION, Frame, FrameReader, Msg, WireDirEntry, write_msg};
use crate::secure::{self, Wire};

/// What a folder of an export holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// Folders first, then files, by name.
    pub entries: Vec<WireDirEntry>,
    /// Whether the folder had more entries than were sent.
    pub truncated: bool,
}

/// How long to wait for the sender at each step, and who to be.
#[derive(Debug, Clone)]
pub struct BrowseConfig {
    /// Connecting.
    pub connect_timeout: Duration,
    /// Each answer.
    pub answer_timeout: Duration,
    /// This agent's key, so a protocol 7 sender shows the exports it
    /// shares with this device.
    pub key: Option<Arc<LocalKey>>,
    /// Which sender to accept.
    pub expect: Expect,
    /// Encrypt the connection, or don't ask at all (but for
    /// [`who_answers`]).
    pub encrypt: bool,
}

impl Default for BrowseConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            answer_timeout: Duration::from_secs(20),
            key: None,
            expect: Expect::Anyone,
            encrypt: false,
        }
    }
}

/// How a request to pair ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairOutcome {
    /// The sender's fingerprint, as its key proved it.
    pub peer: Fingerprint,
    /// The sender PC's name.
    pub name: String,
    /// Its user accepted.
    pub accepted: bool,
    /// Why not, when not accepted.
    pub reason: String,
}

/// Ask the sender at `addr` to pair, as `name`. Waits up to `wait` for its
/// user to answer. `on_connected` gets the sender's fingerprint as soon as
/// its key is proved, so the six-digit code can show while waiting.
pub fn request_pairing(
    addr: SocketAddr,
    cfg: &BrowseConfig,
    name: &str,
    wait: Duration,
    on_connected: impl FnOnce(&Fingerprint),
) -> Result<PairOutcome> {
    if cfg.key.is_none() {
        return Err(Error::Network("this PC has no key to pair with".into()));
    }
    let (mut conn, mut fr, version, peer) = open(addr, cfg)?;
    if !auth::authenticates(version) {
        return Err(Error::Network(format!(
            "the other PC speaks protocol {version}; pairing needs {} (update gannet there)",
            proto::AUTH_VERSION
        )));
    }
    let Some(peer) = peer else {
        return Err(Error::Network(
            "the other PC proves no key, so it cannot be paired with".into(),
        ));
    };
    on_connected(&peer);
    if let Some(socket) = conn.socket() {
        socket
            .set_read_timeout(Some(wait.max(Duration::from_millis(1))))
            .map_err(|e| Error::Network(e.to_string()))?;
    }
    write_msg(
        &mut conn,
        &Msg::Pair {
            name: name.to_owned(),
        },
    )
    .map_err(net)?;
    let answer = recv(&mut fr, &mut conn).map_err(|e| match e {
        Error::Network(m) if m.contains("timed out") || m.contains("os error 10060") => {
            Error::Network("no answer from the other PC in time".into())
        }
        e => e,
    })?;
    let _ = write_msg(&mut conn, &Msg::Bye);
    match answer {
        Msg::PairAnswer {
            accepted,
            name,
            reason,
        } => Ok(PairOutcome {
            peer,
            name,
            accepted,
            reason,
        }),
        Msg::Error { msg, .. } => Err(Error::Network(msg)),
        other => Err(unexpected(&other)),
    }
}

/// The names of the sender's exports, sorted.
pub fn list_exports(addr: SocketAddr, cfg: &BrowseConfig) -> Result<Vec<String>> {
    match ask(addr, cfg, &Msg::ListExports)? {
        Msg::Exports { names } => Ok(names),
        other => Err(unexpected(&other)),
    }
}

/// One folder of export `root`: `path` inside it (`None`: the root).
pub fn list_dir(
    addr: SocketAddr,
    cfg: &BrowseConfig,
    root: &str,
    path: Option<&str>,
) -> Result<Listing> {
    let path = path.map(|p| p.trim_matches('/')).filter(|p| !p.is_empty());
    let request = Msg::ListDir {
        root: root.to_owned(),
        path: path.map(str::to_owned),
    };
    match ask(addr, cfg, &request)? {
        Msg::DirListing { entries, truncated } => Ok(Listing { entries, truncated }),
        other => Err(unexpected(&other)),
    }
}

/// Every file under `path` of export `root` (protocol 9), and every empty
/// folder (protocol 10), handed to `emit` batch by batch as the sender scans. Stops (and hangs up) soon
/// after `stop` is set. Returns what a copy would leave out; a sender older
/// than protocol 11 only says how many entries that is.
pub fn list_files(
    addr: SocketAddr,
    cfg: &BrowseConfig,
    root: &str,
    path: Option<&str>,
    stop: &std::sync::atomic::AtomicBool,
    mut emit: impl FnMut(Vec<proto::WireEntry>, Vec<String>),
) -> Result<Issues> {
    let (mut conn, mut fr, version, _) = open(addr, cfg)?;
    if version < proto::LIST_FILES_VERSION {
        return Err(Error::Network(format!(
            "the other PC speaks protocol {version}; listing its files needs {} (update \
             gannet there)",
            proto::LIST_FILES_VERSION
        )));
    }
    let path = path.map(|p| p.trim_matches('/')).filter(|p| !p.is_empty());
    write_msg(
        &mut conn,
        &Msg::ListFiles {
            root: root.to_owned(),
            path: path.map(str::to_owned),
        },
    )
    .map_err(net)?;
    let mut issues = Issues::default();
    loop {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            // Hanging up ends the sender's scan.
            return Ok(Issues::default());
        }
        match recv(&mut fr, &mut conn)? {
            Msg::FileList {
                entries,
                last,
                skipped,
            } => {
                emit(entries, Vec::new());
                if last {
                    let _ = write_msg(&mut conn, &Msg::Bye);
                    if version < proto::ISSUES_VERSION {
                        issues.left_out_total = skipped;
                    }
                    return Ok(issues);
                }
            }
            Msg::EmptyDirs { paths } => emit(Vec::new(), paths),
            Msg::Issues {
                named,
                left_out,
                warnings,
            } => {
                issues = Issues::told(named, left_out, warnings, |_| true);
            }
            Msg::Error { msg, .. } => return Err(Error::Network(msg)),
            other => return Err(unexpected(&other)),
        }
    }
}

/// Offer drop `offer` to the PC at `addr` (the receiving PC). Returns
/// once it took the offer in; its user decides later. With `cfg.expect`
/// set, only that device is offered it.
pub fn send_offer(
    addr: SocketAddr,
    cfg: &BrowseConfig,
    offer: &crate::sender::Offer,
) -> Result<Fingerprint> {
    let msg = Msg::Offer {
        token: offer.token.clone(),
        name: offer.name.clone(),
        item: offer.item.clone(),
        dir: offer.dir,
        files: offer.files,
        bytes: offer.bytes,
        port: offer.port,
    };
    let (peer, answer) = ask_peer(addr, cfg, &msg, "sending")?;
    match answer {
        Msg::OfferAnswer { queued: true, .. } => Ok(peer),
        Msg::OfferAnswer { reason, .. } => Err(Error::Network(format!(
            "the other PC refused the offer: {reason}"
        ))),
        other => Err(unexpected(&other)),
    }
}

/// Tell the PC at `addr` (that offered drop `token`) that it was copied
/// (`done`) or declined.
pub fn close_drop(addr: SocketAddr, cfg: &BrowseConfig, token: &str, done: bool) -> Result<()> {
    let msg = Msg::DropClosed {
        token: token.to_owned(),
        done,
    };
    match ask_peer(addr, cfg, &msg, "drops")?.1 {
        Msg::Ack => Ok(()),
        other => Err(unexpected(&other)),
    }
}

/// Tell the PC at `addr` how the copy it served as `job` ended.
pub fn copy_ended(
    addr: SocketAddr,
    cfg: &BrowseConfig,
    job: u64,
    end: proto::CopyEnd,
) -> Result<()> {
    match ask_peer(addr, cfg, &Msg::CopyEnded { job, end }, "copies")?.1 {
        Msg::Ack => Ok(()),
        other => Err(unexpected(&other)),
    }
}

/// Connect to the PC at `addr` only to learn its fingerprint (`None`: it
/// proves no key, or speaks protocol 6 or older).
pub fn identify(addr: SocketAddr, cfg: &BrowseConfig) -> Result<Option<Fingerprint>> {
    Ok(who_answers(addr, cfg)?.map(|(peer, _)| peer))
}

/// [`identify`], and the newest protocol both PCs speak. Also asks a PC
/// that is too old to encrypt when this one insists on that: only keys and
/// versions are told, and what is asked of it next says why it is refused.
pub fn who_answers(addr: SocketAddr, cfg: &BrowseConfig) -> Result<Option<(Fingerprint, u32)>> {
    let (mut conn, _, version, peer) = open_for(addr, cfg, true)?;
    let _ = write_msg(&mut conn, &Msg::Bye);
    Ok(peer.map(|peer| (peer, version)))
}

/// [`ask`] for a request that needs protocol 8 and both keys. Returns the
/// other PC's fingerprint and its answer.
fn ask_peer(
    addr: SocketAddr,
    cfg: &BrowseConfig,
    request: &Msg,
    what: &str,
) -> Result<(Fingerprint, Msg)> {
    if cfg.key.is_none() {
        return Err(Error::Network(format!("this PC has no key for {what}")));
    }
    let (mut conn, mut fr, version, peer) = open(addr, cfg)?;
    if version < proto::DROP_VERSION {
        return Err(Error::Network(format!(
            "the other PC speaks protocol {version}; {what} needs {} (update gannet there)",
            proto::DROP_VERSION
        )));
    }
    let Some(peer) = peer else {
        return Err(Error::Network("the other PC proves no key".into()));
    };
    write_msg(&mut conn, request).map_err(net)?;
    let answer = recv(&mut fr, &mut conn)?;
    let _ = write_msg(&mut conn, &Msg::Bye);
    match answer {
        Msg::Error { msg, .. } => Err(Error::Network(msg)),
        other => Ok((peer, other)),
    }
}

/// Say hello, send `request`, return the answer (an `Error` from the sender
/// becomes an error here).
fn ask(addr: SocketAddr, cfg: &BrowseConfig, request: &Msg) -> Result<Msg> {
    let (mut conn, mut fr, version, _) = open(addr, cfg)?;
    if version < BROWSE_VERSION {
        return Err(Error::Network(format!(
            "the sender speaks protocol {version}; browsing needs {BROWSE_VERSION} \
             (update gannet on the sender)"
        )));
    }
    write_msg(&mut conn, request).map_err(net)?;
    let answer = recv(&mut fr, &mut conn)?;
    let _ = write_msg(&mut conn, &Msg::Bye);
    match answer {
        Msg::Error { msg, .. } => Err(Error::Network(msg)),
        other => Ok(other),
    }
}

/// Connect, say hello and, on protocol 7, prove keys. Returns the
/// connection, the version and the sender's fingerprint.
fn open(addr: SocketAddr, cfg: &BrowseConfig) -> Result<Opened> {
    open_for(addr, cfg, false)
}

type Opened = (Wire<TcpStream>, FrameReader, u32, Option<Fingerprint>);

/// [`open`], maybe `only_to_identify` the other PC.
fn open_for(addr: SocketAddr, cfg: &BrowseConfig, only_to_identify: bool) -> Result<Opened> {
    let io = |e: std::io::Error| Error::Network(e.to_string());
    let conn = TcpStream::connect_timeout(&addr, cfg.connect_timeout).map_err(io)?;
    let _ = conn.set_nodelay(true);
    conn.set_read_timeout(Some(cfg.answer_timeout))
        .map_err(io)?;
    let mut conn = Wire::new(conn);
    let mut fr = FrameReader::new();
    write_msg(&mut conn, &proto::hello("gannet browse")).map_err(net)?;
    let version = match recv(&mut fr, &mut conn)? {
        Msg::Hello {
            min_version,
            max_version,
            ..
        } => proto::negotiate(min_version, max_version).map_err(net)?,
        Msg::Error { msg, .. } => return Err(Error::Network(format!("sender refused: {msg}"))),
        other => return Err(unexpected(&other)),
    };
    let encrypt = cfg.encrypt && !(only_to_identify && version < proto::ENCRYPTION_VERSION);
    secure::agree_as_receiver(&mut conn, &mut fr, version, encrypt).map_err(net)?;
    let peer = if auth::authenticates(version) {
        let binding = conn.binding().map_err(io)?;
        let me = cfg.key.as_deref();
        auth::prove_as_receiver(&mut conn, &mut fr, me, cfg.expect, binding.as_ref())
            .map_err(net)?
    } else if cfg.expect != Expect::Anyone {
        return Err(Error::Network(format!(
            "the sender speaks protocol {version}, too old to prove which device it is"
        )));
    } else {
        None
    };
    Ok((conn, fr, version, peer))
}

fn recv(fr: &mut FrameReader, conn: &mut Wire<TcpStream>) -> Result<Msg> {
    match fr.read(conn).map_err(net)? {
        Frame::Control(m) => Ok(m),
        Frame::Data(..) => Err(Error::Network("unexpected data from the sender".into())),
    }
}

fn unexpected(msg: &Msg) -> Error {
    Error::Network(format!("unexpected answer from the sender: {msg:?}"))
}

fn net(e: proto::ProtoError) -> Error {
    Error::Network(e.to_string())
}
