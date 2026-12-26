//! Names that one program of the user's session holds, so that others can see
//! that it runs. Windows gives a name back when its program ends, however it
//! ends.

use std::io;

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::{CreateMutexW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
use windows::core::HSTRING;

/// A name that is held for as long as this lives.
#[derive(Debug)]
pub struct Mark(HANDLE);

// SAFETY: a mutex handle may be closed by any thread, and nothing else is done
// with it.
unsafe impl Send for Mark {}
// SAFETY: as above; a shared one can't be used for anything.
unsafe impl Sync for Mark {}

impl Mark {
    /// Hold `name`, whoever else does. Also says whether anyone did before.
    pub fn hold(name: &str) -> io::Result<(Self, bool)> {
        // SAFETY: the name is a string that ends with a zero, valid for the
        // call.
        let handle = unsafe { CreateMutexW(None, false, &full(name)) }?;
        // SAFETY: reads this thread's last error, which the call above sets
        // also when it works.
        let before = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        Ok((Self(handle), before))
    }

    /// Hold `name` if nobody does.
    pub fn only(name: &str) -> io::Result<Option<Self>> {
        let (mark, before) = Self::hold(name)?;
        Ok((!before).then_some(mark))
    }
}

impl Drop for Mark {
    fn drop(&mut self) {
        // SAFETY: opened by `hold`, and closed only here.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Whether a program of this session holds `name`.
pub fn held(name: &str) -> bool {
    // SAFETY: as in `hold`; the handle is closed at once.
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &full(name)) } {
        Ok(handle) => {
            drop(Mark(handle));
            true
        }
        Err(_) => false,
    }
}

fn full(name: &str) -> HSTRING {
    HSTRING::from(format!(r"Local\{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_held_until_the_last_one_lets_go() {
        let name = format!("gannet-test-{}", std::process::id());
        assert!(!held(&name));
        let (first, before) = Mark::hold(&name).unwrap();
        assert!(!before);
        let (second, before) = Mark::hold(&name).unwrap();
        assert!(before);
        drop(first);
        assert!(held(&name));
        drop(second);
        assert!(!held(&name));
    }

    #[test]
    fn a_name_for_one_is_free_again_once_that_one_lets_go() {
        let name = format!("gannet-test-one-{}", std::process::id());
        let only = Mark::only(&name).unwrap().unwrap();
        assert!(held(&name));
        assert!(Mark::only(&name).unwrap().is_none());
        drop(only);
        assert!(Mark::only(&name).unwrap().is_some());
        assert!(!held(&name));
    }
}
