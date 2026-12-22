//! Writing one large file to a share with several writes under way.
//!
//! Windows lets one write at a time through while a file grows, which leaves
//! a fast link idle in between (one file over 2.5 GbE: 270 of 295 MB/s, with
//! any number of writes). Writes below the furthest byte written do run side
//! by side. So a small block goes in some way ahead first, and the data then
//! below it.
//!
//! A server may fill the gap before that block with zeros (NTFS does), and
//! would write everything twice. That shows in the time the block takes, see
//! [`Gaps`]; the job then goes on with one write at a time, as without this.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gannet_sys::aligned::{ALIGN, AlignedBuf};
use gannet_sys::direct::DirectFile;

/// Files with less than this to write gain too little.
pub const MIN_SIZE: u64 = 256 << 20;
/// Writes at a time. Over 2.5 GbE two were nearly as fast.
pub const WRITES: usize = 3;

/// How the block ahead is written.
#[derive(Debug, Clone, Copy)]
pub struct Ahead {
    /// How far ahead it goes: far enough that filling the gap takes time on
    /// any disk, and little enough to do a few times in vain.
    pub by: u64,
    /// Longer than this is slow. Filling 256 MiB took an NVMe disk 43 ms and
    /// more; a server that does not fill needs below 1 ms, or about 14 ms
    /// when the block waits behind another stream's write on 2.5 GbE.
    pub slow: Duration,
    /// Writes a block at an offset.
    pub write: fn(&DirectFile, &mut AlignedBuf, u64) -> io::Result<()>,
}

impl Default for Ahead {
    fn default() -> Self {
        Self {
            by: 256 << 20,
            slow: Duration::from_millis(20),
            write: DirectFile::write_at,
        }
    }
}

/// Whether the server fills gaps, as far as a job's files showed.
///
/// A slow block may only have waited on a busy link, but a fast one proves
/// that nothing was filled, and settles the matter. Several slow ones and
/// none fast mean that it does.
#[derive(Debug, Default)]
pub struct Gaps {
    slow: AtomicU32,
    free: AtomicBool,
}

impl Gaps {
    /// Slow blocks, with none fast, that mean the server fills.
    pub const SLOW_MAX: u32 = 3;

    /// Whether it does: then one write at a time.
    pub fn filled(&self) -> bool {
        !self.free.load(Ordering::Relaxed) && self.slow.load(Ordering::Relaxed) >= Self::SLOW_MAX
    }

    fn note(&self, slow: bool) {
        if slow {
            self.slow.fetch_add(1, Ordering::Relaxed);
        } else {
            self.free.store(true, Ordering::Relaxed);
        }
    }
}

type Full = (AlignedBuf, u64);
type Written = (AlignedBuf, io::Result<()>);

/// The writes to one file.
#[derive(Debug)]
pub struct SeveralWrites {
    full: Vec<mpsc::Sender<Full>>,
    done: mpsc::Receiver<Written>,
    threads: Vec<JoinHandle<()>>,
    free: Vec<AlignedBuf>,
    /// Writes under way.
    running: usize,
    next: usize,
    /// Size of the file, and up to where writes can run side by side.
    size: u64,
    open_to: u64,
    ahead: Ahead,
    /// What all files of the job found.
    gaps: Arc<Gaps>,
}

impl SeveralWrites {
    /// For the file at `path`, which exists, gets `size` bytes, and is
    /// written from `at` on in blocks of `block`.
    pub fn new(
        path: &Path,
        size: u64,
        at: u64,
        block: usize,
        ahead: Ahead,
        gaps: Arc<Gaps>,
    ) -> io::Result<Self> {
        let (done_tx, done) = mpsc::channel();
        let mut all = Self {
            full: Vec::new(),
            done,
            threads: Vec::new(),
            free: (0..WRITES).map(|_| AlignedBuf::new(block)).collect(),
            running: 0,
            next: 0,
            size,
            open_to: at,
            ahead,
            gaps,
        };
        for _ in 0..WRITES {
            // One handle does one write at a time.
            let file = DirectFile::open_write(path)?;
            let (tx, rx) = mpsc::channel::<Full>();
            let done_tx = done_tx.clone();
            all.full.push(tx);
            all.threads.push(std::thread::spawn(move || {
                for (mut buf, at) in rx {
                    let result = file.write_at(&mut buf, at);
                    if done_tx.send((buf, result)).is_err() {
                        break;
                    }
                }
            }));
        }
        Ok(all)
    }

    /// Write the full `buf` at `at`, and return an empty one to go on with.
    /// An error may be that of an earlier write; the file is then lost.
    pub fn write(&mut self, file: &DirectFile, buf: AlignedBuf, at: u64) -> io::Result<AlignedBuf> {
        let end = at + buf.len() as u64;
        if end > self.open_to && end < self.size && !self.gaps.filled() {
            self.go_ahead(file, end)?;
        }
        let most = if self.gaps.filled() { 1 } else { WRITES };
        while self.running >= most {
            self.wait_one()?;
        }
        self.full[self.next].send((buf, at)).map_err(|_| gone())?;
        self.next = (self.next + 1) % self.full.len();
        self.running += 1;
        loop {
            if let Some(mut buf) = self.free.pop() {
                buf.set_len(0);
                return Ok(buf);
            }
            self.wait_one()?;
        }
    }

    /// Wait until every write is done.
    pub fn drain(&mut self) -> io::Result<()> {
        while self.running > 0 {
            self.wait_one()?;
        }
        Ok(())
    }

    fn wait_one(&mut self) -> io::Result<()> {
        let (buf, result) = self.done.recv().map_err(|_| gone())?;
        self.running -= 1;
        self.free.push(buf);
        result
    }

    /// Write a block ahead of `end`, so that the writes before it can run
    /// side by side. The data overwrites it later.
    fn go_ahead(&mut self, file: &DirectFile, end: u64) -> io::Result<()> {
        // It would wait for them, and its time tell nothing.
        self.drain()?;
        let block = ALIGN as u64;
        let to = (end + self.ahead.by).min(self.size) / block * block;
        let mut zeros = AlignedBuf::new(ALIGN);
        zeros.extend_from(&[0; ALIGN]);
        let start = Instant::now();
        (self.ahead.write)(file, &mut zeros, to - block)?;
        self.gaps.note(start.elapsed() > self.ahead.slow);
        self.open_to = to;
        Ok(())
    }
}

impl Drop for SeveralWrites {
    /// No write may still be under way once the file is given up: it could
    /// land in what a later try writes.
    fn drop(&mut self) {
        self.full.clear();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn gone() -> io::Error {
    io::Error::other("a writer thread is gone")
}
