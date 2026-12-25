//! Wire protocol between a receiver and a sender agent.
//!
//! Every frame on a TCP stream is
//!
//! ```text
//! u32 LE  body length (type byte + payload)
//! u8      frame type: 0 = control, 1 = data
//! ...     payload
//! ```
//!
//! Control payloads are a [`Msg`] encoded with `postcard`. Data payloads are
//! a fixed 28-byte [`DataHeader`] followed by the raw file bytes, so the hot
//! path never runs a serializer.
//!
//! The receiver drives the conversation: it says [`Msg::Hello`], opens a job
//! on an exported root (further streams attach to it by job ID), receives
//! the manifest in batches, grants credit and
//! asks for byte ranges of files by manifest ID. The sender answers each read
//! with data chunks followed by [`Msg::FileEnd`] (carrying the hash of the
//! whole file when the read covered it), [`Msg::Changed`] if the source file
//! changed since the scan, or [`Msg::Error`].
//!
//! Decoding never trusts the peer: lengths are bounded before anything is
//! allocated, unknown frame types and trailing bytes are errors, and every
//! path in a manifest batch must pass [`validate_rel_path`].

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

use crate::hash::Digest;
use crate::issues::{Issue, Issues};
use crate::manifest::{FileId, FileMeta, ManifestEntry, UnixNanos};
use crate::scan::{PathProblem, validate_rel_dir, validate_rel_path};

/// Protocol version spoken by this build. Version 3 adds
/// [`Msg::HashFile`] / [`Msg::FileHash`]; version 4 adds
/// [`Msg::ManifestMeta`] (creation times and attributes); version 5 adds
/// [`Msg::ReadResume`] / [`Msg::Hashing`] (continuing an interrupted
/// file); version 6 adds [`Msg::ListExports`] / [`Msg::ListDir`] (browsing
/// a sender's exports before a copy); version 7 adds the key handshake
/// ([`Msg::AuthHello`], see [`crate::auth`]) and pairing ([`Msg::Pair`]);
/// version 8 adds drops ([`Msg::Offer`], [`Msg::DropClosed`]); version 9
/// adds [`Msg::ListFiles`] (every file of a folder, for Files & Filters);
/// version 10 adds [`Msg::Wanted`] (how much of the manifest the receiver
/// fetches) and [`Msg::EmptyDirs`]; version 11 adds [`Msg::Issues`] (what
/// the scan left out, by name); version 12 adds [`Msg::MissingFrames`];
/// version 13 adds [`Msg::CopyEnded`] (how a copy ended, for the sender);
/// version 14 adds [`Msg::Encryption`] (see [`crate::secure`]).
/// Everything else is unchanged, so protocol 2 to 13 peers still work except
/// for those features.
pub const PROTO_VERSION: u32 = 14;
/// First protocol version that can encrypt a connection.
pub const ENCRYPTION_VERSION: u32 = 14;
/// First protocol version whose receivers say how a copy ended.
pub const ENDED_VERSION: u32 = 13;
/// First protocol version whose senders name what they leave out.
pub const ISSUES_VERSION: u32 = 11;
/// First protocol version whose senders tell the frames a drop lacks.
pub const FRAMES_VERSION: u32 = 12;
/// First protocol version whose receivers say how much they will fetch.
pub const WANTED_VERSION: u32 = 10;
/// First protocol version whose senders name the empty folders.
pub const EMPTY_DIRS_VERSION: u32 = 10;
/// First protocol version that lists every file of an export folder.
pub const LIST_FILES_VERSION: u32 = 9;
/// Most entries a [`Msg::FileList`] batch carries.
pub const MAX_FILE_LIST_BATCH: usize = 5000;
/// First protocol version that can browse a sender.
pub const BROWSE_VERSION: u32 = 6;
/// First protocol version whose connections prove both keys.
pub const AUTH_VERSION: u32 = 7;
/// Longest device name a [`Msg::Pair`] or [`Msg::PairAnswer`] carries.
pub const MAX_PAIR_NAME: usize = 200;
/// First protocol version that can send and receive drops.
pub const DROP_VERSION: u32 = 8;
/// A drop is opened as the root `drop/<token>`; export names cannot hold a
/// slash, so it never names an export.
pub const DROP_ROOT_PREFIX: &str = "drop/";
/// Longest drop token.
pub const MAX_DROP_TOKEN: usize = 64;

/// The root that opens drop `token`.
pub fn drop_root(token: &str) -> String {
    format!("{DROP_ROOT_PREFIX}{token}")
}

/// The token of a drop root, if `root` is one.
pub fn drop_token(root: &str) -> Option<&str> {
    root.strip_prefix(DROP_ROOT_PREFIX)
}
/// Most bytes of entries a [`Msg::DirListing`] carries, about 50,000 files; a
/// larger folder is cut off (and says so). That keeps it well under
/// [`MAX_CONTROL`], and under what the local API takes in one answer.
pub const MAX_LISTING: usize = 3 << 20;
/// Oldest protocol version this build still accepts.
pub const MIN_PROTO_VERSION: u32 = 2;

/// Largest file payload in one data frame (16 MiB).
pub const MAX_CHUNK: u32 = 16 << 20;
/// Largest control payload (4 MiB; a manifest batch of ~20k entries).
pub const MAX_CONTROL: u32 = 4 << 20;

const TYPE_CONTROL: u8 = 0;
const TYPE_DATA: u8 = 1;
/// Size of the encoded [`DataHeader`].
pub const DATA_HEADER_LEN: usize = 28;

/// Protocol errors.
#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    /// The underlying stream failed or ended mid-frame.
    #[error("connection error: {0}")]
    Io(#[from] io::Error),
    /// The peer closed the stream cleanly between frames.
    #[error("connection closed")]
    Closed,
    /// A frame declared a body longer than allowed.
    #[error("frame of {len} bytes exceeds the limit of {max}")]
    TooLarge {
        /// Declared length.
        len: u32,
        /// Limit for this frame type.
        max: u32,
    },
    /// Unknown frame type byte.
    #[error("unknown frame type {0}")]
    UnknownType(u8),
    /// The payload could not be decoded.
    #[error("malformed frame: {0}")]
    Malformed(String),
    /// A manifest entry carried an unsafe path.
    #[error("unsafe path {path:?} from peer: {problem}")]
    BadPath {
        /// The offending path.
        path: String,
        /// Why it was rejected.
        problem: PathProblem,
    },
    /// One side only uses encrypted connections, and the other can't.
    #[error("{0}")]
    NotEncrypted(&'static str),
    /// The two sides share no protocol version.
    #[error(
        "peer speaks protocol {peer_min}..={peer_max}, we speak {MIN_PROTO_VERSION}..={PROTO_VERSION}"
    )]
    Version {
        /// Peer's oldest version.
        peer_min: u32,
        /// Peer's newest version.
        peer_max: u32,
    },
}

/// One manifest entry on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireEntry {
    /// Manifest ID.
    pub id: FileId,
    /// `/`-separated relative path.
    pub path: String,
    /// Size at scan time.
    pub size: u64,
    /// Modification time at scan time.
    pub mtime: UnixNanos,
}

/// One entry of a [`Msg::DirListing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireDirEntry {
    /// File or folder name (one path component).
    pub name: String,
    /// Whether it is a folder.
    pub dir: bool,
    /// Size in bytes (0 for folders).
    pub size: u64,
    /// Modification time.
    pub mtime: UnixNanos,
}

impl WireDirEntry {
    /// The most bytes it takes in a message, here and in the local API.
    pub fn wire_len(&self) -> usize {
        self.name.len() + 32
    }
}

impl From<&ManifestEntry> for WireEntry {
    fn from(e: &ManifestEntry) -> Self {
        Self {
            id: e.id,
            path: e.rel_path.clone(),
            size: e.size,
            mtime: e.mtime,
        }
    }
}

impl From<WireEntry> for ManifestEntry {
    fn from(e: WireEntry) -> Self {
        Self {
            id: e.id,
            rel_path: e.path,
            size: e.size,
            mtime: e.mtime,
            meta: FileMeta::default(),
        }
    }
}

/// Creation time and attributes of one manifest entry on the wire
/// (protocol 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireMeta {
    /// Creation time.
    pub created: Option<UnixNanos>,
    /// Windows attribute bits.
    pub attrs: Option<u32>,
    /// Unix permission bits.
    pub mode: Option<u32>,
}

impl From<&FileMeta> for WireMeta {
    fn from(m: &FileMeta) -> Self {
        Self {
            created: m.created,
            attrs: m.attrs,
            mode: m.mode,
        }
    }
}

impl From<WireMeta> for FileMeta {
    fn from(m: WireMeta) -> Self {
        Self {
            created: m.created,
            attrs: m.attrs,
            mode: m.mode,
        }
    }
}

/// Why the sender refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    /// The requested root is not exported.
    NoSuchRoot,
    /// The job ID in an attach request is unknown or finished.
    NoSuchJob,
    /// The file ID is not in this job's manifest.
    NoSuchFile,
    /// The byte range is outside the file.
    BadRange,
    /// Reading the source failed.
    ReadFailed,
    /// The request violated the protocol (e.g. read without credit).
    Protocol,
    /// Anything else.
    Internal,
}

/// Control messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Msg {
    /// First message from each side: the versions it speaks.
    Hello {
        /// Oldest version accepted.
        min_version: u32,
        /// Newest version spoken.
        max_version: u32,
        /// Free-form agent name and build, for logs.
        agent: String,
    },
    /// Receiver → sender: start a job on an exported root.
    OpenJob {
        /// Name of the exported root.
        root: String,
        /// Optional sub-path inside the root (validated like file paths).
        sub_path: Option<String>,
    },
    /// Receiver → sender: join an already opened job on another stream.
    AttachJob {
        /// Job ID from [`Msg::JobOpened`].
        job: u64,
    },
    /// Sender → receiver: reply to `OpenJob` / `AttachJob`. After `OpenJob`
    /// the manifest batches follow.
    JobOpened {
        /// Job ID, valid for `AttachJob` while any stream of the job is open.
        job: u64,
        /// Number of files in the manifest.
        files: u64,
        /// Total bytes in the manifest.
        bytes: u64,
        /// Always 0 since protocol 2: the final [`Msg::ManifestBatch`]
        /// carries it, because the scan is still running here.
        skipped: u64,
    },
    /// Sender → receiver: part of the manifest. Batches stream while the
    /// sender scans; files can be requested as soon as they are listed.
    ManifestBatch {
        /// Entries in manifest order.
        entries: Vec<WireEntry>,
        /// Whether this is the final batch.
        last: bool,
        /// On the final batch: how many entries the sender's scan left out
        /// (bad names, unreadable, links). Zero on earlier batches.
        skipped: u64,
    },
    /// Receiver → sender: permission to send this many more payload bytes.
    Credit {
        /// Additional bytes.
        bytes: u64,
    },
    /// Receiver → sender: send `len` bytes of `file` from `offset`.
    Read {
        /// Request ID chosen by the receiver, echoed in replies.
        req: u64,
        /// Manifest ID.
        file: FileId,
        /// Start offset.
        offset: u64,
        /// Number of bytes.
        len: u64,
    },
    /// Sender → receiver: all data for `req` has been sent.
    FileEnd {
        /// Request ID.
        req: u64,
        /// Hash of the whole file, if the request covered the whole file.
        hash: Option<[u8; 16]>,
    },
    /// Sender → receiver: the file no longer matches its manifest entry.
    Changed {
        /// Request ID.
        req: u64,
        /// Current size.
        size: u64,
        /// Current mtime.
        mtime: UnixNanos,
    },
    /// Either direction: a request failed.
    Error {
        /// Request ID, if the error belongs to one.
        req: Option<u64>,
        /// Category.
        code: ErrorCode,
        /// Human-readable detail.
        msg: String,
    },
    /// Receiver → sender: cancel an outstanding read.
    Cancel {
        /// Request ID.
        req: u64,
    },
    /// Either direction: orderly shutdown of the job.
    Bye,
    /// Receiver → sender (protocol 3): hash the whole file and answer with
    /// [`Msg::FileHash`], [`Msg::Changed`] or [`Msg::Error`]. Used to
    /// compare a file that already exists at the destination.
    HashFile {
        /// Request ID chosen by the receiver, echoed in the reply.
        req: u64,
        /// Manifest ID.
        file: FileId,
    },
    /// Sender → receiver (protocol 3): the hash of a file, read in full.
    FileHash {
        /// Request ID.
        req: u64,
        /// XXH3-128 of the whole file.
        hash: [u8; 16],
    },
    /// Sender → receiver (protocol 4): follows every
    /// [`Msg::ManifestBatch`] with the metadata of its entries, in the same
    /// order.
    ManifestMeta {
        /// One per entry of the batch before.
        metas: Vec<WireMeta>,
    },
    /// Receiver → sender (protocol 5): send `file` from `offset` to its
    /// end, like [`Msg::Read`], but end with the hash of the whole file:
    /// the sender reads (without sending) the part before `offset` to hash
    /// it. Used to continue a file the receiver already has the start of.
    ReadResume {
        /// Request ID.
        req: u64,
        /// Manifest ID.
        file: FileId,
        /// First byte to send.
        offset: u64,
    },
    /// Sender → receiver (protocol 5): still hashing the start of `req`
    /// before sending data; keeps the receiver from timing out.
    Hashing {
        /// Request ID.
        req: u64,
    },
    /// Receiver → sender (protocol 6), instead of `OpenJob`: the names of
    /// the exported roots. Answered with [`Msg::Exports`]; more browse
    /// requests may follow on the same connection.
    ListExports,
    /// Sender → receiver (protocol 6): reply to `ListExports`, sorted.
    Exports {
        /// Export names.
        names: Vec<String>,
    },
    /// Receiver → sender (protocol 6), instead of `OpenJob`: list one
    /// folder of an export. Answered with [`Msg::DirListing`] or
    /// [`Msg::Error`].
    ListDir {
        /// Name of the exported root.
        root: String,
        /// Folder inside the root (validated like file paths); `None` for
        /// the root itself.
        path: Option<String>,
    },
    /// Sender → receiver (protocol 6): reply to `ListDir`, folders first,
    /// then by name.
    DirListing {
        /// Entries that can be copied (names a copy would leave out, and
        /// links, are not listed).
        entries: Vec<WireDirEntry>,
        /// Whether the folder had more than fit in [`MAX_LISTING`], or could
        /// be read in time.
        truncated: bool,
    },
    /// Receiver → sender (protocol 7), right after the `Hello`s: its
    /// public key, if it has one, and a fresh nonce.
    AuthHello {
        /// Raw Ed25519 public key.
        key: Option<[u8; 32]>,
        /// Random, new for every connection.
        nonce: [u8; 32],
    },
    /// Sender → receiver (protocol 7): its key, its nonce and its
    /// signature over both (see [`crate::auth`]).
    AuthReply {
        /// Raw Ed25519 public key.
        key: Option<[u8; 32]>,
        /// Random, new for every connection.
        nonce: [u8; 32],
        /// Ed25519 signature (64 bytes), present with `key`.
        sig: Option<Vec<u8>>,
    },
    /// Receiver → sender (protocol 7): its signature over both nonces and
    /// keys, when both sides have a key.
    AuthProof {
        /// Ed25519 signature (64 bytes).
        sig: Option<Vec<u8>>,
    },
    /// Receiver → sender (protocol 7), instead of `OpenJob`: ask to trust
    /// each other. The sender's user sees the request with the six-digit
    /// code and answers with [`Msg::PairAnswer`]; it may take minutes.
    Pair {
        /// The asking PC's name, as its user sees it.
        name: String,
    },
    /// Sender → receiver (protocol 7): the answer to `Pair`.
    PairAnswer {
        /// The sender's user accepted: both sides now trust each other.
        accepted: bool,
        /// The sender PC's name.
        name: String,
        /// Why not, when not accepted ("declined", "no answer", ...).
        reason: String,
    },
    /// Sending PC → receiving PC (protocol 8), on a connection to the
    /// receiving PC's listener: "I have a file or folder for you". The
    /// receiving PC's user decides later; accepting copies the drop
    /// `drop/<token>` from the sending PC, at this connection's address and
    /// `port`.
    Offer {
        /// The drop's token.
        token: String,
        /// The sending PC's name.
        name: String,
        /// The file's or folder's name (one path component).
        item: String,
        /// Whether it is a folder.
        dir: bool,
        /// Files in it.
        files: u64,
        /// Bytes in it.
        bytes: u64,
        /// Where the sending PC listens.
        port: u16,
    },
    /// Receiving PC → sending PC (protocol 8): the offer was taken in (the
    /// user decides later) or refused at once.
    OfferAnswer {
        /// Shown to the receiving PC's user.
        queued: bool,
        /// Why not.
        reason: String,
    },
    /// Receiving PC → sending PC (protocol 8): drop `token` is finished
    /// with: copied (`done`), or declined. The sending PC forgets it.
    DropClosed {
        /// The drop's token.
        token: String,
        /// Copied completely; `false`: declined.
        done: bool,
    },
    /// Sending PC → receiving PC (protocol 8): `DropClosed` was heard.
    Ack,
    /// Receiver → sender (protocol 9), a browse request: every file under
    /// `path` of export `root`, as a copy of it would list them. Answered
    /// with [`Msg::FileList`] batches (or an `Error`); the receiver may
    /// hang up to stop the listing.
    ListFiles {
        /// Name of the exported root.
        root: String,
        /// Folder inside the root (validated like file paths); `None` for
        /// the root itself.
        path: Option<String>,
    },
    /// Sender → receiver (protocol 9): part of a `ListFiles` answer.
    FileList {
        /// Files with paths relative to the folder listed.
        entries: Vec<WireEntry>,
        /// Whether this is the final batch.
        last: bool,
        /// On the final batch: entries a copy would leave out (bad names,
        /// unreadable, links).
        skipped: u64,
    },
    /// Receiver → sender (protocol 10), once the whole manifest is in: what
    /// it fetches of it. The rest it has already, was not picked or is left
    /// out by its filter. Only for showing how far the copy is.
    Wanted {
        /// Files it asks for.
        files: u64,
        /// Bytes of them (without the start of a file it continues).
        bytes: u64,
    },
    /// Sender → receiver (protocol 10), any number of times before the last
    /// [`Msg::ManifestBatch`] or [`Msg::FileList`]: folders of the source
    /// with nothing in them, which no file's path tells about. An older
    /// receiver is told how many there are, among those `skipped`.
    EmptyDirs {
        /// `/`-separated paths, relative like those of the files.
        paths: Vec<String>,
    },
    /// Sender → receiver (protocol 11), once before the last
    /// [`Msg::ManifestBatch`] or [`Msg::FileList`] if there is anything to
    /// tell: what the scan left out, and what it warns about. Older
    /// receivers only get the count, as `skipped`.
    Issues {
        /// The first ones by name. For showing only: the paths are those of
        /// entries that can't be copied, and are not checked.
        named: Vec<WireIssue>,
        /// How many there are in all of those left out.
        left_out: u64,
        /// And of those copied that need a look.
        warnings: u64,
    },
    /// Sender → receiver (protocol 12), at most once before the last
    /// [`Msg::ManifestBatch`] of a drop: the frames its sequences lack. A
    /// drop can leave files out, which the receiver would take for missing;
    /// of an export, it sees every file and finds the gaps itself.
    MissingFrames {
        /// The first sequences, each with what it lacks. For showing only.
        named: Vec<Issue>,
        /// How many sequences lack frames, and how many frames.
        sequences: u64,
        frames: u64,
    },
    /// Receiver → sender (protocol 13), on a connection of its own once the
    /// copy has ended: how. The sender only sees that nothing is asked for
    /// any more, not whether what it sent was written and verified.
    /// Answered with [`Msg::Ack`].
    CopyEnded {
        /// The job, from [`Msg::JobOpened`].
        job: u64,
        end: CopyEnd,
    },
    /// Both directions (protocol 14), right after `Hello`: the receiver says
    /// whether it encrypts, the sender answers whether the connection is
    /// encrypted from here on: when either of them does. See
    /// [`crate::secure`].
    Encryption {
        /// From the receiver: it does. From the sender: TLS starts now.
        on: bool,
    },
}

/// How a copy ended, as its receiver tells the sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CopyEnd {
    /// Everything is in place and verified.
    Done,
    /// It came to its end, but this many files failed or changed.
    Problems(u64),
    /// It broke off.
    Failed,
    /// Stopped by the receiving PC's user, or waiting for a decision there.
    Unfinished,
}

/// One entry of [`Msg::Issues`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireIssue {
    /// Path and reason, for people.
    pub issue: Issue,
    /// It is not copied; otherwise it is, and this is only a warning.
    pub left_out: bool,
}

impl From<Issues> for Msg {
    fn from(all: Issues) -> Self {
        let named = |issues: Vec<Issue>, left_out| {
            issues
                .into_iter()
                .map(move |issue| WireIssue { issue, left_out })
        };
        Self::Issues {
            left_out: all.left_out_total,
            warnings: all.warnings_total,
            named: named(all.left_out, true)
                .chain(named(all.warnings, false))
                .collect(),
        }
    }
}

impl Msg {
    /// `FileEnd` with a [`Digest`].
    pub fn file_end(req: u64, hash: Option<Digest>) -> Self {
        Self::FileEnd {
            req,
            hash: hash.map(|d| d.0),
        }
    }
}

/// Header of a data frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataHeader {
    /// Request this chunk answers.
    pub req: u64,
    /// Manifest ID (redundant with `req`, checked by the receiver).
    pub file: FileId,
    /// Offset of the first byte in the file.
    pub offset: u64,
    /// Number of payload bytes that follow.
    pub len: u32,
}

impl DataHeader {
    fn encode(&self) -> [u8; DATA_HEADER_LEN] {
        let mut b = [0u8; DATA_HEADER_LEN];
        b[0..8].copy_from_slice(&self.req.to_le_bytes());
        b[8..16].copy_from_slice(&self.file.to_le_bytes());
        b[16..24].copy_from_slice(&self.offset.to_le_bytes());
        b[24..28].copy_from_slice(&self.len.to_le_bytes());
        b
    }

    fn decode(b: &[u8; DATA_HEADER_LEN]) -> Self {
        let u64_at = |i: usize| {
            let mut a = [0u8; 8];
            a.copy_from_slice(&b[i..i + 8]);
            u64::from_le_bytes(a)
        };
        let mut l = [0u8; 4];
        l.copy_from_slice(&b[24..28]);
        Self {
            req: u64_at(0),
            file: u64_at(8),
            offset: u64_at(16),
            len: u32::from_le_bytes(l),
        }
    }
}

/// A decoded frame. Data payloads borrow the reader's buffer.
#[derive(Debug, PartialEq, Eq)]
pub enum Frame<'a> {
    /// A control message.
    Control(Msg),
    /// A data chunk.
    Data(DataHeader, &'a [u8]),
}

/// Write one control message.
pub fn write_msg<W: Write + ?Sized>(w: &mut W, msg: &Msg) -> Result<(), ProtoError> {
    let payload = postcard::to_stdvec(msg).map_err(|e| ProtoError::Malformed(e.to_string()))?;
    let len = u32::try_from(payload.len())
        .ok()
        .filter(|&l| l <= MAX_CONTROL)
        .ok_or(ProtoError::TooLarge {
            len: u32::try_from(payload.len()).unwrap_or(u32::MAX),
            max: MAX_CONTROL,
        })?;
    w.write_all(&(len + 1).to_le_bytes())?;
    w.write_all(&[TYPE_CONTROL])?;
    w.write_all(&payload)?;
    Ok(())
}

/// Write one data chunk. `data.len()` must not exceed [`MAX_CHUNK`].
pub fn write_data(
    w: &mut impl Write,
    req: u64,
    file: FileId,
    offset: u64,
    data: &[u8],
) -> Result<(), ProtoError> {
    let len = u32::try_from(data.len())
        .ok()
        .filter(|&l| l <= MAX_CHUNK)
        .ok_or(ProtoError::TooLarge {
            len: u32::try_from(data.len()).unwrap_or(u32::MAX),
            max: MAX_CHUNK,
        })?;
    let hdr = DataHeader {
        req,
        file,
        offset,
        len,
    };
    let body = 1 + DATA_HEADER_LEN as u32 + len;
    w.write_all(&body.to_le_bytes())?;
    w.write_all(&[TYPE_DATA])?;
    w.write_all(&hdr.encode())?;
    w.write_all(data)?;
    Ok(())
}

/// Reads frames from a stream, reusing one buffer.
#[derive(Debug, Default)]
pub struct FrameReader {
    buf: Vec<u8>,
}

impl FrameReader {
    /// New reader with an empty buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Read the next frame. Returns [`ProtoError::Closed`] if the stream ends
    /// cleanly before a frame starts.
    pub fn read<'a>(&'a mut self, r: &mut impl Read) -> Result<Frame<'a>, ProtoError> {
        let mut len = [0u8; 4];
        if !read_exact_or_eof(r, &mut len)? {
            return Err(ProtoError::Closed);
        }
        let body = u32::from_le_bytes(len);
        if body == 0 {
            return Err(ProtoError::Malformed("empty frame".into()));
        }
        let mut ty = [0u8; 1];
        r.read_exact(&mut ty)?;
        let rest = body - 1;
        match ty[0] {
            TYPE_CONTROL => {
                if rest > MAX_CONTROL {
                    return Err(ProtoError::TooLarge {
                        len: rest,
                        max: MAX_CONTROL,
                    });
                }
                self.fill(r, rest as usize)?;
                let msg = decode_msg(&self.buf)?;
                Ok(Frame::Control(msg))
            }
            TYPE_DATA => {
                let max = MAX_CHUNK + DATA_HEADER_LEN as u32;
                if rest > max {
                    return Err(ProtoError::TooLarge { len: rest, max });
                }
                if (rest as usize) < DATA_HEADER_LEN {
                    return Err(ProtoError::Malformed("short data header".into()));
                }
                let mut hb = [0u8; DATA_HEADER_LEN];
                r.read_exact(&mut hb)?;
                let hdr = DataHeader::decode(&hb);
                if hdr.len as usize != rest as usize - DATA_HEADER_LEN {
                    return Err(ProtoError::Malformed(format!(
                        "data header says {} bytes, frame carries {}",
                        hdr.len,
                        rest as usize - DATA_HEADER_LEN
                    )));
                }
                self.fill(r, hdr.len as usize)?;
                Ok(Frame::Data(hdr, &self.buf))
            }
            t => Err(ProtoError::UnknownType(t)),
        }
    }

    /// Take the buffer holding the last frame's payload (the data of a
    /// [`Frame::Data`]) without copying, leaving `replacement` in its place.
    pub fn take_buf(&mut self, replacement: Vec<u8>) -> Vec<u8> {
        std::mem::replace(&mut self.buf, replacement)
    }

    fn fill(&mut self, r: &mut impl Read, n: usize) -> io::Result<()> {
        self.buf.resize(n, 0);
        r.read_exact(&mut self.buf)
    }
}

/// Like `read_exact`, but returns `Ok(false)` on EOF before the first byte.
fn read_exact_or_eof(r: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) if got == 0 => return Ok(false),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn decode_msg(payload: &[u8]) -> Result<Msg, ProtoError> {
    let (msg, rest): (Msg, _) =
        postcard::take_from_bytes(payload).map_err(|e| ProtoError::Malformed(e.to_string()))?;
    if !rest.is_empty() {
        return Err(ProtoError::Malformed(format!(
            "{} trailing bytes after message",
            rest.len()
        )));
    }
    validate_msg(&msg)?;
    Ok(msg)
}

fn validate_msg(msg: &Msg) -> Result<(), ProtoError> {
    let check = |p: &str| {
        validate_rel_path(p).map_err(|problem| ProtoError::BadPath {
            path: p.to_owned(),
            problem,
        })
    };
    match msg {
        Msg::ManifestBatch { entries, .. } | Msg::FileList { entries, .. } => {
            entries.iter().try_for_each(|e| check(&e.path))
        }
        Msg::EmptyDirs { paths } => paths.iter().try_for_each(|p| {
            validate_rel_dir(p).map_err(|problem| ProtoError::BadPath {
                path: p.clone(),
                problem,
            })
        }),
        Msg::OpenJob {
            sub_path: Some(p), ..
        }
        | Msg::ListDir { path: Some(p), .. }
        | Msg::ListFiles { path: Some(p), .. } => check(p),
        Msg::AuthReply { sig: Some(s), .. } | Msg::AuthProof { sig: Some(s) } if s.len() != 64 => {
            Err(ProtoError::Malformed(format!(
                "a signature of {} bytes (Ed25519 has 64)",
                s.len()
            )))
        }
        Msg::Offer { token, .. } | Msg::DropClosed { token, .. }
            if token.is_empty()
                || token.len() > MAX_DROP_TOKEN
                || !token.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            Err(ProtoError::Malformed(format!("bad drop token {token:?}")))
        }
        Msg::Offer { item, .. } if item.contains('/') || validate_rel_path(item).is_err() => {
            Err(ProtoError::BadPath {
                path: item.clone(),
                problem: validate_rel_path(item)
                    .err()
                    .unwrap_or(PathProblem::BadChar('/')),
            })
        }
        Msg::Offer { name, .. } if name.len() > MAX_PAIR_NAME => Err(ProtoError::Malformed(
            format!("a device name of {} bytes", name.len()),
        )),
        Msg::Pair { name } | Msg::PairAnswer { name, .. } if name.len() > MAX_PAIR_NAME => Err(
            ProtoError::Malformed(format!("a device name of {} bytes", name.len())),
        ),
        Msg::DirListing { entries, .. } => entries.iter().try_for_each(|e| {
            if e.name.contains('/') {
                return Err(ProtoError::BadPath {
                    path: e.name.clone(),
                    problem: PathProblem::BadChar('/'),
                });
            }
            check(&e.name)
        }),
        _ => Ok(()),
    }
}

/// Pick the version both sides speak: the highest common one.
pub fn negotiate(peer_min: u32, peer_max: u32) -> Result<u32, ProtoError> {
    let v = peer_max.min(PROTO_VERSION);
    if v < peer_min.max(MIN_PROTO_VERSION) {
        return Err(ProtoError::Version { peer_min, peer_max });
    }
    Ok(v)
}

/// This side's [`Msg::Hello`].
pub fn hello(agent: impl Into<String>) -> Msg {
    Msg::Hello {
        min_version: MIN_PROTO_VERSION,
        max_version: PROTO_VERSION,
        agent: agent.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::io::Cursor;

    fn all_msgs() -> Vec<Msg> {
        vec![
            hello("gannet 0.1"),
            Msg::OpenJob {
                root: "scans".into(),
                sub_path: Some("reel1".into()),
            },
            Msg::OpenJob {
                root: "scans".into(),
                sub_path: None,
            },
            Msg::AttachJob { job: 42 },
            Msg::ReadResume {
                req: 4,
                file: 9,
                offset: 1 << 40,
            },
            Msg::Hashing { req: 4 },
            Msg::Wanted {
                files: 12,
                bytes: 1 << 40,
            },
            Msg::EmptyDirs {
                paths: vec!["reel1/sound".into(), "old.partial".into()],
            },
            Msg::Issues {
                named: vec![WireIssue {
                    issue: Issue {
                        path: "../a:b\n".into(),
                        reason: "a link".into(),
                    },
                    left_out: true,
                }],
                left_out: 3,
                warnings: 0,
            },
            Msg::CopyEnded {
                job: 7,
                end: CopyEnd::Problems(2),
            },
            Msg::MissingFrames {
                named: vec![Issue {
                    path: "reel".into(),
                    reason: "1 frame missing: 7".into(),
                }],
                sequences: 2,
                frames: 9,
            },
            Msg::HashFile { req: 3, file: 7 },
            Msg::FileHash {
                req: 3,
                hash: [9; 16],
            },
            Msg::ManifestMeta {
                metas: vec![
                    WireMeta {
                        created: Some(-7),
                        attrs: Some(0x21),
                        mode: None,
                    },
                    WireMeta {
                        created: None,
                        attrs: None,
                        mode: Some(0o644),
                    },
                ],
            },
            Msg::JobOpened {
                job: 42,
                files: 3,
                bytes: 1 << 33,
                skipped: 1,
            },
            Msg::ManifestBatch {
                entries: vec![
                    WireEntry {
                        id: 0,
                        path: "reel1/f_0000.dpx".into(),
                        size: 12 << 20,
                        mtime: 1_700_000_000_000_000_000,
                    },
                    WireEntry {
                        id: 1,
                        path: "ünïcode/ß.mov".into(),
                        size: 0,
                        mtime: -5,
                    },
                ],
                last: true,
                skipped: 0,
            },
            Msg::ManifestBatch {
                entries: vec![],
                last: false,
                skipped: 0,
            },
            Msg::Credit { bytes: u64::MAX },
            Msg::Read {
                req: 7,
                file: 1,
                offset: 4096,
                len: 1 << 40,
            },
            Msg::file_end(7, Some(crate::hash::Hasher::digest(b"x"))),
            Msg::file_end(8, None),
            Msg::Changed {
                req: 9,
                size: 1,
                mtime: 2,
            },
            Msg::Error {
                req: Some(3),
                code: ErrorCode::BadRange,
                msg: "past end".into(),
            },
            Msg::Error {
                req: None,
                code: ErrorCode::Protocol,
                msg: String::new(),
            },
            Msg::Cancel { req: 4 },
            Msg::Bye,
            Msg::AuthHello {
                key: Some([7; 32]),
                nonce: [1; 32],
            },
            Msg::AuthHello {
                key: None,
                nonce: [2; 32],
            },
            Msg::AuthReply {
                key: Some([3; 32]),
                nonce: [4; 32],
                sig: Some(vec![5; 64]),
            },
            Msg::AuthProof { sig: None },
            Msg::AuthProof {
                sig: Some(vec![6; 64]),
            },
            Msg::Pair {
                name: "Scanner room".into(),
            },
            Msg::PairAnswer {
                accepted: false,
                name: "Able Cherry".into(),
                reason: "declined".into(),
            },
            Msg::Offer {
                token: "a1b2c3".into(),
                name: "Scanner room".into(),
                item: "reel1".into(),
                dir: true,
                files: 3,
                bytes: 4096,
                port: 7700,
            },
            Msg::OfferAnswer {
                queued: true,
                reason: String::new(),
            },
            Msg::DropClosed {
                token: "a1b2c3".into(),
                done: true,
            },
            Msg::Ack,
            Msg::Encryption { on: true },
        ]
    }

    #[test]
    fn control_round_trip() {
        let mut wire = Vec::new();
        for m in all_msgs() {
            write_msg(&mut wire, &m).unwrap();
        }
        let mut r = Cursor::new(wire);
        let mut fr = FrameReader::new();
        for want in all_msgs() {
            assert_eq!(fr.read(&mut r).unwrap(), Frame::Control(want));
        }
        assert!(matches!(fr.read(&mut r), Err(ProtoError::Closed)));
    }

    #[test]
    fn data_round_trip_interleaved() {
        let payload: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let mut wire = Vec::new();
        write_data(&mut wire, 1, 2, 3, &payload).unwrap();
        write_msg(&mut wire, &Msg::file_end(1, None)).unwrap();
        write_data(&mut wire, 5, 6, 7, &[]).unwrap();

        let mut r = Cursor::new(wire);
        let mut fr = FrameReader::new();
        match fr.read(&mut r).unwrap() {
            Frame::Data(h, d) => {
                assert_eq!(
                    h,
                    DataHeader {
                        req: 1,
                        file: 2,
                        offset: 3,
                        len: 100_000
                    }
                );
                assert!(d == payload.as_slice());
            }
            f => panic!("unexpected {f:?}"),
        }
        assert_eq!(
            fr.read(&mut r).unwrap(),
            Frame::Control(Msg::file_end(1, None))
        );
        assert!(
            matches!(fr.read(&mut r).unwrap(), Frame::Data(h, d) if h.len == 0 && d.is_empty())
        );
    }

    #[test]
    fn data_header_layout_is_fixed() {
        let mut wire = Vec::new();
        write_data(&mut wire, 0x0102, 0x0304, 0x0506, b"ab").unwrap();
        assert_eq!(wire.len(), 4 + 1 + DATA_HEADER_LEN + 2);
        assert_eq!(&wire[0..4], &(1 + 28 + 2u32).to_le_bytes());
        assert_eq!(wire[4], TYPE_DATA);
        assert_eq!(&wire[5..13], &0x0102u64.to_le_bytes());
        assert_eq!(&wire[29..33], &2u32.to_le_bytes());
        assert_eq!(&wire[33..], b"ab");
    }

    #[test]
    fn oversized_chunk_is_refused_on_write() {
        let big = vec![0u8; MAX_CHUNK as usize + 1];
        assert!(matches!(
            write_data(&mut Vec::new(), 0, 0, 0, &big),
            Err(ProtoError::TooLarge { .. })
        ));
    }

    fn frame(ty: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = (payload.len() as u32 + 1).to_le_bytes().to_vec();
        v.push(ty);
        v.extend_from_slice(payload);
        v
    }

    fn read_one(bytes: Vec<u8>) -> Result<(), ProtoError> {
        FrameReader::new().read(&mut Cursor::new(bytes)).map(drop)
    }

    #[test]
    fn huge_declared_length_is_rejected_before_allocating() {
        let mut v = u32::MAX.to_le_bytes().to_vec();
        v.push(TYPE_CONTROL);
        assert!(matches!(read_one(v), Err(ProtoError::TooLarge { .. })));
        let mut v = u32::MAX.to_le_bytes().to_vec();
        v.push(TYPE_DATA);
        assert!(matches!(read_one(v), Err(ProtoError::TooLarge { .. })));
    }

    #[test]
    fn malformed_frames() {
        assert!(matches!(
            read_one(0u32.to_le_bytes().to_vec()),
            Err(ProtoError::Malformed(_))
        ));
        assert!(matches!(
            read_one(frame(9, b"")),
            Err(ProtoError::UnknownType(9))
        ));
        assert!(matches!(
            read_one(frame(TYPE_DATA, &[0; 10])),
            Err(ProtoError::Malformed(_))
        ));
        // Header claims 5 bytes but the frame carries 2.
        let mut p = DataHeader {
            req: 0,
            file: 0,
            offset: 0,
            len: 5,
        }
        .encode()
        .to_vec();
        p.extend_from_slice(b"ab");
        assert!(matches!(
            read_one(frame(TYPE_DATA, &p)),
            Err(ProtoError::Malformed(_))
        ));
        // Garbage control payload.
        assert!(matches!(
            read_one(frame(TYPE_CONTROL, &[0xff; 8])),
            Err(ProtoError::Malformed(_))
        ));
        // Valid message followed by trailing bytes.
        let mut p = postcard::to_stdvec(&Msg::Bye).unwrap();
        p.push(0);
        assert!(matches!(
            read_one(frame(TYPE_CONTROL, &p)),
            Err(ProtoError::Malformed(_))
        ));
    }

    #[test]
    fn truncated_stream_is_an_io_error_not_closed() {
        let mut wire = Vec::new();
        write_msg(&mut wire, &hello("x")).unwrap();
        for cut in 1..wire.len() {
            let r = read_one(wire[..cut].to_vec());
            assert!(matches!(r, Err(ProtoError::Io(_))), "cut {cut}: {r:?}");
        }
    }

    #[test]
    fn unsafe_paths_from_peer_are_rejected() {
        for bad in ["../../etc/passwd", "C:/Windows/x", "a\\b", "x.partial", ""] {
            let m = Msg::ManifestBatch {
                entries: vec![WireEntry {
                    id: 0,
                    path: bad.into(),
                    size: 0,
                    mtime: 0,
                }],
                last: true,
                skipped: 0,
            };
            let p = postcard::to_stdvec(&m).unwrap();
            assert!(
                matches!(
                    read_one(frame(TYPE_CONTROL, &p)),
                    Err(ProtoError::BadPath { .. })
                ),
                "{bad:?}"
            );
        }
        let m = Msg::OpenJob {
            root: "r".into(),
            sub_path: Some("../up".into()),
        };
        let p = postcard::to_stdvec(&m).unwrap();
        assert!(matches!(
            read_one(frame(TYPE_CONTROL, &p)),
            Err(ProtoError::BadPath { .. })
        ));
    }

    #[test]
    fn signatures_and_names_are_bounded() {
        for (msg, what) in [
            (
                Msg::AuthProof {
                    sig: Some(vec![0; 63]),
                },
                "signature",
            ),
            (
                Msg::AuthReply {
                    key: Some([0; 32]),
                    nonce: [0; 32],
                    sig: Some(vec![0; 65]),
                },
                "signature",
            ),
            (
                Msg::Pair {
                    name: "x".repeat(MAX_PAIR_NAME + 1),
                },
                "name",
            ),
            (
                Msg::DropClosed {
                    token: "../x".into(),
                    done: true,
                },
                "token",
            ),
            (
                Msg::Offer {
                    token: "ab".into(),
                    name: "x".into(),
                    item: "a/b".into(),
                    dir: false,
                    files: 1,
                    bytes: 1,
                    port: 1,
                },
                "unsafe path",
            ),
        ] {
            let mut buf = Vec::new();
            write_msg(&mut buf, &msg).unwrap();
            let e = FrameReader::new()
                .read(&mut Cursor::new(buf))
                .unwrap_err()
                .to_string();
            assert!(e.contains(what), "{e}");
        }
    }

    #[test]
    fn version_negotiation() {
        assert_eq!(negotiate(2, 2).unwrap(), 2);
        assert_eq!(negotiate(1, 99).unwrap(), PROTO_VERSION);
        // Protocol 1 sent the whole manifest before any data; not spoken.
        assert!(matches!(negotiate(1, 1), Err(ProtoError::Version { .. })));
        assert!(matches!(
            negotiate(PROTO_VERSION + 1, PROTO_VERSION + 5),
            Err(ProtoError::Version { .. })
        ));
        assert!(matches!(negotiate(0, 0), Err(ProtoError::Version { .. })));
    }

    #[test]
    fn manifest_entry_conversion() {
        let e = ManifestEntry {
            id: 3,
            rel_path: "a/b".into(),
            size: 9,
            mtime: 10,
            meta: FileMeta::default(),
        };
        assert_eq!(ManifestEntry::from(WireEntry::from(&e)), e);
        let m = FileMeta {
            created: Some(5),
            attrs: Some(1),
            mode: Some(0o600),
        };
        assert_eq!(FileMeta::from(WireMeta::from(&m)), m);
    }

    proptest! {
        #[test]
        fn random_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
            let mut r = Cursor::new(bytes);
            let mut fr = FrameReader::new();
            // Read until error; must terminate without panicking.
            for _ in 0..64 {
                if fr.read(&mut r).is_err() {
                    break;
                }
            }
        }

        #[test]
        fn random_control_payloads_never_panic(p in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = read_one(frame(TYPE_CONTROL, &p));
        }

        #[test]
        fn read_requests_round_trip(req: u64, file: u64, offset: u64, len: u64) {
            let m = Msg::Read { req, file, offset, len };
            let mut wire = Vec::new();
            write_msg(&mut wire, &m).unwrap();
            let mut fr = FrameReader::new();
            prop_assert_eq!(fr.read(&mut Cursor::new(wire)).unwrap(), Frame::Control(m));
        }
    }
}
