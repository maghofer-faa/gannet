//! Starting the agent that ships next to the window.
//!
//! An installed gannet (the Windows setup, the macOS app) has
//! `gannet-agent` beside `gannet-gui`. When the window opens and no agent
//! answers on the user's endpoint, it starts that one, without a console
//! window and detached from the window, so copies keep running after the
//! window closes. An agent run as a service or a systemd unit answers, and
//! is left alone. The AppImage starts its agent itself (from a copy outside
//! the image), so this does nothing there. An older agent that still runs
//! answers too: see [`crate::agent_update`].

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gannet_api::Endpoint;

/// What Windows starts the agent under at logon. The installer knows it too
/// (`installer/windows/gannet.iss`).
#[cfg(windows)]
pub const LOGON_NAME: &str = "gannet agent";

/// Whether the agent starts when this user logs in.
#[cfg(windows)]
pub fn at_logon() -> bool {
    gannet_sys::logon::has(LOGON_NAME)
}

/// Start it at each logon from now on, or no longer. One that runs goes on.
#[cfg(windows)]
pub fn set_at_logon(on: bool) -> std::io::Result<()> {
    if !on {
        return gannet_sys::logon::remove(LOGON_NAME);
    }
    let exe = std::env::current_exe()?;
    gannet_sys::logon::set(LOGON_NAME, &format!("\"{}\" --start-agent", exe.display()))
}

/// How long to wait for a started agent to answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(3);

/// Whether an agent listens on `endpoint`.
pub fn agent_answers(endpoint: &Endpoint) -> bool {
    probe(&endpoint.0)
}

#[cfg(windows)]
fn probe(pipe: &Path) -> bool {
    // A pipe with a server opens (or is busy with another client); without
    // one it does not exist.
    const ERROR_PIPE_BUSY: i32 = 231;
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(pipe)
    {
        Ok(_) => true,
        Err(e) => e.raw_os_error() == Some(ERROR_PIPE_BUSY),
    }
}

#[cfg(unix)]
fn probe(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

/// The agent installed next to this program, if there is one.
pub fn bundled_agent() -> Option<PathBuf> {
    if std::env::var_os("APPIMAGE").is_some() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let agent = exe
        .parent()?
        .join(format!("gannet-agent{}", std::env::consts::EXE_SUFFIX));
    agent.is_file().then_some(agent)
}

/// Start `agent` in the background: no console window, its own process
/// group, so it outlives the window and the terminal it came from.
fn spawn(agent: &Path) -> std::io::Result<()> {
    use std::process::Stdio;
    spawn_with_output(agent, Stdio::null(), Stdio::null())
}

/// The same, adding what it says to `agent.log` beside it, as the AppImage's
/// start script does.
#[cfg(target_os = "linux")]
pub(crate) fn spawn_logging(agent: &Path) -> std::io::Result<()> {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(agent.with_file_name("agent.log"))?;
    spawn_with_output(agent, log.try_clone()?.into(), log.into())
}

fn spawn_with_output(
    agent: &Path,
    stdout: std::process::Stdio,
    stderr: std::process::Stdio,
) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(agent);
    cmd.stdin(Stdio::null()).stdout(stdout).stderr(stderr);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    cmd.spawn().map(drop)
}

/// If no agent answers on `endpoint`, start the bundled one and wait a
/// moment for it. Returns whether an agent answers now.
pub fn ensure_agent(endpoint: &Endpoint) -> bool {
    if agent_answers(endpoint) {
        return true;
    }
    let Some(agent) = bundled_agent() else {
        return false;
    };
    if let Err(e) = spawn(&agent) {
        eprintln!("gannet-gui: cannot start {}: {e}", agent.display());
        return false;
    }
    let start = Instant::now();
    while start.elapsed() < ANSWER_WITHIN {
        if agent_answers(endpoint) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The installer adds and removes the same value.
    #[cfg(windows)]
    #[test]
    fn the_installer_knows_the_name() {
        let iss = include_str!("../../../installer/windows/gannet.iss");
        assert!(iss.contains(&format!("#define AgentName \"{LOGON_NAME}\"")));
    }

    #[test]
    fn nothing_answers_on_an_unused_endpoint() {
        let endpoint = if cfg!(windows) {
            Endpoint(r"\\.\pipe\gannet-autostart-test-nobody".into())
        } else {
            Endpoint(std::env::temp_dir().join("gannet-autostart-test-nobody.sock"))
        };
        assert!(!agent_answers(&endpoint));
    }
}
