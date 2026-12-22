//! Newer versions of gannet.
//!
//! gannet's releases are on GitHub. [`Source::latest`] asks for the newest
//! one with a single request that says nothing but "gannet": no version, no
//! name, no identifier.
//!
//! [`installer`] says how this gannet can be updated, if it can do that
//! itself. A downloaded file is used only if it has the SHA-256 sum that the
//! release lists for it, and the list is signed with gannet's key. That key
//! is not on GitHub, so changing a release there is not enough to get
//! another program installed.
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
mod signature;
#[cfg(test)]
mod testing;
mod version;
mod web;

pub use fetch::Progress;
pub use install::{Installed, Installer, installer};
pub use release::{Release, Source};
pub use signature::check_signature;
pub use version::Version;
