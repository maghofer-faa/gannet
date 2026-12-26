//! What Windows starts when this user logs in: the values under
//! `Software\Microsoft\Windows\CurrentVersion\Run`. The user can turn each off
//! in Windows too (Settings, Task Manager), which leaves the value there and
//! notes it in another key.

use std::io;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW,
    RegSetKeyValueW,
};
use windows::core::{HSTRING, PCWSTR, w};

const RUN: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
/// Has a value with the same name for what was turned off in Windows, and
/// maybe for what was turned on again.
const APPROVED: PCWSTR =
    w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");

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
    found == ERROR_SUCCESS && !turned_off(name)
}

/// Whether the user turned `name` off in Windows: the first byte is then odd
/// (Microsoft doesn't document this; Task Manager writes 2 for on, 3 for off).
fn turned_off(name: &str) -> bool {
    let mut data = [0u8; 64];
    let mut len = data.len() as u32;
    // SAFETY: the names end with a zero, and `len` is the size of `data`; all
    // are valid for the call.
    let found = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            APPROVED,
            &HSTRING::from(name),
            RRF_RT_REG_BINARY,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut len),
        )
    };
    found == ERROR_SUCCESS && len > 0 && data[0] % 2 == 1
}

/// Start `command` at each logon, under `name`, also if that was turned off in
/// Windows.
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
    })?;
    delete(APPROVED, name)
}

/// No longer start what is under `name`.
pub fn remove(name: &str) -> io::Result<()> {
    delete(RUN, name)
}

fn delete(key: PCWSTR, name: &str) -> io::Result<()> {
    // SAFETY: the names end with a zero and are valid for the call.
    let done = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key, &HSTRING::from(name)) };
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
    use windows::Win32::System::Registry::REG_BINARY;

    use super::*;

    /// As Task Manager does.
    fn turn_off(name: &str) {
        let data = [3u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        // SAFETY: the names end with a zero, and the data is as long as said.
        result(unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                APPROVED,
                &HSTRING::from(name),
                REG_BINARY.0,
                Some(data.as_ptr().cast()),
                data.len() as u32,
            )
        })
        .unwrap();
    }

    #[test]
    fn a_program_is_added_and_taken_out_again() {
        let name = format!("gannet test {}", std::process::id());
        assert!(!has(&name));
        // Harmless if this test is stopped here.
        set(&name, "cmd /c rem").unwrap();
        assert!(has(&name));
        turn_off(&name);
        assert!(!has(&name));
        set(&name, "cmd /c rem").unwrap();
        assert!(has(&name));
        remove(&name).unwrap();
        assert!(!has(&name));
        remove(&name).unwrap();
    }
}
