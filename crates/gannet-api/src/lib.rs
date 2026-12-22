//! Local control API shared by the agent, the `gannet` CLI and the GUI.
//!
//! gRPC (tonic) over a named pipe on Windows and a Unix domain socket on
//! Linux/macOS, never TCP, so access is controlled by the OS and checked
//! again for each connection (see [`Access`]). Clients depend on this crate
//! only: what they need of `gannet-core` (the copy options' syntax) comes
//! through [`copy`].
#![forbid(unsafe_code)]

mod access;
pub mod busy;
pub mod copy;
pub mod identity;
pub mod settings;
pub mod text;
mod transport;

pub use access::{ACCESS_DENIED, Access, is_access_denied};
pub use settings::SettingField;
pub use transport::{Endpoint, connect, serve, serve_with_access};

/// Generated protobuf types and gRPC client/server for `gannet.v1`.
#[allow(missing_debug_implementations, clippy::all, clippy::pedantic)]
pub mod v1 {
    tonic::include_proto!("gannet.v1");
}

pub use tonic;

/// Text for a failed call: the agent's own message, or, when the agent does
/// not know the call at all, that it is older than this client.
pub fn status_text(status: &tonic::Status) -> String {
    if status.code() == tonic::Code::Unimplemented {
        "the local gannet agent is older than this program and cannot do this; \
         update gannet-agent"
            .to_owned()
    } else {
        status.message().to_owned()
    }
}
