//! The files on the Windows clipboard, as Explorer and other file managers
//! put them there with Ctrl+C or Ctrl+X.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt as _;
use std::path::PathBuf;
use std::time::Duration;

use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{CF_HDROP, DROPEFFECT_MOVE};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::core::w;

/// How often to try again while another program has the clipboard open, and
/// how long to wait in between.
const TRIES: u32 = 20;
const BETWEEN: Duration = Duration::from_millis(25);

/// Files and folders that were copied or cut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    /// Their full paths.
    pub paths: Vec<PathBuf>,
    /// Cut, so a paste moves them.
    pub cut: bool,
    /// What the clipboard's counter was at: another number means that
    /// something else is on it now.
    counter: u32,
}

/// Whether there are files on the clipboard. Cheap: it reads none of them.
pub fn has_files() -> bool {
    // SAFETY: takes a format number and touches no memory of ours.
    unsafe { IsClipboardFormatAvailable(u32::from(CF_HDROP.0)) }.is_ok()
}

/// The files on the clipboard; `None` if there is something else on it, or
/// nothing.
pub fn files() -> io::Result<Option<Files>> {
    if !has_files() {
        return Ok(None);
    }
    let _open = Open::now()?;
    // SAFETY: the clipboard is open.
    let Ok(data) = (unsafe { GetClipboardData(u32::from(CF_HDROP.0)) }) else {
        return Ok(None);
    };
    let drop = HDROP(data.0);
    // SAFETY: a file list that belongs to the clipboard, which stays open
    // until the end of this function. With this index it is only counted.
    let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
    let mut paths = Vec::with_capacity(count as usize);
    for i in 0..count {
        // SAFETY: as above; without a buffer it answers with the length.
        let length = unsafe { DragQueryFileW(drop, i, None) } as usize;
        // One more for the zero at the end.
        let mut path = vec![0; length + 1];
        // SAFETY: as above.
        let length = unsafe { DragQueryFileW(drop, i, Some(&mut path)) } as usize;
        if length > 0 {
            paths.push(OsString::from_wide(&path[..length]).into());
        }
    }
    if paths.is_empty() {
        return Ok(None);
    }
    Ok(Some(Files {
        paths,
        cut: is_cut(),
        // SAFETY: only reads a number.
        counter: unsafe { GetClipboardSequenceNumber() },
    }))
}

/// Take `files` off the clipboard, as pasting cut files does, unless
/// something else is on it by now.
pub fn clear(files: &Files) -> io::Result<()> {
    let _open = Open::now()?;
    // SAFETY: only reads a number; nobody else changes the clipboard while it
    // is open here.
    if unsafe { GetClipboardSequenceNumber() } != files.counter {
        return Ok(());
    }
    // SAFETY: the clipboard is open.
    unsafe { EmptyClipboard() }.map_err(io::Error::from)
}

/// Whether the files on the open clipboard were cut. A program that doesn't
/// say so copied them.
fn is_cut() -> bool {
    // SAFETY: the name is a string that ends with a zero.
    let format = unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) };
    // SAFETY: the clipboard is open, as this is called with it open.
    let Ok(data) = (unsafe { GetClipboardData(format) }) else {
        return false;
    };
    let memory = HGLOBAL(data.0);
    // SAFETY: the clipboard's memory, there while it is open. The number is
    // read only if there are enough bytes for it, wherever they start, and
    // the lock is given back.
    unsafe {
        if GlobalSize(memory) < size_of::<u32>() {
            return false;
        }
        let start = GlobalLock(memory).cast::<u32>();
        if start.is_null() {
            return false;
        }
        let effect = start.read_unaligned();
        // An error here only says that nobody has it locked any more.
        let _ = GlobalUnlock(memory);
        effect & DROPEFFECT_MOVE.0 != 0
    }
}

/// The open clipboard, closed again when this goes.
struct Open;

impl Open {
    fn now() -> io::Result<Self> {
        let mut tries = 1;
        loop {
            // SAFETY: opened for this thread; closed by `drop`.
            match unsafe { OpenClipboard(None) } {
                Ok(()) => return Ok(Self),
                Err(_) if tries < TRIES => std::thread::sleep(BETWEEN),
                Err(e) => return Err(e.into()),
            }
            tries += 1;
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: this thread opened it.
        let _ = unsafe { CloseClipboard() };
    }
}
