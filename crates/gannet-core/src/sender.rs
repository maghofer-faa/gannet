//! Sender engine: serves exported roots to receivers over the wire protocol.
//!
//! The sender is passive and read-only. A receiver connects, opens a job on
//! an exported root (optionally a sub-path inside it) and gets the manifest.
//! From then on the sender only answers [`Msg::Read`] requests by manifest
//! ID: it never opens a path the receiver sent, so a receiver cannot reach
//! anything outside the scanned tree. Symlinks are never followed (the
//! scanner skips them), and `..`, drive letters, `\\?\` prefixes and
//! alternate data streams (`file:stream`) are rejected by
//! [`validate_rel_path`](crate::scan::validate_rel_path).
//!
//! Before serving a file the sender checks that its size and mtime still
//! match the manifest and checks again after the last byte is read; if the
//! file changed it answers [`Msg::Changed`] instead of [`Msg::FileEnd`], so a
//! file modified mid-copy can never verify.
//!
//! Files are read with unbuffered I/O ([`DirectFile`]) and hashed (XXH3-128)
//! as they are read. Each connection serves its read requests in order; the
//! receiver gets many files in flight by opening several streams on the same
//! job ([`Msg::AttachJob`]), each served by its own thread.
//!
//! Flow control: the sender never sends more payload bytes than the receiver
//! has granted with [`Msg::Credit`]. When credit runs out it blocks reading
//! control messages until more arrives.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak, mpsc};
use std::time::{Duration, Instant};

use gannet_sys::aligned::{ALIGN, AlignedBuf};
use gannet_sys::direct::DirectFile;
/// Whether a path is on a network share (used for [`ReadMode::Auto`]).
pub use gannet_sys::direct::is_network_path;

use crate::auth::{self, Fingerprint, LocalKey};
use crate::filter::Filter;
use crate::frames::GapFinder;
use crate::hash::{Digest, Hasher};
use crate::issues::Issues;
use crate::manifest::{FileId, ManifestEntry, UnixNanos};
use crate::proto::{
    self, ErrorCode, Frame, FrameReader, MAX_CHUNK, Msg, ProtoError, WireEntry, WireMeta,
    write_data, write_msg,
};
use crate::scan::{Found, ScanIssue, join_rel, to_unix_nanos};
use crate::secure::{self, Wire};
use crate::sources::Source;

/// Sender settings.
#[derive(Debug, Clone)]
pub struct SenderConfig {
    /// Exported roots by name. Only these trees are ever read.
    pub exports: HashMap<String, PathBuf>,
    /// Read size per unbuffered read (rounded up to the alignment).
    pub chunk: usize,
    /// Manifest entries per [`Msg::ManifestBatch`].
    pub manifest_batch: usize,
    /// Name sent in [`Msg::Hello`].
    pub agent: String,
    /// How source files are read.
    pub read_mode: ReadMode,
    /// This agent's key, proved to protocol 7 receivers. Without one the
    /// sender is anonymous and cannot pair.
    pub key: Option<Arc<LocalKey>>,
    /// Who answers a receiver's request to pair; none: pairing is refused.
    pub pairing: Option<Arc<dyn PairingHandler>>,
    /// Who takes offers of drops and hears what becomes of this PC's own
    /// drops; none: offers are refused.
    pub drops: Option<Arc<dyn DropHandler>>,
    /// Only take encrypted connections; [`Sender::set_encrypt`] changes it.
    pub encrypt: bool,
    /// Tests: pause after each scanned entry, to simulate a slow share.
    /// Zero (the default) in real use.
    #[doc(hidden)]
    pub scan_delay: Duration,
}

/// Answers requests to pair, usually by asking this PC's user.
pub trait PairingHandler: Send + Sync + std::fmt::Debug {
    /// The device `peer` (which calls itself `name`) asks to pair. Blocks
    /// until the user answers or the request runs out.
    fn request(&self, peer: Fingerprint, name: &str) -> PairDecision;
}

/// The answer to a request to pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairDecision {
    /// Accepted: the asking device is now trusted here.
    pub accepted: bool,
    /// This PC's name, for the asking device to show.
    pub name: String,
    /// Why not, when not accepted.
    pub reason: String,
}

/// Takes offers of drops from other PCs, and hears what happens to the
/// drops this PC offered.
pub trait DropHandler: Send + Sync + std::fmt::Debug {
    /// Device `peer`, connected from `from`, offers a drop. Return quickly
    /// (the user decides later); an error refuses it with that reason.
    fn offer(
        &self,
        peer: Fingerprint,
        from: Option<SocketAddr>,
        offer: &Offer,
    ) -> Result<(), String>;
    /// `peer` opened a job on this PC's drop `token`.
    fn opened(&self, peer: Fingerprint, token: &str);
    /// `peer` is done with drop `token`: copied, or declined.
    fn closed(&self, peer: Fingerprint, token: &str, done: bool);
}

/// An offer of a drop, as [`Msg::Offer`] carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// The drop's token; the receiving PC copies `drop/<token>`.
    pub token: String,
    /// The sending PC's name.
    pub name: String,
    /// The file's or folder's name.
    pub item: String,
    /// Whether it is a folder.
    pub dir: bool,
    /// Files in it.
    pub files: u64,
    /// Bytes in it.
    pub bytes: u64,
    /// Where the sending PC listens.
    pub port: u16,
}

/// A drop this PC offers: a one-time export only `peer` may copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropExport {
    /// The file or folder, or several.
    pub source: Source,
    /// What of it is offered: files this leaves out are not named to the
    /// receiver. Paths are those inside the folder.
    pub filter: Filter,
    /// The only device that may copy it.
    pub peer: Fingerprint,
    /// After this it cannot be opened any more (jobs already open carry
    /// on).
    pub until: std::time::SystemTime,
}

/// Who may see and copy an export.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Audience {
    /// Any receiver that can reach this PC, also older agents (protocol 6
    /// or older) and ones without a key. Exports without an audience are
    /// open to anyone.
    #[default]
    Anyone,
    /// Devices this PC trusts (see [`Sender::set_trusted`]).
    Trusted,
    /// Only these devices.
    Devices(Vec<Fingerprint>),
}

impl Audience {
    /// Whether a receiver that proved `peer` (or nothing) may see it, given
    /// the devices this PC trusts.
    pub fn admits(&self, peer: Option<&Fingerprint>, trusted: &HashSet<Fingerprint>) -> bool {
        match self {
            Self::Anyone => true,
            Self::Trusted => peer.is_some_and(|p| trusted.contains(p)),
            Self::Devices(list) => peer.is_some_and(|p| list.contains(p)),
        }
    }
}

/// Who may see what: the trusted devices and each export's audience.
#[derive(Debug, Default)]
struct Access {
    trusted: HashSet<Fingerprint>,
    audiences: HashMap<String, Audience>,
}

/// How the sender reads source files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReadMode {
    /// Buffered for exports on network shares, unbuffered otherwise.
    #[default]
    Auto,
    /// Always bypass the OS cache (fastest for local NVMe/RAID).
    Direct,
    /// Always read through the OS cache with a sequential hint (lets an SMB
    /// or NFS client read ahead).
    Buffered,
}

impl Default for SenderConfig {
    fn default() -> Self {
        Self {
            exports: HashMap::new(),
            chunk: 16 << 20,
            manifest_batch: 4096,
            agent: format!("gannet {}", crate::VERSION),
            read_mode: ReadMode::Auto,
            key: None,
            pairing: None,
            drops: None,
            encrypt: false,
            scan_delay: Duration::ZERO,
        }
    }
}

/// Where a job's files are.
#[derive(Debug)]
enum Base {
    /// Manifest paths are relative to this folder.
    Folder(PathBuf),
    /// They start with the name of one of several sources.
    Several(Source),
}

/// One opened job: the tree being scanned. Entries grow while the scan
/// runs; an entry is added before the batch naming it is sent, so any ID a
/// receiver can ask for is already here.
#[derive(Debug)]
struct Job {
    id: u64,
    /// Where the files of the manifest are.
    base: Base,
    entries: RwLock<Vec<ManifestEntry>>,
    /// Read through the OS cache instead of unbuffered.
    buffered: bool,
    /// The device that opened it; only it may attach more streams.
    peer: Option<Fingerprint>,
    /// What was asked for: the export (or `drop/<token>`) and the path in it.
    root: String,
    sub: Option<String>,
    /// What of it is offered (a drop can leave files out).
    filter: Filter,
    /// When it was opened, seconds since the Unix epoch.
    started_unix: u64,
    /// What was sent, and whether it was stopped: shared with the
    /// sender's list, which keeps it after the job ends.
    stats: Arc<JobStats>,
}

/// A job's counters, kept by the sender after the job ends.
#[derive(Debug, Default)]
struct JobStats {
    /// Bytes and files sent so far (a file counts once it is sent whole).
    bytes_sent: AtomicU64,
    files_sent: AtomicU64,
    /// What the scan found.
    files_total: AtomicU64,
    bytes_total: AtomicU64,
    /// Files and bytes of it the receiver fetches, once it said so.
    wanted: std::sync::OnceLock<(u64, u64)>,
    /// Stopped on this PC: every read is refused from now on.
    stopped: AtomicBool,
    /// How it ended, once the receiver said so.
    end: std::sync::OnceLock<proto::CopyEnd>,
}

/// Ended jobs [`Sender::outbound`] keeps listing.
const ENDED_KEPT: usize = 20;

/// A job a receiver is copying from this sender, as [`Sender::outbound`]
/// reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundJob {
    pub id: u64,
    /// The export, or `drop/<token>` for a drop.
    pub root: String,
    /// The folder or file in it, if one was asked for.
    pub sub: Option<String>,
    /// The receiving device's key, if it proved one.
    pub peer: Option<Fingerprint>,
    /// Where it connected from.
    pub from: Option<SocketAddr>,
    /// What the receiver fetches, or what the scan found so far until it
    /// says so (see `wanted_known`).
    pub files_total: u64,
    pub bytes_total: u64,
    /// The totals are what the receiver fetches (protocol 10).
    pub wanted_known: bool,
    pub files_sent: u64,
    pub bytes_sent: u64,
    pub started_unix: u64,
    pub stopped: bool,
    /// The receiver is done with it (finished, stopped or gone).
    pub ended: bool,
    /// The receiver says how it ended (protocol 13, with a key), and what
    /// it said. It says so a little after `ended`, and not at all if it
    /// lost the connection.
    pub tells_end: bool,
    pub end: Option<proto::CopyEnd>,
}

/// Why a read of a stopped job is refused.
const STOPPED: &str = "stopped by the sending PC";
/// A folder is listed for this long at most, but at least so many entries of
/// it; the one who asked waits 20 seconds.
const LISTING_TIME: Duration = Duration::from_secs(10);
const LISTED_ANYWAY: usize = 5000;

impl Job {
    /// Reply to `OpenJob`/`AttachJob`. Counts are what is known so far; the
    /// manifest batches carry the rest.
    fn opened(&self) -> Msg {
        let entries = self.entries.read().unwrap_or_else(|p| p.into_inner());
        Msg::JobOpened {
            job: self.id,
            files: entries.len() as u64,
            bytes: entries.iter().map(|e| e.size).sum(),
            skipped: 0,
        }
    }

    /// The file a manifest entry names.
    fn path(&self, entry: &ManifestEntry) -> PathBuf {
        match &self.base {
            Base::Folder(base) => join_rel(base, &entry.rel_path),
            // Always found: the manifest was made from these sources.
            Base::Several(s) => s.file(&entry.rel_path).unwrap_or_default(),
        }
    }

    fn entry(&self, id: FileId) -> Option<ManifestEntry> {
        let entries = self.entries.read().unwrap_or_else(|p| p.into_inner());
        let e = entries.get(usize::try_from(id).ok()?)?;
        (e.id == id).then(|| e.clone())
    }

    /// Take over the size and time just reported in a [`Msg::Changed`], so
    /// that the receiver can ask for the file as it is now.
    fn refresh(&self, id: FileId, size: u64, mtime: UnixNanos) {
        let mut entries = self.entries.write().unwrap_or_else(|p| p.into_inner());
        if let Some(e) = usize::try_from(id).ok().and_then(|i| entries.get_mut(i))
            && e.id == id
        {
            e.size = size;
            e.mtime = mtime;
        }
    }
}

/// Stops a [`Sender::listen_until`] loop from another thread. Cheap to
/// clone; every clone stops the same loop.
#[derive(Debug, Clone, Default)]
pub struct StopListening {
    stopped: Arc<std::sync::atomic::AtomicBool>,
    wake: Arc<Mutex<Option<std::net::SocketAddr>>>,
}

impl StopListening {
    /// Stop accepting connections. The loop notices at once: a connection
    /// to the listener wakes its blocked accept.
    pub fn stop(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(addr) = *self.wake.lock().unwrap_or_else(|p| p.into_inner()) {
            let _ = std::net::TcpStream::connect(addr);
        }
    }

    /// Whether [`StopListening::stop`] was called.
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Serves exported roots. Share it between connection threads with [`Arc`].
#[derive(Debug)]
pub struct Sender {
    cfg: SenderConfig,
    /// Exported roots now in effect: `cfg.exports` at start, replaced by
    /// [`Sender::set_exports`]. Jobs already open keep their root.
    exports: std::sync::RwLock<HashMap<String, PathBuf>>,
    /// Trusted devices and export audiences.
    access: RwLock<Access>,
    /// Drops by token.
    drops: RwLock<HashMap<String, DropExport>>,
    /// Jobs stay attachable while at least one stream holds them.
    jobs: Mutex<HashMap<u64, Weak<Job>>>,
    /// Every job opened, oldest first, the ended ones kept a while.
    outbound: Mutex<Vec<OutboundEntry>>,
    /// Only encrypted connections: `cfg.encrypt` at start.
    encrypt: AtomicBool,
    next_job: AtomicU64,
}

/// A job in [`Sender::outbound`]'s list.
#[derive(Debug)]
struct OutboundEntry {
    job: Weak<Job>,
    stats: Arc<JobStats>,
    info: OutboundJob,
}

/// Why a read request could not be served.
enum Refusal {
    Error(ErrorCode, String),
    Changed { size: u64, mtime: UnixNanos },
    Cancelled,
}

impl Sender {
    /// New sender with the given exports.
    pub fn new(cfg: SenderConfig) -> Arc<Self> {
        Arc::new(Self {
            exports: std::sync::RwLock::new(cfg.exports.clone()),
            access: RwLock::new(Access::default()),
            drops: RwLock::new(HashMap::new()),
            encrypt: AtomicBool::new(cfg.encrypt),
            cfg,
            jobs: Mutex::new(HashMap::new()),
            outbound: Mutex::new(Vec::new()),
            next_job: AtomicU64::new(1),
        })
    }

    /// Only take encrypted connections from now on, or any. Those that are
    /// open stay as they are.
    pub fn set_encrypt(&self, on: bool) {
        self.encrypt.store(on, Ordering::Relaxed);
    }

    /// Replace the exported roots. New jobs see the new set at once; jobs
    /// already open keep reading the root they were opened on.
    pub fn set_exports(&self, exports: HashMap<String, PathBuf>) {
        *self.exports.write().unwrap_or_else(|p| p.into_inner()) = exports;
    }

    /// Replace the devices this PC trusts. Takes effect for new requests;
    /// jobs already open carry on.
    pub fn set_trusted(&self, trusted: impl IntoIterator<Item = Fingerprint>) {
        self.access
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .trusted = trusted.into_iter().collect();
    }

    /// Replace the exports' audiences. An export without one is open to
    /// anyone.
    pub fn set_audiences(&self, audiences: HashMap<String, Audience>) {
        self.access
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .audiences = audiences;
    }

    /// Replace the drops this PC offers, by token. Jobs already open carry
    /// on.
    pub fn set_drops(&self, drops: HashMap<String, DropExport>) {
        *self.drops.write().unwrap_or_else(|p| p.into_inner()) = drops;
    }

    /// The folder or file behind `root` for `peer`, and what of it is
    /// offered: an export it may see, or a drop meant for it. `None` looks
    /// the same as a missing export.
    fn root_source(&self, root: &str, peer: Option<&Fingerprint>) -> Option<(Source, Filter)> {
        if let Some(token) = proto::drop_token(root) {
            let drops = self.drops.read().unwrap_or_else(|p| p.into_inner());
            return drops
                .get(token)
                .filter(|d| peer == Some(&d.peer) && std::time::SystemTime::now() < d.until)
                .map(|d| (d.source.clone(), d.filter.clone()));
        }
        self.exports
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(root)
            .filter(|_| self.admits(root, peer))
            .map(|path| (path.clone().into(), Filter::default()))
    }

    /// Like [`root_source`](Self::root_source), for looking around in it:
    /// not for several sources, which only this PC's own copies have.
    fn root_path(&self, root: &str, peer: Option<&Fingerprint>) -> Option<(PathBuf, Filter)> {
        match self.root_source(root, peer)? {
            (Source::One(path), filter) => Some((path, filter)),
            (Source::Several(_), _) => None,
        }
    }

    /// Whether `peer` may see export `root` (it need not exist).
    fn admits(&self, root: &str, peer: Option<&Fingerprint>) -> bool {
        let access = self.access.read().unwrap_or_else(|p| p.into_inner());
        access
            .audiences
            .get(root)
            .is_none_or(|a| a.admits(peer, &access.trusted))
    }

    /// The exported roots now in effect.
    pub fn exports(&self) -> HashMap<String, PathBuf> {
        self.exports
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Accept connections forever, one thread per connection.
    pub fn listen(self: &Arc<Self>, listener: TcpListener) -> std::io::Result<()> {
        self.listen_until(listener, &StopListening::default())
    }

    /// Accept connections, one thread per connection, until `stop` is
    /// used. Connections already accepted carry on; only new ones are
    /// refused, by closing the listener.
    pub fn listen_until(
        self: &Arc<Self>,
        listener: TcpListener,
        stop: &StopListening,
    ) -> std::io::Result<()> {
        // The address a stop connects to, to wake the blocked accept.
        let mut wake = listener.local_addr()?;
        if wake.ip().is_unspecified() {
            wake.set_ip(match wake {
                std::net::SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
                std::net::SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
            });
        }
        *stop.wake.lock().unwrap_or_else(|p| p.into_inner()) = Some(wake);
        for conn in listener.incoming() {
            if stop.is_stopped() {
                break;
            }
            let conn = match conn {
                Ok(c) => c,
                // A connection that died while queued (e.g. after a network
                // drop) must not stop the listener.
                Err(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    continue;
                }
            };
            // Best effort; small control messages should not wait for Nagle.
            let _ = conn.set_nodelay(true);
            // A receiver that vanished must not pin this thread forever.
            let _ = conn.set_write_timeout(Some(std::time::Duration::from_secs(60)));
            let _ = conn.set_read_timeout(Some(std::time::Duration::from_secs(30 * 60)));
            let me = Arc::clone(self);
            let from = conn.peer_addr().ok();
            std::thread::spawn(move || {
                // Errors end only this connection; the receiver retries.
                let _ = me.serve_from(conn, from);
            });
        }
        Ok(())
    }

    /// Serve one connection until the receiver says `Bye` or disconnects.
    pub fn serve<S: Read + Write>(&self, conn: S) -> Result<(), ProtoError> {
        self.serve_from(conn, None)
    }

    /// [`Sender::serve`] for a connection from `from` (offers of drops are
    /// copied back from that address).
    pub fn serve_from<S: Read + Write>(
        &self,
        conn: S,
        from: Option<SocketAddr>,
    ) -> Result<(), ProtoError> {
        let mut conn = Wire::new(conn);
        // The same for all of this connection.
        let encrypt = self.encrypt.load(Ordering::Relaxed);
        let mut fr = FrameReader::new();

        let version = match next_msg(&mut fr, &mut conn)? {
            Msg::Hello {
                min_version,
                max_version,
                ..
            } => match proto::negotiate(min_version, max_version) {
                Ok(v) if encrypt && v < proto::ENCRYPTION_VERSION => {
                    let e = secure::agree_as_sender(&mut conn, &mut fr, v, encrypt);
                    if let Err(e) = &e {
                        send_error(&mut conn, None, ErrorCode::Protocol, e.to_string())?;
                    }
                    return e;
                }
                Ok(v) => {
                    write_msg(&mut conn, &proto::hello(self.cfg.agent.clone()))?;
                    v
                }
                Err(e) => {
                    send_error(&mut conn, None, ErrorCode::Protocol, e.to_string())?;
                    return Err(e);
                }
            },
            other => return protocol_error(&mut conn, "expected Hello", &other),
        };

        // Protocol 14: encrypted from here on, if either PC wants that.
        secure::agree_as_sender(&mut conn, &mut fr, version, encrypt)?;
        let binding = conn.binding()?;

        // Protocol 7: who is asking.
        let peer = if auth::authenticates(version) {
            match next_msg(&mut fr, &mut conn)? {
                Msg::AuthHello { key, nonce } => {
                    let me = self.cfg.key.as_deref();
                    auth::prove_as_sender(&mut conn, &mut fr, me, key, nonce, binding.as_ref())?
                }
                other => return protocol_error(&mut conn, "expected AuthHello", &other),
            }
        } else {
            None
        };

        // Browse requests (protocol 6) and pairing (protocol 7) come before
        // any job, as many as the receiver likes; a job request ends them.
        let mut next = next_msg(&mut fr, &mut conn)?;
        if version >= proto::BROWSE_VERSION {
            loop {
                match next {
                    Msg::ListExports => write_msg(&mut conn, &self.list_exports(peer.as_ref()))?,
                    Msg::ListDir { root, path } => {
                        match self.list_dir(&root, path.as_deref(), peer.as_ref()) {
                            Ok(listing) => write_msg(&mut conn, &listing)?,
                            Err((code, msg)) => send_error(&mut conn, None, code, msg)?,
                        }
                    }
                    Msg::ListFiles { root, path } if version >= proto::LIST_FILES_VERSION => {
                        self.list_files(&mut conn, &root, path.as_deref(), peer.as_ref(), version)?;
                    }
                    Msg::Pair { name } if auth::authenticates(version) => {
                        write_msg(&mut conn, &self.pair(peer, &name))?;
                    }
                    Msg::Offer {
                        token,
                        name,
                        item,
                        dir,
                        files,
                        bytes,
                        port,
                    } if version >= proto::DROP_VERSION => {
                        let offer = Offer {
                            token,
                            name,
                            item,
                            dir,
                            files,
                            bytes,
                            port,
                        };
                        write_msg(&mut conn, &self.offer(peer, from, &offer))?;
                    }
                    Msg::DropClosed { token, done } if version >= proto::DROP_VERSION => {
                        if let (Some(peer), Some(h)) = (peer, &self.cfg.drops) {
                            let owned = self
                                .drops
                                .read()
                                .unwrap_or_else(|p| p.into_inner())
                                .get(&token)
                                .is_some_and(|d| d.peer == peer);
                            if owned {
                                h.closed(peer, &token, done);
                            }
                        }
                        write_msg(&mut conn, &Msg::Ack)?;
                    }
                    Msg::CopyEnded { job, end } if version >= proto::ENDED_VERSION => {
                        self.copy_ended(job, peer, end);
                        write_msg(&mut conn, &Msg::Ack)?;
                    }
                    _ => break,
                }
                next = match fr.read(&mut conn) {
                    Ok(Frame::Control(m)) => m,
                    Ok(Frame::Data(..)) => {
                        return Err(ProtoError::Malformed("data frame from receiver".into()));
                    }
                    // A browsing receiver may just hang up.
                    Err(ProtoError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                };
            }
        }

        let job = match next {
            Msg::OpenJob { root, sub_path } => {
                match self.open_job(&root, sub_path.as_deref(), peer, from, version) {
                    Ok((job, target)) => {
                        if let (Some(token), Some(peer), Some(h)) =
                            (proto::drop_token(&root), peer, &self.cfg.drops)
                        {
                            h.opened(peer, token);
                        }
                        write_msg(&mut conn, &job.opened())?;
                        if !self.send_manifest(&mut conn, &job, &target, version)? {
                            return Ok(());
                        }
                        job
                    }
                    Err((code, msg)) => {
                        send_error(&mut conn, None, code, msg)?;
                        return Ok(());
                    }
                }
            }
            Msg::AttachJob { job } => match self.attach(job, peer.as_ref()) {
                Some(job) => {
                    write_msg(&mut conn, &job.opened())?;
                    job
                }
                None => {
                    send_error(
                        &mut conn,
                        None,
                        ErrorCode::NoSuchJob,
                        format!("job {job} is not open"),
                    )?;
                    return Ok(());
                }
            },
            Msg::Bye => return Ok(()),
            other => return protocol_error(&mut conn, "expected OpenJob or AttachJob", &other),
        };

        let mut stream = Stream {
            conn,
            fr,
            credit: 0,
            queue: VecDeque::new(),
            hashes: VecDeque::new(),
            bufs: Vec::new(),
            chunk: self.cfg.chunk.max(ALIGN),
        };
        stream.run(&job)
    }

    /// Answer a request to pair from `peer`.
    fn pair(&self, peer: Option<Fingerprint>, name: &str) -> Msg {
        let refuse = |reason: &str| Msg::PairAnswer {
            accepted: false,
            name: String::new(),
            reason: reason.into(),
        };
        let (Some(peer), Some(_), Some(handler)) = (peer, &self.cfg.key, &self.cfg.pairing) else {
            return refuse(if peer.is_none() {
                "the asking PC proved no key"
            } else {
                "this PC does not pair"
            });
        };
        let d = handler.request(peer, name);
        Msg::PairAnswer {
            accepted: d.accepted,
            name: d.name,
            reason: d.reason,
        }
    }

    /// Take an offer of a drop from `peer`.
    fn offer(&self, peer: Option<Fingerprint>, from: Option<SocketAddr>, offer: &Offer) -> Msg {
        let result = match (peer, &self.cfg.drops) {
            (None, _) => Err("the sending PC proved no key".to_string()),
            (_, None) => Err("this PC does not take drops".to_string()),
            (Some(peer), Some(h)) => h.offer(peer, from, offer),
        };
        match result {
            Ok(()) => Msg::OfferAnswer {
                queued: true,
                reason: String::new(),
            },
            Err(reason) => Msg::OfferAnswer {
                queued: false,
                reason,
            },
        }
    }

    /// The names of the exports `peer` may see, sorted.
    fn list_exports(&self, peer: Option<&Fingerprint>) -> Msg {
        let mut names: Vec<String> = self
            .exports
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .filter(|name| self.admits(name, peer))
            .cloned()
            .collect();
        names.sort();
        Msg::Exports { names }
    }

    /// One folder of an export: folders first, then files, by name. Links
    /// and names a copy would leave out are not listed.
    fn list_dir(
        &self,
        root: &str,
        path: Option<&str>,
        peer: Option<&Fingerprint>,
    ) -> Result<Msg, (ErrorCode, String)> {
        let (export, filter) = self
            .root_path(root, peer)
            .ok_or_else(|| (ErrorCode::NoSuchRoot, not_exported(root)))?;
        // `path` was validated by the codec.
        let shown = path.map_or_else(|| root.to_owned(), |p| format!("{root}/{p}"));
        let dir = inside(&export, path).map_err(|why| {
            (
                ErrorCode::NoSuchRoot,
                format!("cannot list {shown:?}: {why}"),
            )
        })?;
        let read = fs::read_dir(&dir)
            .map_err(|e| (ErrorCode::NoSuchRoot, format!("cannot list {shown:?}: {e}")))?;
        let mut entries = Vec::new();
        let mut truncated = false;
        let mut bytes = 0;
        let begun = Instant::now();
        for item in read.flatten() {
            let Some(name) = item.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if crate::scan::validate_rel_path(&name).is_err() {
                continue;
            }
            // What the folder itself says: asking each file takes minutes in
            // a large folder on a network share.
            let Ok(meta) = item.metadata() else {
                continue;
            };
            if meta.file_type().is_symlink() || !(meta.is_dir() || meta.is_file()) {
                continue;
            }
            let mtime = meta.modified().map_or(0, to_unix_nanos);
            if meta.is_file()
                && filter
                    .left_out(&in_root(path, &name), meta.len(), mtime)
                    .is_some()
            {
                continue;
            }
            let entry = proto::WireDirEntry {
                name,
                dir: meta.is_dir(),
                size: if meta.is_file() { meta.len() } else { 0 },
                mtime,
            };
            bytes += entry.wire_len();
            let late = entries.len() >= LISTED_ANYWAY && begun.elapsed() > LISTING_TIME;
            if bytes > proto::MAX_LISTING || late {
                truncated = true;
                break;
            }
            entries.push(entry);
        }
        entries.sort_by_cached_key(|e| (!e.dir, e.name.to_lowercase()));
        Ok(Msg::DirListing { entries, truncated })
    }

    /// Answer `ListFiles`: every file under `path` of export `root`, in
    /// batches as the scan finds them (at least each second). Stops when
    /// the receiver hangs up.
    fn list_files<S: Write>(
        &self,
        conn: &mut S,
        root: &str,
        path: Option<&str>,
        peer: Option<&Fingerprint>,
        version: u32,
    ) -> Result<(), ProtoError> {
        let Some((export, filter)) = self.root_path(root, peer) else {
            return send_error(conn, None, ErrorCode::NoSuchRoot, not_exported(root));
        };
        let shown = path.map_or_else(|| root.to_owned(), |p| format!("{root}/{p}"));
        let dir = match inside(&export, path) {
            Ok(d) => d,
            Err(why) => {
                return send_error(
                    conn,
                    None,
                    ErrorCode::NoSuchRoot,
                    format!("cannot list {shown:?}: {why}"),
                );
            }
        };
        let stop = std::sync::atomic::AtomicBool::new(false);
        let mut batch = Vec::new();
        let mut empty_dirs = Vec::new();
        let mut sent = std::time::Instant::now();
        let mut failed: Option<ProtoError> = None;
        let folder = folder_of(path, &dir);
        let scanned = crate::scan::scan_stream_stoppable(&dir, &stop, |found| {
            if failed.is_some() || left_out(&filter, folder, &found) {
                return;
            }
            match found {
                Found::File(e) => batch.push(proto::WireEntry::from(&e)),
                Found::EmptyDir(d) => empty_dirs.push(d),
            }
            if batch.len() + empty_dirs.len() >= proto::MAX_FILE_LIST_BATCH
                || sent.elapsed() >= std::time::Duration::from_secs(1)
            {
                let entries = std::mem::take(&mut batch);
                if let Err(e) = send_empty_dirs(conn, &mut empty_dirs, version).and_then(|_| {
                    write_msg(
                        conn,
                        &Msg::FileList {
                            entries,
                            last: false,
                            skipped: 0,
                        },
                    )
                }) {
                    failed = Some(e);
                    stop.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                sent = std::time::Instant::now();
            }
        });
        if let Some(e) = failed {
            return Err(e);
        }
        match scanned {
            Ok(issues) => {
                send_empty_dirs(conn, &mut empty_dirs, version)?;
                let skipped = send_issues(conn, &issues, &filter, folder, version)?;
                write_msg(
                    conn,
                    &Msg::FileList {
                        entries: batch,
                        last: true,
                        skipped,
                    },
                )
            }
            Err(e) => send_error(
                conn,
                None,
                ErrorCode::NoSuchRoot,
                format!("cannot list {shown:?}: {e}"),
            ),
        }
    }

    /// Register a job on `root`/`sub`. The scan itself runs in
    /// [`send_manifest`](Self::send_manifest), so other streams can attach
    /// and fetch while it is still going. An export `peer` may not see is
    /// refused as if it did not exist.
    fn open_job(
        &self,
        root: &str,
        sub: Option<&str>,
        peer: Option<Fingerprint>,
        from: Option<SocketAddr>,
        version: u32,
    ) -> Result<(Arc<Job>, Source), (ErrorCode, String)> {
        let no_scan = |why: String| {
            (
                ErrorCode::NoSuchRoot,
                format!("cannot scan {root:?}: {why}"),
            )
        };
        let Some((export, filter)) = self.root_source(root, peer.as_ref()) else {
            return Err((ErrorCode::NoSuchRoot, not_exported(root)));
        };
        let buffered = match self.cfg.read_mode {
            ReadMode::Direct => false,
            ReadMode::Buffered => true,
            ReadMode::Auto => export.paths().into_iter().any(is_network_path),
        };
        let (base, target) = match export {
            Source::One(export) => {
                // `sub` was validated by the codec; join it component by
                // component.
                let target = inside(&export, sub).map_err(no_scan)?;
                let meta = fs::symlink_metadata(&target).map_err(|e| no_scan(e.to_string()))?;
                let base = if meta.is_file() {
                    target.parent().map_or_else(PathBuf::new, Path::to_path_buf)
                } else {
                    target.clone()
                };
                (Base::Folder(base), Source::One(target))
            }
            several if sub.is_none() => (Base::Several(several.clone()), several),
            _ => return Err(no_scan("it is several files or folders".into())),
        };
        let id = self.next_job.fetch_add(1, Ordering::Relaxed);
        let job = Arc::new(Job {
            id,
            base,
            entries: RwLock::new(Vec::new()),
            buffered,
            peer,
            root: root.to_owned(),
            sub: sub.map(str::to_owned),
            filter,
            started_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            stats: Arc::new(JobStats::default()),
        });
        {
            let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
            outbound.push(OutboundEntry {
                job: Arc::downgrade(&job),
                stats: Arc::clone(&job.stats),
                info: OutboundJob {
                    id,
                    root: job.root.clone(),
                    sub: job.sub.clone(),
                    peer,
                    from,
                    files_total: 0,
                    bytes_total: 0,
                    wanted_known: false,
                    files_sent: 0,
                    bytes_sent: 0,
                    started_unix: job.started_unix,
                    stopped: false,
                    ended: false,
                    tells_end: peer.is_some() && version >= proto::ENDED_VERSION,
                    end: None,
                },
            });
            // Keep the running ones and the last few that ended.
            let ended = outbound
                .iter()
                .filter(|e| e.job.strong_count() == 0)
                .count();
            let mut drop = ended.saturating_sub(ENDED_KEPT);
            outbound.retain(|e| {
                if drop > 0 && e.job.strong_count() == 0 {
                    drop -= 1;
                    false
                } else {
                    true
                }
            });
        }
        let mut jobs = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        jobs.retain(|_, w| w.strong_count() > 0);
        jobs.insert(id, Arc::downgrade(&job));
        Ok((job, target))
    }

    /// Job `id`, if it is open and `peer` opened it (job IDs are easy to
    /// guess; the device is not).
    /// The jobs receivers are copying from this sender now, oldest first.
    pub fn outbound(&self) -> Vec<OutboundJob> {
        let outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
        outbound
            .iter()
            .map(|e| {
                // A running job: what its scan found so far.
                if let Some(job) = e.job.upgrade() {
                    let entries = job.entries.read().unwrap_or_else(|p| p.into_inner());
                    e.stats
                        .files_total
                        .store(entries.len() as u64, Ordering::Relaxed);
                    e.stats
                        .bytes_total
                        .store(entries.iter().map(|x| x.size).sum(), Ordering::Relaxed);
                }
                let wanted = e.stats.wanted.get().copied();
                let (files_total, bytes_total) = wanted.unwrap_or_else(|| {
                    (
                        e.stats.files_total.load(Ordering::Relaxed),
                        e.stats.bytes_total.load(Ordering::Relaxed),
                    )
                });
                OutboundJob {
                    files_total,
                    bytes_total,
                    wanted_known: wanted.is_some(),
                    files_sent: e.stats.files_sent.load(Ordering::Relaxed),
                    bytes_sent: e.stats.bytes_sent.load(Ordering::Relaxed),
                    stopped: e.stats.stopped.load(Ordering::Relaxed),
                    ended: e.job.strong_count() == 0,
                    end: e.stats.end.get().copied(),
                    ..e.info.clone()
                }
            })
            .collect()
    }

    /// Whether a receiver has a job open here now.
    pub fn is_sending(&self) -> bool {
        let jobs = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        jobs.values().any(|job| job.strong_count() > 0)
    }

    /// `peer` says how its copy `id` ended. One that is not its own, or no
    /// longer listed, is ignored.
    fn copy_ended(&self, id: u64, peer: Option<Fingerprint>, end: proto::CopyEnd) {
        let outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
        let own = |e: &&OutboundEntry| e.info.id == id && peer.is_some() && e.info.peer == peer;
        if let Some(e) = outbound.iter().find(own) {
            // Said once.
            let _ = e.stats.end.set(end);
        }
    }

    /// Stop job `id`: every read of it is refused from now on (the
    /// receiver's job ends with its files not copied, to be resumed
    /// later). Returns whether the job was open.
    pub fn stop_job(&self, id: u64) -> bool {
        let jobs = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        match jobs.get(&id).and_then(Weak::upgrade) {
            Some(job) => {
                job.stats.stopped.store(true, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    fn attach(&self, id: u64, peer: Option<&Fingerprint>) -> Option<Arc<Job>> {
        let jobs = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        jobs.get(&id)?
            .upgrade()
            .filter(|job| job.peer.is_none() || job.peer.as_ref() == peer)
    }

    /// Scan `target` and stream the manifest while scanning: a batch goes
    /// out when it is full or [`MANIFEST_FLUSH`] has passed since the last
    /// one, so the receiver can start fetching early. The final batch carries
    /// the number of entries the scan left out. Returns `false` if the scan
    /// failed (the receiver got an error instead of the last batch).
    fn send_manifest(
        &self,
        conn: &mut impl Write,
        job: &Job,
        target: &Source,
        version: u32,
    ) -> Result<bool, ProtoError> {
        let batch = self.cfg.manifest_batch.max(1);
        let mut pending: Vec<ManifestEntry> = Vec::new();
        let mut empty_dirs: Vec<String> = Vec::new();
        // Empty folders an older receiver is not told of by name.
        let mut untold = 0u64;
        let mut last_flush = Instant::now();
        let mut failed: Option<ProtoError> = None;
        let flush = |pending: &mut Vec<ManifestEntry>, conn: &mut dyn Write| {
            // Publish before naming them to the receiver.
            job.entries
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .extend(pending.iter().cloned());
            let msg = Msg::ManifestBatch {
                entries: pending.iter().map(WireEntry::from).collect(),
                last: false,
                skipped: 0,
            };
            write_msg(conn, &msg)?;
            send_meta(conn, pending, version)?;
            pending.clear();
            Ok(())
        };
        let folder = match target {
            Source::One(target) => folder_of(job.sub.as_deref(), target),
            Source::Several(_) => None,
        };
        // Only this side knows what a drop leaves out.
        let mut gaps = (version >= proto::FRAMES_VERSION && proto::drop_token(&job.root).is_some())
            .then(|| GapFinder::new(job.filter.frames, matches!(target, Source::Several(_))));
        let mut next_id: FileId = 0;
        let scanned = target.scan(|found| {
            if failed.is_some() {
                return;
            }
            let out = left_out(&job.filter, folder, &found);
            if let (Some(gaps), Found::File(e)) = (&mut gaps, &found) {
                gaps.add(&e.rel_path, !out);
            }
            if out {
                return;
            }
            if !self.cfg.scan_delay.is_zero() {
                std::thread::sleep(self.cfg.scan_delay);
            }
            // The scan numbers every file it finds; the receiver asks for
            // files by their place in what it is told, without gaps.
            match found {
                Found::File(mut e) => {
                    e.id = next_id;
                    next_id += 1;
                    pending.push(e);
                }
                Found::EmptyDir(d) => empty_dirs.push(d),
            }
            if pending.len() + empty_dirs.len() >= batch || last_flush.elapsed() >= MANIFEST_FLUSH {
                match send_empty_dirs(conn, &mut empty_dirs, version)
                    .and_then(|n| flush(&mut pending, conn).map(|()| n))
                {
                    Ok(n) => untold += n,
                    Err(err) => failed = Some(err),
                }
                last_flush = Instant::now();
            }
        });
        if let Some(e) = failed {
            return Err(e);
        }
        let issues = match scanned {
            Ok(issues) => issues,
            Err(e) => {
                send_error(
                    conn,
                    None,
                    ErrorCode::NoSuchRoot,
                    format!("cannot scan: {e}"),
                )?;
                return Ok(false);
            }
        };
        {
            let mut entries = job.entries.write().unwrap_or_else(|p| p.into_inner());
            entries.extend(pending.iter().cloned());
            // The totals, kept after the job ends.
            job.stats
                .files_total
                .store(entries.len() as u64, Ordering::Relaxed);
            job.stats
                .bytes_total
                .store(entries.iter().map(|e| e.size).sum(), Ordering::Relaxed);
        }
        untold += send_empty_dirs(conn, &mut empty_dirs, version)?;
        let skipped = send_issues(conn, &issues, &job.filter, folder, version)?;
        if let Some(found) = gaps.map(GapFinder::finish).filter(|f| f.sequences > 0) {
            write_msg(
                conn,
                &Msg::MissingFrames {
                    named: found.named,
                    sequences: found.sequences,
                    frames: found.frames,
                },
            )?;
        }
        write_msg(
            conn,
            &Msg::ManifestBatch {
                entries: pending.iter().map(WireEntry::from).collect(),
                last: true,
                skipped: skipped + untold,
            },
        )?;
        send_meta(conn, &pending, version)?;
        Ok(true)
    }
}

/// `name` in folder `folder` of a root, as a path inside the root.
fn in_root(folder: Option<&str>, name: &str) -> String {
    match folder.filter(|f| !f.is_empty()) {
        Some(f) => format!("{f}/{name}"),
        None => name.to_owned(),
    }
}

/// The folder of the root that a scan of `target` (`path` inside the root)
/// names its files from: the folder itself, or the one a single file is in.
fn folder_of<'a>(path: Option<&'a str>, target: &Path) -> Option<&'a str> {
    match path {
        Some(p) if target.is_file() => p.rsplit_once('/').map(|(folder, _)| folder),
        p => p,
    }
}

/// Whether `filter` leaves out what a scan of `folder` of a root found.
fn left_out(filter: &Filter, folder: Option<&str>, found: &Found) -> bool {
    !filter.is_empty()
        && match found {
            Found::File(e) => filter
                .left_out(&in_root(folder, &e.rel_path), e.size, e.mtime)
                .is_some(),
            Found::EmptyDir(d) => !filter.keeps_empty_dir(&in_root(folder, d)),
        }
}

/// Name the empty folders in `dirs`, which is empty afterwards, to a
/// receiver that knows of them. Returns how many one that does not was not
/// told of.
fn send_empty_dirs(
    conn: &mut (impl Write + ?Sized),
    dirs: &mut Vec<String>,
    version: u32,
) -> Result<u64, ProtoError> {
    let paths = std::mem::take(dirs);
    if paths.is_empty() {
        return Ok(0);
    }
    if version < proto::EMPTY_DIRS_VERSION {
        return Ok(paths.len() as u64);
    }
    write_msg(conn, &Msg::EmptyDirs { paths })?;
    Ok(0)
}

/// Name what a scan of `folder` of a root left out, to a receiver that knows
/// of it. What `filter` does not offer is not named, and not counted. Returns
/// how many entries are left out.
fn send_issues(
    conn: &mut impl Write,
    found: &[ScanIssue],
    filter: &Filter,
    folder: Option<&str>,
    version: u32,
) -> Result<u64, ProtoError> {
    let issues = Issues::of(found, |path| filter.wants(&in_root(folder, path)));
    let left_out = issues.left_out_total;
    if version >= proto::ISSUES_VERSION && !issues.is_empty() {
        write_msg(conn, &Msg::from(issues))?;
    }
    Ok(left_out)
}

/// Protocol 4: the metadata of the batch just sent.
fn send_meta(
    conn: &mut (impl Write + ?Sized),
    entries: &[ManifestEntry],
    version: u32,
) -> Result<(), ProtoError> {
    if version < 4 {
        return Ok(());
    }
    let metas = entries.iter().map(|e| WireMeta::from(&e.meta)).collect();
    write_msg(conn, &Msg::ManifestMeta { metas })
}

/// Longest a scanned entry waits before it is sent to the receiver.
const MANIFEST_FLUSH: Duration = Duration::from_millis(200);

/// Per-connection state after the job is open.
struct Stream<S> {
    conn: S,
    fr: FrameReader,
    credit: u64,
    queue: VecDeque<ReadReq>,
    /// Hash requests (request ID, file), answered before the next read.
    hashes: VecDeque<(u64, FileId)>,
    /// Read-ahead buffers, refilled after each read.
    bufs: Vec<AlignedBuf>,
    /// Size of each read-ahead buffer.
    chunk: usize,
}

#[derive(Debug, Clone, Copy)]
struct ReadReq {
    req: u64,
    file: FileId,
    offset: u64,
    /// Ignored for `resume` (it runs to the end of the file).
    len: u64,
    /// [`Msg::ReadResume`]: hash from the start, send from `offset`.
    resume: bool,
}

/// What handling one control message asks the caller to do.
enum Next {
    Continue,
    /// The receiver cancelled this request.
    Cancel(u64),
    Stop,
}

impl<S: Read + Write> Stream<S> {
    fn run(&mut self, job: &Job) -> Result<(), ProtoError> {
        loop {
            if let Some((req, file)) = self.hashes.pop_front() {
                let reply = hash_reply(job, req, file);
                write_msg(&mut self.conn, &reply)?;
                continue;
            }
            let Some(r) = self.queue.pop_front() else {
                match self.handle_next(job)? {
                    Next::Stop => return Ok(()),
                    Next::Continue | Next::Cancel(_) => continue,
                }
            };
            match self.serve_read(job, r) {
                Ok(Ok(())) => {}
                Ok(Err(Refusal::Error(code, msg))) => {
                    send_error(&mut self.conn, Some(r.req), code, msg)?
                }
                Ok(Err(Refusal::Changed { size, mtime })) => {
                    job.refresh(r.file, size, mtime);
                    write_msg(
                        &mut self.conn,
                        &Msg::Changed {
                            req: r.req,
                            size,
                            mtime,
                        },
                    )?
                }
                Ok(Err(Refusal::Cancelled)) => {}
                Err(StopOr::Stop) => return Ok(()),
                Err(StopOr::Proto(e)) => return Err(e),
            }
        }
    }

    /// Read and handle one control message.
    fn handle_next(&mut self, job: &Job) -> Result<Next, ProtoError> {
        let msg = match self.fr.read(&mut self.conn) {
            Ok(Frame::Control(m)) => m,
            Ok(Frame::Data(..)) => {
                send_error(
                    &mut self.conn,
                    None,
                    ErrorCode::Protocol,
                    "receiver sent data".into(),
                )?;
                return Err(ProtoError::Malformed("data frame from receiver".into()));
            }
            Err(ProtoError::Closed) => return Ok(Next::Stop),
            Err(e) => return Err(e),
        };
        match msg {
            Msg::Credit { bytes } => {
                self.credit = self.credit.saturating_add(bytes);
                Ok(Next::Continue)
            }
            Msg::Read {
                req,
                file,
                offset,
                len,
            } => {
                self.queue.push_back(ReadReq {
                    req,
                    file,
                    offset,
                    len,
                    resume: false,
                });
                Ok(Next::Continue)
            }
            Msg::ReadResume { req, file, offset } => {
                self.queue.push_back(ReadReq {
                    req,
                    file,
                    offset,
                    len: 0,
                    resume: true,
                });
                Ok(Next::Continue)
            }
            Msg::HashFile { req, file } => {
                self.hashes.push_back((req, file));
                Ok(Next::Continue)
            }
            Msg::Cancel { req } => {
                self.queue.retain(|r| r.req != req);
                Ok(Next::Cancel(req))
            }
            Msg::Wanted { files, bytes } => {
                // Said once per job.
                let _ = job.stats.wanted.set((files, bytes));
                Ok(Next::Continue)
            }
            Msg::Bye => Ok(Next::Stop),
            other => {
                protocol_error::<_, ()>(&mut self.conn, "unexpected message", &other)?;
                Ok(Next::Stop)
            }
        }
    }

    /// Serve one read. The outer error ends the connection; the inner one is
    /// a per-request refusal to report to the receiver.
    fn serve_read(&mut self, job: &Job, mut r: ReadReq) -> Result<Result<(), Refusal>, StopOr> {
        if job.stats.stopped.load(Ordering::Relaxed) {
            return Ok(Err(Refusal::Error(ErrorCode::Internal, STOPPED.into())));
        }
        let Some(entry) = job.entry(r.file) else {
            return Ok(Err(Refusal::Error(
                ErrorCode::NoSuchFile,
                format!("file {} is not in the manifest", r.file),
            )));
        };
        if r.resume {
            // Past the end gives an overflow below, which is refused.
            r.len = entry.size.checked_sub(r.offset).unwrap_or(u64::MAX);
        }
        let end = match r.offset.checked_add(r.len) {
            Some(end) if end <= entry.size => end,
            _ => {
                return Ok(Err(Refusal::Error(
                    ErrorCode::BadRange,
                    format!(
                        "range {}+{} is outside {} bytes",
                        r.offset, r.len, entry.size
                    ),
                )));
            }
        };
        let path = job.path(&entry);
        if let Err(refusal) = unchanged(&path, &entry) {
            return Ok(Err(refusal));
        }
        let opened = if job.buffered {
            DirectFile::open_read_buffered(&path)
        } else {
            DirectFile::open_read(&path)
        };
        let file = match opened {
            Ok(f) => f,
            Err(e) => {
                return Ok(Err(Refusal::Error(
                    ErrorCode::ReadFailed,
                    format!("{}: {e}", entry.rel_path),
                )));
            }
        };

        // A resumed read hashes from the start but sends from `offset`.
        let whole = r.resume || (r.offset == 0 && r.len == entry.size);
        let from = if r.resume { 0 } else { r.offset };
        let first = from - from % ALIGN as u64;
        while self.bufs.len() < READ_AHEAD {
            self.bufs.push(AlignedBuf::new(self.chunk));
        }
        let (full_tx, full_rx) = mpsc::sync_channel::<ReadOut>(READ_AHEAD);
        let (free_tx, free_rx) = mpsc::channel::<AlignedBuf>();
        for b in self.bufs.drain(..) {
            let _ = free_tx.send(b);
        }
        // Read (and hash) on a helper thread while this one sends, so disk
        // and network overlap.
        let (sent, hash, free_rx) = std::thread::scope(|s| {
            let range = Range {
                pos: first,
                from,
                send_from: r.offset,
                end,
            };
            let reader = s.spawn(move || read_ahead(&file, range, whole, free_rx, full_tx));
            // Dropping both channel ends stops the reader if we stop early.
            let sent = self.send_pieces(job, r, &path, full_rx, free_tx);
            let (hash, free_rx) = reader
                .join()
                .unwrap_or_else(|p| std::panic::resume_unwind(p));
            (sent, hash, free_rx)
        });
        self.bufs.extend(free_rx.try_iter());
        if let Err(refusal) = sent? {
            return Ok(Err(refusal));
        }

        // The file must still match after reading, or the hash is of a
        // mixture of old and new contents.
        if let Err(refusal) = unchanged(&path, &entry) {
            return Ok(Err(refusal));
        }
        write_msg(&mut self.conn, &Msg::file_end(r.req, hash)).map_err(StopOr::Proto)?;
        job.stats.files_sent.fetch_add(1, Ordering::Relaxed);
        Ok(Ok(()))
    }
    /// Send the pieces the reader produces, within the granted credit, and
    /// hand each buffer back for reuse.
    fn send_pieces(
        &mut self,
        job: &Job,
        r: ReadReq,
        path: &Path,
        full: mpsc::Receiver<ReadOut>,
        free: mpsc::Sender<AlignedBuf>,
    ) -> Result<Result<(), Refusal>, StopOr> {
        let mut sent = r.offset;
        for out in full.iter() {
            let (buf, start, end) = match out {
                ReadOut::Piece { buf, start, end } => (buf, start, end),
                ReadOut::Hashing => {
                    write_msg(&mut self.conn, &Msg::Hashing { req: r.req })
                        .map_err(StopOr::Proto)?;
                    continue;
                }
                ReadOut::Shrunk => return Ok(Err(changed_now(path))),
                ReadOut::Failed(e) => {
                    return Ok(Err(Refusal::Error(
                        ErrorCode::ReadFailed,
                        format!("{}: {e}", path.display()),
                    )));
                }
            };
            let mut off = start;
            while off < end {
                while self.credit == 0 {
                    match self.handle_next(job).map_err(StopOr::Proto)? {
                        Next::Stop => return Err(StopOr::Stop),
                        Next::Cancel(req) if req == r.req => return Ok(Err(Refusal::Cancelled)),
                        Next::Continue | Next::Cancel(_) => {}
                    }
                }
                let n = (end - off)
                    .min(usize::try_from(self.credit).unwrap_or(usize::MAX))
                    .min(MAX_CHUNK as usize);
                write_data(
                    &mut self.conn,
                    r.req,
                    r.file,
                    sent,
                    &buf.as_slice()[off..off + n],
                )
                .map_err(StopOr::Proto)?;
                self.credit -= n as u64;
                off += n;
                sent += n as u64;
                job.stats.bytes_sent.fetch_add(n as u64, Ordering::Relaxed);
                if job.stats.stopped.load(Ordering::Relaxed) {
                    return Ok(Err(Refusal::Error(ErrorCode::Internal, STOPPED.into())));
                }
            }
            let _ = free.send(buf);
        }
        Ok(Ok(()))
    }
}

/// Buffers per stream: one being sent while the others are filled.
const READ_AHEAD: usize = 3;

/// What the read-ahead thread hands to the sending thread.
enum ReadOut {
    /// `buf.as_slice()[start..end]` is the next piece of the range.
    Piece {
        buf: AlignedBuf,
        start: usize,
        end: usize,
    },
    /// Still hashing the part before a resumed read's offset.
    Hashing,
    /// The file is shorter than the manifest says.
    Shrunk,
    /// A read failed.
    Failed(String),
}

/// The bytes one read covers.
#[derive(Debug, Clone, Copy)]
struct Range {
    /// Aligned offset of the first disk read (at or before `from`).
    pos: u64,
    /// First byte read (and hashed).
    from: u64,
    /// First byte passed on; the bytes before it are only hashed.
    send_from: u64,
    /// End of the range.
    end: u64,
}

/// How often a resumed read reports that it is still hashing.
const HASHING_KEEPALIVE: Duration = Duration::from_secs(2);

/// Read `from..end` (starting the aligned reads at `pos`) into buffers from
/// `free` and pass on the part from `send_from`. Returns the hash if
/// `whole`, and `free` so the caller can collect the buffers.
fn read_ahead(
    file: &DirectFile,
    range: Range,
    whole: bool,
    free: mpsc::Receiver<AlignedBuf>,
    full: mpsc::SyncSender<ReadOut>,
) -> (Option<Digest>, mpsc::Receiver<AlignedBuf>) {
    let Range {
        mut pos,
        from: mut sent,
        send_from,
        end,
    } = range;
    let mut hasher = whole.then(Hasher::default);
    // A buffer whose bytes were only hashed is reused right away.
    let mut spare: Option<AlignedBuf> = None;
    let mut last_note: Option<Instant> = None;
    while sent < end {
        if sent < send_from && last_note.is_none_or(|t| t.elapsed() >= HASHING_KEEPALIVE) {
            if full.send(ReadOut::Hashing).is_err() {
                return (None, free);
            }
            last_note = Some(Instant::now());
        }
        let Some(mut buf) = spare.take().or_else(|| free.recv().ok()) else {
            return (None, free);
        };
        let n = match file.read_at(&mut buf, pos) {
            Ok(n) => n,
            Err(e) => {
                let _ = full.send(ReadOut::Failed(e.to_string()));
                return (None, free);
            }
        };
        let skip = (sent - pos) as usize;
        if n <= skip {
            // The file shrank since the check before reading.
            let _ = full.send(ReadOut::Shrunk);
            return (None, free);
        }
        let take = (n - skip).min((end - sent) as usize);
        if let Some(h) = hasher.as_mut() {
            h.update(&buf.as_slice()[skip..skip + take]);
        }
        // Bytes before `send_from` are hashed, not sent.
        let hidden = send_from.saturating_sub(sent).min(take as u64) as usize;
        pos += n as u64;
        sent += take as u64;
        if hidden == take {
            spare = Some(buf);
            continue;
        }
        let piece = ReadOut::Piece {
            buf,
            start: skip + hidden,
            end: skip + take,
        };
        if full.send(piece).is_err() {
            return (None, free);
        }
    }
    (hasher.map(|h| h.finish()), free)
}

enum StopOr {
    Stop,
    Proto(ProtoError),
}

fn unchanged(path: &Path, entry: &ManifestEntry) -> Result<(), Refusal> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => {
            let mtime = m.modified().map_or(0, to_unix_nanos);
            if m.len() == entry.size && mtime == entry.mtime {
                Ok(())
            } else {
                Err(Refusal::Changed {
                    size: m.len(),
                    mtime,
                })
            }
        }
        Ok(_) => Err(Refusal::Error(
            ErrorCode::ReadFailed,
            format!("{} is no longer a regular file", entry.rel_path),
        )),
        Err(e) => Err(Refusal::Error(
            ErrorCode::ReadFailed,
            format!("{}: {e}", entry.rel_path),
        )),
    }
}

/// Answer a [`Msg::HashFile`]: read the whole file (buffered: a hash
/// compares one file at a time) and hash it, if it still matches its entry
/// before and after.
fn hash_reply(job: &Job, req: u64, file: FileId) -> Msg {
    let err = |code, msg| Msg::Error {
        req: Some(req),
        code,
        msg,
    };
    let Some(entry) = job.entry(file) else {
        return err(
            ErrorCode::NoSuchFile,
            format!("file {file} is not in the manifest"),
        );
    };
    let path = job.path(&entry);
    let refused = |r: Refusal| match r {
        Refusal::Changed { size, mtime } => Msg::Changed { req, size, mtime },
        Refusal::Error(code, msg) => err(code, msg),
        Refusal::Cancelled => err(ErrorCode::Internal, "cancelled".into()),
    };
    if let Err(r) = unchanged(&path, &entry) {
        return refused(r);
    }
    let hashed = (|| -> std::io::Result<(u64, Digest)> {
        let mut f = fs::File::open(&path)?;
        let mut h = crate::hash::Hasher::default();
        let mut buf = vec![0u8; 4 << 20];
        let mut len = 0u64;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                return Ok((len, h.finish()));
            }
            h.update(&buf[..n]);
            len += n as u64;
        }
    })();
    match hashed {
        Err(e) => err(ErrorCode::ReadFailed, format!("{}: {e}", entry.rel_path)),
        Ok((len, _)) if len != entry.size => refused(changed_now(&path)),
        Ok((_, digest)) => match unchanged(&path, &entry) {
            Err(r) => refused(r),
            Ok(()) => Msg::FileHash {
                req,
                hash: digest.0,
            },
        },
    }
}

fn changed_now(path: &Path) -> Refusal {
    match fs::symlink_metadata(path) {
        Ok(m) => Refusal::Changed {
            size: m.len(),
            mtime: m.modified().map_or(0, to_unix_nanos),
        },
        Err(e) => Refusal::Error(ErrorCode::ReadFailed, e.to_string()),
    }
}

fn next_msg(fr: &mut FrameReader, conn: &mut impl Read) -> Result<Msg, ProtoError> {
    match fr.read(conn)? {
        Frame::Control(m) => Ok(m),
        Frame::Data(..) => Err(ProtoError::Malformed("data frame from receiver".into())),
    }
}

/// `rel` (already validated as a relative path) under `export`, refusing
/// any component that is a link (a symlink, or a junction on Windows): a
/// link inside an export must not reach what lies outside it. The scan
/// itself never follows links; this covers the path a receiver names.
fn inside(export: &Path, rel: Option<&str>) -> Result<PathBuf, String> {
    let mut p = export.to_path_buf();
    for part in rel
        .into_iter()
        .flat_map(|r| r.split('/'))
        .filter(|c| !c.is_empty())
    {
        p.push(part);
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(format!("{part:?} is a link, which is not followed"));
            }
            // A missing component is reported by whoever opens it.
            _ => {}
        }
    }
    Ok(p)
}

/// Why `root` cannot be opened, without saying whether it exists.
fn not_exported(root: &str) -> String {
    if proto::drop_token(root).is_some() {
        "the sending PC no longer offers this (it was cancelled, copied or expired)".into()
    } else {
        format!("root {root:?} is not exported")
    }
}

fn send_error(
    conn: &mut impl Write,
    req: Option<u64>,
    code: ErrorCode,
    msg: String,
) -> Result<(), ProtoError> {
    write_msg(conn, &Msg::Error { req, code, msg })
}

fn protocol_error<W: Write, T>(conn: &mut W, what: &str, got: &Msg) -> Result<T, ProtoError> {
    let text = format!("{what}, got {got:?}");
    send_error(conn, None, ErrorCode::Protocol, text.clone())?;
    Err(ProtoError::Malformed(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::Digest;
    use crate::manifest::FileMeta;
    use crate::proto::{DataHeader, PROTO_VERSION};
    use crate::scan::join_rel;
    use std::net::TcpStream;

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        sender: Arc<Sender>,
        addr: std::net::SocketAddr,
    }

    fn content(seed: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u32).wrapping_mul(31).wrapping_add(seed as u32) as u8)
            .collect()
    }

    /// Files with sizes around the alignment and chunk boundaries.
    const FILES: [(&str, usize); 5] = [
        ("empty.bin", 0),
        ("reel/a.dpx", 20_001),
        ("reel/b.dpx", 3 * 8192),
        ("reel/c.dpx", 4095),
        ("tail.mov", 8193),
    ];

    fn fixture(batch: usize) -> Fixture {
        fixture_with(batch, ReadMode::Auto)
    }

    fn fixture_with(batch: usize, read_mode: ReadMode) -> Fixture {
        fixture_cfg(|cfg| {
            cfg.manifest_batch = batch;
            cfg.read_mode = read_mode;
        })
    }

    fn fixture_cfg(change: impl FnOnce(&mut SenderConfig)) -> Fixture {
        let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = tmp.path().join("export");
        for (i, (p, len)) in FILES.iter().enumerate() {
            let path = join_rel(&root, p);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content(i as u8, *len)).unwrap();
        }
        let mut cfg = SenderConfig {
            chunk: 8192,
            ..Default::default()
        };
        cfg.exports.insert("scans".into(), root.clone());
        change(&mut cfg);
        let sender = Sender::new(cfg);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let s = Arc::clone(&sender);
        std::thread::spawn(move || s.listen(listener));
        Fixture {
            _tmp: tmp,
            root,
            sender,
            addr,
        }
    }

    /// Minimal receiver side for tests.
    struct Client {
        conn: TcpStream,
        fr: FrameReader,
        version: u32,
        metas: Vec<WireMeta>,
        empty_dirs: Vec<String>,
        issues: Vec<Msg>,
        /// What the last batch said.
        skipped: u64,
    }

    #[derive(Debug, PartialEq)]
    enum Got {
        Data(DataHeader, Vec<u8>),
        Msg(Msg),
    }

    impl Client {
        fn connect(addr: std::net::SocketAddr) -> Self {
            Self::connect_as(addr, PROTO_VERSION)
        }

        /// Connect speaking at most protocol `version`.
        fn connect_as(addr: std::net::SocketAddr, version: u32) -> Self {
            Self::connect_keyed(addr, version, None)
        }

        /// Connect, proving `key` on protocol 7.
        fn connect_keyed(addr: std::net::SocketAddr, version: u32, key: Option<&LocalKey>) -> Self {
            let mut c = Self {
                conn: TcpStream::connect(addr).unwrap(),
                fr: FrameReader::new(),
                version,
                metas: Vec::new(),
                empty_dirs: Vec::new(),
                issues: Vec::new(),
                skipped: 0,
            };
            c.send(&Msg::Hello {
                min_version: proto::MIN_PROTO_VERSION,
                max_version: version,
                agent: "test".into(),
            });
            match c.recv() {
                Got::Msg(Msg::Hello { max_version, .. }) => assert_eq!(max_version, PROTO_VERSION),
                g => panic!("expected Hello, got {g:?}"),
            }
            if version >= proto::ENCRYPTION_VERSION {
                c.send(&Msg::Encryption { on: false });
                assert_eq!(c.recv(), Got::Msg(Msg::Encryption { on: false }));
            }
            if version >= proto::AUTH_VERSION {
                let any = auth::Expect::Anyone;
                auth::prove_as_receiver(&mut c.conn, &mut c.fr, key, any, None).unwrap();
            }
            c
        }

        fn exports(&mut self) -> Vec<String> {
            self.send(&Msg::ListExports);
            match self.recv() {
                Got::Msg(Msg::Exports { names }) => names,
                g => panic!("expected Exports, got {g:?}"),
            }
        }

        /// Open a job on `root` and return the first answer.
        fn try_open(&mut self, root: &str) -> Msg {
            self.send(&Msg::OpenJob {
                root: root.into(),
                sub_path: None,
            });
            match self.recv() {
                Got::Msg(m) => m,
                g => panic!("expected a message, got {g:?}"),
            }
        }

        fn send(&mut self, m: &Msg) {
            write_msg(&mut self.conn, m).unwrap();
        }

        fn recv(&mut self) -> Got {
            match self.fr.read(&mut self.conn).unwrap() {
                Frame::Control(m) => Got::Msg(m),
                Frame::Data(h, d) => Got::Data(h, d.to_vec()),
            }
        }

        /// Open a job and collect the manifest.
        fn open(&mut self, sub: Option<&str>) -> (u64, Vec<WireEntry>, usize) {
            self.open_root("scans", sub)
        }

        fn open_root(&mut self, root: &str, sub: Option<&str>) -> (u64, Vec<WireEntry>, usize) {
            self.send(&Msg::OpenJob {
                root: root.into(),
                sub_path: sub.map(Into::into),
            });
            // Counts in JobOpened are what is known so far (the scan runs
            // after it): nothing yet.
            let job = match self.recv() {
                Got::Msg(Msg::JobOpened { job, files: 0, .. }) => job,
                g => panic!("expected JobOpened with no files yet, got {g:?}"),
            };
            let mut entries = Vec::new();
            let mut batches = 0;
            loop {
                match self.recv() {
                    Got::Msg(Msg::EmptyDirs { paths }) => self.empty_dirs.extend(paths),
                    Got::Msg(m @ (Msg::Issues { .. } | Msg::MissingFrames { .. })) => {
                        self.issues.push(m)
                    }
                    Got::Msg(Msg::ManifestBatch {
                        entries: e,
                        last,
                        skipped,
                    }) => {
                        batches += 1;
                        self.skipped = skipped;
                        // Protocol 4: the batch's metadata follows it.
                        match if self.version >= 4 {
                            self.recv()
                        } else {
                            Got::Msg(Msg::ManifestMeta {
                                metas: vec![WireMeta::from(&FileMeta::default()); e.len()],
                            })
                        } {
                            Got::Msg(Msg::ManifestMeta { metas }) => {
                                assert_eq!(metas.len(), e.len());
                                self.metas.extend(metas);
                            }
                            g => panic!("expected ManifestMeta, got {g:?}"),
                        }
                        entries.extend(e);
                        if last {
                            break;
                        }
                    }
                    g => panic!("expected ManifestBatch, got {g:?}"),
                }
            }
            let ids: Vec<u64> = entries.iter().map(|e| e.id).collect();
            assert_eq!(ids, (0..entries.len() as u64).collect::<Vec<_>>());
            (job, entries, batches)
        }

        /// Read a range; returns the bytes and the final message.
        fn read(&mut self, req: u64, file: u64, offset: u64, len: u64) -> (Vec<u8>, Msg) {
            self.send(&Msg::Read {
                req,
                file,
                offset,
                len,
            });
            self.collect(req, offset)
        }

        fn collect(&mut self, req: u64, offset: u64) -> (Vec<u8>, Msg) {
            let mut data = Vec::new();
            loop {
                match self.recv() {
                    Got::Data(h, d) => {
                        assert_eq!(h.req, req);
                        assert_eq!(h.offset, offset + data.len() as u64, "chunks in order");
                        data.extend(d);
                    }
                    Got::Msg(m) => return (data, m),
                }
            }
        }
    }

    fn expected(i: usize) -> Vec<u8> {
        content(i as u8, FILES[i].1)
    }

    fn index_of(entries: &[WireEntry], path: &str) -> (u64, usize) {
        let e = entries.iter().find(|e| e.path == path).unwrap();
        let i = FILES.iter().position(|(p, _)| *p == path).unwrap();
        (e.id, i)
    }

    #[test]
    fn resumed_reads_send_the_rest_and_hash_the_whole_file() {
        let f = fixture(4096);
        let mut c = Client::connect(f.addr);
        let (_, entries, _) = c.open(None);
        c.send(&Msg::Credit { bytes: u64::MAX });
        let mut req = 0;
        for (path, size) in FILES {
            let (id, i) = index_of(&entries, path);
            let want = expected(i);
            let offsets = [0, 1, 4096, size as u64 / 2, size as u64];
            for offset in offsets.into_iter().filter(|&o| o <= size as u64) {
                req += 1;
                c.send(&Msg::ReadResume {
                    req,
                    file: id,
                    offset,
                });
                let mut data = Vec::new();
                let mut notes = 0;
                let end = loop {
                    match c.recv() {
                        Got::Msg(Msg::Hashing { req: r }) => {
                            assert_eq!(r, req);
                            assert!(data.is_empty(), "notes come before data");
                            notes += 1;
                        }
                        Got::Data(h, d) => {
                            assert_eq!(h.offset, offset + data.len() as u64);
                            data.extend(d);
                        }
                        Got::Msg(m) => break m,
                    }
                };
                let ctx = format!("{path} from {offset}");
                assert!(data == want[offset as usize..], "{ctx}");
                assert_eq!(notes > 0, offset > 0, "{ctx}");
                assert_eq!(
                    end,
                    Msg::FileEnd {
                        req,
                        hash: Some(Hasher::digest(&want).0)
                    },
                    "{ctx}"
                );
            }
        }
        // Past the end is refused.
        let (id, i) = index_of(&entries, FILES[1].0);
        c.send(&Msg::ReadResume {
            req: 99,
            file: id,
            offset: FILES[i].1 as u64 + 1,
        });
        assert!(matches!(
            c.recv(),
            Got::Msg(Msg::Error {
                req: Some(99),
                code: ErrorCode::BadRange,
                ..
            })
        ));
    }

    #[test]
    fn serves_whole_files_with_hashes() {
        for mode in [ReadMode::Auto, ReadMode::Direct, ReadMode::Buffered] {
            serves_whole_files(mode);
        }
    }

    fn serves_whole_files(mode: ReadMode) {
        let f = fixture_with(4096, mode);
        let mut c = Client::connect(f.addr);
        let (_, entries, batches) = c.open(None);
        assert_eq!(batches, 1);
        assert_eq!(entries.len(), FILES.len());
        c.send(&Msg::Credit { bytes: u64::MAX });
        for (req, (path, _)) in FILES.iter().enumerate() {
            let (id, i) = index_of(&entries, path);
            let (data, end) = c.read(req as u64, id, 0, FILES[i].1 as u64);
            assert!(data == expected(i), "{path}: content differs");
            let want = Hasher::digest(&expected(i));
            assert_eq!(end, Msg::file_end(req as u64, Some(want)), "{path}");
        }
        c.send(&Msg::Bye);
    }

    #[test]
    fn hashes_files_on_request() {
        let f = fixture(4096);
        let mut c = Client::connect(f.addr);
        let (_, entries, _) = c.open(None);
        // No credit needed: a hash moves no file data.
        for (req, (path, _)) in FILES.iter().enumerate() {
            let (id, i) = index_of(&entries, path);
            c.send(&Msg::HashFile {
                req: req as u64,
                file: id,
            });
            let want = Hasher::digest(&expected(i));
            assert_eq!(
                c.recv(),
                Got::Msg(Msg::FileHash {
                    req: req as u64,
                    hash: want.0
                }),
                "{path}"
            );
        }
        c.send(&Msg::HashFile { req: 77, file: 999 });
        assert!(matches!(
            c.recv(),
            Got::Msg(Msg::Error {
                req: Some(77),
                code: ErrorCode::NoSuchFile,
                ..
            })
        ));
        // A file that changed since the listing is reported as changed.
        let (id, _) = index_of(&entries, "reel/a.dpx");
        fs::write(join_rel(&f.root, "reel/a.dpx"), b"new").unwrap();
        c.send(&Msg::HashFile { req: 78, file: id });
        assert!(matches!(
            c.recv(),
            Got::Msg(Msg::Changed {
                req: 78,
                size: 3,
                ..
            })
        ));
        c.send(&Msg::Bye);
    }

    #[test]
    fn unaligned_range_has_no_hash() {
        let f = fixture(4096);
        let mut c = Client::connect(f.addr);
        let (_, entries, _) = c.open(None);
        c.send(&Msg::Credit { bytes: u64::MAX });
        let (id, i) = index_of(&entries, "reel/a.dpx");
        let (data, end) = c.read(9, id, 5000, 10_000);
        assert!(data == expected(i)[5000..15_000]);
        assert_eq!(end, Msg::FileEnd { req: 9, hash: None });
    }

    #[test]
    fn never_exceeds_granted_credit() {
        let f = fixture(4096);
        let mut c = Client::connect(f.addr);
        let (_, entries, _) = c.open(None);
        let (id, i) = index_of(&entries, "reel/a.dpx");
        c.send(&Msg::Read {
            req: 1,
            file: id,
            offset: 0,
            len: 20_001,
        });
        let mut data = Vec::new();
        let mut granted = 0u64;
        let end = loop {
            if granted == data.len() as u64 {
                c.send(&Msg::Credit { bytes: 3000 });
                granted += 3000;
            }
            match c.recv() {
                Got::Data(h, d) => {
                    assert!(h.len <= 3000);
                    data.extend(d);
                    assert!(data.len() as u64 <= granted, "sent beyond credit");
                }
                Got::Msg(m) => break m,
            }
        };
        assert!(data == expected(i));
        assert!(matches!(end, Msg::FileEnd { hash: Some(_), .. }));
    }

    #[test]
    fn manifest_comes_in_batches() {
        let f = fixture(2);
        let mut c = Client::connect(f.addr);
        let (_, entries, batches) = c.open(None);
        assert_eq!(batches, 3);
        let ids: Vec<_> = entries.iter().map(|e| e.id).collect();
        assert_eq!(ids, [0, 1, 2, 3, 4]);
        // Each entry's metadata, as the platform has it.
        let first = fs::metadata(join_rel(&f.root, &entries[0].path)).unwrap();
        assert_eq!(c.metas[0], WireMeta::from(&crate::scan::file_meta(&first)));
        assert_eq!(c.metas[0].mode.is_some(), cfg!(unix));
        assert_eq!(c.metas[0].attrs.is_some(), cfg!(windows));
    }

    #[test]
    fn empty_folders_are_named_or_only_counted_for_older_peers() {
        let f = fixture(2);
        for d in ["later/a", "later/b", "zz"] {
            fs::create_dir_all(f.root.join(d)).unwrap();
        }
        let mut c = Client::connect(f.addr);
        assert_eq!(c.open(None).1.len(), FILES.len());
        assert_eq!(c.empty_dirs, ["later/a", "later/b", "zz"]);
        assert_eq!(c.skipped, 0);
        let mut c = Client::connect_as(f.addr, proto::EMPTY_DIRS_VERSION - 1);
        assert_eq!(c.open(None).1.len(), FILES.len());
        assert!(c.empty_dirs.is_empty());
        assert_eq!(c.skipped, 3);
    }

    #[test]
    fn what_is_left_out_is_named_or_only_counted_for_older_peers() {
        let f = fixture(2);
        fs::write(f.root.join("reel").join("x.dpx.partial"), b"x").unwrap();
        let mut c = Client::connect(f.addr);
        assert_eq!(c.open(None).1.len(), FILES.len());
        assert_eq!(c.skipped, 1);
        let [
            Msg::Issues {
                named,
                left_out: 1,
                warnings: 0,
            },
        ] = &c.issues[..]
        else {
            panic!("{:?}", c.issues);
        };
        assert_eq!(named.len(), 1);
        assert!(named[0].left_out);
        assert_eq!(named[0].issue.path, "reel/x.dpx.partial");
        // Named from the folder that is copied.
        let mut c = Client::connect(f.addr);
        c.open(Some("reel"));
        let [Msg::Issues { named, .. }] = &c.issues[..] else {
            panic!("{:?}", c.issues);
        };
        assert_eq!(named[0].issue.path, "x.dpx.partial");
        // Nothing to tell where nothing is left out.
        let mut c = Client::connect(f.addr);
        c.open(Some("tail.mov"));
        assert!(c.issues.is_empty());

        let mut c = Client::connect_as(f.addr, proto::ISSUES_VERSION - 1);
        assert_eq!(c.open(None).1.len(), FILES.len());
        assert!(c.issues.is_empty());
        assert_eq!(c.skipped, 1);
    }

    #[test]
    fn only_what_the_filter_offers_is_named() {
        let found = [
            ScanIssue::Skipped {
                path: "link".into(),
            },
            ScanIssue::Skipped {
                path: "private/link".into(),
            },
            ScanIssue::CaseCollision {
                first: "A".into(),
                second: "a".into(),
            },
        ];
        let picks = [("reel/private", false), ("reel/a", false)];
        let filter = Filter {
            picks: crate::filter::Picks::new(picks.map(|(p, t)| (p.to_owned(), t))),
            ..Default::default()
        };
        let mut sent = Vec::new();
        let n = send_issues(&mut sent, &found, &filter, Some("reel"), PROTO_VERSION).unwrap();
        assert_eq!(n, 1);
        let mut fr = FrameReader::new();
        let Frame::Control(Msg::Issues {
            named,
            left_out: 1,
            warnings: 0,
        }) = fr.read(&mut &sent[..]).unwrap()
        else {
            panic!("no issues sent");
        };
        assert_eq!(named.len(), 1);
        assert_eq!(named[0].issue.path, "link");
    }

    #[test]
    fn protocol_3_peers_get_no_metadata() {
        let f = fixture(4096);
        let mut c = Client::connect_as(f.addr, 3);
        // Speaking protocol 3, `open` panics on a ManifestMeta between batches.
        let (_, entries, _) = c.open(None);
        let (id, i) = index_of(&entries, FILES[0].0);
        c.send(&Msg::HashFile { req: 1, file: id });
        assert_eq!(
            c.recv(),
            Got::Msg(Msg::FileHash {
                req: 1,
                hash: Hasher::digest(&expected(i)).0
            })
        );
    }

    #[test]
    fn sub_path_and_single_file() {
        let f = fixture(4096);
        let mut c = Client::connect(f.addr);
        let (_, entries, _) = c.open(Some("reel"));
        let paths: Vec<_> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["a.dpx", "b.dpx", "c.dpx"]);

        let mut c = Client::connect(f.addr);
        let (_, entries, _) = c.open(Some("tail.mov"));
        assert_eq!(entries.len(), 1);
        c.send(&Msg::Credit { bytes: u64::MAX });
        let (data, _) = c.read(1, entries[0].id, 0, entries[0].size);
        assert!(data == expected(4));
    }

    #[test]
    fn refusals() {
        let f = fixture(4096);
        let mut c = Client::connect(f.addr);
        c.send(&Msg::OpenJob {
            root: "nope".into(),
            sub_path: None,
        });
        assert!(matches!(
            c.recv(),
            Got::Msg(Msg::Error {
                code: ErrorCode::NoSuchRoot,
                ..
            })
        ));

        let mut c = Client::connect(f.addr);
        let (_, entries, _) = c.open(None);
        c.send(&Msg::Credit { bytes: u64::MAX });
        let (_, end) = c.read(1, 99, 0, 1);
        assert!(matches!(
            end,
            Msg::Error {
                req: Some(1),
                code: ErrorCode::NoSuchFile,
                ..
            }
        ));
        let (id, _) = index_of(&entries, "reel/c.dpx");
        let (_, end) = c.read(2, id, 4000, 96);
        assert!(matches!(
            end,
            Msg::Error {
                code: ErrorCode::BadRange,
                ..
            }
        ));
        let (_, end) = c.read(3, id, u64::MAX, 2);
        assert!(matches!(
            end,
            Msg::Error {
                code: ErrorCode::BadRange,
                ..
            }
        ));
        // The connection is still usable after refusals.
        let (data, _) = c.read(4, id, 0, 4095);
        assert_eq!(data.len(), 4095);
    }

    #[test]
    fn changed_file_is_reported_not_served() {
        let f = fixture(4096);
        let mut c = Client::connect(f.addr);
        let (_, entries, _) = c.open(None);
        let (id, _) = index_of(&entries, "reel/b.dpx");
        fs::write(join_rel(&f.root, "reel/b.dpx"), b"different").unwrap();
        c.send(&Msg::Credit { bytes: u64::MAX });
        let (data, end) = c.read(1, id, 0, 3 * 8192);
        assert!(data.is_empty());
        assert!(matches!(
            end,
            Msg::Changed {
                req: 1,
                size: 9,
                ..
            }
        ));
    }

    #[test]
    fn attach_shares_the_job() {
        let f = fixture(4096);
        let mut c1 = Client::connect(f.addr);
        let (job, entries, _) = c1.open(None);

        let mut c2 = Client::connect(f.addr);
        c2.send(&Msg::AttachJob { job });
        match c2.recv() {
            Got::Msg(Msg::JobOpened { job: j, files, .. }) => {
                assert_eq!(j, job);
                assert_eq!(files, FILES.len() as u64);
            }
            g => panic!("{g:?}"),
        }
        c2.send(&Msg::Credit { bytes: u64::MAX });
        let (id, i) = index_of(&entries, "tail.mov");
        let (data, _) = c2.read(1, id, 0, 8193);
        assert!(data == expected(i));

        let mut c3 = Client::connect(f.addr);
        c3.send(&Msg::AttachJob { job: job + 100 });
        assert!(matches!(
            c3.recv(),
            Got::Msg(Msg::Error {
                code: ErrorCode::NoSuchJob,
                ..
            })
        ));

        // Once every stream of the job is gone it can no longer be attached.
        drop(c1);
        drop(c2);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while f.sender.attach(job, None).is_some() {
            assert!(std::time::Instant::now() < deadline, "job never released");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn cancel_drops_queued_reads() {
        let f = fixture(4096);
        let mut c = Client::connect(f.addr);
        let (_, entries, _) = c.open(None);
        let (a, _) = index_of(&entries, "reel/a.dpx");
        let (t, ti) = index_of(&entries, "tail.mov");
        // No credit yet: request 1 blocks, request 2 is queued and cancelled.
        c.send(&Msg::Read {
            req: 1,
            file: a,
            offset: 0,
            len: 20_001,
        });
        c.send(&Msg::Read {
            req: 2,
            file: a,
            offset: 0,
            len: 20_001,
        });
        c.send(&Msg::Cancel { req: 1 });
        c.send(&Msg::Cancel { req: 2 });
        c.send(&Msg::Credit { bytes: u64::MAX });
        let (data, end) = c.read(3, t, 0, 8193);
        assert!(data == expected(ti));
        assert!(matches!(end, Msg::FileEnd { req: 3, .. }));
    }

    #[test]
    fn version_mismatch_is_refused() {
        let f = fixture(4096);
        let mut conn = TcpStream::connect(f.addr).unwrap();
        write_msg(
            &mut conn,
            &Msg::Hello {
                min_version: PROTO_VERSION + 1,
                max_version: PROTO_VERSION + 1,
                agent: "future".into(),
            },
        )
        .unwrap();
        let mut fr = FrameReader::new();
        assert!(matches!(
            fr.read(&mut conn).unwrap(),
            Frame::Control(Msg::Error {
                code: ErrorCode::Protocol,
                ..
            })
        ));
    }

    /// A fixture with a second export, "private", for trusted devices only.
    fn with_private_export(key: Option<Arc<LocalKey>>) -> Fixture {
        let f = fixture_cfg(|cfg| cfg.key = key);
        let mut exports = f.sender.exports();
        exports.insert("private".into(), f.root.join("reel"));
        f.sender.set_exports(exports);
        f.sender
            .set_audiences([("private".to_string(), Audience::Trusted)].into());
        f
    }

    #[test]
    fn an_export_for_trusted_devices_is_hidden_from_everyone_else() {
        let f = with_private_export(Some(Arc::new(LocalKey::generate())));
        let stranger = LocalKey::generate();
        let friend = LocalKey::generate();
        f.sender.set_trusted([*friend.fingerprint()]);

        // Anonymous, a stranger with a key, and an older agent: only the
        // open export, and the hidden one looks like it does not exist.
        for mut c in [
            Client::connect(f.addr),
            Client::connect_keyed(f.addr, PROTO_VERSION, Some(&stranger)),
            Client::connect_as(f.addr, 6),
        ] {
            assert_eq!(c.exports(), ["scans"]);
            match c.try_open("private") {
                Msg::Error {
                    code: ErrorCode::NoSuchRoot,
                    msg,
                    ..
                } => assert!(msg.contains("is not exported"), "{msg}"),
                m => panic!("expected NoSuchRoot, got {m:?}"),
            }
        }

        let mut c = Client::connect_keyed(f.addr, PROTO_VERSION, Some(&friend));
        assert_eq!(c.exports(), ["private", "scans"]);
        assert!(matches!(c.try_open("private"), Msg::JobOpened { .. }));

        // Untrusting takes effect for the next request.
        f.sender.set_trusted([]);
        let mut c = Client::connect_keyed(f.addr, PROTO_VERSION, Some(&friend));
        assert_eq!(c.exports(), ["scans"]);
    }

    #[test]
    fn an_export_for_chosen_devices_admits_only_those() {
        let f = with_private_export(Some(Arc::new(LocalKey::generate())));
        let chosen = LocalKey::generate();
        let trusted = LocalKey::generate();
        f.sender.set_trusted([*trusted.fingerprint()]);
        f.sender.set_audiences(
            [(
                "private".to_string(),
                Audience::Devices(vec![*chosen.fingerprint()]),
            )]
            .into(),
        );
        let mut c = Client::connect_keyed(f.addr, PROTO_VERSION, Some(&chosen));
        assert_eq!(c.exports(), ["private", "scans"]);
        let mut c = Client::connect_keyed(f.addr, PROTO_VERSION, Some(&trusted));
        assert_eq!(c.exports(), ["scans"]);
    }

    #[test]
    fn only_the_device_that_opened_a_job_may_attach_to_it() {
        let f = with_private_export(Some(Arc::new(LocalKey::generate())));
        let friend = LocalKey::generate();
        f.sender.set_trusted([*friend.fingerprint()]);
        let mut c = Client::connect_keyed(f.addr, PROTO_VERSION, Some(&friend));
        let Msg::JobOpened { job, .. } = c.try_open("private") else {
            panic!("not opened");
        };

        let mut other = Client::connect(f.addr);
        other.send(&Msg::AttachJob { job });
        assert!(matches!(
            other.recv(),
            Got::Msg(Msg::Error {
                code: ErrorCode::NoSuchJob,
                ..
            })
        ));

        let mut same = Client::connect_keyed(f.addr, PROTO_VERSION, Some(&friend));
        same.send(&Msg::AttachJob { job });
        assert!(matches!(same.recv(), Got::Msg(Msg::JobOpened { .. })));
    }

    /// Accepts every request and remembers who asked.
    #[derive(Debug, Default)]
    struct Accepting {
        asked: Mutex<Vec<(Fingerprint, String)>>,
    }

    impl PairingHandler for Accepting {
        fn request(&self, peer: Fingerprint, name: &str) -> PairDecision {
            self.asked.lock().unwrap().push((peer, name.to_owned()));
            PairDecision {
                accepted: true,
                name: "Scanner room".into(),
                reason: String::new(),
            }
        }
    }

    #[test]
    fn a_receiver_can_ask_to_pair_and_both_learn_each_others_key() {
        let key = Arc::new(LocalKey::generate());
        let handler = Arc::new(Accepting::default());
        let h: Arc<dyn PairingHandler> = handler.clone();
        let f = fixture_cfg(|cfg| {
            cfg.key = Some(Arc::clone(&key));
            cfg.pairing = Some(h);
        });
        let mine = Arc::new(LocalKey::generate());
        let cfg = crate::receiver::browse::BrowseConfig {
            key: Some(Arc::clone(&mine)),
            ..Default::default()
        };
        let mut seen = None;
        let out = crate::receiver::browse::request_pairing(
            f.addr,
            &cfg,
            "Edit bay",
            Duration::from_secs(10),
            |fp| seen = Some(*fp),
        )
        .unwrap();
        assert!(out.accepted);
        assert_eq!(out.name, "Scanner room");
        assert_eq!(out.peer, *key.fingerprint());
        assert_eq!(seen, Some(*key.fingerprint()));
        assert_eq!(
            *handler.asked.lock().unwrap(),
            [(*mine.fingerprint(), "Edit bay".to_string())]
        );
    }

    #[test]
    fn a_sender_without_a_pairing_handler_or_key_refuses_to_pair() {
        let cfg = crate::receiver::browse::BrowseConfig {
            key: Some(Arc::new(LocalKey::generate())),
            ..Default::default()
        };
        for f in [
            fixture_cfg(|cfg| cfg.key = Some(Arc::new(LocalKey::generate()))),
            fixture(4096),
        ] {
            let r = crate::receiver::browse::request_pairing(
                f.addr,
                &cfg,
                "Edit bay",
                Duration::from_secs(10),
                |_| {},
            );
            match r {
                Ok(out) => {
                    assert!(!out.accepted);
                    assert_eq!(out.reason, "this PC does not pair");
                }
                // Without a key the sender cannot be paired with at all.
                Err(e) => assert!(e.to_string().contains("proves no key"), "{e}"),
            }
        }
    }

    /// Takes every offer and records what happens to drops.
    #[derive(Debug, Default)]
    struct Drops {
        events: Mutex<Vec<String>>,
    }

    impl DropHandler for Drops {
        fn offer(
            &self,
            peer: Fingerprint,
            from: Option<SocketAddr>,
            offer: &Offer,
        ) -> Result<(), String> {
            let from = from.map(|a| a.ip().to_string()).unwrap_or_default();
            self.events.lock().unwrap().push(format!(
                "offer {} {} {} {} from {from} port {}",
                &auth::hex(&peer)[..4],
                offer.name,
                offer.item,
                offer.files,
                offer.port
            ));
            if offer.item == "nope" {
                return Err("not today".into());
            }
            Ok(())
        }
        fn opened(&self, peer: Fingerprint, token: &str) {
            let e = format!("opened {} {token}", &auth::hex(&peer)[..4]);
            self.events.lock().unwrap().push(e);
        }
        fn closed(&self, peer: Fingerprint, token: &str, done: bool) {
            let e = format!("closed {} {token} {done}", &auth::hex(&peer)[..4]);
            self.events.lock().unwrap().push(e);
        }
    }

    #[test]
    fn a_drop_opens_only_for_its_device_and_is_never_listed() {
        let drops = Arc::new(Drops::default());
        let h: Arc<dyn DropHandler> = drops.clone();
        let f = fixture_cfg(|cfg| {
            cfg.key = Some(Arc::new(LocalKey::generate()));
            cfg.drops = Some(h);
        });
        let friend = LocalKey::generate();
        let stranger = LocalKey::generate();
        f.sender.set_drops(
            [(
                "t0k3n".to_string(),
                DropExport {
                    source: f.root.join("reel").into(),
                    filter: Filter::default(),
                    peer: *friend.fingerprint(),
                    until: std::time::SystemTime::now() + Duration::from_secs(60),
                },
            )]
            .into(),
        );
        let mut c = Client::connect_keyed(f.addr, PROTO_VERSION, Some(&stranger));
        assert_eq!(c.exports(), ["scans"]);
        match c.try_open("drop/t0k3n") {
            Msg::Error {
                code: ErrorCode::NoSuchRoot,
                msg,
                ..
            } => assert!(msg.contains("no longer offers"), "{msg}"),
            m => panic!("expected NoSuchRoot, got {m:?}"),
        }
        let mut c = Client::connect_keyed(f.addr, PROTO_VERSION, Some(&friend));
        assert_eq!(c.exports(), ["scans"]);
        assert!(matches!(c.try_open("drop/t0k3n"), Msg::JobOpened { .. }));
        let code = &auth::hex(friend.fingerprint())[..4];
        assert_eq!(
            *drops.events.lock().unwrap(),
            [format!("opened {code} t0k3n")]
        );
    }

    #[test]
    fn a_drop_with_files_left_out_still_serves_every_other_one() {
        // A batch of one file: the numbering goes on across batches.
        for batch in [1, 4096] {
            let f = fixture_cfg(|cfg| {
                cfg.manifest_batch = batch;
                cfg.key = Some(Arc::new(LocalKey::generate()));
            });
            // Out: the first file, and one between the others.
            let filter = Filter {
                exclude: vec![
                    crate::filter::Glob::new("empty.bin").unwrap(),
                    crate::filter::Glob::new("reel/b.dpx").unwrap(),
                ],
                ..Default::default()
            };
            let me = LocalKey::generate();
            f.sender.set_drops(
                [(
                    "abc".to_string(),
                    DropExport {
                        source: f.root.clone().into(),
                        filter,
                        peer: *me.fingerprint(),
                        until: std::time::SystemTime::now() + Duration::from_secs(60),
                    },
                )]
                .into(),
            );
            let mut c = Client::connect_keyed(f.addr, PROTO_VERSION, Some(&me));
            // `open_root` checks that the numbers have no gaps.
            let (_, entries, _) = c.open_root("drop/abc", None);
            c.send(&Msg::Credit { bytes: 1 << 20 });
            let mut names: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
            names.sort_unstable();
            assert_eq!(names, ["reel/a.dpx", "reel/c.dpx", "tail.mov"]);
            for (req, e) in entries.iter().enumerate() {
                let (_, i) = index_of(&entries, &e.path);
                let (data, end) = c.read(req as u64, e.id, 0, e.size);
                assert_eq!(data, expected(i), "{}: {end:?}", e.path);
            }
        }
    }

    #[test]
    fn a_drop_tells_the_frames_its_source_lacks_but_not_those_it_leaves_out() {
        let f = fixture_cfg(|cfg| cfg.key = Some(Arc::new(LocalKey::generate())));
        let reel = f.root.join("shot");
        fs::create_dir_all(&reel).unwrap();
        for n in (1..=40).filter(|n| *n != 12 && *n != 33) {
            fs::write(reel.join(format!("r_{n:04}.dpx")), b"x").unwrap();
        }
        let me = LocalKey::generate();
        let offer = |name: &str, filter: Filter| {
            (
                name.to_owned(),
                DropExport {
                    source: reel.clone().into(),
                    filter,
                    peer: *me.fingerprint(),
                    until: std::time::SystemTime::now() + Duration::from_secs(60),
                },
            )
        };
        let without = Filter {
            exclude: vec![crate::filter::Glob::new("r_002?.dpx").unwrap()],
            ..Default::default()
        };
        let none = Filter {
            picks: crate::filter::Picks::new([(String::new(), false)]),
            ..Default::default()
        };
        f.sender
            .set_drops([offer("some", without), offer("none", none)].into());
        let told = |root: &str, version| {
            let mut c = Client::connect_keyed(f.addr, version, Some(&me));
            c.open_root(root, None);
            c.issues
        };
        assert_eq!(
            told("drop/some", PROTO_VERSION),
            [Msg::MissingFrames {
                named: vec![crate::issues::Issue {
                    path: "r".into(),
                    reason: "2 frames missing: 12, 33".into(),
                }],
                sequences: 1,
                frames: 2,
            }]
        );
        assert_eq!(told("drop/none", PROTO_VERSION), []);
        assert_eq!(told("drop/some", proto::FRAMES_VERSION - 1), []);
        // Of an export, the receiver sees every file itself.
        assert_eq!(told("scans", PROTO_VERSION), []);
    }

    #[test]
    fn offers_reach_the_handler_and_only_the_drops_device_can_close_it() {
        let drops = Arc::new(Drops::default());
        let h: Arc<dyn DropHandler> = drops.clone();
        let f = fixture_cfg(|cfg| {
            cfg.key = Some(Arc::new(LocalKey::generate()));
            cfg.drops = Some(h);
        });
        let me = Arc::new(LocalKey::generate());
        let code = auth::hex(me.fingerprint())[..4].to_string();
        let cfg = crate::receiver::browse::BrowseConfig {
            key: Some(Arc::clone(&me)),
            ..Default::default()
        };
        let mut offer = Offer {
            token: "abc".into(),
            name: "Edit bay".into(),
            item: "reel1".into(),
            dir: true,
            files: 3,
            bytes: 30,
            port: 7700,
        };
        crate::receiver::browse::send_offer(f.addr, &cfg, &offer).unwrap();
        offer.item = "nope".into();
        let e = crate::receiver::browse::send_offer(f.addr, &cfg, &offer).unwrap_err();
        assert!(e.to_string().contains("not today"), "{e}");

        // Closing a drop this PC does not offer to that device is ignored.
        f.sender.set_drops(
            [(
                "abc".to_string(),
                DropExport {
                    source: f.root.clone().into(),
                    filter: Filter::default(),
                    peer: *me.fingerprint(),
                    until: std::time::SystemTime::now() + Duration::from_secs(60),
                },
            )]
            .into(),
        );
        crate::receiver::browse::close_drop(f.addr, &cfg, "zzz", true).unwrap();
        crate::receiver::browse::close_drop(f.addr, &cfg, "abc", false).unwrap();
        let other = crate::receiver::browse::BrowseConfig {
            key: Some(Arc::new(LocalKey::generate())),
            ..Default::default()
        };
        crate::receiver::browse::close_drop(f.addr, &other, "abc", true).unwrap();
        assert_eq!(
            *drops.events.lock().unwrap(),
            [
                format!("offer {code} Edit bay reel1 3 from 127.0.0.1 port 7700"),
                format!("offer {code} Edit bay nope 3 from 127.0.0.1 port 7700"),
                format!("closed {code} abc false"),
            ]
        );
    }

    /// Only the device that made a copy says how it ended, and only once.
    #[test]
    fn a_receiver_says_how_its_own_copy_ended() {
        use crate::receiver::browse::{BrowseConfig, copy_ended};
        use proto::CopyEnd;
        let f = fixture_cfg(|cfg| {
            cfg.key = Some(Arc::new(LocalKey::generate()));
        });
        let me = Arc::new(LocalKey::generate());
        let mut c = Client::connect_keyed(f.addr, PROTO_VERSION, Some(&me));
        c.send(&Msg::OpenJob {
            root: "scans".into(),
            sub_path: None,
        });
        let Got::Msg(Msg::JobOpened { job, .. }) = c.recv() else {
            panic!("not opened");
        };
        let as_device = |key: &Arc<LocalKey>| BrowseConfig {
            key: Some(Arc::clone(key)),
            ..Default::default()
        };
        let end = || {
            let o = f.sender.outbound().remove(0);
            assert!(o.tells_end);
            o.end
        };
        let other = as_device(&Arc::new(LocalKey::generate()));
        copy_ended(f.addr, &other, job, CopyEnd::Failed).unwrap();
        copy_ended(f.addr, &as_device(&me), job + 1, CopyEnd::Failed).unwrap();
        assert_eq!(end(), None);
        copy_ended(f.addr, &as_device(&me), job, CopyEnd::Problems(3)).unwrap();
        copy_ended(f.addr, &as_device(&me), job, CopyEnd::Done).unwrap();
        assert_eq!(end(), Some(CopyEnd::Problems(3)));
    }

    /// A folder link to `target` at `link` (a junction on Windows, which
    /// needs no privilege), or `false` where none can be made.
    fn folder_link(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .is_ok_and(|o| o.status.success())
        }
    }

    #[test]
    fn a_link_inside_an_export_does_not_reach_outside_it() {
        let f = fixture(4096);
        let outside = f._tmp.path().join("secret");
        fs::create_dir_all(outside.join("sub")).unwrap();
        fs::write(outside.join("sub").join("key.txt"), b"secret").unwrap();
        if !folder_link(&outside, &f.root.join("link")) {
            eprintln!("cannot make a folder link here; skipped");
            return;
        }
        let mut c = Client::connect(f.addr);
        for path in ["link", "link/sub"] {
            c.send(&Msg::ListDir {
                root: "scans".into(),
                path: Some(path.into()),
            });
            match c.recv() {
                Got::Msg(Msg::Error { msg, .. }) => assert!(msg.contains("is a link"), "{msg}"),
                g => panic!("listed through a link: {g:?}"),
            }
        }
        let mut c = Client::connect(f.addr);
        c.send(&Msg::OpenJob {
            root: "scans".into(),
            sub_path: Some("link/sub".into()),
        });
        match c.recv() {
            Got::Msg(Msg::Error { msg, .. }) => assert!(msg.contains("is a link"), "{msg}"),
            g => panic!("opened through a link: {g:?}"),
        }
        // The export itself still scans, the link left out.
        let mut c = Client::connect(f.addr);
        let (_, entries, _) = c.open(None);
        assert!(entries.iter().all(|e| !e.path.starts_with("link")));
    }

    #[test]
    fn digest_type_matches_wire() {
        // FileEnd carries the raw 16 bytes of the XXH3-128 digest.
        let d: Digest = Hasher::digest(b"abc");
        assert_eq!(
            Msg::file_end(0, Some(d)),
            Msg::FileEnd {
                req: 0,
                hash: Some(d.0)
            }
        );
    }
}

#[cfg(test)]
mod listen_tests {
    use super::*;

    #[test]
    fn stopping_ends_the_listen_loop_and_frees_the_port() {
        let sender = Sender::new(SenderConfig::default());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = StopListening::default();
        let (s, l) = (Arc::clone(&sender), stop.clone());
        let done = std::thread::spawn(move || s.listen_until(listener, &l));
        // Wait until the loop is listening.
        while stop.wake.lock().unwrap().is_none() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(std::net::TcpStream::connect(addr).is_ok());
        stop.stop();
        done.join().unwrap().unwrap();
        assert!(stop.is_stopped());
        // The port is free again: this PC no longer listens there.
        assert!(TcpListener::bind(addr).is_ok());
    }
}
