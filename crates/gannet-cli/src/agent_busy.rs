//! `gannet agent-busy`: whether an installed agent can be stopped without
//! interrupting anything, and `gannet stop-agent`, which stops it. The
//! Windows installer asks before it replaces or removes the agent, and then
//! stops it (`installer/windows/gannet.iss`), so the exit codes and the one
//! line printed are for it.

use std::io;
use std::path::Path;
use std::time::Duration;

use gannet_api::Endpoint;
use gannet_api::busy::{self, Busy};
use gannet_sys::process;

/// The exit code for "busy"; the reason is on standard output.
pub const BUSY: u8 = 3;

/// Why the agents that run from the file `agent` should not be stopped now;
/// `None` when they can be, or when none runs. `endpoint` is where the
/// user's agent answers.
pub async fn reason(agent: &Path, endpoint: &Endpoint) -> io::Result<Option<&'static str>> {
    let running = process::running(agent)?;
    if running.is_empty() {
        return Ok(None);
    }
    let answering = server_of(&endpoint.0).await;
    for pid in running {
        // One that does not answer may be copying: started by hand with
        // another endpoint, or hanging.
        let busy = if answering.as_ref().is_ok_and(|&p| p == pid) {
            ask(endpoint).await
        } else {
            Err(())
        };
        match busy {
            Ok(Some(busy)) => return Ok(Some(text(busy))),
            Ok(None) => {}
            Err(()) => {
                return Ok(Some(
                    "gannet is running, but does not say whether it is copying.",
                ));
            }
        }
        // Also for agents that cannot tell what other PCs copy from them
        // (0.1).
        if process::has_visitors(pid)? {
            return Ok(Some("Another PC is connected to gannet on this PC."));
        }
    }
    Ok(None)
}

/// End the agents that run from the file `agent`, whatever they are doing;
/// their copies go on when one starts again. Fine when none runs.
pub fn stop(agent: &Path) -> io::Result<()> {
    process::stop(agent, Duration::from_secs(20))
}

async fn ask(endpoint: &Endpoint) -> Result<Option<Busy>, ()> {
    let mut client = gannet_api::connect(endpoint).await.map_err(drop)?;
    busy::ask(&mut client).await.map_err(drop)
}

fn text(busy: Busy) -> &'static str {
    match busy {
        Busy::Copying => "gannet is copying files to or from this PC.",
        Busy::OfferWaits => "An offer from another PC waits for your answer in gannet.",
        Busy::PairingWaits => "A request to pair waits for an answer in gannet.",
        Busy::Preparing => "gannet is preparing something you send to another PC.",
    }
}

/// The process that serves the pipe.
async fn server_of(pipe: &Path) -> io::Result<u32> {
    const ERROR_PIPE_BUSY: i32 = 231;
    let mut tries = 0;
    loop {
        let client = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(pipe);
        match client {
            Ok(client) => return process::pipe_server(&client),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && tries < 50 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => return Err(e),
        }
    }
}
