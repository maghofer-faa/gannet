//! The real sender and receiver over TCP, plain and encrypted: `serve` on one
//! PC (or this one), `pull` on the other.

use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::time::Instant;

use clap::Parser;
use gannet_core::destfs::StdFs;
use gannet_core::journal::MemJournal;
use gannet_core::receiver::{DirectSink, ReceiveConfig, Remote, receive};
use gannet_core::sender::{Sender, SenderConfig};

#[derive(Parser, Debug)]
pub struct ServeArgs {
    /// The folder to offer to anyone who asks.
    #[arg(long)]
    dir: PathBuf,
    #[arg(long, default_value = "127.0.0.1:7790")]
    listen: SocketAddr,
}

#[derive(Parser, Debug)]
pub struct PullArgs {
    /// Where `serve` listens.
    #[arg(long, default_value = "127.0.0.1:7790")]
    from: SocketAddr,
    /// Written, then removed after each run. Must not exist.
    #[arg(long)]
    to: PathBuf,
    /// Connections, one run for each number given.
    #[arg(long, value_delimiter = ',', default_value = "4")]
    streams: Vec<usize>,
    /// Rounds. Plain and encrypted runs take turns, so that a slow spell of
    /// a PC hits both.
    #[arg(long, default_value_t = 3)]
    repeat: usize,
    /// Process ID of `serve` on this machine, to count its CPU time too
    /// (Linux).
    #[arg(long)]
    sender_pid: Option<u32>,
}

pub fn serve(a: &ServeArgs) -> std::io::Result<()> {
    let sender = Sender::new(SenderConfig {
        exports: HashMap::from([("bench".into(), a.dir.clone())]),
        ..Default::default()
    });
    let l = TcpListener::bind(a.listen)?;
    eprintln!("serving on {}", l.local_addr()?);
    sender.listen(l)
}

/// CPU seconds a process has used (Linux; 0 elsewhere).
fn cpu(pid: &str) -> f64 {
    let Ok(s) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return 0.0;
    };
    let f: Vec<_> = s
        .rsplit(')')
        .next()
        .unwrap_or("")
        .split_whitespace()
        .collect();
    let n = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    (n(11) + n(12)) / 100.0
}

pub fn pull(a: &PullArgs) -> Result<(), Box<dyn std::error::Error>> {
    if a.to.exists() {
        return Err(format!("{} exists already", a.to.display()).into());
    }
    let pid = a.sender_pid.map(|p| p.to_string());
    println!("connection,streams,run,mb_per_s,sender_cpu_s_per_gb,receiver_cpu_s_per_gb");
    for run in 1..=a.repeat {
        for &streams in &a.streams {
            for encrypt in [false, true] {
                let way = if encrypt { "encrypted" } else { "plain" };
                std::fs::create_dir_all(&a.to)?;
                let cfg = ReceiveConfig {
                    streams,
                    encrypt,
                    ..Default::default()
                };
                let remote = Remote {
                    addr: a.from,
                    root: "bench".into(),
                    sub_path: None,
                };
                let (s0, r0) = (pid.as_deref().map_or(0.0, cpu), cpu("self"));
                let t = Instant::now();
                let report = receive(
                    &remote,
                    &mut MemJournal::default(),
                    &mut StdFs::new(&a.to),
                    &DirectSink::new(&a.to, 4 << 20),
                    &cfg,
                );
                let secs = t.elapsed().as_secs_f64();
                let (s1, r1) = (pid.as_deref().map_or(0.0, cpu), cpu("self"));
                let bytes: u64 = walk(&a.to)?;
                std::fs::remove_dir_all(&a.to)?;
                let report = report?;
                if bytes == 0 || !report.failed.is_empty() {
                    return Err(format!("{way}: not everything arrived").into());
                }
                let gb = bytes as f64 / 1e9;
                println!(
                    "{way},{streams},{run},{:.0},{:.3},{:.3}",
                    gb * 1000.0 / secs,
                    (s1 - s0) / gb,
                    (r1 - r0) / gb
                );
            }
        }
    }
    Ok(())
}

fn walk(dir: &std::path::Path) -> std::io::Result<u64> {
    let mut n = 0;
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        n += if e.file_type()?.is_dir() {
            walk(&e.path())?
        } else {
            e.metadata()?.len()
        };
    }
    Ok(n)
}
