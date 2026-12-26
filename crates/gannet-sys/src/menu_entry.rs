//! Entries in Explorer's context menu: verbs under `Software\Classes`, which
//! the installer or the window add for this user, or the installer for
//! everyone.
//!
//! An entry that the user turned off leaves [`HIDDEN`] in its key. Windows
//! then hides it, also one that was installed for everyone, and also after an
//! update has written it again.

use std::io;
use std::path::Path;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, REG_SZ, RRF_RT_REG_SZ, RegDeleteTreeW,
    RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
use windows::core::{GUID, HSTRING};

const CLASSES: &str = r"Software\Classes";
/// Windows leaves out an entry whose key has this value.
const HIDDEN: &str = "LegacyDisable";
/// In the key of an entry that was turned on here and not in the installer,
/// which then doesn't remove it. The installer knows the name.
const FROM_SETTINGS: &str = "FromSettings";
/// The text of an entry; one without is not there.
const TEXT: &str = "MUIVerb";

/// An entry, which may be in several menus.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    /// What it says.
    pub text: &'static str,
    /// Its keys below `Software\Classes`, one for each menu.
    pub keys: &'static [&'static str],
    /// What a click does.
    pub click: Click,
}

/// What a click on an entry does.
#[derive(Debug, Clone, Copy)]
pub enum Click {
    /// Hands everything selected to this object of the program
    /// ([`crate::context_menu`]).
    Object(u128),
    /// Starts the program with these arguments.
    Run(&'static str),
}

impl Entry {
    /// Whether it is in the menus.
    pub fn is_on(&self) -> bool {
        self.keys.iter().any(|key| {
            let key = format!(r"{CLASSES}\{key}");
            let anyone =
                |name| has(HKEY_CURRENT_USER, &key, name) || has(HKEY_LOCAL_MACHINE, &key, name);
            anyone(TEXT) && !anyone(HIDDEN)
        })
    }

    /// Put it into the menus of this user, to start `program`, or take it
    /// out.
    pub fn set(&self, on: bool, program: &Path) -> io::Result<()> {
        let done = self.write(on, program);
        // Explorer looks again.
        // SAFETY: this event takes no pointers.
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
        done
    }

    fn write(&self, on: bool, program: &Path) -> io::Result<()> {
        let program = format!("\"{}\"", program.display());
        for key in self.keys {
            let key = format!(r"{CLASSES}\{key}");
            remove(&key)?;
            if !on {
                set(&key, HIDDEN, "")?;
                continue;
            }
            // Installed for everyone, it is there again now.
            if has(HKEY_LOCAL_MACHINE, &key, TEXT) {
                continue;
            }
            set(&key, FROM_SETTINGS, "")?;
            set(&key, "Icon", &program)?;
            let command = format!(r"{key}\command");
            match self.click {
                Click::Object(class) => {
                    set(&key, "MultiSelectModel", "Player")?;
                    set(&command, "DelegateExecute", &braced(class))?;
                }
                Click::Run(args) => set(&command, "", &format!("{program} {args}"))?,
            }
            // Last, as it is there with this.
            set(&key, TEXT, self.text)?;
        }
        let Click::Object(class) = self.click else {
            return Ok(());
        };
        let class = format!(r"{CLASSES}\CLSID\{}", braced(class));
        remove(&class)?;
        if on && !has(HKEY_LOCAL_MACHINE, &format!(r"{class}\LocalServer32"), "") {
            set(&class, "", self.text)?;
            set(&format!(r"{class}\LocalServer32"), "", &program)?;
        }
        Ok(())
    }
}

/// `{C1385FDB-…}`, as the registry names classes.
fn braced(class: u128) -> String {
    format!("{{{:?}}}", GUID::from_u128(class))
}

fn has(root: HKEY, key: &str, name: &str) -> bool {
    // SAFETY: the names end with a zero and are valid for the call, which is
    // given no place to write to.
    let found = unsafe {
        RegGetValueW(
            root,
            &HSTRING::from(key),
            &HSTRING::from(name),
            RRF_RT_REG_SZ,
            None,
            None,
            None,
        )
    };
    found == ERROR_SUCCESS
}

/// Write a text for this user; an empty `name` is the key's own.
fn set(key: &str, name: &str, text: &str) -> io::Result<()> {
    let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // SAFETY: the names end with a zero, and the text is as long as said; all
    // are valid for the call.
    result(unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(name),
            REG_SZ.0,
            Some(text.as_ptr().cast()),
            (text.len() * size_of::<u16>()) as u32,
        )
    })
}

/// Remove this user's `key` with all that is in it.
fn remove(key: &str) -> io::Result<()> {
    // SAFETY: the name ends with a zero and is valid for the call.
    let done = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(key)) };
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

    /// Below a type of files that nothing has, so that no menu shows it.
    const ENTRY: Entry = Entry {
        text: "gannet test",
        keys: &[
            r".gannet-test\shell\gannet.one",
            r".gannet-test\shell\gannet.two",
        ],
        click: Click::Run("--paste \"%V\""),
    };

    #[test]
    fn an_entry_that_was_turned_off_stays_off_when_it_is_written_again() {
        let key = format!(r"{CLASSES}\{}", ENTRY.keys[1]);
        assert!(!ENTRY.is_on());
        ENTRY
            .set(true, Path::new(r"C:\gannet\gannet-gui.exe"))
            .unwrap();
        assert!(ENTRY.is_on());
        assert!(has(HKEY_CURRENT_USER, &format!(r"{key}\command"), ""));
        assert!(has(HKEY_CURRENT_USER, &key, FROM_SETTINGS));

        ENTRY.set(false, Path::new("")).unwrap();
        assert!(!ENTRY.is_on());
        assert!(!has(HKEY_CURRENT_USER, &format!(r"{key}\command"), ""));
        // As an update does.
        for key in ENTRY.keys {
            set(&format!(r"{CLASSES}\{key}"), TEXT, ENTRY.text).unwrap();
        }
        assert!(!ENTRY.is_on());

        ENTRY
            .set(true, Path::new(r"C:\gannet\gannet-gui.exe"))
            .unwrap();
        assert!(ENTRY.is_on());
        remove(&format!(r"{CLASSES}\.gannet-test")).unwrap();
        assert!(!ENTRY.is_on());
    }

    #[test]
    fn classes_are_written_as_the_registry_has_them() {
        assert_eq!(
            braced(0xc1385fdb_20e1_4067_9828_22633533c4ea),
            "{C1385FDB-20E1-4067-9828-22633533C4EA}"
        );
    }
}
