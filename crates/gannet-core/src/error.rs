//! Error type for the core library.

use std::io;

use crate::manifest::FileId;

/// Errors produced by the core library.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Destination filesystem error.
    #[error("destination I/O error: {0}")]
    Io(#[from] io::Error),
    /// The destination is out of reach or stuck: unplugged, a share whose
    /// server went away. Trying again later can help.
    #[error("destination I/O error: {0}")]
    TargetLost(String),
    /// Journal backend error.
    #[error("journal error: {0}")]
    Journal(String),
    /// The journal has no record for a file the caller referenced.
    #[error("file {0} is not in the journal")]
    UnknownFile(FileId),
    /// The job was cancelled; unfinished files stay `Pending`.
    #[error("cancelled")]
    Cancelled,
    /// The network transfer could not continue.
    #[error("transfer error: {0}")]
    Network(String),
    /// The sender could not be reached, or the connection to it broke or
    /// went silent. Trying again later can help.
    #[error("transfer error: {0}")]
    ConnectionLost(String),
    /// Fetching data from the sender failed.
    #[error("source error for file {id}: {msg}")]
    Source {
        /// File that failed.
        id: FileId,
        /// Description of the failure.
        msg: String,
    },
}

/// Result alias for the core library.
pub type Result<T, E = Error> = std::result::Result<T, E>;
