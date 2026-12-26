//! An icon beside the clock for a copy that has no window: it says how far
//! the copy is, and shows a notice when that ends.

use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LRESULT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO, NIIF_RESPECT_QUIET_TIME,
    NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONHIDE,
    NIN_BALLOONTIMEOUT, NIN_BALLOONUSERCLICK, NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    HICON, IDI_APPLICATION, LoadIconW, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MessageBoxW,
    RegisterWindowMessageW, WM_APP, WM_CLOSE, WM_CONTEXTMENU,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::hidden_window;

/// The class of the window behind the icon.
pub const CLASS: &str = "gannet.paste";

/// The icon tells its window about clicks with this.
const CLICKED: u32 = WM_APP + 1;
/// What the icon says has changed.
const CHANGED: u32 = WM_APP + 2;
/// The icon is no longer needed.
const LEAVE: u32 = WM_APP + 3;

/// Longest texts Windows shows, without the zero at the end.
const TIP: usize = 127;
const TITLE: usize = 63;
const TEXT: usize = 255;

/// Say `text` in a small window of Windows' own, and wait until it is closed.
pub fn tell(title: &str, text: &str) {
    // SAFETY: both are strings that end with a zero, valid for the call.
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from(title),
            MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
        );
    }
}

/// The icon; it goes when this does.
#[derive(Debug)]
pub struct Tray {
    window: isize,
    says: Arc<Mutex<Says>>,
    noticed: Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

/// What the icon says.
#[derive(Debug, Default)]
struct Says {
    tip: String,
    /// Title, text and whether something is wrong; taken when it is shown.
    notice: Option<(String, String, bool)>,
}

impl Tray {
    /// Show the icon, which says `tip` under the pointer. `clicked` is called
    /// on another thread for each click on it or on its notice.
    ///
    /// The program ends when its window is told to close (the installer
    /// replaces the program then).
    pub fn show(tip: &str, clicked: impl Fn() + Send + 'static) -> io::Result<Self> {
        let says = Arc::new(Mutex::new(Says {
            tip: tip.to_owned(),
            notice: None,
        }));
        let (made, window) = mpsc::channel();
        let (seen, noticed) = mpsc::channel();
        let shared = says.clone();
        let thread = std::thread::Builder::new()
            .name("tray".into())
            .spawn(move || match open(shared, Box::new(clicked), seen) {
                Ok(window) => {
                    let _ = made.send(Ok(window.0 as isize));
                    hidden_window::run();
                }
                Err(e) => {
                    let _ = made.send(Err(e));
                }
            })?;
        let window = window.recv().map_err(io::Error::other)??;
        Ok(Self {
            window,
            says,
            noticed,
            thread: Some(thread),
        })
    }

    /// Say `tip` from now on.
    pub fn say(&self, tip: &str) {
        let mut says = lock(&self.says);
        if says.tip != tip {
            tip.clone_into(&mut says.tip);
            drop(says);
            self.post(CHANGED);
        }
    }

    /// Show a notice, and wait until it was closed or went by itself, no
    /// longer than `patience`: it goes with the icon.
    pub fn notice(&self, title: &str, text: &str, wrong: bool, patience: Duration) {
        lock(&self.says).notice = Some((title.to_owned(), text.to_owned(), wrong));
        while self.noticed.try_recv().is_ok() {}
        self.post(CHANGED);
        let _ = self.noticed.recv_timeout(patience);
    }

    fn post(&self, message: u32) {
        let _ = hidden_window::post(HWND(self.window as _), message);
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.post(LEAVE);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Make the window and its icon, on the thread that runs them.
fn open(
    says: Arc<Mutex<Says>>,
    clicked: Box<dyn Fn() + Send>,
    seen: Sender<()>,
) -> io::Result<HWND> {
    // Explorer sends this when it starts again: its icons are gone then.
    // SAFETY: the name is a string that ends with a zero.
    let restarted = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    let shared = says.clone();
    let window = hidden_window::create(
        CLASS,
        Box::new(move |window, message, _, l| {
            match message {
                CLICKED => match (l.0 as u32) & 0xffff {
                    // Both a click and Enter; a right click has no menu, so
                    // it does the same.
                    NIN_SELECT | WM_CONTEXTMENU => clicked(),
                    NIN_BALLOONUSERCLICK => {
                        clicked();
                        let _ = seen.send(());
                    }
                    NIN_BALLOONHIDE | NIN_BALLOONTIMEOUT => {
                        let _ = seen.send(());
                    }
                    _ => {}
                },
                CHANGED => change(window, &mut lock(&shared)),
                LEAVE => {
                    take_away(window);
                    hidden_window::close(window);
                }
                WM_CLOSE => {
                    take_away(window);
                    std::process::exit(0);
                }
                _ if message == restarted => {
                    let _ = add(window, &lock(&shared).tip);
                }
                _ => return None,
            }
            Some(LRESULT(0))
        }),
    )?;
    // Bound first: the lock must not be held while the window goes.
    let added = add(window, &lock(&says).tip);
    if let Err(e) = added {
        hidden_window::close(window);
        return Err(e);
    }
    Ok(window)
}

fn add(window: HWND, tip: &str) -> io::Result<()> {
    let mut icon = icon(window);
    icon.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    icon.uCallbackMessage = CLICKED;
    icon.hIcon = picture();
    put(&mut icon.szTip, tip, TIP);
    // SAFETY: a complete description, valid for the call.
    if !unsafe { Shell_NotifyIconW(NIM_ADD, &icon) }.as_bool() {
        return Err(io::Error::last_os_error());
    }
    icon.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    // SAFETY: as above.
    let _ = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &icon) };
    Ok(())
}

fn change(window: HWND, says: &mut Says) {
    let mut icon = icon(window);
    icon.uFlags = NIF_TIP | NIF_SHOWTIP;
    put(&mut icon.szTip, &says.tip, TIP);
    if let Some((title, text, wrong)) = says.notice.take() {
        icon.uFlags |= NIF_INFO;
        icon.dwInfoFlags = NIIF_RESPECT_QUIET_TIME | if wrong { NIIF_WARNING } else { NIIF_INFO };
        put(&mut icon.szInfoTitle, &title, TITLE);
        put(&mut icon.szInfo, &text, TEXT);
    }
    // SAFETY: a complete description, valid for the call.
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &icon) };
}

fn take_away(window: HWND) {
    // SAFETY: as in `change`.
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &icon(window)) };
}

/// The icon of `window`, which has one.
fn icon(window: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: 1,
        ..Default::default()
    }
}

/// The program's own icon (resource 1), or a plain one.
fn picture() -> HICON {
    // SAFETY: names no module, so this is the program itself, and 1 is a
    // resource's number in the place of a name, as Windows takes it.
    unsafe {
        GetModuleHandleW(None)
            .and_then(|module| LoadIconW(Some(module.into()), PCWSTR(1 as _)))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default()
    }
}

/// Write `text` into `place`, cut to `most` units, with a zero behind it.
fn put(place: &mut [u16], text: &str, most: usize) {
    place.fill(0);
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut length = units.len().min(most);
    // Not through the middle of a character that takes two.
    if length < units.len() && (0xd800..0xdc00).contains(&units[length - 1]) {
        length -= 1;
    }
    place[..length].copy_from_slice(&units[..length]);
}

fn lock(says: &Mutex<Says>) -> MutexGuard<'_, Says> {
    says.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_texts_are_cut_between_characters() {
        let mut place = [7u16; 8];
        put(&mut place, "abc", 7);
        assert_eq!(place, [97, 98, 99, 0, 0, 0, 0, 0]);
        put(&mut place, "abcdef\u{1f426}", 7);
        assert_eq!(place, [97, 98, 99, 100, 101, 102, 0, 0]);
    }
}
