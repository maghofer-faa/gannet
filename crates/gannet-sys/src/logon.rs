//! What Windows starts when this user logs in: the values under
//! `Software\Microsoft\Windows\CurrentVersion\Run`.

use std::io;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::core::{HSTRING, PCWSTR, w};

const RUN: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");

/// Whether something is started at logon under `name`.
pub fn has(name: &str) -> bool {
    // SAFETY: the names end with a zero and are valid for the call, which
    // is given no place to write to.
    let found = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN,
            &HSTRING::from(name),
            RRF_RT_REG_SZ,
            None,
            None,
            None,
        )
    };
    found == ERROR_SUCCESS
}

/// Start `command` at each logon, under `name`.
pub fn set(name: &str, command: &str) -> io::Result<()> {
    let text: Vec<u16> = command.encode_utf16().chain([0]).collect();
    // SAFETY: the names end with a zero, and the text is as long as said;
    // all are valid for the call.
    result(unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            RUN,
            &HSTRING::from(name),
            REG_SZ.0,
            Some(text.as_ptr().cast()),
            (text.len() * size_of::<u16>()) as u32,
        )
    })
}

/// No longer start what is under `name`.
pub fn remove(name: &str) -> io::Result<()> {
    // SAFETY: the names end with a zero and are valid for the call.
    let done = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, &HSTRING::from(name)) };
    if done == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    result(done)
}

fn result(code: WIN32_ERROR) -> io::Result<()> {
    code.ok().map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_is_added_and_taken_out_again() {
        let name = format!("gannet test {}", std::process::id());
        assert!(!has(&name));
        // Harmless if this test is stopped here.
        set(&name, "cmd /c rem").unwrap();
        assert!(has(&name));
        remove(&name).unwrap();
        assert!(!has(&name));
        remove(&name).unwrap();
    }
}
