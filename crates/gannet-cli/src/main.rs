//! `gannet`: thin command-line client of the local gannet agent API.
//! It never performs file or network I/O itself; the agent does the copying.
#![forbid(unsafe_code)]

#[cfg(windows)]
mod agent_busy;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use clap::{Parser, Subcommand};
use gannet_api::Endpoint;
use gannet_api::text::{human_bytes, thousands};
use gannet_api::tonic::transport::Channel;
use gannet_api::v1::agent_client::AgentClient;
use gannet_api::v1::{
    AcceptOfferRequest, DropList, DropRef, DropState, IncomingOffer, ListDropsRequest, OfferRef,
    OfferState, SendDropRequest,
};
use gannet_api::v1::{
    AgentInfo, ConflictPolicy as ApiConflict, DeviceAddress, DeviceList, DeviceRef,
    GetAgentInfoRequest, JobRef, JobRefs, JobState, JobStatus, ListDevicesRequest, ListJobsRequest,
    ListPairingsRequest, ListTrustedRequest, PairTarget, Pairing, PairingAnswer, PairingList,
    PairingState, PeerDir, PeerDirRequest, PeerRef, ResolveConflictsRequest, TrustedList,
};
use gannet_api::v1::{CheckFilesRequest, CheckResult, JobFile, JobFilesRequest};
use gannet_api::v1::{
    ChecksumFormat, ChecksumList, SaveChecksumsRequest, SaveChecksumsUpdate, SavedChecksums,
};
use gannet_cli::CopyArgs;
use tokio_stream::StreamExt;

/// Fast, resumable LAN copies through the local gannet agent.
#[derive(Debug, Parser)]
#[command(name = "gannet", version)]
struct Cli {
    /// Agent API endpoint (named pipe on Windows, Unix socket elsewhere).
    #[arg(long, global = true)]
    api: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Copy an exported folder from a sender into a local folder. Running the
    /// same copy again resumes it.
    Copy {
        #[command(flatten)]
        args: Box<CopyArgs>,
        /// Submit and return the job ID without waiting.
        #[arg(long)]
        detach: bool,
    },
    /// Follow a running job until it ends.
    Watch {
        /// Job ID.
        id: u64,
    },
    /// List jobs known to the agent.
    Jobs,
    /// Show the agent: version, machine, endpoint, state, exports.
    Info,
    /// List the PCs the agent knows: found on the network (one subnet),
    /// added by address, and trusted ones that answer where they were
    /// before (over a VPN, say).
    Nearby {
        #[command(subcommand)]
        change: Option<NearbyCmd>,
    },
    /// List the PCs this one trusts and requests to pair; pair with a PC,
    /// answer a request, or stop trusting one.
    Trust {
        #[command(subcommand)]
        change: Option<TrustCmd>,
    },
    /// Send a file or folder to other PCs: each gets an offer and copies
    /// it from this PC once its user accepts (both PCs must be visible).
    Send {
        /// The file or folder.
        path: PathBuf,
        /// Who gets it: a name, two words or code from `gannet nearby`, or
        /// host:port. Repeat for several PCs.
        #[arg(long, required = true)]
        to: Vec<String>,
    },
    /// List offers this PC got and what it sent.
    Offers,
    /// Accept an offer and copy it (the only waiting one, if there is just
    /// one).
    Accept {
        /// Which offer: its number, or the sending PC's name.
        offer: Option<String>,
        /// Where to put it (default: the receive folder from the settings).
        #[arg(long)]
        dest: Option<PathBuf>,
        /// Start the copy and return its job ID without waiting.
        #[arg(long)]
        detach: bool,
    },
    /// Decline an offer.
    Decline {
        /// Which offer: its number, or the sending PC's name.
        offer: Option<String>,
    },
    /// Take back something this PC sent.
    Unsend {
        /// Its name, or the start of its token.
        what: String,
    },
    /// List a sender's exports, or a folder of one (the sender needs
    /// protocol 6).
    Ls {
        /// Sender agent, host:port.
        #[arg(long, value_parser = gannet_api::copy::parse_peer)]
        from: String,
        /// Export, optionally followed by a folder in it: `scans` or
        /// `scans/reel1`. Without it, the exports are listed.
        path: Option<String>,
    },
    /// Print the JSON report of an ended job.
    Report {
        /// Job ID.
        id: u64,
    },
    /// Save a checksum list of what a finished job copied, to check the files
    /// with later (also with xxhsum). The hashes are those the copy was
    /// verified with; only files that were there before are read. Exit code
    /// 1: some files of the job are not in the list, each named.
    Checksums {
        /// Job ID.
        id: u64,
        /// The kind of list.
        #[arg(long, value_enum, default_value_t = ListFormat::Xxh128)]
        format: ListFormat,
        /// The file to write (default: one named after the copy, in its
        /// target folder). A file that exists is never replaced.
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
    },
    /// Check files against a checksum list: one saved by gannet, or made by
    /// xxhsum, md5sum, sha1sum, sha256sum and the like. Each file is read
    /// from the disk; nothing is changed. Exit code 0: every file in the list
    /// is there and has the checksum it says. 1: not so. 2: the check did not
    /// get to its end.
    Check {
        /// The checksum list.
        manifest: PathBuf,
        /// Where the files are (default: the folder the list is in).
        #[arg(long, value_name = "FOLDER")]
        dir: Option<PathBuf>,
        /// Print the job ID and return instead of following the check.
        #[arg(long)]
        detach: bool,
    },
    /// Stop a job; unfinished files are fetched by the next run.
    Cancel {
        /// Job ID.
        id: u64,
    },
    /// Pause a job (a queued one leaves the queue); `gannet resume` goes on.
    Pause {
        /// Job ID.
        id: u64,
    },
    /// Run a paused, cancelled, failed or interrupted job again; only what
    /// is not verified yet is copied. A check starts over.
    Resume {
        /// Job ID. Several targets of one copy go on together (what they lack
        /// is read once) if all their jobs are given.
        #[arg(required = true, value_name = "ID")]
        ids: Vec<u64>,
        /// Print the new job ID and return instead of following the job.
        #[arg(long)]
        detach: bool,
    },
    /// A move to several targets: do not wait for the target of this job any
    /// longer. Once all others have their copies, the originals are deleted,
    /// also those this target never got.
    LeaveOut {
        /// Job ID of the target that failed or was stopped.
        id: u64,
    },
    /// Decide the conflicts a finished job listed (--on-conflict ask), then
    /// run the same copy again with those decisions.
    Resolve {
        /// Job ID of the finished job.
        id: u64,
        /// Replace the existing files.
        #[arg(long, group = "decision", required = true)]
        overwrite: bool,
        /// Keep the existing files; do not copy these.
        #[arg(long, group = "decision")]
        skip: bool,
        /// Copy, and keep each existing file as "name (old).ext".
        #[arg(long, group = "decision")]
        rename: bool,
        /// Only this conflict (repeatable; path as listed). Default: all.
        #[arg(long = "path", value_name = "PATH")]
        paths: Vec<String>,
        /// Start the new run and return its job ID without waiting.
        #[arg(long)]
        detach: bool,
    },
    /// Say what stopping an agent now would interrupt (the Windows installer
    /// asks before it replaces the agent). Exit code 0: nothing.
    #[cfg(windows)]
    #[command(hide = true)]
    AgentBusy {
        /// The agent's program file. One that runs from elsewhere is ignored.
        agent: PathBuf,
    },
    /// Stop an agent at once, whatever it is doing (the Windows installer
    /// does before it replaces or removes the agent). Exit code 0: none runs
    /// any more.
    #[cfg(windows)]
    #[command(hide = true)]
    StopAgent {
        /// The agent's program file. One that runs from elsewhere is ignored.
        agent: PathBuf,
    },
}

/// The kinds of checksum list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum ListFormat {
    /// A plain text list that xxhsum reads.
    Xxh128,
}

impl From<ListFormat> for ChecksumFormat {
    fn from(f: ListFormat) -> Self {
        match f {
            ListFormat::Xxh128 => Self::Xxh128,
        }
    }
}

/// A folder listing: folders with `/`, files with their size.
fn format_listing(dir: &PeerDir) -> String {
    let mut out = String::new();
    for e in &dir.entries {
        if e.dir {
            out += &format!("{:>10}  {}/\n", "", e.name);
        } else {
            out += &format!("{:>10}  {}\n", human_bytes(e.size), e.name);
        }
    }
    if dir.entries.is_empty() {
        out += "(empty)\n";
    }
    if dir.truncated {
        out += &format!("(only the first {} entries)\n", dir.entries.len());
    }
    out
}

fn progress_line(s: &JobStatus) -> String {
    if let Some(check) = s
        .check
        .as_ref()
        .filter(|_| s.state == JobState::Done as i32)
    {
        return check_counts(check);
    }
    if let Some(list) = s.checksum_list.as_ref().filter(|l| l.saving) {
        return saving_line(&SaveChecksumsUpdate {
            files_done: list.files_done,
            files_total: list.files_total,
            bytes_read: list.bytes_read,
            bytes_to_read: list.bytes_to_read,
            saved: None,
        });
    }
    let secs = (s.elapsed_ms as f64 / 1000.0).max(0.001);
    format!(
        "{}/{} files  {} / {}  {}/s  {} streams",
        s.files_done,
        s.files_total,
        human_bytes(s.bytes_done),
        human_bytes(s.bytes_total),
        human_bytes((s.bytes_done.saturating_sub(s.bytes_skipped) as f64 / secs) as u64),
        s.streams,
    )
}

fn state_name(s: &JobStatus) -> &'static str {
    match JobState::try_from(s.state).unwrap_or(JobState::Unspecified) {
        JobState::Running => "running",
        JobState::Done => "done",
        JobState::Failed => "failed",
        JobState::Cancelled => "cancelled",
        JobState::Interrupted => "interrupted",
        JobState::Queued => "queued",
        JobState::Paused => "paused",
        JobState::Unspecified => "unknown",
    }
}

/// "3 OK, 1 changed".
fn check_counts(c: &CheckResult) -> String {
    let mut text = format!("{} OK", thousands(c.ok));
    for (n, what) in [
        (c.changed, "changed"),
        (c.missing, "missing"),
        (c.unreadable, "unreadable"),
        (c.not_checked, "not checked"),
    ] {
        if n > 0 {
            text += &format!(", {} {what}", thousands(n));
        }
    }
    text
}

/// Whether every file in the list is what it says.
fn all_good(c: &CheckResult) -> bool {
    c.changed + c.missing + c.unreadable + c.not_checked == 0 && c.ok > 0
}

/// A file a check found something wrong with.
fn problem_line(f: &JobFile) -> String {
    let what = match f.state.as_str() {
        "different" => "CHANGED",
        "missing" => return format!("MISSING {}", f.path),
        "unreadable" => "UNREADABLE",
        _ => "NOT CHECKED",
    };
    format!("{what} {}: {}", f.path, f.note)
}

/// Print how check `s`, which has ended, went; returns the exit code.
async fn report_check(
    client: &mut AgentClient<Channel>,
    s: &JobStatus,
    check: &CheckResult,
) -> anyhow::Result<ExitCode> {
    let secs = s.elapsed_ms as f64 / 1000.0;
    if s.state != JobState::Done as i32 {
        let why = match state_name(s) {
            "failed" => format!("check failed: {}", s.error),
            state => format!("check {state} after {secs:.1} s, with no result"),
        };
        println!("{why}\nstart over with: gannet resume {}", s.id);
        return Ok(ExitCode::from(2));
    }
    let mut offset = 0;
    loop {
        let request = JobFilesRequest {
            job: s.id,
            offset,
            limit: 5000,
            problems_only: true,
        };
        let page = client.list_job_files(request).await?.into_inner();
        for f in &page.files {
            println!("{}", problem_line(f));
        }
        offset += u32::try_from(page.files.len()).unwrap_or(u32::MAX);
        if page.files.is_empty() || offset >= page.total {
            break;
        }
    }
    println!(
        "checked in {secs:.1} s ({}): {}",
        check.checksum,
        check_counts(check)
    );
    if check.unlisted > 0 {
        println!(
            "note: files in the folder that are not in the list: {}{}",
            if check.unlisted_more {
                "more than "
            } else {
                ""
            },
            thousands(check.unlisted)
        );
    }
    Ok(ExitCode::from(u8::from(!all_good(check))))
}

/// Start a check of the files in `dir` against `manifest`.
async fn check(
    client: &mut AgentClient<Channel>,
    manifest: PathBuf,
    dir: Option<PathBuf>,
    detach: bool,
) -> anyhow::Result<ExitCode> {
    // The agent has another working directory.
    let full = |path: PathBuf| {
        std::path::absolute(&path)
            .map(|p| p.display().to_string())
            .with_context(|| format!("cannot tell where {} is", path.display()))
    };
    let request = CheckFilesRequest {
        manifest: full(manifest)?,
        folder: dir.map(full).transpose()?.unwrap_or_default(),
    };
    let started = client.check_files(request).await;
    let id = started
        .map_err(|e| anyhow::anyhow!(gannet_api::status_text(&e)))?
        .into_inner()
        .id;
    if detach {
        println!("{id}");
        return Ok(ExitCode::SUCCESS);
    }
    watch(client, id).await
}

/// Say how many of `total` entries are not among the `named` ones just
/// printed, and where they are.
fn and_more(s: &JobStatus, total: u64, named: usize) {
    let more = total.saturating_sub(named as u64);
    if named > 0 && more > 0 {
        println!(
            "... and {} more; gannet report {} names more of them",
            thousands(more),
            s.id
        );
    }
}

/// Print the final report; returns the process exit code.
fn report(s: &JobStatus) -> ExitCode {
    let secs = s.elapsed_ms as f64 / 1000.0;
    let code = match JobState::try_from(s.state).unwrap_or(JobState::Unspecified) {
        JobState::Done => {
            println!(
                "done in {secs:.1} s: {} verified, {} skipped, {} flagged, {} failed",
                s.verified,
                s.skipped,
                s.flagged.len(),
                s.failed.len()
            );
            if s.identical > 0 {
                let how = if s.compared_by_hash > 0 {
                    "same contents"
                } else {
                    "same size and time"
                };
                println!(
                    "{} of the skipped files were already at the destination ({how})",
                    s.identical
                );
            }
            if !s.kept.is_empty() {
                println!(
                    "{} existing files at the destination were left as they are",
                    s.kept.len()
                );
            }
            for k in &s.kept {
                println!("KEPT {k}");
            }
            for r in &s.renamed {
                println!("RENAMED {} -> {}", r.path, r.new_path);
            }
            if s.empty_folders > 0 {
                println!(
                    "empty folders created or already there: {}",
                    s.empty_folders
                );
            }
            if s.filtered > 0 {
                println!("{} files left out by the filter", s.filtered);
            }
            if s.sender_skipped > 0 {
                println!(
                    "note: entries of the source that were left out: {}{}",
                    thousands(s.sender_skipped),
                    if s.left_out.is_empty() {
                        " (links, unreadable files or names that do not work everywhere; the \
                         sender has an older gannet, which does not name them)"
                    } else {
                        ""
                    }
                );
            }
            for f in &s.left_out {
                println!("LEFT OUT {}: {}", f.path, f.reason);
            }
            and_more(s, s.sender_skipped, s.left_out.len());
            for f in &s.name_warnings {
                println!("WARNING {}: {}", f.path, f.reason);
            }
            and_more(s, s.name_warnings_total, s.name_warnings.len());
            for f in &s.missing_frames {
                println!("WARNING {}: {}", f.path, f.reason);
            }
            and_more(s, s.incomplete_sequences, s.missing_frames.len());
            for f in &s.flagged {
                println!("FLAGGED {}: {}", f.path, f.reason);
            }
            for f in &s.failed {
                println!("FAILED {}: {}", f.path, f.reason);
            }
            for c in &s.conflicts {
                println!("CONFLICT {c}: exists at the destination and differs");
            }
            let waits = s.move_state.is_some_and(|m| m.waits);
            if s.request.as_ref().is_some_and(|r| !r.group.is_empty()) && waits {
                println!("the originals stay until all targets have their copies");
            } else if s.request.as_ref().is_some_and(|r| r.r#move) {
                println!(
                    "moved: {} originals deleted, {} left in place",
                    s.moved,
                    s.not_moved.len()
                );
                for f in &s.not_moved {
                    println!("NOT MOVED {}: {}", f.path, f.reason);
                }
            }
            if let Some(line) = s.checksum_list.as_ref().and_then(list_line) {
                println!("{line}");
            }
            if !s.conflicts.is_empty() {
                println!(
                    "decide with: gannet resolve {} --overwrite | --skip | --rename [--path PATH]...",
                    s.id
                );
            }
            if s.failed.is_empty() && s.flagged.is_empty() && s.conflicts.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        JobState::Cancelled => {
            println!(
                "cancelled after {secs:.1} s; continue with: gannet resume {}",
                s.id
            );
            ExitCode::from(2)
        }
        JobState::Paused => {
            println!(
                "paused after {secs:.1} s; continue with: gannet resume {}",
                s.id
            );
            ExitCode::from(2)
        }
        JobState::Interrupted => {
            println!(
                "interrupted (the agent stopped); continue with: gannet resume {}",
                s.id
            );
            ExitCode::from(2)
        }
        _ => {
            println!("job failed: {}", s.error);
            for f in &s.failed {
                println!("FAILED {}: {}", f.path, f.reason);
            }
            ExitCode::from(2)
        }
    };
    if !s.report_path.is_empty() {
        println!("report: {}", s.report_path);
    }
    code
}

/// What became of the checksum list a job saved by itself.
fn list_line(l: &ChecksumList) -> Option<String> {
    if !l.error.is_empty() {
        return Some(format!("WARNING no checksum list was saved: {}", l.error));
    }
    if l.path.is_empty() {
        return None;
    }
    let mut line = format!(
        "checksum list: {} ({} {}",
        l.path,
        thousands(l.files),
        if l.files == 1 { "file" } else { "files" }
    );
    if l.left_out > 0 {
        line += &format!(", {} left out", thousands(l.left_out));
    }
    line += if l.was_there {
        "; it was there already and says the same)"
    } else {
        ")"
    };
    Some(line)
}

/// `gannet info` output.
fn format_info(i: &AgentInfo) -> String {
    let secs = i.uptime_ms / 1000;
    let mut out = format!(
        "gannet agent {} (protocol {}) on {}\n\
         endpoint:  {}\n\
         state:     {}\n\
         settings:  {}\n\
         listening: {}\n\
         uptime:    {}h {:02}m {:02}s\n",
        i.version,
        i.protocol_version,
        i.hostname,
        i.endpoint,
        i.state_dir,
        i.settings_path,
        if i.listen.is_empty() {
            "no (receive only)"
        } else {
            &i.listen
        },
        secs / 3600,
        secs / 60 % 60,
        secs % 60,
    );
    // An agent from before identities reports none.
    if let Some(fp) = gannet_api::identity::parse_fingerprint(&i.fingerprint) {
        let words = &i.device_words;
        let code = gannet_api::identity::short_code(&fp);
        out.push_str(&if i.device_name.is_empty() || i.device_name == *words {
            format!("this PC:   {words} ({code})\n")
        } else {
            format!("this PC:   {} ({words}, {code})\n", i.device_name)
        });
        out.push_str(&format!("key:       {}\n", i.fingerprint));
    }
    if i.encrypt {
        out.push_str("encrypts:  yes, only encrypted copies to and from other PCs\n");
    }
    if i.exports.is_empty() {
        out.push_str("exports:   none\n");
    } else {
        out.push_str("exports:\n");
        for e in &i.exports {
            let who = match gannet_api::v1::ExportAudience::try_from(e.audience) {
                Ok(gannet_api::v1::ExportAudience::ExportTrusted) => "  (trusted PCs only)",
                Ok(gannet_api::v1::ExportAudience::ExportDevices) => "  (chosen PCs only)",
                _ => "",
            };
            out.push_str(&format!("  {} = {}{who}\n", e.name, e.path));
        }
    }
    out
}

async fn watch(client: &mut AgentClient<Channel>, id: u64) -> anyhow::Result<ExitCode> {
    let mut stream = client.watch_job(JobRef { id }).await?.into_inner();
    let mut last = None;
    let tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
    // A progress line was drawn (none for a copy that ends before anything
    // is known, which would only show zeros).
    let mut drew = false;
    let mut said_queued = false;
    while let Some(s) = stream.next().await {
        let s = match s {
            Ok(s) => s,
            Err(e) => {
                if drew {
                    eprintln!();
                }
                eprintln!("gannet: {}", lost_agent(id, Some(&e)));
                return Ok(ExitCode::from(2));
            }
        };
        if s.state == JobState::Queued as i32 && !said_queued {
            eprintln!("queued: waits for the job on the same disk that runs now");
            said_queued = true;
        }
        let known = s.files_total > 0 || s.bytes_done > 0 || s.elapsed_ms >= 1000;
        if tty && s.state == JobState::Running as i32 && known {
            eprint!("\r{:<70}", progress_line(&s));
            let _ = std::io::stderr().flush();
            drew = true;
        }
        last = Some(s);
    }
    if drew {
        eprintln!();
    }
    let last = last.context("agent sent no status")?;
    if last.state == JobState::Running as i32 || last.state == JobState::Queued as i32 {
        // The stream ended without a final state: the agent went away.
        eprintln!("gannet: {}", lost_agent(id, None));
        return Ok(ExitCode::from(2));
    }
    if let Some(check) = &last.check {
        return report_check(client, &last, check).await;
    }
    Ok(report(&last))
}

/// Save the checksums of job `id`.
async fn checksums(
    client: &mut AgentClient<Channel>,
    id: u64,
    format: ListFormat,
    out: Option<PathBuf>,
) -> anyhow::Result<ExitCode> {
    let path = match out {
        // The agent has another working directory.
        Some(out) => std::path::absolute(&out)
            .with_context(|| format!("cannot tell where {} is", out.display()))?
            .display()
            .to_string(),
        None => String::new(),
    };
    let request = SaveChecksumsRequest {
        job: id,
        format: ChecksumFormat::from(format).into(),
        path,
    };
    let mut stream = client.save_checksums(request).await?.into_inner();
    let tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
    let mut drew = false;
    let saved = loop {
        let u = stream.next().await;
        if drew && !matches!(&u, Some(Ok(u)) if u.saved.is_none()) {
            eprintln!();
        }
        let u = u.context("the agent stopped before the list was written")??;
        if let Some(saved) = u.saved {
            break saved;
        }
        if tty {
            eprint!("\r{:<70}", saving_line(&u));
            let _ = std::io::stderr().flush();
            drew = true;
        }
    };
    let (out, err) = format_saved(&saved);
    print!("{out}");
    eprint!("{err}");
    Ok(ExitCode::from(u8::from(saved.left_out > 0)))
}

fn saving_line(u: &SaveChecksumsUpdate) -> String {
    if u.bytes_to_read > 0 {
        format!(
            "reading files that were there before: {} of {}",
            human_bytes(u.bytes_read),
            human_bytes(u.bytes_to_read)
        )
    } else {
        format!(
            "looking at files: {} of {}",
            thousands(u.files_done),
            thousands(u.files_total)
        )
    }
}

/// What was saved, and what is not in the list.
fn format_saved(s: &SavedChecksums) -> (String, String) {
    let files = |n: u64| format!("{} file{}", thousands(n), if n == 1 { "" } else { "s" });
    let mut out = format!("{}: {}", s.path, files(s.files));
    if s.files_read > 0 {
        out += &format!(
            ", {} of them read now, as they were there before the copy",
            thousands(s.files_read)
        );
    }
    out += &format!("\npaths in it start from {}\n", s.base);
    let mut err = String::new();
    if s.left_out > 0 {
        err += &format!("not in the list: {}\n", files(s.left_out));
        for f in &s.left_out_files {
            err += &format!("  {}: {}\n", f.path, f.reason);
        }
        let more = s.left_out - (s.left_out_files.len() as u64).min(s.left_out);
        if more > 0 {
            err += &format!("  and {} more\n", thousands(more));
        }
    }
    (out, err)
}

/// What to tell the user when the agent stops answering while a job is
/// followed. The raw transport error is kept short, as a detail at the end.
fn lost_agent(id: u64, err: Option<&gannet_api::tonic::Status>) -> String {
    let mut msg = format!(
        "lost the connection to the gannet agent while following job {id}. \
         If the agent stopped, start it again and run the same copy to resume; \
         if it is still running, `gannet watch {id}` follows the job again."
    );
    if let Some(e) = err {
        let detail = e.message().lines().next().unwrap_or("").trim();
        if !detail.is_empty() {
            msg.push_str(&format!(" (detail: {detail})"));
        }
    }
    msg
}

/// Changes to the devices added by address.
#[derive(Debug, clap::Subcommand)]
enum NearbyCmd {
    /// Add a PC by address (on another subnet, or over a VPN) and remember it.
    Add {
        /// host:port of its agent.
        address: String,
    },
    /// Forget a PC added by address.
    Remove {
        /// host:port as added.
        address: String,
    },
}

/// Pairing and trusted devices.
#[derive(Debug, clap::Subcommand)]
enum TrustCmd {
    /// Pair with a PC: both PCs show a six-digit code; its user accepts.
    /// The PC is a name, its two words or code from `gannet nearby`, or
    /// host:port.
    Add {
        /// Which PC.
        device: String,
    },
    /// Accept a request to pair (the only one, if there is just one).
    Accept {
        /// Who asked: name, words, code or fingerprint.
        device: Option<String>,
    },
    /// Decline a request to pair.
    Decline {
        /// Who asked: name, words, code or fingerprint.
        device: Option<String>,
    },
    /// Ask before taking what a trusted PC sends (by default it lands in
    /// the receive folder without asking); `--off` stops asking again.
    Ask {
        /// Name, words, code or fingerprint.
        device: String,
        /// Stop asking.
        #[arg(long)]
        off: bool,
    },
    /// Stop trusting a PC.
    Remove {
        /// Name, words, code or fingerprint.
        device: String,
    },
}

/// How long `gannet trust accept` waits for a request that has not arrived.
const PAIR_ARRIVAL_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// "123456" as people read it: "123 456".
fn spaced_code(code: &str) -> String {
    if code.len() == 6 {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.to_owned()
    }
}

/// Whether `query` names a device known by these: name, two words, short
/// code or the start of its fingerprint, ignoring case.
fn names_device(query: &str, name: &str, words: &str, fingerprint: &str) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return false;
    }
    let code = gannet_api::identity::parse_fingerprint(fingerprint)
        .map(|fp| gannet_api::identity::short_code(&fp))
        .unwrap_or_default();
    q == name.to_lowercase()
        || q == words.to_lowercase()
        || (!code.is_empty() && q == code)
        || (q.len() >= 4 && fingerprint.starts_with(&q))
}

/// The one item `query` names, or why not.
fn pick<'a, T>(
    items: &'a [T],
    query: &str,
    what: &str,
    key: impl Fn(&T) -> (&str, &str, &str),
) -> anyhow::Result<&'a T> {
    let found: Vec<&T> = items
        .iter()
        .filter(|i| {
            let (n, w, f) = key(i);
            names_device(query, n, w, f)
        })
        .collect();
    match found.as_slice() {
        [one] => Ok(one),
        [] => anyhow::bail!("no {what} called {query:?}"),
        _ => anyhow::bail!("{query:?} names more than one {what}; use its code"),
    }
}

/// `gannet trust` output: requests first, then trusted PCs.
fn format_trust(trusted: &TrustedList, pairings: &PairingList) -> String {
    let mut out = String::new();
    for p in pairings
        .pairings
        .iter()
        .filter(|p| p.incoming && p.state == PairingState::PairingWaiting as i32)
    {
        out += &format!(
            "{} asks to pair, code {}: `gannet trust accept` or `gannet trust decline`\n",
            p.name,
            spaced_code(&p.code)
        );
    }
    if trusted.devices.is_empty() {
        out += "no trusted PCs (pair with one: `gannet trust add NAME`)\n";
    }
    for d in &trusted.devices {
        let code = gannet_api::identity::parse_fingerprint(&d.fingerprint)
            .map(|fp| gannet_api::identity::short_code(&fp))
            .unwrap_or_default();
        let who = if d.words == d.name || d.words.is_empty() {
            format!("{} ({code})", d.name)
        } else {
            format!("{} ({}, {code})", d.name, d.words)
        };
        let asks = if d.ask_before_receiving {
            ", asks before receiving"
        } else {
            ""
        };
        out += &format!("{who}  trusted{asks}\n");
    }
    out
}

/// Pair with `device` and wait for the other PC's answer.
async fn pair(client: &mut AgentClient<Channel>, device: &str) -> anyhow::Result<ExitCode> {
    let status = |s: gannet_api::tonic::Status| anyhow::anyhow!(gannet_api::status_text(&s));
    let devices = client
        .list_devices(ListDevicesRequest { look: true })
        .await
        .map_err(status)?
        .into_inner()
        .devices;
    let target = match pick(&devices, device, "nearby PC", |d| {
        (&d.name, &d.words, &d.fingerprint)
    }) {
        Ok(d) => PairTarget {
            address: d
                .addresses
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("{} has no address", d.name))?,
            fingerprint: d.fingerprint.clone(),
        },
        Err(_) if device.contains(':') => PairTarget {
            address: device.to_owned(),
            fingerprint: String::new(),
        },
        Err(e) => return Err(e),
    };
    let started = client
        .start_pairing(target)
        .await
        .map_err(status)?
        .into_inner();
    let mut shown_code = String::new();
    loop {
        let list = client
            .list_pairings(ListPairingsRequest {})
            .await
            .map_err(status)?
            .into_inner();
        let Some(p) = list.pairings.into_iter().find(|p| p.id == started.id) else {
            anyhow::bail!("the pairing went away");
        };
        if !p.code.is_empty() && p.code != shown_code {
            eprintln!(
                "asked {}; check that it shows code {} and accept there",
                if p.name.is_empty() { device } else { &p.name },
                spaced_code(&p.code)
            );
            shown_code = p.code.clone();
        }
        match PairingState::try_from(p.state).unwrap_or(PairingState::Unspecified) {
            PairingState::PairingAccepted => {
                println!("paired: this PC and {} trust each other", p.name);
                return Ok(ExitCode::SUCCESS);
            }
            PairingState::PairingDeclined => {
                println!("not paired: {}", p.detail);
                return Ok(ExitCode::from(1));
            }
            PairingState::PairingFailed => anyhow::bail!("cannot pair: {}", p.detail),
            _ => tokio::time::sleep(std::time::Duration::from_millis(250)).await,
        }
    }
}

/// `gannet trust ...`.
async fn trust(
    client: &mut AgentClient<Channel>,
    change: Option<TrustCmd>,
) -> anyhow::Result<ExitCode> {
    let status = |s: gannet_api::tonic::Status| anyhow::anyhow!(gannet_api::status_text(&s));
    let answer = async |client: &mut AgentClient<Channel>,
                        device: Option<String>,
                        accept: bool|
           -> anyhow::Result<(String, String)> {
        // Accepting right after the other PC asked: give its request a
        // moment to arrive.
        let deadline = std::time::Instant::now() + PAIR_ARRIVAL_WAIT;
        let mut said = false;
        let asking: Vec<Pairing> = loop {
            let list = client
                .list_pairings(ListPairingsRequest {})
                .await
                .map_err(status)?
                .into_inner();
            let asking: Vec<Pairing> = list
                .pairings
                .into_iter()
                .filter(|p| p.incoming && p.state == PairingState::PairingWaiting as i32)
                .collect();
            if !asking.is_empty() || !accept || std::time::Instant::now() >= deadline {
                break asking;
            }
            if !said {
                eprintln!(
                    "no PC asks to pair yet; waiting up to {} s (run `gannet trust add` on the other PC)",
                    PAIR_ARRIVAL_WAIT.as_secs()
                );
                said = true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        };
        let p = match (&device, asking.as_slice()) {
            (_, []) => {
                anyhow::bail!("no PC asks to pair (run `gannet trust add` on the other PC first)")
            }
            (None, [one]) => one,
            (None, _) => anyhow::bail!("more than one PC asks to pair; say which"),
            (Some(q), all) => pick(all, q, "PC asking to pair", |p| {
                (&p.name, &p.words, &p.fingerprint)
            })?,
        };
        client
            .answer_pairing(PairingAnswer {
                fingerprint: p.fingerprint.clone(),
                accept,
            })
            .await
            .map_err(status)?;
        Ok((p.name.clone(), spaced_code(&p.code)))
    };
    match change {
        None => {
            let trusted = client
                .list_trusted(ListTrustedRequest {})
                .await
                .map_err(status)?
                .into_inner();
            let pairings = client
                .list_pairings(ListPairingsRequest {})
                .await
                .map_err(status)?
                .into_inner();
            print!("{}", format_trust(&trusted, &pairings));
        }
        Some(TrustCmd::Add { device }) => return pair(client, &device).await,
        Some(TrustCmd::Accept { device }) => {
            let (name, code) = answer(client, device, true).await?;
            println!("paired with code {code}: this PC and {name} trust each other");
        }
        Some(TrustCmd::Decline { device }) => {
            let (name, _) = answer(client, device, false).await?;
            println!("declined {name}");
        }
        Some(TrustCmd::Ask { device, off }) => {
            let trusted = client
                .list_trusted(ListTrustedRequest {})
                .await
                .map_err(status)?
                .into_inner()
                .devices;
            let d = pick(&trusted, &device, "trusted PC", |d| {
                (&d.name, &d.words, &d.fingerprint)
            })?;
            client
                .set_trusted_ask(gannet_api::v1::TrustedAsk {
                    fingerprint: d.fingerprint.clone(),
                    ask: !off,
                })
                .await
                .map_err(status)?;
            if off {
                println!("what {} sends now lands without asking", d.name);
            } else {
                println!("this PC now asks before taking what {} sends", d.name);
            }
        }
        Some(TrustCmd::Remove { device }) => {
            let trusted = client
                .list_trusted(ListTrustedRequest {})
                .await
                .map_err(status)?
                .into_inner()
                .devices;
            let d = pick(&trusted, &device, "trusted PC", |d| {
                (&d.name, &d.words, &d.fingerprint)
            })?;
            client
                .untrust(DeviceRef {
                    fingerprint: d.fingerprint.clone(),
                })
                .await
                .map_err(status)?;
            println!("this PC no longer trusts {}", d.name);
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `gannet offers` output.
fn format_drops(list: &DropList) -> String {
    let mut out = String::new();
    let what = |item: &str, dir: bool, files: u64, bytes: u64| {
        let kind = if dir { "/" } else { "" };
        if files == 0 {
            format!("{item}{kind}")
        } else {
            let s = if files == 1 { "" } else { "s" };
            format!("{item}{kind} ({files} file{s}, {})", human_bytes(bytes))
        }
    };
    if list.offers.is_empty() && list.sent.is_empty() {
        out += "no offers, nothing sent\n";
    }
    for o in &list.offers {
        let state = match OfferState::try_from(o.state).unwrap_or(OfferState::Unspecified) {
            OfferState::OfferWaiting if o.dest.is_empty() => {
                "waiting: `gannet accept --dest DIR` or `gannet decline`".to_string()
            }
            OfferState::OfferWaiting => format!("waiting: `gannet accept` puts it in {}", o.dest),
            OfferState::OfferAccepted => format!("accepted, job {} into {}", o.job, o.dest),
            OfferState::OfferDeclined => "declined".to_string(),
            OfferState::Unspecified => String::new(),
        };
        let trusted = if o.trusted { ", trusted" } else { "" };
        let state = if o.error.is_empty() {
            state
        } else {
            format!("{state}\n     the last try failed: {}", o.error)
        };
        out += &format!(
            "{:>3}  from {}{trusted}: {}  {state}\n",
            o.id,
            o.name,
            what(&o.item, o.dir, o.files, o.bytes)
        );
    }
    for d in &list.sent {
        let state = match DropState::try_from(d.state).unwrap_or(DropState::Unspecified) {
            DropState::DropPreparing => "counting files".to_string(),
            DropState::DropOffered => "offered, not accepted yet".to_string(),
            DropState::DropCopying => "being copied".to_string(),
            DropState::DropDone => "copied".to_string(),
            DropState::DropDeclined => "declined".to_string(),
            DropState::DropFailed => format!("failed: {}", d.detail),
            DropState::DropCancelled => "taken back".to_string(),
            DropState::DropExpired => "expired (not copied within a day)".to_string(),
            DropState::Unspecified => String::new(),
        };
        out += &format!(
            "sent to {}: {}  {state}\n",
            d.device_name,
            what(&d.item, d.dir, d.files, d.bytes)
        );
    }
    out
}

/// The offer `query` names (number or sender), or the only waiting one.
fn pick_offer<'a>(
    offers: &'a [IncomingOffer],
    query: Option<&str>,
) -> anyhow::Result<&'a IncomingOffer> {
    let waiting: Vec<&IncomingOffer> = offers
        .iter()
        .filter(|o| o.state == OfferState::OfferWaiting as i32)
        .collect();
    match query {
        None => match waiting.as_slice() {
            [one] => Ok(one),
            [] => anyhow::bail!("no offers waiting"),
            _ => anyhow::bail!("more than one offer is waiting; say which (`gannet offers`)"),
        },
        Some(q) => {
            if let Ok(id) = q.parse::<u64>() {
                return waiting
                    .into_iter()
                    .find(|o| o.id == id)
                    .ok_or_else(|| anyhow::anyhow!("no offer {id} waiting"));
            }
            let found: Vec<&IncomingOffer> = waiting
                .into_iter()
                .filter(|o| names_device(q, &o.name, &o.words, &o.fingerprint))
                .collect();
            match found.as_slice() {
                [one] => Ok(one),
                [] => anyhow::bail!("no offer waiting from {q:?}"),
                _ => anyhow::bail!("more than one offer from {q:?}; use its number"),
            }
        }
    }
}

/// `gannet send`: offer `path` to each PC and wait until each offer is
/// made (or fails).
async fn send(
    client: &mut AgentClient<Channel>,
    path: PathBuf,
    to: Vec<String>,
) -> anyhow::Result<ExitCode> {
    let status = |s: gannet_api::tonic::Status| anyhow::anyhow!(gannet_api::status_text(&s));
    let path = std::fs::canonicalize(&path).with_context(|| format!("{}", path.display()))?;
    let path = path.display().to_string();
    let path = path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned();
    let devices = client
        .list_devices(ListDevicesRequest { look: true })
        .await
        .map_err(status)?
        .into_inner()
        .devices;
    let mut tokens = Vec::new();
    for device in &to {
        let (address, fingerprint) = match pick(&devices, device, "nearby PC", |d| {
            (&d.name, &d.words, &d.fingerprint)
        }) {
            Ok(d) => (
                d.addresses
                    .first()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("{} has no address", d.name))?,
                d.fingerprint.clone(),
            ),
            Err(_) if device.contains(':') => (device.clone(), String::new()),
            Err(e) => return Err(e),
        };
        let sent = client
            .send_drop(SendDropRequest {
                path: path.clone(),
                address,
                fingerprint,
                filter: None,
            })
            .await
            .map_err(status)?
            .into_inner();
        tokens.push((sent.token, device.clone()));
    }
    let mut failed = false;
    for (token, device) in tokens {
        loop {
            let list = client
                .list_drops(ListDropsRequest {})
                .await
                .map_err(status)?
                .into_inner();
            let Some(d) = list.sent.into_iter().find(|d| d.token == token) else {
                anyhow::bail!("the drop went away");
            };
            match DropState::try_from(d.state).unwrap_or(DropState::Unspecified) {
                DropState::DropPreparing => {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                DropState::DropFailed => {
                    eprintln!("not sent to {device}: {}", d.detail);
                    failed = true;
                    break;
                }
                _ => {
                    let s = if d.files == 1 { "" } else { "s" };
                    println!(
                        "offered {} ({} file{s}, {}) to {}; it is copied once they accept (`gannet offers` shows how it goes)",
                        d.item,
                        d.files,
                        human_bytes(d.bytes),
                        d.device_name
                    );
                    break;
                }
            }
        }
    }
    Ok(if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

/// `gannet nearby` output.
fn format_devices(list: &DeviceList) -> String {
    let mut out = String::new();
    if !list.discovery_error.is_empty() {
        out += &format!("not looking on the network: {}\n", list.discovery_error);
    }
    if list.devices.is_empty() {
        out += "no other PCs found";
        out += if list.discovery_error.is_empty() {
            " (only PCs on this subnet that listen are found; add others with `gannet nearby add host:port`)\n"
        } else {
            "\n"
        };
    }
    for d in &list.devices {
        let code = gannet_api::identity::parse_fingerprint(&d.fingerprint)
            .map(|fp| gannet_api::identity::short_code(&fp));
        let who = match (&code, d.words == d.name || d.words.is_empty()) {
            (Some(code), true) => format!("{} ({code})", d.name),
            (Some(code), false) => format!("{} ({}, {code})", d.name, d.words),
            (None, _) => d.name.clone(),
        };
        let how = match (d.discovered, d.answers, d.added) {
            (true, _, true) => "found, added",
            (true, _, false) => "found",
            (false, true, true) => "answers, added",
            (false, true, false) => "answers",
            (false, false, _) => "added, not seen",
        };
        let how = if d.trusted {
            format!("{how}, trusted")
        } else {
            how.to_owned()
        };
        let os = if d.os.is_empty() {
            String::new()
        } else {
            format!("  {}", d.os)
        };
        out += &format!("{who}  [{how}]{os}  {}\n", d.addresses.join(" "));
    }
    out
}

async fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    let endpoint = cli.api.map_or_else(Endpoint::default_for_user, Endpoint);
    // These two also have an answer when no agent runs.
    #[cfg(windows)]
    if let Cmd::AgentBusy { agent } = &cli.cmd {
        return Ok(match agent_busy::reason(agent, &endpoint).await? {
            Some(why) => {
                println!("{why}");
                ExitCode::from(agent_busy::BUSY)
            }
            None => ExitCode::SUCCESS,
        });
    }
    #[cfg(windows)]
    if let Cmd::StopAgent { agent } = &cli.cmd {
        agent_busy::stop(agent)
            .with_context(|| format!("cannot stop the agent {}", agent.display()))?;
        return Ok(ExitCode::SUCCESS);
    }
    let mut client = match gannet_api::connect(&endpoint).await {
        Ok(c) => c,
        Err(e) if gannet_api::is_access_denied(&e) => anyhow::bail!(gannet_api::ACCESS_DENIED),
        Err(e) => {
            return Err(anyhow::Error::new(e).context(format!(
                "cannot reach the gannet agent at {endpoint}; is it running?"
            )));
        }
    };

    match cli.cmd {
        #[cfg(windows)]
        Cmd::AgentBusy { .. } | Cmd::StopAgent { .. } => unreachable!("answered above"),
        Cmd::Copy { args, detach } => {
            let spec = args.spec()?;
            let mut ids = Vec::new();
            for request in spec.requests() {
                let what = if !request.local_sources.is_empty() {
                    request.local_sources.join(", ")
                } else if request.local_source.is_empty() {
                    spec.src.clone()
                } else {
                    request.local_source.clone()
                };
                let started = client
                    .submit_job(request)
                    .await
                    .map_err(|s| anyhow::anyhow!(gannet_api::status_text(&s)))?
                    .into_inner();
                let dests = std::iter::once(&spec.dest).chain(&spec.more_dests);
                let started_ids = std::iter::once(started.id).chain(started.more);
                let before = ids.len();
                for (id, dest) in started_ids.zip(dests) {
                    if detach {
                        println!("{id}");
                    } else {
                        eprintln!("job {id}: {what} -> {}", dest.display());
                    }
                    ids.push(id);
                }
                anyhow::ensure!(
                    ids.len() - before > spec.more_dests.len(),
                    "the agent is older than this program and copies to {} only; restart it to \
                     copy to several targets",
                    spec.dest.display()
                );
            }
            if detach {
                return Ok(ExitCode::SUCCESS);
            }
            // One after another; the worst result is the exit code.
            let mut code = ExitCode::SUCCESS;
            let several = ids.len() > 1;
            for id in ids {
                if several {
                    eprintln!("job {id}:");
                }
                let c = watch(&mut client, id).await?;
                if c != ExitCode::SUCCESS {
                    code = c;
                }
            }
            Ok(code)
        }
        Cmd::Watch { id } => watch(&mut client, id).await,
        Cmd::Jobs => {
            let jobs = client
                .list_jobs(ListJobsRequest {})
                .await?
                .into_inner()
                .jobs;
            if jobs.is_empty() {
                println!("no jobs");
            }
            for j in jobs {
                println!(
                    "{:>4}  {:<9}  {} {} -> {}  ({})",
                    j.id,
                    state_name(&j),
                    j.from,
                    j.source,
                    j.dest,
                    progress_line(&j)
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Resolve {
            id,
            overwrite,
            skip,
            rename: _,
            paths,
            detach,
        } => {
            let decision = match (overwrite, skip) {
                (true, _) => ApiConflict::Overwrite,
                (_, true) => ApiConflict::Skip,
                _ => ApiConflict::Rename,
            };
            let new = client
                .resolve_conflicts(ResolveConflictsRequest {
                    job: id,
                    decision: decision as i32,
                    paths,
                })
                .await?
                .into_inner()
                .id;
            if detach {
                println!("{new}");
                return Ok(ExitCode::SUCCESS);
            }
            eprintln!("job {new}: job {id} again with the decisions");
            watch(&mut client, new).await
        }
        Cmd::Nearby { change } => {
            let list = match change {
                None => client.list_devices(ListDevicesRequest { look: true }).await,
                Some(NearbyCmd::Add { address }) => {
                    match client.add_device(DeviceAddress { address }).await {
                        Ok(_) => client.list_devices(ListDevicesRequest { look: true }).await,
                        Err(e) => Err(e),
                    }
                }
                Some(NearbyCmd::Remove { address }) => {
                    client.remove_device(DeviceAddress { address }).await
                }
            }
            .map_err(|s| anyhow::anyhow!(gannet_api::status_text(&s)))?
            .into_inner();
            print!("{}", format_devices(&list));
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Trust { change } => trust(&mut client, change).await,
        Cmd::Send { path, to } => send(&mut client, path, to).await,
        Cmd::Offers => {
            let list = client
                .list_drops(ListDropsRequest {})
                .await
                .map_err(|s| anyhow::anyhow!(gannet_api::status_text(&s)))?
                .into_inner();
            print!("{}", format_drops(&list));
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Accept {
            offer,
            dest,
            detach,
        } => {
            let status =
                |s: gannet_api::tonic::Status| anyhow::anyhow!(gannet_api::status_text(&s));
            let list = client
                .list_drops(ListDropsRequest {})
                .await
                .map_err(status)?
                .into_inner();
            let o = pick_offer(&list.offers, offer.as_deref())?;
            let dest = match dest {
                Some(d) => std::path::absolute(&d)
                    .with_context(|| d.display().to_string())?
                    .display()
                    .to_string(),
                None => String::new(),
            };
            let id = client
                .accept_offer(AcceptOfferRequest { id: o.id, dest })
                .await
                .map_err(status)?
                .into_inner()
                .id;
            if detach {
                println!("{id}");
                return Ok(ExitCode::SUCCESS);
            }
            eprintln!("job {id}: {} from {}", o.item, o.name);
            watch(&mut client, id).await
        }
        Cmd::Decline { offer } => {
            let status =
                |s: gannet_api::tonic::Status| anyhow::anyhow!(gannet_api::status_text(&s));
            let list = client
                .list_drops(ListDropsRequest {})
                .await
                .map_err(status)?
                .into_inner();
            let o = pick_offer(&list.offers, offer.as_deref())?;
            client
                .decline_offer(OfferRef { id: o.id })
                .await
                .map_err(status)?;
            println!("declined {} from {}", o.item, o.name);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Unsend { what } => {
            let status =
                |s: gannet_api::tonic::Status| anyhow::anyhow!(gannet_api::status_text(&s));
            let list = client
                .list_drops(ListDropsRequest {})
                .await
                .map_err(status)?
                .into_inner();
            let live = |d: &&gannet_api::v1::SentDrop| {
                matches!(
                    DropState::try_from(d.state),
                    Ok(DropState::DropPreparing | DropState::DropOffered | DropState::DropCopying)
                )
            };
            let found: Vec<_> = list
                .sent
                .iter()
                .filter(live)
                .filter(|d| d.item == what || (what.len() >= 4 && d.token.starts_with(&what)))
                .collect();
            let d = match found.as_slice() {
                [one] => one,
                [] => anyhow::bail!("nothing sent called {what:?} is still offered"),
                _ => anyhow::bail!("{what:?} was sent more than once; use the start of its token"),
            };
            client
                .cancel_drop(DropRef {
                    token: d.token.clone(),
                })
                .await
                .map_err(status)?;
            println!("took back {} (sent to {})", d.item, d.device_name);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Info => {
            let i = client
                .get_agent_info(GetAgentInfoRequest {})
                .await?
                .into_inner();
            print!("{}", format_info(&i));
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Ls { from, path } => {
            match path {
                None => {
                    let names = client
                        .list_peer_exports(PeerRef {
                            from,
                            ..Default::default()
                        })
                        .await
                        .map_err(|s| anyhow::anyhow!(gannet_api::status_text(&s)))?
                        .into_inner()
                        .names;
                    if names.is_empty() {
                        println!("the sender exports nothing");
                    }
                    for n in names {
                        println!("{n}/");
                    }
                }
                Some(path) => {
                    let (root, path) = gannet_api::copy::split_src(&path);
                    let dir = client
                        .list_peer_dir(PeerDirRequest {
                            from,
                            root,
                            path,
                            ..Default::default()
                        })
                        .await
                        .map_err(|s| anyhow::anyhow!(gannet_api::status_text(&s)))?
                        .into_inner();
                    print!("{}", format_listing(&dir));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Report { id } => {
            let r = client.get_job_report(JobRef { id }).await?.into_inner();
            println!("{}", r.json.trim_end());
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Checksums { id, format, out } => checksums(&mut client, id, format, out).await,
        Cmd::Check {
            manifest,
            dir,
            detach,
        } => check(&mut client, manifest, dir, detach).await,
        Cmd::Cancel { id } => {
            client.cancel_job(JobRef { id }).await?;
            println!("cancel requested for job {id}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::LeaveOut { id } => {
            let left = client.leave_out_target(JobRef { id }).await?.into_inner();
            if left.waits {
                println!("left out; the originals stay until the other targets have their copies");
            } else {
                println!(
                    "moved: {} originals deleted, {} left in place",
                    left.moved,
                    left.not_moved.len()
                );
            }
            for f in &left.not_moved {
                println!("NOT MOVED {}: {}", f.path, f.reason);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Pause { id } => {
            client.pause_job(JobRef { id }).await?;
            println!("pause requested for job {id}; continue with: gannet resume {id}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Resume { ids, detach } => {
            let new = match ids[..] {
                [id] => vec![client.resume_job(JobRef { id }).await?.into_inner().id],
                _ => {
                    let ids = ids.clone();
                    client.resume_jobs(JobRefs { ids }).await?.into_inner().ids
                }
            };
            for (new, id) in new.iter().zip(&ids) {
                if detach {
                    println!("{new}");
                } else {
                    eprintln!("job {new}: job {id} resumed");
                }
            }
            if detach {
                return Ok(ExitCode::SUCCESS);
            }
            // One after another; the worst result is the exit code.
            let mut code = ExitCode::SUCCESS;
            for id in new {
                let c = watch(&mut client, id).await?;
                if c != ExitCode::SUCCESS {
                    code = c;
                }
            }
            Ok(code)
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("gannet: {e:#}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gannet_api::copy::ConflictPolicy;

    #[test]
    fn a_check_is_only_good_if_nothing_is_wrong() {
        let mut c = CheckResult {
            ok: 1200,
            unlisted: 3,
            ..Default::default()
        };
        assert!(all_good(&c));
        assert_eq!(check_counts(&c), "1,200 OK");
        c.not_checked = 1;
        assert!(!all_good(&c));
        (c.changed, c.missing) = (2, 1);
        let text = "1,200 OK, 2 changed, 1 missing, 1 not checked";
        assert_eq!(check_counts(&c), text);
        let s = JobStatus {
            state: JobState::Done as i32,
            check: Some(c),
            ..Default::default()
        };
        assert_eq!(progress_line(&s), text);
        assert!(!all_good(&CheckResult::default()), "nothing was checked");
    }

    #[test]
    fn saved_checksums_say_what_is_missing() {
        let mut s = SavedChecksums {
            path: "/a/Reel.xxh128".into(),
            base: "/a".into(),
            files: 1200,
            ..Default::default()
        };
        let (out, err) = format_saved(&s);
        assert_eq!(
            out,
            "/a/Reel.xxh128: 1,200 files\npaths in it start from /a\n"
        );
        assert_eq!(err, "");
        s.files_read = 3;
        s.left_out = 2;
        s.left_out_files = vec![gannet_api::v1::FailedFile {
            path: "x.mov".into(),
            reason: "has changed since the transfer".into(),
        }];
        let (out, err) = format_saved(&s);
        assert!(out.contains("3 of them read now"), "{out}");
        assert_eq!(
            err,
            "not in the list: 2 files\n  x.mov: has changed since the transfer\n  and 1 more\n"
        );
    }

    #[test]
    fn a_dropped_agent_reads_as_a_plain_message() {
        let e = gannet_api::tonic::Status::unknown(
            "h2 protocol error: error reading a body from connection\nBrokenPipe",
        );
        let m = lost_agent(7, Some(&e));
        assert!(m.starts_with("lost the connection to the gannet agent while following job 7."));
        assert!(m.contains("run the same copy to resume"));
        assert!(m.contains("`gannet watch 7`"));
        assert!(m.ends_with("(detail: h2 protocol error: error reading a body from connection)"));
        assert!(!m.contains("BrokenPipe"));
        assert!(!lost_agent(7, None).contains("detail"));
    }

    #[test]
    fn rate_ignores_bytes_skipped_on_resume() {
        let s = JobStatus {
            files_total: 10,
            files_done: 6,
            bytes_total: 10_000_000_000,
            bytes_done: 6_000_000_000,
            bytes_skipped: 5_000_000_000,
            elapsed_ms: 1000,
            streams: 2,
            ..Default::default()
        };
        let line = progress_line(&s);
        assert!(line.contains("1.0 GB/s"), "{line}");
    }

    #[test]
    fn info_lists_exports_and_listen() {
        use gannet_api::v1::Export;
        let i = AgentInfo {
            version: "0.1.0".into(),
            protocol_version: 5,
            hostname: "PC1".into(),
            listen: String::new(),
            exports: vec![
                Export {
                    name: "scans".into(),
                    path: "E:/scans".into(),
                    ..Default::default()
                },
                Export {
                    name: "grades".into(),
                    path: "E:/grades".into(),
                    audience: gannet_api::v1::ExportAudience::ExportTrusted as i32,
                    ..Default::default()
                },
            ],
            uptime_ms: 3_725_000,
            ..Default::default()
        };
        let text = format_info(&i);
        assert!(
            text.starts_with("gannet agent 0.1.0 (protocol 5) on PC1"),
            "{text}"
        );
        assert!(text.contains("listening: no (receive only)"), "{text}");
        assert!(text.contains("  scans = E:/scans\n"), "{text}");
        assert!(
            text.contains("  grades = E:/grades  (trusted PCs only)"),
            "{text}"
        );
        assert!(text.contains("uptime:    1h 02m 05s"), "{text}");
        assert!(!text.contains("this PC:"), "no identity: {text}");
        let named = AgentInfo {
            device_name: "Scanner room".into(),
            device_words: "Able Cherry".into(),
            fingerprint: format!("0013{}", "7f3a".repeat(15)),
            ..i.clone()
        };
        let text = format_info(&named);
        assert!(
            text.contains("this PC:   Scanner room (Able Cherry, 7f3a)"),
            "{text}"
        );
        assert!(!text.contains("encrypts:"), "{text}");
        let text = format_info(&AgentInfo {
            encrypt: true,
            ..named
        });
        assert!(text.contains("encrypts:  yes"), "{text}");
        let none = format_info(&AgentInfo::default());
        assert!(none.contains("exports:   none"), "{none}");
        assert!(Cli::try_parse_from(["gannet", "report", "3"]).is_ok());
        assert!(Cli::try_parse_from(["gannet", "info"]).is_ok());
        assert!(Cli::try_parse_from(["gannet", "nearby"]).is_ok());
        assert!(Cli::try_parse_from(["gannet", "nearby", "add", "pc2:7700"]).is_ok());
        let list = DeviceList {
            devices: vec![
                gannet_api::v1::Device {
                    name: "Scanner room".into(),
                    words: "Able Cherry".into(),
                    fingerprint: format!("0013{}", "7f3a".repeat(15)),
                    addresses: vec!["10.0.0.5:7700".into()],
                    os: "windows".into(),
                    discovered: true,
                    ..Default::default()
                },
                gannet_api::v1::Device {
                    name: "pc2:7700".into(),
                    addresses: vec!["pc2:7700".into()],
                    added: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let text = format_devices(&list);
        assert!(
            text.contains("Scanner room (Able Cherry, 7f3a)  [found]  windows  10.0.0.5:7700"),
            "{text}"
        );
        assert!(
            text.contains("pc2:7700  [added, not seen]  pc2:7700"),
            "{text}"
        );
    }

    #[test]
    fn trust_names_devices_and_shows_requests_and_trusted_pcs() {
        assert!(Cli::try_parse_from(["gannet", "trust"]).is_ok());
        assert!(Cli::try_parse_from(["gannet", "trust", "add", "Scanner room"]).is_ok());
        assert!(Cli::try_parse_from(["gannet", "trust", "accept"]).is_ok());
        assert!(Cli::try_parse_from(["gannet", "trust", "remove", "7f3a"]).is_ok());

        let fp = format!("0013{}", "7f3a".repeat(15));
        for q in ["scanner room", "Able Cherry", "7f3a", "0013", &fp] {
            assert!(names_device(q, "Scanner room", "Able Cherry", &fp), "{q}");
        }
        assert!(!names_device("00", "Scanner room", "Able Cherry", &fp));
        assert!(!names_device(
            "Edit bay",
            "Scanner room",
            "Able Cherry",
            &fp
        ));

        let trusted = TrustedList {
            devices: vec![gannet_api::v1::TrustedDevice {
                fingerprint: fp.clone(),
                name: "Scanner room".into(),
                words: "Able Cherry".into(),
                since_unix: 1,
                ask_before_receiving: true,
                last_seen_unix: 0,
            }],
        };
        let pairings = PairingList {
            pairings: vec![Pairing {
                incoming: true,
                name: "Edit bay".into(),
                code: "042917".into(),
                state: PairingState::PairingWaiting as i32,
                ..Default::default()
            }],
        };
        let text = format_trust(&trusted, &pairings);
        assert!(
            text.starts_with("Edit bay asks to pair, code 042 917"),
            "{text}"
        );
        assert!(
            text.contains("Scanner room (Able Cherry, 7f3a)  trusted, asks before receiving"),
            "{text}"
        );
        let empty = format_trust(&TrustedList::default(), &PairingList::default());
        assert!(empty.contains("no trusted PCs"), "{empty}");
    }

    #[test]
    fn offers_and_sent_drops_read_plainly() {
        assert!(Cli::try_parse_from(["gannet", "send", "x", "--to", "Edit bay"]).is_ok());
        assert!(Cli::try_parse_from(["gannet", "send", "x"]).is_err());
        assert!(Cli::try_parse_from(["gannet", "accept", "3", "--dest", "D:/in"]).is_ok());
        assert!(Cli::try_parse_from(["gannet", "decline"]).is_ok());
        let list = DropList {
            offers: vec![
                IncomingOffer {
                    id: 3,
                    name: "Edit bay".into(),
                    item: "reel1".into(),
                    dir: true,
                    files: 2,
                    bytes: 2_500_000,
                    state: OfferState::OfferWaiting as i32,
                    dest: "D:/in/Edit bay/reel1".into(),
                    ..Default::default()
                },
                IncomingOffer {
                    id: 2,
                    name: "Scanner room".into(),
                    item: "notes.txt".into(),
                    files: 1,
                    bytes: 3,
                    state: OfferState::OfferAccepted as i32,
                    job: 7,
                    dest: "D:/in/Scanner room".into(),
                    trusted: true,
                    ..Default::default()
                },
            ],
            sent: vec![gannet_api::v1::SentDrop {
                item: "grade".into(),
                dir: true,
                files: 1,
                bytes: 10,
                device_name: "PC2".into(),
                state: DropState::DropFailed as i32,
                detail: "the other PC refused the offer".into(),
                ..Default::default()
            }],
        };
        let text = format_drops(&list);
        assert!(
            text.contains("  3  from Edit bay: reel1/ (2 files, 2.5 MB)  waiting: `gannet accept` puts it in D:/in/Edit bay/reel1"),
            "{text}"
        );
        assert!(
            text.contains(
                "  2  from Scanner room, trusted: notes.txt (1 file, 3 B)  accepted, job 7"
            ),
            "{text}"
        );
        assert!(
            text.contains("sent to PC2: grade/ (1 file, 10 B)  failed: the other PC refused"),
            "{text}"
        );
        assert!(pick_offer(&list.offers, None).unwrap().id == 3);
        assert!(pick_offer(&list.offers, Some("edit bay")).unwrap().id == 3);
        assert!(
            pick_offer(&list.offers, Some("2")).is_err(),
            "already accepted"
        );
    }

    #[test]
    fn listings_mark_folders_and_sizes() {
        use gannet_api::v1::PeerDirEntry;
        let dir = PeerDir {
            entries: vec![
                PeerDirEntry {
                    name: "reel1".into(),
                    dir: true,
                    ..Default::default()
                },
                PeerDirEntry {
                    name: "a.dpx".into(),
                    size: 12_500_000,
                    ..Default::default()
                },
            ],
            truncated: true,
        };
        assert_eq!(
            format_listing(&dir),
            "            reel1/\n   12.5 MB  a.dpx\n(only the first 2 entries)\n"
        );
        assert!(Cli::try_parse_from(["gannet", "ls", "--from", "h:1"]).is_ok());
        assert!(Cli::try_parse_from(["gannet", "ls", "--from", "h", "scans"]).is_err());
    }

    #[test]
    fn bytes_are_human() {
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(12_500_000), "12.5 MB");
        assert_eq!(human_bytes(10_000_000_000_000), "10.0 TB");
    }

    #[test]
    fn cli_parses() {
        let c = Cli::try_parse_from([
            "gannet",
            "copy",
            "--from",
            "h:7700",
            "--src",
            "scans/r1",
            "--dest",
            "D:/x",
            "--streams",
            "8",
        ])
        .unwrap();
        assert!(matches!(c.cmd, Cmd::Copy { ref args, .. } if args.streams == Some(8)));
        assert!(Cli::try_parse_from(["gannet", "copy", "--src", "a"]).is_err());
    }

    /// --move moves files on this PC; it is refused for a copy from
    /// another PC, and reaches each local request.
    #[test]
    fn move_is_for_files_on_this_pc() {
        let args = |extra: &[&str]| -> CopyArgs {
            let mut a = vec!["gannet", "copy", "--dest", "/d", "--move"];
            a.extend_from_slice(extra);
            match Cli::try_parse_from(a).unwrap().cmd {
                Cmd::Copy { args, .. } => *args,
                _ => unreachable!(),
            }
        };
        let e = args(&["--from", "h:1", "--src", "s"]).spec().unwrap_err();
        assert!(e.to_string().contains("--move"), "{e}");
        let spec = args(&["/a/reel1", "/a/take.mov"]).spec().unwrap();
        assert!(spec.requests().iter().all(|r| r.r#move));
    }

    #[test]
    fn resolve_flags() {
        let c = Cli::try_parse_from(["gannet", "resolve", "4", "--rename", "--path", "r/a.dpx"])
            .unwrap();
        assert!(matches!(
            c.cmd,
            Cmd::Resolve {
                id: 4,
                rename: true,
                overwrite: false,
                ref paths,
                ..
            } if paths == &["r/a.dpx"]
        ));
        assert!(
            Cli::try_parse_from(["gannet", "resolve", "4"]).is_err(),
            "a decision is required"
        );
        assert!(Cli::try_parse_from(["gannet", "resolve", "4", "--skip", "--rename"]).is_err());
    }

    #[test]
    fn filter_flags() {
        let base = [
            "gannet", "copy", "--from", "h:1", "--src", "s", "--dest", "/d",
        ];
        let parse = |extra: &[&str]| gannet_cli::parse_copy(base.iter().chain(extra));
        assert_eq!(parse(&[]).unwrap().request().filter, None);
        let f = parse(&[
            "--include",
            "*.dpx",
            "--include",
            "reel1/**",
            "--exclude",
            "*_old*",
            "--frames",
            "100-",
            "--min-size",
            "1M",
            "--newer-than",
            "1970-01-02",
        ])
        .unwrap()
        .request()
        .filter
        .unwrap();
        assert_eq!(f.include, ["*.dpx", "reel1/**"]);
        assert_eq!(f.exclude, ["*_old*"]);
        assert_eq!((f.frame_first, f.frame_last), (Some(100), Some(u64::MAX)));
        assert_eq!(f.min_size, Some(1_000_000));
        assert_eq!(f.newer_than, Some(86_400_000_000_000));
        assert!(parse(&["--include", "f_[0-9.dpx"]).is_err());
        assert!(parse(&["--frames", "9-1"]).is_err());
        assert!(parse(&["--min-size", "10Q"]).is_err());
        assert!(parse(&["--older-than", "last week"]).is_err());
        assert!(parse(&["--streams", "0"]).is_err());
        assert!(parse(&["--streams", "auto"]).is_err());
        let policy = |p| parse(&["--on-conflict", p]).map(|s| s.on_conflict);
        assert_eq!(policy("rename").unwrap(), ConflictPolicy::Rename);
        assert!(policy("maybe").is_err());
        assert_eq!(
            parse(&[]).unwrap().on_conflict,
            ConflictPolicy::SkipIdentical
        );
        // A local copy: sources instead of --from/--src, one job for
        // all of them.
        let local =
            gannet_cli::parse_copy(["gannet", "copy", "/a/reel1", "/a/x.mov", "--dest", "/d"])
                .unwrap();
        let reqs = local.requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].local_sources.len(), 2);
        assert!(reqs[0].local_sources[0].ends_with("reel1"));
        assert!(reqs[0].from.is_empty() && reqs[0].root.is_empty());
        assert!(gannet_cli::parse_copy(["gannet", "copy", "--dest", "/d"]).is_err());
        assert!(
            gannet_cli::parse_copy([
                "gannet", "copy", "/a", "--from", "h:1", "--src", "s", "--dest", "/d"
            ])
            .is_err()
        );
        // The sender address is checked before anything is sent.
        let bad_peer = [
            "gannet", "copy", "--from", "h", "--src", "s", "--dest", "/d",
        ];
        assert!(gannet_cli::parse_copy(bad_peer).is_err());
    }
}
