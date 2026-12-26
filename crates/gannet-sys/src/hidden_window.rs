//! A window that is never shown and only takes messages: Windows tells
//! windows, not programs, about shortcuts, the clipboard and the icons beside
//! the clock.
//!
//! It is a top-level window, so that the installer finds it by its class and
//! can ask the program behind it to end (`WM_CLOSE`).

use std::io;

use windows::Win32::Foundation::{ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW,
    GetWindowLongPtrW, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SetWindowLongPtrW,
    WM_CLOSE, WM_DESTROY, WM_NCDESTROY, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{Error, HSTRING, PCWSTR};

/// Takes the window's messages; `None` leaves one to Windows. It may be
/// called again while it answers, as Windows delivers messages during calls
/// to other programs.
pub(crate) type Handler = Box<dyn Fn(HWND, u32, WPARAM, LPARAM) -> Option<LRESULT>>;

/// Make a hidden window of `class`, which hands its messages to `handler`.
/// It belongs to this thread, which has to call [`run`] then.
pub(crate) fn create(class: &str, handler: Handler) -> io::Result<HWND> {
    let name = HSTRING::from(class);
    // SAFETY: names no module, so this is the program itself.
    let module = unsafe { GetModuleHandleW(None) }?;
    let description = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(procedure),
        hInstance: module.into(),
        lpszClassName: PCWSTR(name.as_ptr()),
        ..Default::default()
    };
    // SAFETY: the description and the name in it are valid for the call;
    // Windows copies them.
    if unsafe { RegisterClassExW(&description) } == 0 {
        let error = Error::from_thread();
        if error.code() != ERROR_CLASS_ALREADY_EXISTS.to_hresult() {
            return Err(error.into());
        }
    }
    // SAFETY: the class is registered, with a procedure that lives as long
    // as the program.
    let window = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            &name,
            &name,
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(module.into()),
            None,
        )
    }?;
    let handler = Box::into_raw(Box::new(handler));
    // SAFETY: the window was just made by this thread. `procedure` takes the
    // handler back when the window goes.
    unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, handler as isize) };
    Ok(window)
}

/// Deliver messages to this thread's windows until one of them is gone.
pub(crate) fn run() {
    let mut message = MSG::default();
    // SAFETY: `message` is valid for writes, and then holds a message.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            DispatchMessageW(&message);
        }
    }
}

/// Send `message` to `window`, of whatever thread, without waiting.
pub(crate) fn post(window: HWND, message: u32) -> io::Result<()> {
    // SAFETY: carries no pointers; a window that is gone is an error.
    unsafe { PostMessageW(Some(window), message, WPARAM(0), LPARAM(0)) }.map_err(io::Error::from)
}

/// Close `window`, which belongs to this thread: [`run`] then returns.
pub(crate) fn close(window: HWND) {
    // SAFETY: a window that is gone already is an error, and nothing else.
    let _ = unsafe { DestroyWindow(window) };
}

/// The windows' procedure.
unsafe extern "system" fn procedure(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: only `create` sets this, to a handler that stays until
    // WM_NCDESTROY, the last message of a window. Windows calls this on the
    // thread that made the window.
    let handler = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *mut Handler;
    if message == WM_NCDESTROY && !handler.is_null() {
        // SAFETY: as above; it is taken back once, as the window forgets it.
        unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, 0);
            drop(Box::from_raw(handler));
        }
    } else if !handler.is_null() {
        // SAFETY: as above.
        if let Some(answer) = unsafe { (*handler)(window, message, w, l) } {
            return answer;
        }
    }
    match message {
        WM_CLOSE => close(window),
        // SAFETY: only ends this thread's `run`.
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        // SAFETY: passes on what Windows gave.
        _ => return unsafe { DefWindowProcW(window, message, w, l) },
    }
    LRESULT(0)
}
