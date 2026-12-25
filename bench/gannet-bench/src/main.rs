//! Benchmark harness for gannet.
//!
//! `gannet-bench disk` measures unbuffered write and read throughput for a set
//! of files with two engines, so we can decide how the I/O engine is built:
//!
//! - `threads`: N OS threads, each doing synchronous unbuffered I/O
//!   (`DirectFile`, queue depth 1 per thread).
//! - `compio`: completion-based I/O (IOCP on Windows, io_uring on Linux) via
//!   compio, with F files in flight per thread and Q blocks in flight per file.
//!
//! `gannet-bench serve` and `pull` measure copies over the network, plain and
//! encrypted.
#![forbid(unsafe_code)]

mod net;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand, ValueEnum};
use gannet_sys::{ALIGN, AlignedBuf, DirectFile};

#[derive(Parser, Debug)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Disk write/read throughput with unbuffered I/O.
    Disk(DiskArgs),
    /// Offer a folder to `pull`, until stopped.
    Serve(net::ServeArgs),
    /// Copy what `serve` offers with gannet's engine, plain and encrypted.
    Pull(net::PullArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Engine {
    Threads,
    Compio,
}

#[derive(Parser, Debug, Clone)]
struct DiskArgs {
    /// Directory to write the test files into (created; files are removed at
    /// the end unless --keep).
    #[arg(long)]
    dir: PathBuf,
    /// Engines to run, in order.
    #[arg(long, value_delimiter = ',', default_value = "threads,compio")]
    engine: Vec<Engine>,
    /// Number of files.
    #[arg(long, default_value_t = 200)]
    files: usize,
    /// File size in bytes (default 12 MiB, a typical 4K DPX frame).
    #[arg(long, default_value_t = 12 * 1024 * 1024)]
    size: u64,
    /// I/O block size in bytes (multiple of 4096).
    #[arg(long, default_value_t = 4 * 1024 * 1024)]
    block: usize,
    /// OS threads (both engines).
    #[arg(long, default_value_t = 4)]
    threads: usize,
    /// compio: files in flight per thread.
    #[arg(long, default_value_t = 4)]
    files_in_flight: usize,
    /// compio: blocks in flight per file.
    #[arg(long, default_value_t = 2)]
    qd: usize,
    /// Append result rows to this CSV file.
    #[arg(long)]
    csv: Option<PathBuf>,
    /// Keep the files afterwards.
    #[arg(long)]
    keep: bool,
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    Write,
    Read,
}

fn fill_pattern(buf: &mut AlignedBuf, seed: u64) {
    for (i, b) in buf.full_mut().iter_mut().enumerate() {
        *b = (i as u64).wrapping_mul(31).wrapping_add(seed) as u8;
    }
}

fn file_path(dir: &Path, i: usize) -> PathBuf {
    dir.join(format!("frame_{i:07}.bin"))
}

/// Blocks of a file: (offset, length).
fn blocks(size: u64, block: usize) -> impl Iterator<Item = (u64, usize)> {
    let block = block as u64;
    (0..size.div_ceil(block)).map(move |i| {
        let off = i * block;
        (off, (size - off).min(block) as usize)
    })
}

// ---------------------------------------------------------------- threads

fn run_threads(a: &DiskArgs, phase: Phase) -> std::io::Result<()> {
    let next = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..a.threads)
            .map(|_| {
                let next = next.clone();
                s.spawn(move || -> std::io::Result<()> {
                    let mut buf = AlignedBuf::new(a.block);
                    fill_pattern(&mut buf, 7);
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= a.files {
                            return Ok(());
                        }
                        let path = file_path(&a.dir, i);
                        match phase {
                            Phase::Write => {
                                let f = DirectFile::create(&path, a.size)?;
                                for (off, len) in blocks(a.size, a.block) {
                                    buf.set_len(len);
                                    f.write_at(&mut buf, off)?;
                                    if !len.is_multiple_of(ALIGN) {
                                        // write_at zero-padded the tail; restore.
                                        fill_pattern(&mut buf, 7);
                                    }
                                }
                                f.finish(a.size)?;
                            }
                            Phase::Read => {
                                let f = DirectFile::open_read(&path)?;
                                for (off, _) in blocks(a.size, a.block) {
                                    f.read_at(&mut buf, off)?;
                                }
                            }
                        }
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .try_for_each(|h| h.join().expect("worker panicked"))
    })
}

// ---------------------------------------------------------------- compio

#[cfg(target_os = "linux")]
fn direct_flags(o: &mut compio::fs::OpenOptions) {
    o.custom_flags(libc::O_DIRECT);
}
#[cfg(windows)]
fn direct_flags(o: &mut compio::fs::OpenOptions) {
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    o.custom_flags(FILE_FLAG_NO_BUFFERING);
}
#[cfg(not(any(target_os = "linux", windows)))]
fn direct_flags(_o: &mut compio::fs::OpenOptions) {
    // macOS: no completion-based file I/O backend worth comparing; compio
    // falls back to a thread pool there.
}

async fn compio_file(a: &DiskArgs, i: usize, phase: Phase) -> std::io::Result<()> {
    use compio::BufResult;
    use compio::io::{AsyncReadAt, AsyncWriteAt};
    use futures_util::stream::{FuturesUnordered, StreamExt};

    let path = file_path(&a.dir, i);
    let mut opts = compio::fs::OpenOptions::new();
    match phase {
        Phase::Write => opts.write(true).create(true).truncate(true),
        Phase::Read => opts.read(true),
    };
    direct_flags(&mut opts);
    let file = opts.open(&path).await?;
    if let Phase::Write = phase {
        file.set_len(a.size.div_ceil(ALIGN as u64) * ALIGN as u64)
            .await?;
    }
    let file = &file;
    let mut pending = FuturesUnordered::new();
    let mut free: Vec<AlignedBuf> = (0..a.qd)
        .map(|_| {
            let mut b = AlignedBuf::new(a.block);
            fill_pattern(&mut b, 7);
            b
        })
        .collect();
    let mut it = blocks(a.size, a.block);
    loop {
        while let Some(mut buf) = free.pop() {
            let Some((off, len)) = it.next() else {
                free.push(buf);
                break;
            };
            match phase {
                Phase::Write => {
                    buf.set_len(len);
                    let padded = buf.pad_to_align();
                    buf.set_len(padded);
                    pending.push(Box::pin(async move {
                        let mut w = file;
                        let BufResult(r, b) = w.write_at(buf, off).await;
                        (r, b, padded)
                    })
                        as std::pin::Pin<Box<dyn Future<Output = _>>>);
                }
                Phase::Read => {
                    buf.set_len(0);
                    pending.push(Box::pin(async move {
                        let BufResult(r, b) = file.read_at(buf, off).await;
                        let want = a.size.saturating_sub(off).min(a.block as u64) as usize;
                        (r, b, want)
                    }));
                }
            }
        }
        let Some((r, buf, want)) = pending.next().await else {
            break;
        };
        let n = r?;
        let mut buf = buf;
        if !want.is_multiple_of(ALIGN) {
            // The tail block was zero-padded (write) or partly read; restore
            // the pattern before the buffer is reused.
            fill_pattern(&mut buf, 7);
        }
        if n < want {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("short {phase:?}: {n} of {want} bytes"),
            ));
        }
        free.push(buf);
    }
    if let Phase::Write = phase {
        file.set_len(a.size).await?;
        file.sync_all().await?;
    }
    Ok(())
}

fn run_compio(a: &DiskArgs, phase: Phase) -> std::io::Result<()> {
    let next = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..a.threads)
            .map(|_| {
                let next = next.clone();
                s.spawn(move || -> std::io::Result<()> {
                    let rt = compio::runtime::Runtime::new()?;
                    rt.block_on(async {
                        let workers = (0..a.files_in_flight).map(|_| {
                            let next = next.clone();
                            async move {
                                loop {
                                    let i = next.fetch_add(1, Ordering::Relaxed);
                                    if i >= a.files {
                                        return Ok::<(), std::io::Error>(());
                                    }
                                    compio_file(a, i, phase).await?;
                                }
                            }
                        });
                        futures_util::future::try_join_all(workers).await?;
                        Ok(())
                    })
                })
            })
            .collect();
        handles
            .into_iter()
            .try_for_each(|h| h.join().expect("worker panicked"))
    })
}

// ---------------------------------------------------------------- driver

struct Row {
    engine: Engine,
    phase: Phase,
    secs: f64,
}

fn report(a: &DiskArgs, r: &Row) -> String {
    let bytes = a.files as f64 * a.size as f64;
    let mibs = bytes / (1024.0 * 1024.0) / r.secs;
    let fps = a.files as f64 / r.secs;
    format!(
        "{:?},{:?},{},{},{},{},{},{},{:.3},{:.1},{:.1}",
        r.engine,
        r.phase,
        a.files,
        a.size,
        a.block,
        a.threads,
        a.files_in_flight,
        a.qd,
        r.secs,
        mibs,
        fps
    )
}

const CSV_HEADER: &str =
    "engine,phase,files,size,block,threads,files_in_flight,qd,secs,mib_per_s,files_per_s";

fn disk(a: DiskArgs) -> std::io::Result<()> {
    if a.block == 0 || !a.block.is_multiple_of(ALIGN) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "--block must be a non-zero multiple of 4096",
        ));
    }
    std::fs::create_dir_all(&a.dir)?;
    // Report whether unbuffered I/O is really in effect on this volume.
    let probe = a.dir.join(".gannet-probe");
    let mode = DirectFile::create(&probe, 0)?.mode();
    std::fs::remove_file(&probe)?;
    eprintln!(
        "platform {}, dir {}, mode {mode:?}",
        gannet_sys::platform(),
        a.dir.display()
    );
    println!("{CSV_HEADER}");
    let mut rows = vec![];
    for &engine in &a.engine {
        for phase in [Phase::Write, Phase::Read] {
            let t = Instant::now();
            match engine {
                Engine::Threads => run_threads(&a, phase)?,
                Engine::Compio => run_compio(&a, phase)?,
            }
            let row = Row {
                engine,
                phase,
                secs: t.elapsed().max(Duration::from_micros(1)).as_secs_f64(),
            };
            let line = report(&a, &row);
            println!("{line}");
            rows.push(line);
        }
        if !a.keep {
            for i in 0..a.files {
                let _ = std::fs::remove_file(file_path(&a.dir, i));
            }
        }
    }
    if let Some(csv) = &a.csv {
        use std::io::Write;
        let new = !csv.exists();
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(csv)?;
        if new {
            writeln!(f, "{CSV_HEADER}")?;
        }
        for r in rows {
            writeln!(f, "{r}")?;
        }
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    let res = match cli.cmd {
        Cmd::Disk(a) => disk(a),
        Cmd::Serve(a) => net::serve(&a),
        Cmd::Pull(a) => net::pull(&a).map_err(|e| std::io::Error::other(e.to_string())),
    };
    match res {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(dir: &Path, engine: Engine) -> DiskArgs {
        DiskArgs {
            dir: dir.to_path_buf(),
            engine: vec![engine],
            files: 6,
            size: 3 * 65_536 + 1234,
            block: 65_536,
            threads: 2,
            files_in_flight: 2,
            qd: 2,
            csv: None,
            keep: true,
        }
    }

    /// Both engines produce files with the exact size and expected bytes.
    #[test]
    fn engines_write_correct_files() {
        for engine in [Engine::Threads, Engine::Compio] {
            let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
            let a = args(dir.path(), engine);
            match engine {
                Engine::Threads => run_threads(&a, Phase::Write).unwrap(),
                Engine::Compio => run_compio(&a, Phase::Write).unwrap(),
            }
            let mut expect = AlignedBuf::new(a.block);
            fill_pattern(&mut expect, 7);
            for i in 0..a.files {
                let data = std::fs::read(file_path(dir.path(), i)).unwrap();
                assert_eq!(data.len() as u64, a.size, "{engine:?} file {i} size");
                for (off, len) in blocks(a.size, a.block) {
                    let off = off as usize;
                    assert!(
                        data[off..off + len] == expect.full()[..len],
                        "{engine:?} file {i}: wrong bytes in block at {off}"
                    );
                }
            }
            match engine {
                Engine::Threads => run_threads(&a, Phase::Read).unwrap(),
                Engine::Compio => run_compio(&a, Phase::Read).unwrap(),
            }
        }
    }
}
