//! Core library for gannet: scanning, planning, wire protocol, job journal,
//! file lifecycle and the sender/receiver transfer engines.
//!
//! This crate contains no platform-specific or `unsafe` code; everything that
//! touches OS APIs directly lives in [`gannet_sys`].
#![forbid(unsafe_code)]

pub mod auth;
pub mod checksums;
pub mod conflict;
pub mod destfs;
pub mod error;
pub mod filter;
pub mod frames;
pub mod hash;
pub mod issues;
pub mod journal;
pub mod lifecycle;
pub mod manifest;
pub mod proto;
pub mod receiver;
pub mod scan;
pub mod secure;
pub mod sender;
pub mod sources;
pub mod text;

#[cfg(test)]
mod sim;

pub use error::{Error, Result};

/// Version of the gannet core library.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_set() {
        assert!(!super::VERSION.is_empty());
    }
}
