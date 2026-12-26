//! The files on the clipboard of a Linux desktop, as file managers put them
//! there with Ctrl+C or Ctrl+X.
//!
//! Wayland gives the clipboard to the window in use only, unless the desktop
//! speaks one of the data-control protocols (KDE, COSMIC, Hyprland and Sway
//! do). Elsewhere, as in GNOME, it is read as an X11 program would, which
//! works while the desktop keeps the two in step.

use std::io::{self, Read as _};
use std::path::PathBuf;
use std::time::Duration;

use url::Url;
use wl_clipboard_rs::{copy, paste};
use x11_clipboard::Clipboard;

/// What most file managers say: `copy` or `cut` in the first line, and then
/// one address per line.
const COPIED: &str = "x-special/gnome-copied-files";
/// What all of them say: one address per line.
const LIST: &str = "text/uri-list";
/// `1` beside the list if KDE's cut it.
const KDE_CUT: &str = "application/x-kde-cutselection";

/// How long the program that copied may take to hand it over (X11).
const PATIENCE: Duration = Duration::from_secs(3);

/// Files and folders that were copied or cut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    /// Their full paths.
    pub paths: Vec<PathBuf>,
    /// Cut, so a paste moves them.
    pub cut: bool,
}

/// The files on the clipboard; `None` if there is something else on it, or
/// nothing.
pub fn files() -> io::Result<Option<Files>> {
    let board = Board::open()?;
    if let Some(copied) = board.read(COPIED)? {
        let (how, list) = copied.split_once('\n').unwrap_or((&copied, ""));
        return listed(list, how.trim() == "cut");
    }
    let Some(list) = board.read(LIST)? else {
        return Ok(None);
    };
    let cut = board.read(KDE_CUT)?;
    listed(&list, cut.is_some_and(|c| c.trim_end_matches('\0') == "1"))
}

/// Take `files` off the clipboard, as pasting cut files does, unless
/// something else is on it by now.
pub fn clear(files: &Files) -> io::Result<()> {
    if self::files()?.as_ref() != Some(files) {
        return Ok(());
    }
    match Board::open()? {
        Board::Wayland => {
            copy::clear(copy::ClipboardType::Regular, copy::Seat::All).map_err(io::Error::other)
        }
        // It belongs to this program then, and is empty once that ends.
        Board::X11(x) => x
            .store(x.setter.atoms.clipboard, x.setter.atoms.utf8_string, "")
            .map_err(io::Error::other),
    }
}

/// Read a list of addresses, one per line.
fn listed(list: &str, cut: bool) -> io::Result<Option<Files>> {
    let mut paths = Vec::new();
    for line in list.lines().map(|l| l.trim_end_matches(['\r', '\0'])) {
        // Comments are allowed in such lists.
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let path = Url::parse(line).ok().and_then(|u| u.to_file_path().ok());
        // Leaving it out would look as if everything had been copied.
        let path = path.ok_or_else(|| io::Error::other(format!("{line} is not on this PC")))?;
        paths.push(path);
    }
    Ok((!paths.is_empty()).then_some(Files { paths, cut }))
}

/// The way to the clipboard on this desktop.
enum Board {
    Wayland,
    X11(Box<Clipboard>),
}

impl Board {
    fn open() -> io::Result<Self> {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|d| !d.is_empty());
        if wayland {
            use paste::{ClipboardType, Error, Seat, get_mime_types};
            match get_mime_types(ClipboardType::Regular, Seat::Unspecified) {
                Err(Error::MissingProtocol { .. }) => {}
                _ => return Ok(Self::Wayland),
            }
        }
        match Clipboard::new() {
            Ok(x) => Ok(Self::X11(Box::new(x))),
            Err(_) if wayland => Err(io::Error::other(
                "this desktop shows it only to the window in use",
            )),
            Err(e) => Err(io::Error::other(e)),
        }
    }

    /// What is on it as `kind`, if it is.
    fn read(&self, kind: &str) -> io::Result<Option<String>> {
        let bytes = match self {
            Self::Wayland => {
                use paste::{ClipboardType, Error, MimeType, Seat, get_contents};
                let kind = MimeType::Specific(kind);
                match get_contents(ClipboardType::Regular, Seat::Unspecified, kind) {
                    Ok((mut from, _)) => {
                        let mut bytes = Vec::new();
                        from.read_to_end(&mut bytes)?;
                        bytes
                    }
                    Err(Error::NoSeats | Error::ClipboardEmpty | Error::NoMimeType) => {
                        return Ok(None);
                    }
                    Err(e) => return Err(io::Error::other(e)),
                }
            }
            Self::X11(x) => {
                let atoms = &x.getter.atoms;
                let kind = x.getter.get_atom(kind).map_err(io::Error::other)?;
                match x.load(atoms.clipboard, kind, atoms.property, PATIENCE) {
                    Ok(bytes) => bytes,
                    // Some programs answer with the text they have.
                    Err(x11_clipboard::error::Error::UnexpectedType(_)) => return Ok(None),
                    Err(e) => return Err(io::Error::other(e)),
                }
            }
        };
        // X11 has no other word for "not as this".
        if bytes.is_empty() {
            return Ok(None);
        }
        String::from_utf8(bytes).map(Some).map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_become_paths() {
        let list = "# from a file manager\r\nfile:///data/reel%201\r\nfile:///data/%C3%BC.mov\r\n";
        let files = listed(list, true).unwrap().unwrap();
        assert_eq!(
            files.paths,
            [PathBuf::from("/data/reel 1"), "/data/ü.mov".into()]
        );
        assert!(files.cut);
        assert_eq!(listed("", false).unwrap(), None);
    }

    #[test]
    fn files_that_are_elsewhere_are_named_and_not_left_out() {
        let list = "file:///data/a.mov\nsftp://nas/b.mov\n";
        let why = listed(list, false).unwrap_err().to_string();
        assert!(why.contains("sftp://nas/b.mov"), "{why}");
    }
}
