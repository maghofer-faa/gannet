//! Newer versions of gannet.
//!
//! gannet's releases are on GitHub. [`Source::latest`] asks for the newest
//! one with a single request that says nothing but "gannet": no version, no
//! name, no identifier. It blocks, so call it off the main thread.
#![forbid(unsafe_code)]

mod release;
mod version;
mod web;

pub use release::{Release, Source};
pub use version::Version;
