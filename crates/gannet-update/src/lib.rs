//! Newer versions of gannet.
//!
//! gannet's releases are on GitHub. [`Source::latest`] asks for the newest
//! one with a single request that says nothing but "gannet": no version, no
//! name, no identifier.
//!
//! [`installer`] says how this gannet can be updated, if it can do that
//! itself. A downloaded file is used only if it has the SHA-256 sum that the
//! release lists for it. Both come over https from the same release: that
//! rules out a broken download, not a release that someone tampered with.
//!
//! Everything here blocks, so call it off the main thread.
#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
mod appimage;
mod fetch;
mod install;
mod release;
#[cfg(windows)]
mod setup;
#[cfg(test)]
mod testing;
mod version;
mod web;

pub use fetch::Progress;
pub use install::{Installed, Installer, installer};
pub use release::{Release, Source};
pub use version::Version;
