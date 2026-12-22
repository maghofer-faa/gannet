//! Keep the window above all others (the title bar's pin). Windows only for
//! now: GPUI has no such setting, so the window's handle is used directly.

use gpui_kit::Window;

/// Whether this platform can pin a window on top.
pub const SUPPORTED: bool = cfg!(windows);

/// Put `window` above all others (`on`) or back among them. Returns
/// whether that worked.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn set_on_top(window: &Window, on: bool) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    };
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return false;
    };
    let RawWindowHandle::Win32(h) = handle.as_raw() else {
        return false;
    };
    let after = if on { HWND_TOPMOST } else { HWND_NOTOPMOST };
    // SAFETY: `h.hwnd` is this window's live handle; the call changes only
    // its z-order (no move, size or activation).
    unsafe {
        SetWindowPos(
            h.hwnd.get() as _,
            after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        ) != 0
    }
}

#[cfg(not(windows))]
pub fn set_on_top(_window: &Window, _on: bool) -> bool {
    false
}
