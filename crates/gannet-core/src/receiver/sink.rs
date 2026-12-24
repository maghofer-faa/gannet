//! Where the receiver's workers write incoming file data: the `.partial`
//! files. The commit steps (rename, directory sync, mtime) stay with the
//! journal-owning coordinator and go through [`DestFs`](crate::destfs::DestFs).

use std::io;
use std::path::PathBuf;

use gannet_sys::aligned::{ALIGN, AlignedBuf};
use gannet_sys::direct::{DirectFile, VolumeFlush};

use super::several::{self, Ahead, Gaps, SeveralWrites};
use crate::hash::{Digest, Hasher, read_from_disk};
use crate::scan::join_rel;

/// Creates `.partial` files. Shared by all worker threads.
pub trait PartialSink: Sync {
    /// Create (truncate) the file at `rel`, sized for `size` bytes, creating
    /// parent directories as needed.
    fn create(&self, rel: &str, size: u64) -> io::Result<Box<dyn PartialWriter>>;
    /// Reopen the file at `rel` to continue writing at `at` (a multiple of
    /// [`ALIGN`]), feeding the bytes before it to `hasher`. `read` hears
    /// how many of those were read so far, now and then.
    fn resume(
        &self,
        rel: &str,
        size: u64,
        at: u64,
        hasher: &mut Hasher,
        read: &mut dyn FnMut(u64),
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
    /// Whether the place it writes to is still there, asked after a write
    /// failed: a disk may have been unplugged. The default believes so.
    fn reachable(&self) -> io::Result<()> {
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
    /// Windows, a share: large files get several writes at a time.
    several: Option<Several>,
}

/// When a file gets several writes at a time.
#[derive(Debug, Clone)]
struct Several {
    min_size: u64,
    ahead: Ahead,
    /// Whether the server fills gaps: then none does.
    gaps: std::sync::Arc<Gaps>,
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
        let share = gannet_sys::direct::is_network_path(&root);
        let deferred = cfg!(windows) && !share;
        let volume = if deferred {
            gannet_sys::direct::volume_of(&root)
        } else {
            None
        };
        let several = (cfg!(windows) && share).then(|| Several {
            min_size: several::MIN_SIZE,
            ahead: Ahead::default(),
            gaps: Default::default(),
        });
        Self {
            several,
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

    /// Several writes at a time to `file` (at `path`), if it is large.
    fn several_for(
        &self,
        file: &DirectFile,
        path: &std::path::Path,
        size: u64,
        at: u64,
    ) -> io::Result<Option<SeveralWrites>> {
        let Some(several) = &self.several else {
            return Ok(None);
        };
        if size - at < several.min_size
            || several.gaps.filled()
            || file.mode() != gannet_sys::direct::IoMode::Unbuffered
        {
            return Ok(None);
        }
        let gaps = std::sync::Arc::clone(&several.gaps);
        SeveralWrites::new(path, size, at, self.block, several.ahead, gaps).map(Some)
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
            several: self.several_for(&file, &path, size, 0)?,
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
        hashed: &mut dyn FnMut(u64),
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
            hashed(read);
        }
        if read != at {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("the partial file has {read} of {at} bytes"),
            ));
        }
        let file = DirectFile::open_write(&path)?;
        Ok(Box::new(DirectWriter {
            several: self.several_for(&file, &path, size, at)?,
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

    fn reachable(&self) -> io::Result<()> {
        std::fs::metadata(&self.root).map(drop)
    }

    fn read_back(&self, rel: &str, read: &mut dyn FnMut(u64)) -> io::Result<(u64, Digest)> {
        let mut h = Hasher::default();
        let mut so_far = 0u64;
        let len = read_from_disk(&join_rel(&self.root, rel), self.block, |block| {
            h.update(block);
            so_far += block.len() as u64;
            read(so_far);
            Ok(())
        })?;
        Ok((len, h.finish()))
    }
}

struct DirectWriter {
    file: DirectFile,
    /// Several writes at a time, for a large file on a share.
    several: Option<SeveralWrites>,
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
                let at = self.offset;
                self.offset += self.buf.capacity() as u64;
                if let Some(several) = &mut self.several {
                    let full = std::mem::replace(&mut self.buf, AlignedBuf::new(ALIGN));
                    self.buf = several.write(&self.file, full, at)?;
                } else {
                    self.file.write_at(&mut self.buf, at)?;
                    self.buf.set_len(0);
                }
            }
        }
        Ok(())
    }

    fn checkpoint(&mut self) -> io::Result<u64> {
        if let Some(several) = &mut self.several {
            several.drain()?;
        }
        self.file.sync()?;
        Ok(self.offset)
    }

    fn finish(mut self: Box<Self>) -> io::Result<u64> {
        if let Some(mut several) = self.several.take() {
            several.drain()?;
        }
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

    /// A sink that writes every file with several writes at a time, with
    /// blocks ahead as `ahead` says.
    fn several_sink(root: &std::path::Path, ahead: Ahead) -> DirectSink {
        let mut sink = DirectSink::new(root, 8192);
        sink.several = Some(Several {
            min_size: 0,
            ahead,
            gaps: Default::default(),
        });
        sink
    }

    /// Whether `sink` found that the server fills gaps.
    fn fills_gaps(sink: &DirectSink) -> bool {
        sink.several.as_ref().unwrap().gaps.filled()
    }

    fn numbered(size: usize) -> Vec<u8> {
        (0..size).map(|j| (j / 7 + j * 13) as u8).collect()
    }

    /// Writes `data` as `rel` in uneven pieces and compares the file.
    fn write_and_compare(sink: &DirectSink, root: &std::path::Path, rel: &str, data: &[u8]) {
        let mut w = sink.create(rel, data.len() as u64).unwrap();
        for piece in data.chunks(30_001) {
            w.write(piece).unwrap();
        }
        assert_eq!(w.finish().unwrap(), data.len() as u64);
        let got = std::fs::read(join_rel(root, rel)).unwrap();
        assert!(got == data, "{rel}, {} bytes", data.len());
    }

    /// Blocks ahead that never count as slow.
    const FREE: Ahead = Ahead {
        by: 100_000,
        slow: std::time::Duration::MAX,
        write: DirectFile::write_at,
    };

    #[test]
    fn several_writes_give_the_exact_bytes() {
        let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let sink = several_sink(tmp.path(), FREE);
        for size in [0, 1, 8191, 8192, 8193, 100_000, 106_496, 1_000_001, 3 << 20] {
            write_and_compare(&sink, tmp.path(), &format!("f{size}"), &numbered(size));
        }
        assert!(!fills_gaps(&sink));
    }

    /// Stands in for a server that fills the gap before a block with zeros,
    /// which takes its time: given up after a few, for all files.
    #[test]
    fn a_server_that_fills_gaps_gets_one_write_at_a_time() {
        use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
        static ASKED: AtomicU32 = AtomicU32::new(0);
        static FILLED: AtomicU64 = AtomicU64::new(0);
        fn filling(file: &DirectFile, buf: &mut AlignedBuf, at: u64) -> io::Result<()> {
            ASKED.fetch_add(1, Ordering::Relaxed);
            let mut zeros = AlignedBuf::new(ALIGN);
            zeros.extend_from(&[0; ALIGN]);
            let from = FILLED.swap(at + ALIGN as u64, Ordering::Relaxed);
            for gap in (from..at).step_by(ALIGN) {
                file.write_at(&mut zeros, gap)?;
            }
            std::thread::sleep(std::time::Duration::from_millis(43));
            file.write_at(buf, at)
        }
        let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let sink = several_sink(
            tmp.path(),
            Ahead {
                by: 100_000,
                write: filling,
                ..Ahead::default()
            },
        );
        let data = numbered(1_000_001);
        write_and_compare(&sink, tmp.path(), "a", &data);
        assert!(fills_gaps(&sink));
        write_and_compare(&sink, tmp.path(), "b", &data);
        assert_eq!(ASKED.load(Ordering::Relaxed), Gaps::SLOW_MAX);
        // The next file does not even start the threads.
        let path = join_rel(tmp.path(), "b");
        let file = DirectFile::open_write(&path).unwrap();
        assert!(
            sink.several_for(&file, &path, 1_000_001, 0)
                .unwrap()
                .is_none()
        );
    }

    /// On a busy link blocks wait their turn. One that did not shows that
    /// nothing is filled, however many slow ones follow.
    #[test]
    fn a_busy_link_keeps_several_writes() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static ASKED: AtomicU32 = AtomicU32::new(0);
        fn busy(file: &DirectFile, buf: &mut AlignedBuf, at: u64) -> io::Result<()> {
            // Far apart, so that a loaded test machine changes nothing.
            if ASKED.fetch_add(1, Ordering::Relaxed) != 1 {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            file.write_at(buf, at)
        }
        let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let ahead = Ahead {
            by: 200_000,
            slow: std::time::Duration::from_millis(400),
            write: busy,
        };
        let sink = several_sink(tmp.path(), ahead);
        write_and_compare(&sink, tmp.path(), "a", &numbered(1_000_001));
        assert!(ASKED.load(Ordering::Relaxed) > Gaps::SLOW_MAX);
        assert!(!fills_gaps(&sink));
    }

    /// What a checkpoint counts is in the file, and a later run goes on from
    /// there over the block written ahead.
    #[test]
    fn several_writes_resume_after_a_checkpoint() {
        let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let sink = several_sink(tmp.path(), FREE);
        let data = numbered(500_000);
        let mut w = sink.create("f.partial", data.len() as u64).unwrap();
        w.write(&data[..203_000]).unwrap();
        let at = w.checkpoint().unwrap();
        assert_eq!(at, 203_000 / 8192 * 8192);
        let there = std::fs::read(join_rel(tmp.path(), "f.partial")).unwrap();
        assert!(there[..at as usize] == data[..at as usize]);
        // It goes on a little, then stops.
        w.write(&data[203_000..260_000]).unwrap();
        drop(w);
        let mut h = Hasher::default();
        let mut w = sink
            .resume("f.partial", data.len() as u64, at, &mut h, &mut |_| ())
            .unwrap();
        w.write(&data[at as usize..]).unwrap();
        assert_eq!(w.finish().unwrap(), data.len() as u64);
        let got = std::fs::read(join_rel(tmp.path(), "f.partial")).unwrap();
        assert!(got == data);
    }

    /// The block ahead failing (a full disk, a lost share) fails the file.
    #[test]
    fn an_error_ahead_is_reported() {
        let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let sink = several_sink(
            tmp.path(),
            Ahead {
                write: |_, _, _| Err(io::ErrorKind::StorageFull.into()),
                ..FREE
            },
        );
        let mut w = sink.create("f", 500_000).unwrap();
        let e = w.write(&numbered(500_000)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::StorageFull);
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
            .resume("f.partial", data.len() as u64, at, &mut h, &mut |_| ())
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
        assert!(
            sink.resume("f.partial", 50_000, 100, &mut h, &mut |_| ())
                .is_err()
        );
        std::fs::write(join_rel(tmp.path(), "short.partial"), [0u8; 4096]).unwrap();
        assert!(
            sink.resume("short.partial", 50_000, 8192, &mut h, &mut |_| ())
                .is_err()
        );
    }
}
