//! `gannet-agent service …`: the agent as a Windows service.
//!
//! `install` registers the service with the agent options given, as the
//! installing user (asking for the password), another user or SYSTEM;
//! state defaults to `%ProgramData%\gannet`. The SCM then starts
//! `gannet-agent service run …`, which is the console agent with its output
//! in rotating log files in the state folder and errors also in the Event
//! Log. Stopping the service stops the copies so the next start continues
//! them.

use std::path::PathBuf;

use super::Args;

/// Default service name (also the Event Log source).
pub const DEFAULT_NAME: &str = "gannet-agent";

#[derive(Debug, clap::Subcommand)]
pub enum ServiceCmd {
    /// Install the service (needs an administrator). The agent options
    /// after it are the service's; state defaults to %ProgramData%\gannet.
    Install {
        #[command(flatten)]
        who: Who,
        #[command(flatten)]
        agent: Args,
        /// Service name.
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
    },
    /// Stop and remove the service (needs an administrator). Its state
    /// folder, settings and logs stay.
    Uninstall {
        /// Service name.
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
    },
    /// Start the service.
    Start {
        /// Service name.
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
    },
    /// Stop the service; running copies continue at its next start.
    Stop {
        /// Service name.
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
    },
    /// Show whether the service is installed and running.
    Status {
        /// Service name.
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
    },
    /// Run under the service control manager (what the installed service
    /// starts; not for use in a console).
    #[command(hide = true)]
    Run {
        #[command(flatten)]
        agent: Args,
        /// Service name.
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
    },
}

/// Which account the service runs as.
#[derive(Debug, Clone, clap::Args)]
pub struct Who {
    /// Run as this account (`.\name` for a local one, `DOMAIN\name`).
    /// Default: the account installing it.
    #[arg(long, conflicts_with = "local_system")]
    user: Option<String>,
    /// Read the account's password from the first line of this file
    /// instead of asking for it.
    #[arg(long, value_name = "PATH", conflicts_with = "local_system")]
    password_file: Option<PathBuf>,
    /// Run as SYSTEM (no password). The installing account is added to
    /// allowed_users so it can still use the agent.
    #[arg(long)]
    local_system: bool,
}

/// The state folder a service uses unless told otherwise.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn default_service_state_dir() -> PathBuf {
    std::env::var_os("ProgramData")
        .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from)
        .join("gannet")
}

#[cfg(windows)]
pub use windows::run;

#[cfg(not(windows))]
pub fn run(_: ServiceCmd) -> anyhow::Result<()> {
    anyhow::bail!(
        "`gannet-agent service` is for Windows; on Linux install the systemd unit \
         (contrib/gannet-agent.service, see docs/guide.md)"
    )
}

#[cfg(windows)]
mod windows {
    use std::fs::File;
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use anyhow::Context;
    use gannet_agent::settings::{self, Settings};
    use gannet_sys::service::{self as svc, Account, ServiceSpec};

    use super::{Args, ServiceCmd, Who, default_service_state_dir};

    /// How long start and stop wait for the service.
    const WAIT: Duration = Duration::from_secs(90);
    /// Log files kept: agent.log and agent.1.log … agent.4.log.
    const LOGS_KEPT: usize = 5;
    /// A log file is rotated once it is this big.
    const LOG_MAX: u64 = 10 << 20;

    pub fn run(cmd: ServiceCmd) -> anyhow::Result<()> {
        match cmd {
            ServiceCmd::Install { who, agent, name } => install(&name, who, agent),
            ServiceCmd::Uninstall { name } => {
                svc::uninstall(&name, WAIT).with_context(|| format!("remove service {name}"))?;
                println!("service {name} removed (its state folder and logs stay)");
                Ok(())
            }
            ServiceCmd::Start { name } => {
                svc::start(&name, WAIT).with_context(|| format!("start service {name}"))?;
                println!("service {name} is running");
                Ok(())
            }
            ServiceCmd::Stop { name } => {
                svc::stop(&name, WAIT).with_context(|| format!("stop service {name}"))?;
                println!("service {name} stopped");
                Ok(())
            }
            ServiceCmd::Status { name } => {
                match svc::state(&name)? {
                    Some(state) => println!("service {name}: {state}"),
                    None => println!("service {name}: not installed"),
                }
                Ok(())
            }
            ServiceCmd::Run { agent, name } => run_under_scm(&name, agent),
        }
    }

    fn install(name: &str, who: Who, mut agent: Args) -> anyhow::Result<()> {
        let state_dir = agent
            .state_dir
            .clone()
            .unwrap_or_else(default_service_state_dir);
        std::fs::create_dir_all(&state_dir)
            .with_context(|| format!("create {}", state_dir.display()))?;
        agent.state_dir = Some(std::path::absolute(&state_dir)?);
        let installer = installing_account();
        let account = if who.local_system {
            allow_installer(&agent, &installer)?;
            Account::LocalSystem
        } else {
            let user = who.user.unwrap_or(installer);
            let password = match &who.password_file {
                Some(f) => std::fs::read_to_string(f)
                    .with_context(|| format!("read {}", f.display()))?
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned(),
                None => rpassword::prompt_password(format!(
                    "Password of {user} (the service runs as this account): "
                ))?,
            };
            Account::User {
                name: user,
                password,
            }
        };
        let exe = std::env::current_exe()?;
        let mut args: Vec<std::ffi::OsString> =
            vec!["service".into(), "run".into(), "--name".into(), name.into()];
        args.extend(agent.to_argv());
        let shown = format!("{account:?}");
        svc::install(&ServiceSpec {
            name: name.to_owned(),
            display_name: "gannet agent".into(),
            description: "Fast, resumable LAN copies: sends exported folders and runs copy jobs."
                .into(),
            exe: exe.clone(),
            args,
            account,
        })
        .with_context(|| format!("install service {name} (run this as an administrator)"))?;
        println!(
            "service {name} installed: {} as {shown}, state in {}",
            exe.display(),
            state_dir.display()
        );
        println!("start it with: gannet-agent service start");
        Ok(())
    }

    /// `DOMAIN\user` of the account running this command.
    fn installing_account() -> String {
        let user = std::env::var("USERNAME").unwrap_or_default();
        match std::env::var("USERDOMAIN") {
            Ok(d) if !d.is_empty() => format!("{d}\\{user}"),
            _ => user,
        }
    }

    /// A SYSTEM service's pipe only lets SYSTEM, administrators (elevated)
    /// and allowed_users in: add the installing account.
    fn allow_installer(agent: &Args, installer: &str) -> anyhow::Result<()> {
        let state_dir = agent.state_dir.clone().unwrap_or_default();
        let path = agent
            .config
            .clone()
            .unwrap_or_else(|| state_dir.join(settings::FILE_NAME));
        let mut file = Settings::load(&path)?;
        if !file
            .allowed_users
            .iter()
            .any(|u| u.eq_ignore_ascii_case(installer))
        {
            gannet_api::Access::check_entry(installer)
                .with_context(|| format!("allowed_users entry {installer:?}"))?;
            file.allowed_users.push(installer.to_owned());
            file.save(&path)?;
            println!("added {installer} to allowed_users in {}", path.display());
        }
        Ok(())
    }

    fn run_under_scm(name: &str, agent: Args) -> anyhow::Result<()> {
        let source = name.to_owned();
        let main: svc::ServiceMain = Box::new(move |stop| {
            let state_dir = agent
                .state_dir
                .clone()
                .unwrap_or_else(default_service_state_dir);
            let logs = state_dir.join("logs");
            if let Err(e) = start_logging(&logs) {
                svc::report_error(&source, &format!("gannet agent: cannot open its log: {e}"));
            }
            eprintln!(
                "--- gannet-agent {} service start",
                env!("CARGO_PKG_VERSION")
            );
            let errors = {
                let source = source.clone();
                gannet_agent::ErrorSink::new(move |text| svc::report_error(&source, text))
            };
            let result = tokio::runtime::Runtime::new()
                .map_err(anyhow::Error::from)
                .and_then(|rt| {
                    rt.block_on(crate::run_agent(
                        agent.clone(),
                        async move {
                            // The SCM's stop request arrives on a std channel.
                            let _ = tokio::task::spawn_blocking(move || stop.recv()).await;
                        },
                        errors,
                        Some((source.clone(), logs.join("agent.log"))),
                    ))
                });
            match result {
                Ok(()) => {
                    eprintln!("--- service stopped");
                    0
                }
                Err(e) => {
                    let text = format!("gannet agent stopped with an error: {e:#}");
                    eprintln!("{text}");
                    svc::report_error(&source, &text);
                    1
                }
            }
        });
        svc::run(name, main).context(
            "this is what the installed service runs; use `gannet-agent` in a console, \
             or `gannet-agent service start`",
        )
    }

    /// Send all output to `dir/agent.log`, keeping `LOGS_KEPT` files and
    /// rotating every `LOG_MAX` bytes (checked once a minute).
    fn start_logging(dir: &Path) -> anyhow::Result<()> {
        std::fs::create_dir_all(dir)?;
        let open = |dir: &Path| -> anyhow::Result<()> {
            rotate(dir);
            let file = File::options()
                .create(true)
                .append(true)
                .open(dir.join("agent.log"))?;
            svc::redirect_output(&file)?;
            Ok(())
        };
        open(dir)?;
        let dir: PathBuf = dir.to_owned();
        std::thread::Builder::new()
            .name("gannet-log-rotate".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(60));
                    let big = std::fs::metadata(dir.join("agent.log"))
                        .map(|m| m.len() > LOG_MAX)
                        .unwrap_or(false);
                    if big {
                        let _ = std::io::stderr().flush();
                        let _ = open(&dir);
                    }
                }
            })?;
        Ok(())
    }

    /// agent.3.log -> agent.4.log, …, agent.log -> agent.1.log.
    fn rotate(dir: &Path) {
        let name = |i: usize| {
            if i == 0 {
                dir.join("agent.log")
            } else {
                dir.join(format!("agent.{i}.log"))
            }
        };
        let _ = std::fs::remove_file(name(LOGS_KEPT - 1));
        for i in (0..LOGS_KEPT - 1).rev() {
            let _ = std::fs::rename(name(i), name(i + 1));
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn logs_rotate_and_old_ones_go() {
            let dir = tempfile::tempdir().unwrap();
            for round in 0..7 {
                super::rotate(dir.path());
                std::fs::write(dir.path().join("agent.log"), format!("{round}")).unwrap();
            }
            let read = |n: &str| std::fs::read_to_string(dir.path().join(n)).unwrap();
            assert_eq!(read("agent.log"), "6");
            assert_eq!(read("agent.1.log"), "5");
            assert_eq!(read("agent.4.log"), "2");
            assert!(!dir.path().join("agent.5.log").exists());
        }
    }
}
