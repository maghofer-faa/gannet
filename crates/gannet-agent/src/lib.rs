//! gannet agent: long-running daemon that exports roots as a sender and runs
//! copy jobs as a receiver on behalf of local API clients.
#![forbid(unsafe_code)]

mod awake;
pub mod check;
pub mod checksums;
pub mod discovery;
pub mod drops;
mod file_log;
pub mod history;
pub mod identity;
pub mod moving;
pub mod preview;
pub mod report;
pub mod route;
pub mod service;
pub mod settings;
pub mod trust;

pub use service::{AgentBuilder, AgentService, ErrorSink};

/// Default directory for job journals: `%LOCALAPPDATA%\gannet` on Windows,
/// `$XDG_STATE_HOME/gannet` or `~/.local/state/gannet` elsewhere.
pub fn default_state_dir() -> std::path::PathBuf {
    use std::path::PathBuf;
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    if cfg!(windows) {
        env("LOCALAPPDATA")
            .unwrap_or_else(std::env::temp_dir)
            .join("gannet")
    } else if let Some(d) = env("XDG_STATE_HOME") {
        d.join("gannet")
    } else if let Some(h) = env("HOME") {
        h.join(".local/state/gannet")
    } else {
        std::env::temp_dir().join("gannet")
    }
}
