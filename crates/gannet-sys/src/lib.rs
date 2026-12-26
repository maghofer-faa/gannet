//! Platform layer for gannet: aligned buffers, unbuffered/direct file I/O,
//! preallocation and (later) completion-based I/O (IOCP on Windows, io_uring
//! on Linux).
//!
//! All `unsafe` code in the workspace is confined to this crate and must carry
//! a `// SAFETY:` comment (enforced by `clippy::undocumented_unsafe_blocks`).

#[cfg(windows)]
pub mod access;
pub mod aligned;
pub mod awake;
#[cfg(all(windows, feature = "paste"))]
pub mod clipboard;
#[cfg(all(target_os = "linux", feature = "paste"))]
#[path = "clipboard_linux.rs"]
pub mod clipboard;
#[cfg(all(windows, feature = "context-menu"))]
pub mod context_menu;
pub mod direct;
pub mod firewall;
#[cfg(all(windows, feature = "paste"))]
mod hidden_window;
#[cfg(target_os = "linux")]
pub mod inherited;
#[cfg(all(windows, feature = "paste"))]
pub mod logon;
#[cfg(windows)]
mod lsa;
#[cfg(all(windows, feature = "paste"))]
pub mod mark;
#[cfg(all(target_os = "linux", feature = "paste"))]
#[path = "mark_linux.rs"]
pub mod mark;
#[cfg(all(windows, feature = "context-menu"))]
pub mod menu_entry;
pub mod meta;
pub mod net;
#[cfg(all(windows, feature = "paste"))]
pub mod paste_key;
pub mod places;
#[cfg(unix)]
pub mod process;
#[cfg(windows)]
#[path = "process_windows.rs"]
pub mod process;
#[cfg(windows)]
pub mod service;
#[cfg(all(windows, feature = "paste"))]
pub mod tray;
#[cfg(all(target_os = "linux", feature = "paste"))]
#[path = "tray_linux.rs"]
pub mod tray;
#[cfg(all(windows, feature = "paste"))]
pub mod word;
#[cfg(all(target_os = "linux", feature = "paste"))]
#[path = "word_linux.rs"]
pub mod word;

pub use aligned::{ALIGN, AlignedBuf};
pub use direct::{DirectFile, IoMode, is_network_path};

/// Name of the platform backend compiled into this build.
pub const fn platform() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "unsupported"
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn platform_is_supported() {
        assert_ne!(super::platform(), "unsupported");
    }
}
