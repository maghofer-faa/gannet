//! Sending files and folders to other PCs (drops) and the offers this PC
//! gets.
//!
//! Sending makes a drop: a one-time export only the chosen PC may copy,
//! named by a random token, for 24 hours. The chosen PC gets an offer; when
//! its user accepts, it copies the drop with a normal job (resumable,
//! verified) and says when it is done. Drops in flight are kept in
//! `drops.toml`, so a copy carries on after either PC restarts.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, SystemTime};

use gannet_api::identity::{fingerprint_hex, parse_fingerprint};
use gannet_api::v1::Filter as ApiFilter;
use gannet_core::auth::{Expect, Fingerprint, LocalKey, random_token};
use gannet_core::proto::CopyEnd;
use gannet_core::receiver::browse::{self, BrowseConfig};
use gannet_core::scan::Found;
use gannet_core::sender::{DropExport, DropHandler, Offer, Sender};
use serde::{Deserialize, Serialize};

/// File name inside the state directory.
pub const FILE_NAME: &str = "drops.toml";
/// How long a drop can be copied.
pub const DROP_LIFE: Duration = Duration::from_secs(24 * 3600);
/// How long ended drops and answered offers stay listed.
const KEEP_ENDED: Duration = Duration::from_secs(24 * 3600);
/// Most offers kept waiting at once; more are refused.
const MAX_WAITING: usize = 100;

/// Where a sent drop stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SentState {
    /// Counting the files.
    Preparing,
    /// Offered; the other PC's user has not answered.
    Offered,
    /// The other PC is copying it.
    Copying,
    /// Copied completely.
    Done,
    /// Declined there.
    Declined,
    /// It could not be offered.
    Failed(String),
    /// Taken back here.
    Cancelled,
    /// Not copied in time.
    Expired,
}

impl SentState {
    /// Still copyable.
    fn is_live(&self) -> bool {
        matches!(self, Self::Offered | Self::Copying)
    }
}

/// A drop this PC sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Sent {
    /// Its token.
    pub token: String,
    /// The file or folder.
    pub path: PathBuf,
    /// Its name.
    pub item: String,
    /// Whether it is a folder.
    pub dir: bool,
    /// Which of its files go (the default: all).
    pub filter: ApiFilter,
    /// Files and bytes that go (0 while preparing).
    pub files: u64,
    /// Bytes.
    pub bytes: u64,
    /// The PC it goes to (`None` until known).
    pub peer: Option<Fingerprint>,
    /// That PC's name, as this PC knows it.
    pub peer_name: String,
    /// Its address.
    pub address: String,
    /// When it was made, seconds since the Unix epoch.
    pub created_unix: u64,
    /// Where it stands.
    pub state: SentState,
}

/// Where an offer stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfferState {
    /// Waiting for this PC's user.
    Waiting,
    /// Accepted; this job copies it.
    Accepted(u64),
    /// Declined.
    Declined,
}

/// An offer this PC got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incoming {
    /// Its number here.
    pub id: u64,
    /// The sending PC.
    pub peer: Fingerprint,
    /// Its name, as it says.
    pub name: String,
    /// Where to copy from.
    pub address: SocketAddr,
    /// What it offers.
    pub offer: Offer,
    /// When it came, seconds since the Unix epoch.
    pub received_unix: u64,
    /// Where it stands.
    pub state: OfferState,
    /// Where it was put, once accepted.
    pub dest: Option<PathBuf>,
    /// Why the last copy of it failed (it can be accepted again).
    pub error: Option<String>,
}

/// A live drop as `drops.toml` keeps it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedDrop {
    token: String,
    path: PathBuf,
    item: String,
    dir: bool,
    files: u64,
    bytes: u64,
    peer: String,
    peer_name: String,
    address: String,
    created_unix: u64,
    copying: bool,
    /// Which files go (missing: all).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    filter: Option<SavedFilter>,
}

/// A drop's filter as `drops.toml` keeps it. A rule this agent does not
/// know spoils the file: rather no offer than more than was meant.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SavedFilter {
    include: Vec<String>,
    exclude: Vec<String>,
    frame_first: Option<u64>,
    frame_last: Option<u64>,
    frames_keep_other: bool,
    min_size: Option<u64>,
    max_size: Option<u64>,
    newer_than: Option<i64>,
    older_than: Option<i64>,
    picks: Vec<SavedPick>,
}

/// A file or folder ticked or unticked by hand.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedPick {
    path: String,
    ticked: bool,
}

impl SavedFilter {
    /// `f` to save, or `None` when it leaves nothing out.
    fn of(f: &ApiFilter) -> Option<Self> {
        // TOML has no number above `i64::MAX`; no file or frame has either.
        let number = |n: Option<u64>| n.map(|n| n.min(i64::MAX.unsigned_abs()));
        (*f != ApiFilter::default()).then(|| Self {
            include: f.include.clone(),
            exclude: f.exclude.clone(),
            frame_first: number(f.frame_first),
            frame_last: number(f.frame_last),
            frames_keep_other: f.frames_keep_other,
            min_size: number(f.min_size),
            max_size: number(f.max_size),
            newer_than: f.newer_than,
            older_than: f.older_than,
            picks: f
                .picks
                .iter()
                .map(|p| SavedPick {
                    path: p.path.clone(),
                    ticked: p.ticked,
                })
                .collect(),
        })
    }

    fn into_api(self) -> ApiFilter {
        ApiFilter {
            include: self.include,
            exclude: self.exclude,
            frame_first: self.frame_first,
            frame_last: self.frame_last,
            frames_keep_other: self.frames_keep_other,
            min_size: self.min_size,
            max_size: self.max_size,
            newer_than: self.newer_than,
            older_than: self.older_than,
            picks: self
                .picks
                .into_iter()
                .map(|p| gannet_api::v1::Pick {
                    path: p.path,
                    ticked: p.ticked,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct DropsFile {
    drop: Vec<SavedDrop>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Drops this PC sent and offers it got.
pub struct Drops {
    path: PathBuf,
    key: Option<Arc<LocalKey>>,
    sent: Mutex<BTreeMap<String, Sent>>,
    inbox: Mutex<BTreeMap<u64, Incoming>>,
    next_offer: AtomicU64,
    /// This PC's name, sent with offers.
    name: Mutex<String>,
    /// Only use encrypted connections.
    encrypt: AtomicBool,
    /// The sender, told whenever the live drops change.
    sender: OnceLock<Weak<Sender>>,
    /// Told of each new offer (in its own thread), by number.
    on_offer: OnceLock<OfferHook>,
}

type OfferHook = Box<dyn Fn(u64) + Send + Sync>;

impl std::fmt::Debug for Drops {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Drops")
            .field("path", &self.path)
            .field("sent", &lock(&self.sent).len())
            .field("offers", &lock(&self.inbox).len())
            .finish_non_exhaustive()
    }
}

impl Drops {
    /// Read `drops.toml` in `state_dir` (a broken file is reported and
    /// left alone: its drops are lost, nothing else). Without `key` this PC
    /// can neither send nor take drops.
    pub fn load(state_dir: &Path, key: Option<Arc<LocalKey>>) -> Arc<Self> {
        let path = state_dir.join(FILE_NAME);
        let file: DropsFile = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                eprintln!("{} is not a valid drops file: {e}", path.display());
                DropsFile::default()
            }),
            Err(_) => DropsFile::default(),
        };
        let sent = file
            .drop
            .into_iter()
            .filter_map(|d| {
                let filter = d.filter.map(SavedFilter::into_api).unwrap_or_default();
                // Never offer more than was meant.
                crate::service::to_filter(filter.clone()).ok()?;
                Some((
                    d.token.clone(),
                    Sent {
                        filter,
                        peer: Some(parse_fingerprint(&d.peer)?),
                        state: if d.copying {
                            SentState::Copying
                        } else {
                            SentState::Offered
                        },
                        token: d.token,
                        path: d.path,
                        item: d.item,
                        dir: d.dir,
                        files: d.files,
                        bytes: d.bytes,
                        peer_name: d.peer_name,
                        address: d.address,
                        created_unix: d.created_unix,
                    },
                ))
            })
            .collect();
        Arc::new(Self {
            path,
            key,
            sent: Mutex::new(sent),
            inbox: Mutex::new(BTreeMap::new()),
            next_offer: AtomicU64::new(1),
            name: Mutex::new(String::new()),
            encrypt: AtomicBool::new(false),
            sender: OnceLock::new(),
            on_offer: OnceLock::new(),
        })
    }

    /// Serve the live drops from `sender`, now and after every change.
    pub fn attach_sender(&self, sender: &Arc<Sender>) {
        let _ = self.sender.set(Arc::downgrade(sender));
        self.changed();
    }

    /// Call `hook` with the number of each new offer, in its own thread
    /// (so the sending PC gets its answer at once).
    pub fn on_offer(&self, hook: impl Fn(u64) + Send + Sync + 'static) {
        let _ = self.on_offer.set(Box::new(hook));
    }

    /// This PC's name, sent with offers.
    pub fn set_name(&self, name: &str) {
        *lock(&self.name) = name.to_owned();
    }

    /// Only use encrypted connections from now on, or any.
    pub fn set_encrypt(&self, on: bool) {
        self.encrypt.store(on, Ordering::Relaxed);
    }

    /// End drops past their 24 hours and forget what ended long ago.
    fn tidy(&self) {
        let now = now_unix();
        let mut expired = false;
        {
            let mut sent = lock(&self.sent);
            for d in sent.values_mut() {
                if d.state.is_live() && now >= d.created_unix + DROP_LIFE.as_secs() {
                    d.state = SentState::Expired;
                    expired = true;
                }
            }
            sent.retain(|_, d| {
                d.state.is_live()
                    || d.state == SentState::Preparing
                    || now < d.created_unix + DROP_LIFE.as_secs() + KEEP_ENDED.as_secs()
            });
        }
        lock(&self.inbox).retain(|_, o| {
            o.state == OfferState::Waiting || now < o.received_unix + KEEP_ENDED.as_secs()
        });
        if expired {
            self.changed();
        }
    }

    /// Drops sent, newest first.
    pub fn sent(&self) -> Vec<Sent> {
        self.tidy();
        let mut list: Vec<Sent> = lock(&self.sent).values().cloned().collect();
        list.sort_by_key(|d| std::cmp::Reverse(d.created_unix));
        list
    }

    /// Offers got, newest first.
    pub fn offers(&self) -> Vec<Incoming> {
        self.tidy();
        lock(&self.inbox).values().rev().cloned().collect()
    }

    /// One offer.
    pub fn offer(&self, id: u64) -> Option<Incoming> {
        lock(&self.inbox).get(&id).cloned()
    }

    /// Mark offer `id` accepted: copied by `job` into `dest`.
    pub fn accepted(&self, id: u64, job: u64, dest: PathBuf) {
        if let Some(o) = lock(&self.inbox).get_mut(&id) {
            o.state = OfferState::Accepted(job);
            o.dest = Some(dest);
            o.error = None;
        }
    }

    /// The copy of drop `token` from `peer` failed: its offer waits again,
    /// so it can be accepted once more (the copy resumes).
    pub fn copy_failed(&self, token: &str, peer: Option<Fingerprint>, why: &str) {
        for o in lock(&self.inbox).values_mut() {
            if o.offer.token == token
                && peer.is_none_or(|p| p == o.peer)
                && matches!(o.state, OfferState::Accepted(_))
            {
                o.state = OfferState::Waiting;
                o.error = Some(why.to_owned());
            }
        }
    }

    /// Decline offer `id`; the sending PC hears of it in the background.
    /// Returns whether it was waiting.
    pub fn decline(&self, id: u64) -> bool {
        let o = {
            let mut inbox = lock(&self.inbox);
            match inbox.get_mut(&id) {
                Some(o) if o.state == OfferState::Waiting => {
                    o.state = OfferState::Declined;
                    o.clone()
                }
                _ => return false,
            }
        };
        let cfg = self.browse_config(Some(o.peer));
        std::thread::spawn(move || {
            if let Err(e) = browse::close_drop(o.address, &cfg, &o.offer.token, false) {
                eprintln!("could not tell {} the offer was declined: {e}", o.name);
            }
        });
        true
    }

    /// A copy of a drop ended completely: tell the PC that offered it, in
    /// the background, so it forgets the drop.
    pub fn copied(&self, from: SocketAddr, token: &str, peer: Option<Fingerprint>) {
        let cfg = self.browse_config(peer);
        let token = token.to_owned();
        std::thread::spawn(move || {
            if let Err(e) = browse::close_drop(from, &cfg, &token, true) {
                eprintln!("could not tell {from} that drop {token} was copied: {e}");
            }
        });
    }

    /// Tell the PC at `from`, in the background, how the copy it served as
    /// `job` ended.
    pub fn copy_ended(&self, from: SocketAddr, job: u64, peer: Option<Fingerprint>, end: CopyEnd) {
        let cfg = self.browse_config(peer);
        std::thread::spawn(move || {
            if let Err(e) = browse::copy_ended(from, &cfg, job, end) {
                eprintln!("could not tell {from} how its copy {job} ended: {e}");
            }
        });
    }

    /// Take back drop `token`. Returns whether it was live.
    pub fn cancel(&self, token: &str) -> bool {
        let was = {
            let mut sent = lock(&self.sent);
            match sent.get_mut(token) {
                Some(d) if d.state.is_live() || d.state == SentState::Preparing => {
                    d.state = SentState::Cancelled;
                    true
                }
                _ => false,
            }
        };
        if was {
            self.changed();
        }
        was
    }

    fn browse_config(&self, expect: Option<Fingerprint>) -> BrowseConfig {
        BrowseConfig {
            key: self.key.clone(),
            expect: expect.map_or(Expect::Anyone, Expect::Device),
            encrypt: self.encrypt.load(Ordering::Relaxed),
            ..Default::default()
        }
    }

    /// Send `path` (the files of it that `filter` keeps) to the PC at
    /// `addr` (only to `expect`, if given), which copies it back from this
    /// PC's `port`. Returns the drop as it starts;
    /// counting, offering and the answer happen in the background.
    pub fn send(
        self: &Arc<Self>,
        path: &Path,
        addr: SocketAddr,
        expect: Option<Fingerprint>,
        peer_name: &str,
        port: u16,
        filter: ApiFilter,
    ) -> Result<Sent, String> {
        crate::service::to_filter(filter.clone())?;
        if self.key.is_none() {
            return Err("this PC has no key to send with".into());
        }
        let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let path = std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let item = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned)
            .ok_or_else(|| format!("{} has no usable name", path.display()))?;
        gannet_core::scan::validate_rel_path(&item)
            .map_err(|p| format!("{item:?} cannot be sent as it is named: {p:?}"))?;
        let token = random_token();
        let d = Sent {
            token: token.clone(),
            path: path.clone(),
            item,
            dir: meta.is_dir(),
            filter,
            files: 0,
            bytes: 0,
            peer: expect,
            peer_name: peer_name.to_owned(),
            address: addr.to_string(),
            created_unix: now_unix(),
            state: SentState::Preparing,
        };
        lock(&self.sent).insert(token.clone(), d.clone());
        let me = Arc::clone(self);
        std::thread::spawn(move || me.prepare_and_offer(&token, addr, expect, port));
        Ok(d)
    }

    fn update(&self, token: &str, f: impl FnOnce(&mut Sent)) -> Option<Sent> {
        let mut sent = lock(&self.sent);
        let d = sent.get_mut(token)?;
        f(d);
        Some(d.clone())
    }

    fn prepare_and_offer(
        &self,
        token: &str,
        addr: SocketAddr,
        expect: Option<Fingerprint>,
        port: u16,
    ) {
        let fail = |why: String| {
            self.update(token, |d| d.state = SentState::Failed(why));
            self.changed();
        };
        let Some(d) = self.update(token, |_| {}) else {
            return;
        };
        // Count what goes.
        let filter = match crate::service::to_filter(d.filter.clone()) {
            Ok(f) => f,
            Err(why) => return fail(why),
        };
        let (mut files, mut bytes, mut left_out) = (0u64, 0u64, 0u64);
        let mut empty_dirs = 0u64;
        if let Err(e) = gannet_core::scan::scan_stream(&d.path, |found| match found {
            Found::File(e) if filter.keeps(&e) => {
                files += 1;
                bytes += e.size;
            }
            Found::File(_) => left_out += 1,
            Found::EmptyDir(d) if filter.keeps_empty_dir(&d) => empty_dirs += 1,
            Found::EmptyDir(_) => {}
        }) {
            return fail(format!("cannot read {}: {e}", d.path.display()));
        }
        if files == 0 && empty_dirs == 0 && left_out > 0 {
            return fail("the filters leave out every file".into());
        }
        // Who is at the address, unless the caller said.
        let cfg = self.browse_config(expect);
        let peer = match expect {
            Some(fp) => fp,
            None => match browse::identify(addr, &cfg) {
                Ok(Some(fp)) => fp,
                Ok(None) => {
                    return fail("the other PC is too old for drops (it needs protocol 8)".into());
                }
                Err(e) => return fail(e.to_string()),
            },
        };
        if self.key.as_ref().is_some_and(|k| *k.fingerprint() == peer) {
            return fail("that is this PC".into());
        }
        // Serve it before offering, so an accept can start at once.
        let Some(d) = self.update(token, |d| {
            if d.state == SentState::Preparing {
                d.state = SentState::Offered;
            }
            d.files = files;
            d.bytes = bytes;
            d.peer = Some(peer);
        }) else {
            return;
        };
        if d.state != SentState::Offered {
            return; // cancelled meanwhile
        }
        self.changed();
        let offer = Offer {
            token: token.to_owned(),
            name: lock(&self.name).clone(),
            item: d.item.clone(),
            dir: d.dir,
            files,
            bytes,
            port,
        };
        let cfg = self.browse_config(Some(peer));
        if let Err(e) = browse::send_offer(addr, &cfg, &offer) {
            fail(e.to_string());
        }
    }

    /// Tell the sender which drops are live, and save them.
    fn changed(&self) {
        let live: Vec<Sent> = lock(&self.sent)
            .values()
            .filter(|d| d.state.is_live())
            .cloned()
            .collect();
        if let Some(sender) = self.sender.get().and_then(Weak::upgrade) {
            sender.set_drops(
                live.iter()
                    .filter_map(|d| {
                        Some((
                            d.token.clone(),
                            DropExport {
                                source: d.path.clone().into(),
                                filter: crate::service::to_filter(d.filter.clone()).ok()?,
                                peer: d.peer?,
                                until: SystemTime::UNIX_EPOCH
                                    + Duration::from_secs(d.created_unix)
                                    + DROP_LIFE,
                            },
                        ))
                    })
                    .collect::<HashMap<_, _>>(),
            );
        }
        let file = DropsFile {
            drop: live
                .iter()
                .filter_map(|d| {
                    Some(SavedDrop {
                        token: d.token.clone(),
                        path: d.path.clone(),
                        item: d.item.clone(),
                        dir: d.dir,
                        files: d.files,
                        bytes: d.bytes,
                        peer: fingerprint_hex(&d.peer?),
                        peer_name: d.peer_name.clone(),
                        address: d.address.clone(),
                        created_unix: d.created_unix,
                        copying: d.state == SentState::Copying,
                        filter: SavedFilter::of(&d.filter),
                    })
                })
                .collect(),
        };
        if let Err(e) = self.save(&file) {
            eprintln!("cannot save {}: {e}", self.path.display());
        }
    }

    fn save(&self, file: &DropsFile) -> std::io::Result<()> {
        if file.drop.is_empty() && !self.path.exists() {
            return Ok(());
        }
        let text = toml::to_string_pretty(file).map_err(std::io::Error::other)?;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("toml.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &self.path)
    }
}

/// The sender's side: offers from other PCs, and news of this PC's drops.
#[derive(Debug)]
pub struct DropRequests(pub Arc<Drops>);

impl DropHandler for DropRequests {
    fn offer(
        &self,
        peer: Fingerprint,
        from: Option<SocketAddr>,
        offer: &Offer,
    ) -> Result<(), String> {
        let drops = &self.0;
        if drops.key.as_ref().is_some_and(|k| *k.fingerprint() == peer) {
            return Err("that is this PC".into());
        }
        let Some(mut address) = from else {
            return Err("this PC cannot tell where the offer came from".into());
        };
        address.set_port(offer.port);
        let mut inbox = lock(&drops.inbox);
        // The same drop offered again replaces the earlier offer.
        inbox.retain(|_, o| !(o.peer == peer && o.offer.token == offer.token));
        if inbox
            .values()
            .filter(|o| o.state == OfferState::Waiting)
            .count()
            >= MAX_WAITING
        {
            return Err("this PC has too many offers waiting".into());
        }
        let id = drops.next_offer.fetch_add(1, Ordering::Relaxed);
        inbox.insert(
            id,
            Incoming {
                id,
                peer,
                name: if offer.name.trim().is_empty() {
                    gannet_api::identity::words(&peer)
                } else {
                    offer.name.trim().to_owned()
                },
                address,
                offer: offer.clone(),
                received_unix: now_unix(),
                state: OfferState::Waiting,
                dest: None,
                error: None,
            },
        );
        drop(inbox);
        if drops.on_offer.get().is_some() {
            let drops = Arc::clone(drops);
            std::thread::spawn(move || {
                if let Some(hook) = drops.on_offer.get() {
                    hook(id);
                }
            });
        }
        Ok(())
    }

    fn opened(&self, _peer: Fingerprint, token: &str) {
        let changed = self.0.update(token, |d| {
            if d.state == SentState::Offered {
                d.state = SentState::Copying;
            }
        });
        if changed.is_some() {
            self.0.changed();
        }
    }

    fn closed(&self, _peer: Fingerprint, token: &str, done: bool) {
        let changed = self.0.update(token, |d| {
            if d.state.is_live() {
                d.state = if done {
                    SentState::Done
                } else {
                    SentState::Declined
                };
            }
        });
        if changed.is_some() {
            self.0.changed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(token: &str) -> Offer {
        Offer {
            token: token.into(),
            name: "Edit bay".into(),
            item: "reel1".into(),
            dir: true,
            files: 2,
            bytes: 20,
            port: 7700,
        }
    }

    #[test]
    fn an_offer_is_kept_with_the_address_to_copy_from() {
        let tmp = tempfile::tempdir().unwrap();
        let drops = Drops::load(tmp.path(), Some(Arc::new(LocalKey::generate())));
        let h = DropRequests(Arc::clone(&drops));
        let from: SocketAddr = "10.0.0.7:51234".parse().unwrap();
        h.offer([4; 32], Some(from), &offer("aa")).unwrap();
        // Offered again: still one.
        h.offer([4; 32], Some(from), &offer("aa")).unwrap();
        let list = drops.offers();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].address.to_string(), "10.0.0.7:7700");
        assert_eq!(list[0].name, "Edit bay");
        assert_eq!(list[0].state, OfferState::Waiting);
        assert!(h.offer([4; 32], None, &offer("bb")).is_err());
    }

    #[test]
    fn live_drops_survive_a_restart_and_ended_ones_do_not() {
        let tmp = tempfile::tempdir().unwrap();
        let drops = Drops::load(tmp.path(), Some(Arc::new(LocalKey::generate())));
        let filter = ApiFilter {
            exclude: vec!["*.txt".into()],
            frame_last: Some(u64::MAX),
            newer_than: Some(-5),
            picks: vec![gannet_api::v1::Pick {
                path: "reel1/old".into(),
                ticked: false,
            }],
            ..Default::default()
        };
        for (token, state) in [("live", SentState::Copying), ("done", SentState::Done)] {
            lock(&drops.sent).insert(
                token.into(),
                Sent {
                    token: token.into(),
                    path: tmp.path().into(),
                    item: "x".into(),
                    dir: true,
                    filter: filter.clone(),
                    files: 1,
                    bytes: 1,
                    peer: Some([5; 32]),
                    peer_name: "Edit bay".into(),
                    address: "10.0.0.7:7700".into(),
                    created_unix: now_unix(),
                    state,
                },
            );
        }
        drops.changed();
        let again = Drops::load(tmp.path(), None);
        let sent = again.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].token, "live");
        assert_eq!(sent[0].state, SentState::Copying);
        // It still leaves out the same files.
        let kept = &sent[0].filter;
        assert_eq!(kept.exclude, filter.exclude);
        assert_eq!(kept.frame_last, Some(i64::MAX.unsigned_abs()));
        assert_eq!(kept.newer_than, filter.newer_than);
        assert_eq!(kept.picks, filter.picks);
    }

    #[test]
    fn a_drop_ends_after_its_day() {
        let tmp = tempfile::tempdir().unwrap();
        let drops = Drops::load(tmp.path(), None);
        lock(&drops.sent).insert(
            "old".into(),
            Sent {
                token: "old".into(),
                path: tmp.path().into(),
                item: "x".into(),
                dir: true,
                filter: ApiFilter::default(),
                files: 1,
                bytes: 1,
                peer: Some([5; 32]),
                peer_name: String::new(),
                address: String::new(),
                created_unix: now_unix() - DROP_LIFE.as_secs() - 5,
                state: SentState::Offered,
            },
        );
        assert_eq!(drops.sent()[0].state, SentState::Expired);
    }
}
