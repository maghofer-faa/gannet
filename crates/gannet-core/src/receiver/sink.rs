//! Where the receiver's workers write incoming file data: the `.partial`
//! files. The commit steps (rename, directory sync, mtime) stay with the
//! journal-owning coordinator and go through [`DestFs`](crate::destfs::DestFs).

use std::io;
use std::path::PathBuf;

use gannet_sys::aligned::{ALIGN, AlignedBuf};
use gannet_sys::direct::{DirectFile, VolumeFlush};

use crate::hash::{Digest, Hasher};
use crate::scan::join_rel;

/// Creates `.partial` files. Shared by all worker threads.
pub trait PartialSink: Sync {
    /// Create (truncate) the file at `rel`, sized for `size` bytes, creating
    /// parent directories as needed.
    fn create(&self, rel: &str, size: u64) -> io::Result<Box<dyn PartialWriter>>;
    /// Reopen the file at `rel` to continue writing at `at` (a multiple of
    /// [`ALIGN`]), feeding the bytes before it to `hasher`.
    fn resume(
        &self,
        rel: &str,
        size: u64,
        at: u64,
        hasher: &mut Hasher,
    ) -> io::Result<Box<dyn PartialWriter>>;
    /// Read the finished file at `rel` back from the disk (bypassing the
    /// cache where the platform allows) and return its length and hash.
    /// `read` hears how many bytes were read so far, now and then.
    fn read_back(&self, rel: &str, read: &mut dyn FnMut(u64)) -> io::Result<(u64, Digest)>;
    /// Make every file finished since the last call durable; `last` is
    /// one of them. Only needed when [`PartialWriter::finish`] leaves that
    /// to the group: the default does nothing.
    fn flush_group(&self, last: &str) -> io::Result<()> {
        let _ = last;
        Ok(())
    }
}

/// Sequential writer for one `.partial` file.
pub trait PartialWriter: Send {
    /// Append bytes.
    fn write(&mut self, data: &[u8]) -> io::Result<()>;
    /// Make the bytes written so far durable, up to the last full block,
    /// and return how many that is: the point a later run can continue
    /// from.
    fn checkpoint(&mut self) -> io::Result<u64>;
    /// Write anything buffered, set the exact length and flush data and size
    /// to stable storage, or leave the flush to the sink's
    /// [`PartialSink::flush_group`]. Returns the number of bytes written.
    fn finish(self: Box<Self>) -> io::Result<u64>;
}

/// Unbuffered, preallocated writes (see [`DirectFile`]).
#[derive(Debug, Clone)]
pub struct DirectSink {
    root: PathBuf,
    block: usize,
    /// One flush for a group of files, where the platform allows it
    /// ([`VolumeFlush`]); without it each file is flushed when finished.
    group: Option<std::sync::Arc<VolumeFlush>>,
    /// Windows, local disk: finished files are not flushed one by one;
    /// one flush of the last file of a group flushes the disk's whole
    /// write cache, where the unbuffered writes of every file of the
    /// group already wait, and the file system's log with them. Only for
    /// files written unbuffered on the root's own volume: the others are
    /// flushed one by one.
    deferred: bool,
    /// The root's volume, to spot folders where another volume is mounted.
    volume: Option<String>,
    /// The latest file that left its flush to the group: flushing it
    /// flushes the disk cache of the root's volume.
    last_grouped: std::sync::Arc<std::sync::Mutex<Option<PathBuf>>>,
    /// Folders already checked: whether each is on the root's volume.
    on_root_volume: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<PathBuf, bool>>>,
}

impl DirectSink {
    /// Write under `root` (which must exist) in blocks of `block` bytes
    /// (rounded up to the alignment; 4 MiB is a good default). Files are
    /// flushed in groups where this process can flush the whole volume.
    pub fn new(root: impl Into<PathBuf>, block: usize) -> Self {
        let root = root.into();
        // A flush costs about the same for one small file as for the whole
        // disk cache (2000 files of 100 KB on NVMe: 3.6 s flushed one by
        // one, 0.9 s not at all). Windows, local disk: one flush per group
        // (`deferred`). Elsewhere a flush of the whole file system per
        // group where allowed (Linux), else per file.
        let deferred = cfg!(windows) && !gannet_sys::direct::is_network_path(&root);
        let volume = if deferred {
            gannet_sys::direct::volume_of(&root)
        } else {
            None
        };
        Self {
            volume,
            last_grouped: Default::default(),
            on_root_volume: Default::default(),
            group: if deferred {
                None
            } else {
                VolumeFlush::open(&root).ok().map(std::sync::Arc::new)
            },
            deferred,
            root,
            block: block.max(ALIGN),
        }
    }

    /// Flush every file when it is finished: no groups, no write-through.
    pub fn per_file(mut self) -> Self {
        self.group = None;
        self.deferred = false;
        self
    }

    /// Whether `file` (at `path`) may leave its flush to the group: with a
    /// flush of the whole file system, always; with one flush of the last
    /// file of a group, only if the file bypassed the OS cache (its data
    /// already waits in the disk's cache) and sits on the root's volume.
    fn grouped_for(&self, file: &DirectFile, path: &std::path::Path) -> bool {
        if self.group.is_some() {
            return true;
        }
        if !self.deferred || file.mode() != gannet_sys::direct::IoMode::Unbuffered {
            return false;
        }
        let Some(dir) = path.parent() else {
            return false;
        };
        let mut known = self
            .on_root_volume
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(&same) = known.get(dir) {
            return same;
        }
        let here = gannet_sys::direct::volume_of(dir);
        let same = here.is_some() && here == self.volume;
        known.insert(dir.to_path_buf(), same);
        same
    }

    /// Whether finished files are flushed in groups, not one by one.
    pub fn flushes_in_groups(&self) -> bool {
        self.group.is_some() || self.deferred
    }
}

impl PartialSink for DirectSink {
    fn create(&self, rel: &str, size: u64) -> io::Result<Box<dyn PartialWriter>> {
        let path = join_rel(&self.root, rel);
        // The folder is nearly always there: checking it for each file cost
        // a share more time than creating the file.
        let file = match DirectFile::create(&path, size) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                DirectFile::create(&path, size)?
            }
            r => r?,
        };
        let grouped = self.grouped_for(&file, &path);
        if grouped && self.deferred {
            *self.last_grouped.lock().unwrap_or_else(|p| p.into_inner()) = Some(path.clone());
        }
        // Small files do not need a full block of buffer.
        let cap = self
            .block
            .min(usize::try_from(size).unwrap_or(usize::MAX).max(1));
        Ok(Box::new(DirectWriter {
            file,
            buf: AlignedBuf::new(cap),
            offset: 0,
            grouped,
        }))
    }

    fn resume(
        &self,
        rel: &str,
        size: u64,
        at: u64,
        hasher: &mut Hasher,
    ) -> io::Result<Box<dyn PartialWriter>> {
        use std::io::Read;
        if !at.is_multiple_of(ALIGN as u64) || at > size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("cannot continue at byte {at}"),
            ));
        }
        let path = join_rel(&self.root, rel);
        // Hash what is there through the cache: one sequential pass.
        let mut prefix = std::fs::File::open(&path)?.take(at);
        let mut buf = vec![0u8; 4 << 20];
        let mut read = 0u64;
        loop {
            let n = prefix.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            read += n as u64;
        }
        if read != at {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("the partial file has {read} of {at} bytes"),
            ));
        }
        let file = DirectFile::open_write(&path)?;
        Ok(Box::new(DirectWriter {
            file,
            buf: AlignedBuf::new(self.block),
            offset: at,
            grouped: self.group.is_some(),
        }))
    }

    fn flush_group(&self, last: &str) -> io::Result<()> {
        match &self.group {
            Some(g) => g.flush(),
            None if self.deferred => {
                // A file on the root's volume that skipped its own flush;
                // `last` may be one flushed already, on another volume.
                let file = self
                    .last_grouped
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
                    .unwrap_or_else(|| join_rel(&self.root, last));
                match std::fs::OpenOptions::new().write(true).open(&file) {
                    Ok(f) => f.sync_all(),
                    // Renamed meanwhile (an earlier group): any file of the
                    // group flushes the same disk cache.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::OpenOptions::new()
                        .write(true)
                        .open(join_rel(&self.root, last))?
                        .sync_all(),
                    Err(e) => Err(e),
                }
            }
            None => Ok(()),
        }
    }

    fn read_back(&self, rel: &str, read: &mut dyn FnMut(u64)) -> io::Result<(u64, Digest)> {
        let file = DirectFile::open_read(&join_rel(&self.root, rel))?;
        let mut buf = AlignedBuf::new(self.block);
        let mut h = Hasher::default();
        let mut len = 0u64;
        loop {
            let n = file.read_at(&mut buf, len)?;
            h.update(buf.as_slice());
            len += n as u64;
            read(len);
            if n < buf.capacity() {
                return Ok((len, h.finish()));
            }
        }
    }
}

struct DirectWriter {
    file: DirectFile,
    buf: AlignedBuf,
    /// Bytes already written to the file (always aligned until `finish`).
    offset: u64,
    /// The sink flushes finished files in groups: `finish` does not.
    grouped: bool,
}

impl PartialWriter for DirectWriter {
    fn write(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let n = self.buf.extend_from(data);
            data = &data[n..];
            if self.buf.len() == self.buf.capacity() {
                self.file.write_at(&mut self.buf, self.offset)?;
                self.offset += self.buf.capacity() as u64;
                self.buf.set_len(0);
            }
        }
        Ok(())
    }

    fn checkpoint(&mut self) -> io::Result<u64> {
        self.file.sync()?;
        Ok(self.offset)
    }

    fn finish(mut self: Box<Self>) -> io::Result<u64> {
        let tail = self.buf.len();
        if tail > 0 {
            // Zero-padded to the alignment; `finish` truncates the padding.
            self.file.write_at(&mut self.buf, self.offset)?;
            self.offset += tail as u64;
        }
        let len = self.offset;
        if self.grouped {
            self.file.finish_unsynced(len)?;
        } else {
            self.file.finish(len)?;
        }
        Ok(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_exact_bytes_for_awkward_sizes() {
        let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let sink = DirectSink::new(tmp.path(), 8192);
        for (i, size) in [0usize, 1, 4095, 4096, 8192, 8193, 30_000]
            .into_iter()
            .enumerate()
        {
            let data: Vec<u8> = (0..size).map(|j| (j * 7 + i) as u8).collect();
            let rel = format!("d{i}/f.partial");
            let mut w = sink.create(&rel, size as u64).unwrap();
            // Feed in uneven pieces.
            for piece in data.chunks(3001) {
                w.write(piece).unwrap();
            }
            assert_eq!(w.finish().unwrap(), size as u64);
            let got = std::fs::read(join_rel(tmp.path(), &rel)).unwrap();
            assert!(got == data, "size {size}");
        }
    }

    #[test]
    fn resume_continues_after_a_checkpoint() {
        let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let sink = DirectSink::new(tmp.path(), 8192);
        let data: Vec<u8> = (0..50_000).map(|j| (j * 13) as u8).collect();
        let mut w = sink.create("f.partial", data.len() as u64).unwrap();
        w.write(&data[..20_000]).unwrap();
        // Only full blocks count: 2 * 8192.
        let at = w.checkpoint().unwrap();
        assert_eq!(at, 16_384);
        drop(w);
        let mut h = Hasher::default();
        let mut w = sink
            .resume("f.partial", data.len() as u64, at, &mut h)
            .unwrap();
        w.write(&data[at as usize..]).unwrap();
        h.update(&data[at as usize..]);
        assert_eq!(w.finish().unwrap(), data.len() as u64);
        assert_eq!(h.finish(), Hasher::digest(&data));
        let got = std::fs::read(join_rel(tmp.path(), "f.partial")).unwrap();
        assert!(got == data);
        let mut seen = Vec::new();
        assert_eq!(
            sink.read_back("f.partial", &mut |n| seen.push(n)).unwrap(),
            (data.len() as u64, Hasher::digest(&data))
        );
        assert!(seen.len() > 1 && seen.is_sorted(), "{seen:?}");
        assert_eq!(seen.last(), Some(&(data.len() as u64)));
        // Unaligned points and missing bytes are refused.
        let mut h = Hasher::default();
        assert!(sink.resume("f.partial", 50_000, 100, &mut h).is_err());
        std::fs::write(join_rel(tmp.path(), "short.partial"), [0u8; 4096]).unwrap();
        assert!(sink.resume("short.partial", 50_000, 8192, &mut h).is_err());
    }
}
