//! Installing an update.
//!
//! How that goes depends on how this gannet came here. One that Setup
//! installed for this account runs the new Setup; an AppImage replaces its
//! own file. Any other (unpacked from a zip, installed for all users, …)
//! is left to the user.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{Progress, Release};

/// What came of trying to install an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Installed {
    /// It is installed and its window opens: this one should close.
    Done,
    /// Not now, and why (a sentence): try again later. Nothing was changed.
    Busy(String),
    /// Why it did not work (a sentence's end).
    Failed(String),
}

/// Installs updates over this gannet. The calls block.
pub trait Installer: Send + Sync {
    /// Download what `install` needs of `release`, and check it.
    fn fetch(&self, release: &Release, progress: &Progress) -> Result<PathBuf, String>;

    /// What installing now would interrupt (a sentence), if anything.
    fn busy(&self) -> Result<Option<String>, String>;

    /// Install the downloaded `file` and open the new window, unless that
    /// would interrupt something that began since `busy` was asked.
    fn install(&self, file: &Path) -> Installed;

    /// Whether this replaces the agent's program file as well.
    fn replaces_agent(&self) -> bool;
}

/// The way to update this gannet, or why it is up to the user (a sentence).
/// Downloads that have no better place go to `folder`; what earlier updates
/// left there is deleted.
#[cfg_attr(not(windows), allow(unused_variables))]
pub fn installer(folder: &Path) -> Result<Arc<dyn Installer>, &'static str> {
    #[cfg(windows)]
    {
        crate::setup::Setup::of_this_program(folder).map(|s| Arc::new(s) as Arc<dyn Installer>)
    }
    #[cfg(target_os = "linux")]
    {
        crate::appimage::AppImage::of_this_program().map(|a| Arc::new(a) as Arc<dyn Installer>)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Err("On this system, gannet is updated by hand.")
    }
}
