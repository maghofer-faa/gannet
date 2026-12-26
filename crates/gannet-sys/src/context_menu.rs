//! The program behind an entry in Explorer's context menu.
//!
//! An entry with a plain command line starts the program once for every
//! selected file, and Windows then limits how many may be selected. With a
//! `DelegateExecute` value it asks a COM object instead and hands it the whole
//! selection in one call. The object lives in a program of its own
//! (`LocalServer32`), so nothing of gannet is loaded into Explorer. Windows
//! starts that program when none serves the object yet; one that already
//! does gets the call.

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStringExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use windows::Win32::Foundation::{CLASS_E_NOAGGREGATION, E_FAIL, E_NOTIMPL, E_POINTER, POINT};
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoAllowSetForegroundWindow, CoCreateInstance,
    CoInitializeEx, CoRegisterClassObject, CoTaskMemFree, IClassFactory, IClassFactory_Impl,
    REGCLS_MULTIPLEUSE,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    IExecuteCommand, IExecuteCommand_Impl, ILFree, IObjectWithSelection, IObjectWithSelection_Impl,
    IShellItemArray, SHCreateShellItemArrayFromIDLists, SHParseDisplayName, SIGDN_FILESYSPATH,
};
use windows::core::{
    BOOL, GUID, HSTRING, IUnknown, Interface as _, PCWSTR, Ref, Result, implement,
};

/// Takes the selected files and folders; `false` if it can't any more.
type Take = Arc<dyn Fn(Vec<PathBuf>) -> bool + Send + Sync>;

/// Serve the object `class` until this process ends: `take` gets what was
/// selected, once for each click on the entry. It is called on another
/// thread, while Explorer waits for it.
pub fn serve(
    class: u128,
    take: impl Fn(Vec<PathBuf>) -> bool + Send + Sync + 'static,
) -> io::Result<()> {
    let (done, registered) = mpsc::channel();
    std::thread::Builder::new()
        .name("context-menu".into())
        .spawn(move || {
            let result = register(&GUID::from_u128(class), Arc::new(take));
            let serving = result.is_ok();
            let _ = done.send(result);
            // COM answers on threads of its own for as long as this one,
            // which has set it up, is there.
            if serving {
                loop {
                    std::thread::park();
                }
            }
        })?;
    registered
        .recv()
        .map_err(io::Error::other)?
        .map_err(io::Error::from)
}

/// Hand `paths` to the program that serves the object `class`, as a click on
/// the entry does. Windows starts it when none runs and it is installed; when
/// one does, it may come to the front.
pub fn hand_over(class: u128, paths: &[PathBuf]) -> io::Result<()> {
    let mut lists: Vec<*const ITEMIDLIST> = Vec::with_capacity(paths.len());
    // SAFETY: COM is set up for this thread first (it may have been, in either
    // way). Every ID list comes from Windows, is used while it is valid, and
    // is freed once.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let mut handed = Ok(());
        for path in paths {
            let mut list = std::ptr::null_mut();
            handed = SHParseDisplayName(&HSTRING::from(path.as_path()), None, &mut list, 0, None);
            if handed.is_err() {
                break;
            }
            lists.push(list.cast_const());
        }
        let handed = handed.and_then(|()| {
            let items = SHCreateShellItemArrayFromIDLists(&lists)?;
            let click: IExecuteCommand =
                CoCreateInstance(&GUID::from_u128(class), None, CLSCTX_LOCAL_SERVER)?;
            click.cast::<IObjectWithSelection>()?.SetSelection(&items)?;
            // An error only means that the window stays behind.
            let _ = CoAllowSetForegroundWindow(&click, None);
            click.Execute()
        });
        for list in lists {
            ILFree(Some(list));
        }
        handed.map_err(io::Error::from)
    }
}

fn register(class: &GUID, take: Take) -> Result<()> {
    let factory: IClassFactory = Factory { take }.into();
    // SAFETY: this thread has no COM apartment yet, and never leaves the one
    // it gets here when this succeeds. `class` and `factory` are valid for
    // the call; COM keeps its own reference to the factory.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        CoRegisterClassObject(class, &factory, CLSCTX_LOCAL_SERVER, REGCLS_MULTIPLEUSE)?;
    }
    Ok(())
}

/// Makes a [`Click`] for each use of the entry.
#[implement(IClassFactory)]
struct Factory {
    take: Take,
}

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<'_, IUnknown>,
        iid: *const GUID,
        object: *mut *mut c_void,
    ) -> Result<()> {
        if object.is_null() || iid.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: not null, and COM passes a place for a pointer.
        unsafe { *object = std::ptr::null_mut() };
        if !outer.is_null() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let click: IExecuteCommand = Click {
            take: self.take.clone(),
            selection: Mutex::default(),
        }
        .into();
        // SAFETY: both are valid for this call, as checked above.
        unsafe { click.query(iid, object).ok() }
    }

    fn LockServer(&self, _: BOOL) -> Result<()> {
        // The window decides how long this process runs.
        Ok(())
    }
}

/// One use of the entry: Explorer says what is selected, then to go ahead.
#[implement(IExecuteCommand, IObjectWithSelection)]
struct Click {
    take: Take,
    selection: Mutex<Vec<PathBuf>>,
}

impl IObjectWithSelection_Impl for Click_Impl {
    fn SetSelection(&self, items: Ref<'_, IShellItemArray>) -> Result<()> {
        let paths = items.as_ref().map(paths).transpose()?.unwrap_or_default();
        *self
            .selection
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = paths;
        Ok(())
    }

    fn GetSelection(&self, _: *const GUID, object: *mut *mut c_void) -> Result<()> {
        if !object.is_null() {
            // SAFETY: not null, and COM passes a place for a pointer.
            unsafe { *object = std::ptr::null_mut() };
        }
        Err(E_NOTIMPL.into())
    }
}

impl IExecuteCommand_Impl for Click_Impl {
    fn SetKeyState(&self, _: u32) -> Result<()> {
        Ok(())
    }

    fn SetParameters(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }

    fn SetPosition(&self, _: &POINT) -> Result<()> {
        Ok(())
    }

    fn SetShowWindow(&self, _: i32) -> Result<()> {
        Ok(())
    }

    fn SetNoShowUI(&self, _: BOOL) -> Result<()> {
        Ok(())
    }

    fn SetDirectory(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }

    fn Execute(&self) -> Result<()> {
        let paths = std::mem::take(
            &mut *self
                .selection
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        if (self.take)(paths) {
            Ok(())
        } else {
            Err(E_FAIL.into())
        }
    }
}

/// The paths of `items`; one that is not a file or folder (a printer, say)
/// has none and is left out.
fn paths(items: &IShellItemArray) -> Result<Vec<PathBuf>> {
    // SAFETY: a valid array, used on the thread that got it, as are the
    // items it gives out.
    let count = unsafe { items.GetCount() }?;
    let mut paths = Vec::with_capacity(count as usize);
    for i in 0..count {
        // SAFETY: as above.
        let Ok(path) = (unsafe {
            items
                .GetItemAt(i)
                .and_then(|item| item.GetDisplayName(SIGDN_FILESYSPATH))
        }) else {
            continue;
        };
        // SAFETY: on success this is a string that ends with a zero, which is
        // ours to free, and not used after that.
        unsafe {
            paths.push(std::ffi::OsString::from_wide(path.as_wide()).into());
            CoTaskMemFree(Some(path.as_ptr().cast()));
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As Explorer does it, only that the program runs already.
    #[test]
    fn a_click_hands_over_the_whole_selection_once() {
        let class = 0x5f0c_64a2_9a3e_4a0b_8d0d_0000_0000_0000 | u128::from(std::process::id());
        let (send, clicks) = mpsc::channel();
        let send = Mutex::new(send);
        serve(class, move |paths| send.lock().unwrap().send(paths).is_ok()).unwrap();

        let dir = tempfile::tempdir().unwrap();
        // More than the 15 files Windows starts a plain command for.
        let mut selected: Vec<PathBuf> = (0..40)
            .map(|i| dir.path().join(format!("\u{fc}ber {i}.mov")))
            .collect();
        for file in &selected {
            std::fs::write(file, "x").unwrap();
        }
        selected.push(dir.path().join("reel 1"));
        std::fs::create_dir(&selected[40]).unwrap();

        hand_over(class, &selected).unwrap();
        // Windows writes out short names (RUNNER~1) in the paths it gives.
        let full = |paths: &[PathBuf]| -> Vec<PathBuf> {
            paths.iter().map(|p| p.canonicalize().unwrap()).collect()
        };
        assert_eq!(full(&clicks.try_recv().unwrap()), full(&selected));
        assert!(clicks.try_recv().is_err(), "one call for all");

        // The window is gone: Explorer hears that it did not work.
        drop(clicks);
        assert!(hand_over(class, &selected).is_err());
    }
}
