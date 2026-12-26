//! A shortcut that pastes with gannet, in every file manager this knows.
//!
//! The shortcut is taken from other programs only while it means something: a
//! window of a file manager is in front and files are on the clipboard. At
//! any other time the keys are not registered, and do what they always did.
//! Windows tells about both, so nothing is polled, and no key press but this
//! one is ever seen here.
//!
//! Which folder is open, Explorer says through its documented automation
//! objects and Arke through its integration API (`docs/integration.md` there).

use std::cell::{Cell, RefCell};
use std::ffi::{OsString, c_void};
use std::io;
use std::os::windows::ffi::OsStringExt as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    IServiceProvider,
};
use windows::Win32::System::DataExchange::{AddClipboardFormatListener, COPYDATASTRUCT};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, IFolderView, IPersistFolder2, IShellBrowser, IShellWindows, KF_FLAG_DEFAULT,
    SHGetKnownFolderPath, SHGetNameFromIDList, SID_STopLevelBrowser, SIGDN_FILESYSPATH,
    ShellWindows,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, EVENT_SYSTEM_FOREGROUND, FindWindowExW, FindWindowW, GetClassNameW,
    GetForegroundWindow, KillTimer, SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetTimer,
    WINEVENT_OUTOFCONTEXT, WM_APP, WM_CLIPBOARDUPDATE, WM_CLOSE, WM_COPYDATA, WM_HOTKEY, WM_TIMER,
};
use windows::core::{HSTRING, Interface as _, PWSTR, w};

use crate::{clipboard, hidden_window};

/// The class of the hidden window that waits for the shortcut.
pub const CLASS: &str = "gannet.paste-key";

/// The shortcut's number in this window.
const KEY: i32 = 1;
/// Another window came to the front.
const FRONT_CHANGED: u32 = WM_APP + 1;
/// Windows may say so while the window before still counts as the one in
/// front: a second look follows after this time.
const AGAIN: usize = 1;
const AGAIN_AFTER_MS: u32 = 200;

/// How long the program that waits for the shortcut may take to end.
const ENDS_WITHIN: Duration = Duration::from_secs(3);

/// What marks a message as Arke's ("ARKE").
const ARKE: usize = 0x454B_5241;
const ARKE_ASKED: &[u8] = br#"{"v":1,"cmd":"state","selection":false}"#;
/// How long Arke may take to answer.
const ARKE_ANSWERS_MS: u32 = 1000;

/// The keys of the shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Keys {
    /// Held with it: Ctrl.
    pub ctrl: bool,
    /// Alt.
    pub alt: bool,
    /// Shift.
    pub shift: bool,
    /// The Windows key.
    pub win: bool,
    /// The key itself, by Windows' number (a virtual-key code).
    pub key: u16,
}

impl Keys {
    /// Take them from all other programs, for `window` of this thread or for
    /// the thread itself. An error if another program has them.
    fn take(self, window: Option<HWND>) -> windows::core::Result<()> {
        let mut held = MOD_NOREPEAT;
        for (is_held, key) in [
            (self.ctrl, MOD_CONTROL),
            (self.alt, MOD_ALT),
            (self.shift, MOD_SHIFT),
            (self.win, MOD_WIN),
        ] {
            if is_held {
                held |= key;
            }
        }
        // SAFETY: takes numbers, and a window of this thread or none.
        unsafe { RegisterHotKey(window, KEY, held, u32::from(self.key)) }
    }

    /// Give back what [`Self::take`] took.
    fn give_back(window: Option<HWND>) {
        // SAFETY: as in `take`; an error only means that there was nothing.
        let _ = unsafe { UnregisterHotKey(window, KEY) };
    }
}

/// The file manager's window the shortcut was pressed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Front {
    /// Explorer or the desktop, with the folder it shows. `None` for a place
    /// that is no folder, such as This PC.
    Explorer(Option<PathBuf>),
    /// Arke: the window's handle, and what Arke says about all its windows,
    /// as JSON. `None` if it didn't answer.
    Arke(usize, Option<String>),
}

/// The file managers known here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Manager {
    Explorer,
    Desktop,
    Arke,
}

thread_local! {
    /// The hidden window of this thread, for the hook, which Windows gives
    /// nothing of ours.
    static WINDOW: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
}

/// Call `pressed` whenever `keys` are pressed, until [`stop`]. Returns
/// at once if a program does so already.
pub fn run(keys: Keys, pressed: impl Fn(Front) + 'static) -> io::Result<()> {
    let (_mark, before) = crate::mark::Mark::hold(CLASS)?;
    if before {
        return Ok(());
    }
    // SAFETY: this thread has no COM apartment yet, and keeps this one until
    // the program ends.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
    let taken = Cell::new(false);
    let answer = RefCell::new(None);
    let window = hidden_window::create(
        CLASS,
        Box::new(move |window, message, _, l| {
            match message {
                WM_CLIPBOARDUPDATE => take_key(window, keys, &taken),
                FRONT_CHANGED => {
                    take_key(window, keys, &taken);
                    // SAFETY: a timer of this thread's window, without a
                    // procedure; set again, it starts anew.
                    unsafe { SetTimer(Some(window), AGAIN, AGAIN_AFTER_MS, None) };
                }
                WM_TIMER => {
                    // SAFETY: the timer set above.
                    let _ = unsafe { KillTimer(Some(window), AGAIN) };
                    take_key(window, keys, &taken);
                }
                WM_HOTKEY => match in_front(window, &answer) {
                    Some(front) => pressed(front),
                    // The keys should be free here.
                    None => take_key(window, keys, &taken),
                },
                WM_COPYDATA => {
                    // SAFETY: with this message Windows gives a description
                    // that is valid until this returns.
                    let data = unsafe { &*(l.0 as *const COPYDATASTRUCT) };
                    if data.dwData != ARKE || data.lpData.is_null() {
                        return Some(LRESULT(0));
                    }
                    // SAFETY: as above, for the bytes it describes.
                    let bytes = unsafe {
                        std::slice::from_raw_parts(data.lpData.cast::<u8>(), data.cbData as usize)
                    };
                    answer.replace(Some(String::from_utf8_lossy(bytes).into_owned()));
                    return Some(LRESULT(1));
                }
                _ => return None,
            }
            Some(LRESULT(0))
        }),
    )?;
    WINDOW.set(window);
    // SAFETY: the window belongs to this thread. Windows forgets it when it
    // goes.
    unsafe { AddClipboardFormatListener(window) }?;
    // SAFETY: the procedure lives as long as the program and is called on
    // this thread, while it waits for messages.
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(front_changed),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    };
    if hook.is_invalid() {
        return Err(io::Error::other(
            "Windows doesn't say which window is in front",
        ));
    }
    hidden_window::post(window, FRONT_CHANGED)?;
    hidden_window::run();
    // SAFETY: the hook set above, on the same thread.
    let _ = unsafe { UnhookWinEvent(hook) };
    Ok(())
}

/// Whether a program of this session waits for the shortcut.
pub fn running() -> bool {
    crate::mark::held(CLASS)
}

/// Tell the program that waits for the shortcut to end, and wait until it has.
pub fn stop() -> io::Result<()> {
    let until = Instant::now() + ENDS_WITHIN;
    while running() {
        // SAFETY: the name is valid for the call.
        if let Ok(window) = unsafe { FindWindowW(&HSTRING::from(CLASS), None) } {
            // It may be gone by now.
            let _ = hidden_window::post(window, WM_CLOSE);
        }
        if Instant::now() > until {
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// Whether `keys` can be had: `false` if another program has taken them for
/// itself, everywhere. Only asked while no program waits for them here.
pub fn free(keys: Keys) -> bool {
    let had = keys.take(None).is_ok();
    if had {
        Keys::give_back(None);
    }
    had
}

/// Let the program `process` bring its window to the front. Windows lets a
/// program give this on only shortly after the user did something in it, such
/// as pressing its shortcut.
pub fn let_to_front(process: u32) {
    // SAFETY: takes a number; an error only means that the window stays
    // behind.
    let _ = unsafe { AllowSetForegroundWindow(process) };
}

/// Take the keys if they mean something now, or else give them back.
fn take_key(window: HWND, keys: Keys, taken: &Cell<bool>) {
    // SAFETY: only asks.
    let wanted = manager(unsafe { GetForegroundWindow() }).is_some() && clipboard::has_files();
    if wanted == taken.get() {
        return;
    }
    if wanted {
        // Another program may have them: tried again at the next change.
        taken.set(keys.take(Some(window)).is_ok());
    } else {
        Keys::give_back(Some(window));
        taken.set(false);
    }
}

unsafe extern "system" fn front_changed(
    _: HWINEVENTHOOK,
    _: u32,
    _: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    let _ = hidden_window::post(WINDOW.get(), FRONT_CHANGED);
}

/// Which file manager `window` belongs to.
fn manager(window: HWND) -> Option<Manager> {
    let mut class = [0; 64];
    // SAFETY: writes no more than fits; no window, or one that is gone, has
    // no class.
    let length = unsafe { GetClassNameW(window, &mut class) };
    let class = String::from_utf16_lossy(&class[..usize::try_from(length).ok()?]);
    match class.as_str() {
        "CabinetWClass" => Some(Manager::Explorer),
        // The second one while a picture slides over the desktop.
        "Progman" | "WorkerW" => Some(Manager::Desktop),
        "ArkeWindow" => Some(Manager::Arke),
        _ => None,
    }
}

/// The file manager in front, and what it shows.
fn in_front(own: HWND, answer: &RefCell<Option<String>>) -> Option<Front> {
    // SAFETY: only asks.
    let window = unsafe { GetForegroundWindow() };
    Some(match manager(window)? {
        Manager::Explorer => Front::Explorer(shown_in(window).ok().flatten()),
        Manager::Desktop => Front::Explorer(desktop().ok()),
        Manager::Arke => {
            answer.take();
            ask_arke(own, window);
            Front::Arke(window.0 as usize, answer.take())
        }
    })
}

/// Ask Arke what it shows. The answer comes to `own` as a message, while
/// this waits.
fn ask_arke(own: HWND, window: HWND) {
    let question = COPYDATASTRUCT {
        dwData: ARKE,
        cbData: ARKE_ASKED.len() as u32,
        lpData: ARKE_ASKED.as_ptr() as *mut c_void,
    };
    // SAFETY: the question and its bytes are valid for the call, and only
    // read. Windows copies them for the other program.
    unsafe {
        SendMessageTimeoutW(
            window,
            WM_COPYDATA,
            WPARAM(own.0 as usize),
            LPARAM(&raw const question as isize),
            SMTO_ABORTIFHUNG,
            ARKE_ANSWERS_MS,
            None,
        );
    }
}

/// The folder that Explorer's `window` shows, in the tab that is in front.
fn shown_in(window: HWND) -> windows::core::Result<Option<PathBuf>> {
    // SAFETY: COM is set up on this thread (`run`). All objects are used on
    // it, and checked by the bindings.
    unsafe {
        // Since tabs came, all of a window's tabs are listed with the same
        // window; the one in front is its first child of this class. Without
        // tabs, the browser is the window itself.
        let tab = FindWindowExW(Some(window), None, w!("ShellTabWindowClass"), None);
        let wanted = tab.unwrap_or(window);
        let open: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)?;
        for i in 0..open.Count()? {
            let Ok(browser) = open
                .Item(&VARIANT::from(i))
                .and_then(|w| w.cast::<IServiceProvider>())
                .and_then(|w| w.QueryService::<IShellBrowser>(&SID_STopLevelBrowser))
            else {
                continue;
            };
            if browser.GetWindow() != Ok(wanted) {
                continue;
            }
            let folder: IPersistFolder2 = browser
                .QueryActiveShellView()?
                .cast::<IFolderView>()?
                .GetFolder()?;
            let list = folder.GetCurFolder()?;
            let path = SHGetNameFromIDList(list, SIGDN_FILESYSPATH);
            CoTaskMemFree(Some(list.cast_const().cast()));
            // No path: a place that is no folder.
            return Ok(path.ok().map(taken));
        }
    }
    Ok(None)
}

fn desktop() -> windows::core::Result<PathBuf> {
    // SAFETY: names a folder of this user; gives a string that is ours.
    unsafe { SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None) }.map(taken)
}

/// The path in a string that Windows made for us.
fn taken(text: PWSTR) -> PathBuf {
    // SAFETY: called with strings that a call has just given to us: they end
    // with a zero, are freed here, and not used after that.
    unsafe {
        let path = OsString::from_wide(text.as_wide()).into();
        CoTaskMemFree(Some(text.as_ptr().cast()));
        path
    }
}
