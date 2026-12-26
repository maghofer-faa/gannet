//! gannet agent: long-running daemon that acts as sender and/or receiver.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::Parser;
use gannet_agent::discovery::Discovery;
use gannet_agent::identity::Identity;
use gannet_agent::settings::{self, Settings};
use gannet_agent::{AgentService, default_state_dir};
use gannet_api::Endpoint;
use gannet_core::sender::{ReadMode, Sender, SenderConfig, is_network_path};

/// gannet agent: exports folders to receivers and runs copy jobs for local
/// clients (`gannet`).
#[derive(Debug, Parser)]
#[command(version, args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(flatten)]
    agent: Args,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Debug, clap::Subcommand)]
enum Cmd {
    /// Run as a Windows service: install, uninstall, start, stop, status.
    /// (On Linux, use the systemd unit; see docs/guide.md.)
    #[command(subcommand)]
    Service(service_cmd::ServiceCmd),
}

/// How the agent runs (the same for the console and the service).
#[derive(Debug, Clone, clap::Args)]
struct Args {
    /// Listen for receivers on this address (e.g. 0.0.0.0:7700). Overrides
    /// the settings file for this run. Without it (and without `listen` in
    /// the file) the agent only receives.
    #[arg(long)]
    listen: Option<String>,
    /// Export a folder as NAME=PATH (repeatable). Exports are read-only.
    /// When given, these replace the settings file's exports for this run.
    #[arg(long = "export", value_name = "NAME=PATH")]
    exports: Vec<String>,
    /// Settings file (default: settings.toml in the state directory).
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Local API endpoint (named pipe on Windows, Unix socket elsewhere).
    #[arg(long)]
    api: Option<PathBuf>,
    /// Where job journals are kept.
    #[arg(long)]
    state_dir: Option<PathBuf>,
    /// How exported files are read: `auto` reads network shares through the
    /// OS cache (so SMB/NFS read-ahead works) and local disks unbuffered.
    #[arg(long, value_enum, default_value_t = ReadModeArg::Auto)]
    read_mode: ReadModeArg,
    /// Size of each read from an exported file, in MiB. 16 measured best on
    /// 10GbE (1 stream 921 MB/s vs 721 with 4); costs 3 buffers per stream.
    #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u32).range(1..=64))]
    read_chunk_mib: u32,
}

impl Args {
    /// These options as command-line arguments again (for the service's
    /// command line).
    #[cfg_attr(not(windows), allow(dead_code))]
    fn to_argv(&self) -> Vec<std::ffi::OsString> {
        let mut v: Vec<std::ffi::OsString> = Vec::new();
        let mut push = |k: &str, val: std::ffi::OsString| {
            v.push(k.into());
            v.push(val);
        };
        if let Some(l) = &self.listen {
            push("--listen", l.into());
        }
        for e in &self.exports {
            push("--export", e.into());
        }
        if let Some(c) = &self.config {
            push("--config", c.into());
        }
        if let Some(a) = &self.api {
            push("--api", a.into());
        }
        if let Some(d) = &self.state_dir {
            push("--state-dir", d.into());
        }
        let mode = match self.read_mode {
            ReadModeArg::Auto => "auto",
            ReadModeArg::Direct => "direct",
            ReadModeArg::Buffered => "buffered",
        };
        push("--read-mode", mode.into());
        push("--read-chunk-mib", self.read_chunk_mib.to_string().into());
        v
    }
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum ReadModeArg {
    Auto,
    Direct,
    Buffered,
}

impl From<ReadModeArg> for ReadMode {
    fn from(m: ReadModeArg) -> Self {
        match m {
            ReadModeArg::Auto => ReadMode::Auto,
            ReadModeArg::Direct => ReadMode::Direct,
            ReadModeArg::Buffered => ReadMode::Buffered,
        }
    }
}

fn parse_exports(list: &[String]) -> anyhow::Result<HashMap<String, PathBuf>> {
    let mut out = HashMap::new();
    for e in list {
        let Some((name, path)) = e.split_once('=') else {
            bail!("--export {e:?}: expected NAME=PATH");
        };
        if name.is_empty() || name.contains(['/', '\\']) {
            bail!("--export {e:?}: invalid name");
        }
        let path = std::fs::canonicalize(path).with_context(|| format!("export {name}: {path}"))?;
        if out.insert(name.to_string(), path).is_some() {
            bail!("export {name} given twice");
        }
    }
    Ok(out)
}

mod service_cmd;

/// Started from an AppImage's window, the agent runs from a copy outside,
/// and must not keep the AppImage mounted for as long as it runs.
#[cfg(target_os = "linux")]
fn let_go_of_appimage() {
    // `gannet.AppImage agent` runs the one inside, which needs it.
    let inside = std::env::var_os("APPDIR")
        .and_then(|dir| std::fs::canonicalize(dir).ok())
        .is_some_and(|dir| std::env::current_exe().is_ok_and(|exe| exe.starts_with(dir)));
    if !inside && let Err(e) = gannet_sys::inherited::close() {
        eprintln!("gannet-agent: {e}");
    }
}

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    let_go_of_appimage();
    let cli = Cli::parse();
    let result = match cli.cmd {
        None => run_console(cli.agent),
        Some(Cmd::Service(cmd)) => service_cmd::run(cmd),
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("gannet-agent: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// In a console: until Ctrl+C.
fn run_console(args: Args) -> anyhow::Result<()> {
    tokio::runtime::Runtime::new()?.block_on(run_agent(
        args,
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
        gannet_agent::ErrorSink::default(),
        None,
    ))
}

/// How long stopping waits for running jobs to wind down.
const STOP_JOBS_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Run the agent until `shutdown` resolves or a client asks it to stop, then
/// stop its jobs so the next start can continue them. `service`: the Windows
/// service name and its log file, when the service control manager runs the
/// agent.
async fn run_agent(
    args: Args,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    on_error: gannet_agent::ErrorSink,
    service: Option<(String, PathBuf)>,
) -> anyhow::Result<()> {
    let state_dir = args.state_dir.clone().unwrap_or_else(default_state_dir);
    let settings_path = args
        .config
        .clone()
        .unwrap_or_else(|| state_dir.join(settings::FILE_NAME));
    let file = Settings::load(&settings_path)?;
    // Who this PC is: made on the first start, kept in the state folder.
    let identity = std::sync::Arc::new(Identity::load_or_create(&state_dir)?);
    eprintln!(
        "this PC is {} ({}), fingerprint {}",
        file.name.clone().unwrap_or_else(|| identity.words()),
        identity.short_code(),
        identity.fingerprint_hex()
    );

    // The command line wins over the file for this run, without changing it.
    let exports_from_cli = !args.exports.is_empty();
    let exports = if exports_from_cli {
        parse_exports(&args.exports)?
    } else {
        settings::resolve_exports(&file.exports)
            .with_context(|| format!("settings file {}", settings_path.display()))?
    };
    // Listen (be visible) on --listen, or on the file's address unless this
    // PC was made invisible.
    let listen = args
        .listen
        .clone()
        .or_else(|| file.listen.clone().filter(|_| file.visible != Some(false)));
    if listen.is_none() && exports_from_cli {
        bail!("--export needs --listen");
    }
    for (name, path) in &exports {
        let how = match args.read_mode {
            ReadModeArg::Direct => "unbuffered",
            ReadModeArg::Buffered => "buffered",
            ReadModeArg::Auto if is_network_path(path) => "buffered, network share",
            ReadModeArg::Auto => "unbuffered",
        };
        eprintln!("exporting {name} = {} ({how})", path.display());
    }
    // Trusted devices; requests to pair wait for this PC's user.
    let trust = gannet_agent::trust::Trust::load(&state_dir, Some(identity.signing_key()))?;
    if !trust.devices().is_empty() {
        eprintln!("trusts {} devices", trust.devices().len());
    }
    // Files and folders sent to and from other PCs.
    let drops = gannet_agent::drops::Drops::load(&state_dir, Some(identity.signing_key()));
    // The sender always exists, so this PC can be made visible at any time.
    let sender = Sender::new(SenderConfig {
        exports,
        read_mode: args.read_mode.into(),
        chunk: args.read_chunk_mib as usize * (1 << 20),
        key: Some(identity.signing_key()),
        pairing: Some(std::sync::Arc::new(gannet_agent::trust::PairingRequests(
            std::sync::Arc::clone(&trust),
        ))),
        drops: Some(std::sync::Arc::new(gannet_agent::drops::DropRequests(
            std::sync::Arc::clone(&drops),
        ))),
        encrypt: file.encrypt,
        ..Default::default()
    });

    // Who may use the API: this account, administrators and allowed_users,
    // resolved now (changes take effect at the next start).
    let access = gannet_api::Access::resolve(&file.allowed_users)
        .with_context(|| format!("allowed_users in {}", settings_path.display()))?;
    let endpoint = args.api.map_or_else(Endpoint::default_for_user, Endpoint);
    eprintln!(
        "API on {endpoint}, journals in {}, settings in {}",
        state_dir.display(),
        settings_path.display()
    );
    if !file.allowed_users.is_empty() {
        eprintln!("API also open to: {}", access.describe().join(", "));
    }
    // Other agents on the LAN, and devices added by address.
    let discovery = Discovery::start(&identity.fingerprint_hex(), &state_dir);
    if let Some(why) = discovery.error() {
        eprintln!("not looking for other PCs on the network: {why}");
    }
    let mut builder = AgentService::builder(state_dir)
        .identity(identity)
        .discovery(discovery.clone())
        .trust(trust)
        .drops(drops)
        .on_error(on_error)
        .access_in_effect(access.describe())
        .settings(settings_path, file)
        .exports_from_cli(exports_from_cli)
        .endpoint(endpoint.to_string());
    builder = builder.sender(sender, String::new());
    if let Some((name, log)) = service {
        builder = builder.service(name, log);
    }
    let service = builder.build();
    // While it listens, this PC announces itself so others find it.
    match &listen {
        Some(addr) => {
            let bound = service
                .start_listening(addr)
                .map_err(|why| anyhow::anyhow!("listen on {addr}: {why}"))?;
            eprintln!("sender listening on {bound}");
            if discovery.is_announcing() {
                eprintln!(
                    "announced on the network ({})",
                    gannet_agent::discovery::SERVICE_TYPE
                );
            }
        }
        None => eprintln!("not visible: this PC only receives until it is made visible"),
    }
    let resumed = service.resume_interrupted();
    if !resumed.is_empty() {
        eprintln!("resumed {} interrupted copies", resumed.len());
    }
    // The jobs stop first: the API ends only after all who follow one have
    // seen its end.
    let stopping = service.clone();
    let shutdown = async move {
        tokio::select! {
            () = shutdown => {}
            () = stopping.quit_asked() => {}
        }
        eprintln!("stopping");
        discovery.withdraw();
        stop_jobs(stopping).await;
    };
    let last = service.clone();
    let served = gannet_api::serve_with_access(&endpoint, &access, service, shutdown)
        .await
        .with_context(|| format!("API endpoint {endpoint}"));
    // Those started meanwhile, or all if the API failed.
    stop_jobs(last).await;
    served
}

async fn stop_jobs(service: AgentService) {
    let stop = move || service.shutdown(STOP_JOBS_WAIT);
    let left = tokio::task::spawn_blocking(stop).await.unwrap_or(0);
    if left > 0 {
        eprintln!("stopped {left} running copies; they continue at the next start");
    }
}
