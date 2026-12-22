//! Keep the window above all others (the title bar's pin). GPUI has no such
//! setting: on Windows the window's handle is used directly, on Linux the
//! desktop has to offer it, and of those only COSMIC does. Elsewhere the menu
//! of the desktop itself (a right click on the title bar) often has it.

use gpui_kit::Window;

#[cfg(target_os = "linux")]
mod cosmic;

/// What the pin says while it is off. COSMIC's pinned windows also stay when
/// the workspace changes.
pub const HINT: &str = if cfg!(target_os = "linux") {
    "Keep gannet on top, on every workspace"
} else {
    "Keep gannet on top"
};

/// Whether a window can be pinned on top here.
#[cfg(target_os = "linux")]
pub fn supported() -> bool {
    cosmic::supported()
}

/// Whether a window can be pinned on top here.
#[cfg(not(target_os = "linux"))]
pub const fn supported() -> bool {
    cfg!(windows)
}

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

/// Put the window above all others (`on`) or back among them. Returns
/// whether that worked.
#[cfg(target_os = "linux")]
pub fn set_on_top(_window: &Window, on: bool) -> bool {
    match cosmic::set_sticky(crate::WINDOW_TITLE, on) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("gannet-gui: cannot change the pin: {e}");
            false
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn set_on_top(_window: &Window, _on: bool) -> bool {
    false
}
