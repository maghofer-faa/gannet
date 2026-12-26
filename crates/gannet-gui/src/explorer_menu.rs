//! **Copy with gannet…** in Explorer's context menu, for files and folders.
//!
//! The installer adds the entry (`installer/windows/gannet.iss`), and
//! **Paste with gannet** for folders ([`crate::paste`]); Settings turns each on
//! and off. A click on this one
//! hands the whole selection to the open window, which makes it a new
//! transfer. When none is open, Windows starts `gannet-gui -Embedding`
//! first: a window like any other, which gets the selection as soon as it
//! asks for it here.

use std::path::PathBuf;

use gannet_sys::menu_entry::{Click, Entry};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

/// What the entry names in the registry, and this window answers to.
const CLASS: u128 = 0xc1385fdb_20e1_4067_9828_22633533c4ea;

/// For files and folders alike.
pub const COPY: Entry = Entry {
    text: "Copy with gannet…",
    keys: &[r"AllFilesystemObjects\shell\gannet"],
    click: Click::Object(CLASS),
};

/// For a folder, the empty space in one (the desktop too), and a drive.
pub const PASTE: Entry = Entry {
    text: "Paste with gannet",
    keys: &[
        r"Directory\shell\gannet.paste",
        r"Directory\Background\shell\gannet.paste",
        r"Drive\shell\gannet.paste",
    ],
    click: Click::Run("--paste \"%V\""),
};

/// Put `entry` into the menus, or take it out; at once, and also for the
/// updates to come.
pub fn set(entry: &Entry, on: bool) -> std::io::Result<()> {
    entry.set(on, &std::env::current_exe()?)
}

/// What is selected at each click on the entry, from now on.
pub fn clicks() -> std::io::Result<UnboundedReceiver<Vec<PathBuf>>> {
    let (send, clicks) = unbounded_channel();
    gannet_sys::context_menu::serve(CLASS, move |paths| send.send(paths).is_ok())?;
    Ok(clicks)
}

/// Give `paths` to the open window, as a click on the entry does.
pub fn hand_over(paths: &[PathBuf]) -> std::io::Result<()> {
    gannet_sys::context_menu::hand_over(CLASS, paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The installer and this file have to agree.
    #[test]
    fn the_installer_names_this_class() {
        let iss = include_str!("../../../installer/windows/gannet.iss");
        let hex = format!("{CLASS:032X}");
        let id = [
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..],
        ]
        .join("-");
        assert!(
            iss.contains(&format!("#define MenuClass \"{{{{{id}}}\"")),
            "{id}"
        );
        for entry in [COPY, PASTE] {
            for key in entry.keys {
                let define = format!("\"Software\\Classes\\{key}\"");
                assert!(iss.contains(&define), "{define}");
            }
            assert!(iss.contains(&format!("ValueData: \"{}\"", entry.text)));
        }
        assert!(iss.contains("'FromSettings'"));
    }
}
