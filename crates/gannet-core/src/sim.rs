//! Deterministic simulation for resume tests: a destination filesystem and a
//! journal that can be "killed" after any operation, optionally losing every
//! write that was not made durable (power loss).

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::rc::Rc;

use crate::destfs::DestFs;
use crate::hash::{Digest, Hasher};
use crate::journal::{FileRecord, Journal, MemJournal};
use crate::lifecycle::FileState;
use crate::manifest::{FileId, FileMeta, ManifestEntry, UnixNanos};
use crate::receiver::Source;
use crate::{Error, Result};

/// How a simulated crash behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashKind {
    /// Process killed: everything the OS accepted survives.
    Kill,
    /// Machine lost power: unsynced file data and unsynced directory changes
    /// are lost.
    PowerLoss,
}

/// Counts operations and fails every operation from the `n`th one on.
#[derive(Debug, Default)]
pub struct CrashPlan {
    ops: Cell<u64>,
    crash_at: Cell<Option<u64>>,
    fired: Cell<bool>,
}

impl CrashPlan {
    pub fn arm(&self, at: u64) {
        self.ops.set(0);
        self.fired.set(false);
        self.crash_at.set(Some(at));
    }
    pub fn disarm(&self) {
        self.crash_at.set(None);
    }
    pub fn ops(&self) -> u64 {
        self.ops.get()
    }
    /// Whether an operation was refused because of the crash.
    pub fn crashed(&self) -> bool {
        self.fired.get()
    }
    /// Call before every side-effecting operation.
    fn tick(&self) -> io::Result<()> {
        if matches!(self.crash_at.get(), Some(at) if self.ops.get() >= at) {
            self.fired.set(true);
            return Err(io::Error::other("simulated crash"));
        }
        self.ops.set(self.ops.get() + 1);
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
struct Inode {
    data: Vec<u8>,
    synced: Vec<u8>,
    mtime: UnixNanos,
    meta: FileMeta,
}

/// Simulated destination filesystem with inode-level durability tracking.
#[derive(Debug)]
pub struct SimFs {
    plan: Rc<CrashPlan>,
    next_ino: u64,
    names: BTreeMap<String, u64>,
    /// Folders made on their own; those of files are not kept track of.
    dirs: std::collections::BTreeSet<String>,
    durable_names: BTreeMap<String, u64>,
    inodes: HashMap<u64, Inode>,
}

impl SimFs {
    pub fn new(plan: Rc<CrashPlan>) -> Self {
        Self {
            plan,
            next_ino: 1,
            names: BTreeMap::new(),
            dirs: Default::default(),
            durable_names: BTreeMap::new(),
            inodes: HashMap::new(),
        }
    }

    /// Apply the effects of a crash of the given kind.
    pub fn crash(&mut self, kind: CrashKind) {
        if kind == CrashKind::PowerLoss {
            self.names = self.durable_names.clone();
            for ino in self.inodes.values_mut() {
                ino.data = ino.synced.clone();
            }
        }
    }

    /// Current visible files and their contents.
    pub fn files(&self) -> BTreeMap<String, Vec<u8>> {
        self.names
            .iter()
            .map(|(n, i)| (n.clone(), self.inodes[i].data.clone()))
            .collect()
    }

    pub fn mtime(&self, path: &str) -> Option<UnixNanos> {
        self.names.get(path).map(|i| self.inodes[i].mtime)
    }

    /// Metadata last applied by [`DestFs::set_meta`].
    pub fn meta(&self, path: &str) -> Option<FileMeta> {
        self.names.get(path).map(|i| self.inodes[i].meta)
    }

    fn ino(&self, path: &str) -> io::Result<u64> {
        self.names
            .get(path)
            .copied()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path.to_string()))
    }
}

impl DestFs for SimFs {
    fn create(&mut self, path: &str) -> io::Result<()> {
        self.plan.tick()?;
        let ino = self.next_ino;
        self.next_ino += 1;
        self.inodes.insert(ino, Inode::default());
        self.names.insert(path.to_string(), ino);
        Ok(())
    }

    fn create_dir(&mut self, path: &str) -> io::Result<()> {
        self.plan.tick()?;
        if self.names.contains_key(path) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        self.dirs.insert(path.to_string());
        Ok(())
    }

    fn write_at(&mut self, path: &str, offset: u64, data: &[u8]) -> io::Result<()> {
        self.plan.tick()?;
        let ino = self.ino(path)?;
        let file = &mut self.inodes.get_mut(&ino).expect("inode").data;
        let end = offset as usize + data.len();
        if file.len() < end {
            file.resize(end, 0);
        }
        file[offset as usize..end].copy_from_slice(data);
        Ok(())
    }

    fn sync_file(&mut self, path: &str) -> io::Result<()> {
        self.plan.tick()?;
        let ino = self.ino(path)?;
        let node = self.inodes.get_mut(&ino).expect("inode");
        node.synced = node.data.clone();
        // fsync of a new file also persists its directory entry (ext4/NTFS
        // behaviour for the common case); renames still need sync_dir.
        if !self.durable_names.values().any(|&i| i == ino) {
            self.durable_names.insert(path.to_string(), ino);
        }
        Ok(())
    }

    fn sync_dir(&mut self, _dir: &str) -> io::Result<()> {
        self.plan.tick()?;
        self.durable_names = self.names.clone();
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        self.plan.tick()?;
        let ino = self.ino(from)?;
        self.names.remove(from);
        self.names.insert(to.to_string(), ino);
        Ok(())
    }

    fn remove(&mut self, path: &str) -> io::Result<()> {
        self.plan.tick()?;
        self.names.remove(path);
        Ok(())
    }

    fn exists(&mut self, path: &str) -> io::Result<bool> {
        self.plan.tick()?;
        Ok(self.names.contains_key(path))
    }

    fn stat(&mut self, path: &str) -> io::Result<Option<(u64, UnixNanos)>> {
        self.plan.tick()?;
        Ok(self.names.get(path).map(|i| {
            let n = &self.inodes[i];
            (n.data.len() as u64, n.mtime)
        }))
    }

    fn hash_file(&mut self, path: &str) -> io::Result<(u64, Digest)> {
        self.plan.tick()?;
        let data = &self.inodes[&self.ino(path)?].data;
        Ok((data.len() as u64, Hasher::digest(data)))
    }

    fn set_meta(&mut self, path: &str, mtime: UnixNanos, meta: &FileMeta) -> io::Result<()> {
        self.plan.tick()?;
        let ino = self.ino(path)?;
        let n = self.inodes.get_mut(&ino).expect("inode");
        n.mtime = mtime;
        n.meta = *meta;
        Ok(())
    }
}

/// Wraps a journal whose writes are durable when they return (SQLite
/// `synchronous=FULL` semantics) and adds crash injection.
#[derive(Debug)]
pub struct SimJournal<J = MemJournal> {
    plan: Rc<CrashPlan>,
    pub inner: J,
}

impl<J> SimJournal<J> {
    pub fn new(plan: Rc<CrashPlan>, inner: J) -> Self {
        Self { plan, inner }
    }
}

impl<J: Journal> Journal for SimJournal<J> {
    fn add_entry(&mut self, entry: &ManifestEntry) -> Result<()> {
        self.plan.tick()?;
        self.inner.add_entry(entry)
    }
    fn set_state(&mut self, id: FileId, state: FileState, expected: Option<Digest>) -> Result<()> {
        self.plan.tick()?;
        self.inner.set_state(id, state, expected)
    }
    fn reset_entry(&mut self, entry: &ManifestEntry) -> Result<()> {
        self.plan.tick()?;
        self.inner.reset_entry(entry)
    }
    fn set_checkpoint(&mut self, id: FileId, offset: u64) -> Result<()> {
        self.plan.tick()?;
        self.inner.set_checkpoint(id, offset)
    }
    fn get(&mut self, id: FileId) -> Result<FileRecord> {
        self.plan.tick()?;
        self.inner.get(id)
    }
    fn records(&mut self) -> Result<Vec<FileRecord>> {
        self.plan.tick()?;
        self.inner.records()
    }
}

/// Sender that serves files from memory in fixed-size chunks.
#[derive(Debug)]
pub struct SimSource {
    pub files: HashMap<FileId, Vec<u8>>,
    pub chunk: usize,
    /// Files whose bytes get flipped in transit (the hash is of the original).
    pub corrupt: Vec<FileId>,
}

impl Source for SimSource {
    fn fetch(
        &mut self,
        entry: &ManifestEntry,
        sink: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<Digest> {
        let data = self.files.get(&entry.id).ok_or_else(|| Error::Source {
            id: entry.id,
            msg: "unknown id".into(),
        })?;
        let mut sent = data.clone();
        if self.corrupt.contains(&entry.id) && !sent.is_empty() {
            sent[0] ^= 0xff;
        }
        for chunk in sent.chunks(self.chunk.max(1)) {
            sink(chunk)?;
        }
        Ok(Hasher::digest(data))
    }
}
