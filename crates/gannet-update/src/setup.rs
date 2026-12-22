//! gannet as its Windows installer puts it there: the update is the new
//! installer, run silently.
//!
//! The installer closes the window, stops the agent, and opens the window
//! again; it is also what refuses while the agent is busy
//! (`installer/windows/gannet.iss`). Asking the agent here first only saves
//! starting it in vain.

use std::fs;
use std::io;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows_registry::{CURRENT_USER, Key, LOCAL_MACHINE};

use crate::{Installed, Installer, Progress, Release};

/// Where Setup notes down its installation: its AppId, and what Inno Setup
/// adds.
const INSTALLED: &str = concat!(
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\",
    "{6C3E7B0A-4F1D-4B8E-9A52-2D7C1E9F0B31}_is1"
);
/// What `gannet agent-busy` ends with when the agent should not be stopped.
const BUSY: i32 = 3;
/// What Setup ends with when it changed nothing, for the same reason.
const SETUP_REFUSED: i32 = 7;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The installed gannet that this program belongs to.
#[derive(Debug)]
pub(crate) struct Setup {
    /// Where it is installed.
    app: PathBuf,
    /// For downloads.
    folder: PathBuf,
}

impl Setup {
    pub(crate) fn of_this_program(folder: &Path) -> Result<Self, &'static str> {
        let exe = std::env::current_exe().ok();
        let app = exe.as_deref().and_then(Path::parent);
        let is_here = |root: &Key| app.is_some_and(|app| is_installed_in(root, app));
        if is_here(LOCAL_MACHINE) {
            return Err(
                "gannet is installed for all users of this PC, so an administrator \
                        updates it with the installer.",
            );
        }
        if !is_here(CURRENT_USER) {
            return Err(
                "This gannet was not installed with the installer, so it is updated by \
                        replacing its files.",
            );
        }
        let folder = folder.to_owned();
        delete_downloads(&folder);
        Ok(Self {
            app: app.unwrap_or(Path::new("")).to_owned(),
            folder,
        })
    }
}

impl Installer for Setup {
    fn fetch(&self, release: &Release, progress: &Progress) -> Result<PathBuf, String> {
        let name = format!("gannet-v{}-windows-x86_64-setup.exe", release.version);
        fs::create_dir_all(&self.folder)
            .map_err(|e| format!("can't make {}: {e}", self.folder.display()))?;
        let file = self.folder.join(&name);
        release.fetch(&name, &file, progress)?;
        Ok(file)
    }

    fn busy(&self) -> Result<Option<String>, String> {
        let output = Command::new(self.app.join("gannet.exe"))
            .arg("agent-busy")
            .arg(self.app.join("gannet-agent.exe"))
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("can't run gannet.exe: {e}"))?;
        match output.status.code() {
            Some(0) => Ok(None),
            Some(BUSY) => {
                let why = String::from_utf8_lossy(&output.stdout);
                Ok(Some(why.trim().to_owned()))
            }
            _ => Err("can't tell whether gannet is copying".into()),
        }
    }

    fn install(&self, file: &Path) -> Installed {
        let log = file.with_extension("log");
        // Without /STOPCOPIES, it refuses when a copy started meanwhile.
        let status = Command::new(file)
            .args([
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/CURRENTUSER",
                "/OPENWINDOW",
            ])
            .raw_arg(format!("/LOG=\"{}\"", log.display()))
            .status();
        match status.map(|s| s.code()) {
            // It has closed this window before; just in case.
            Ok(Some(0)) => Installed::Done,
            Ok(Some(SETUP_REFUSED)) => Installed::Busy("gannet is busy again.".into()),
            Ok(code) => Installed::Failed(format!(
                "Setup ended with {}; its log is {}",
                code.map_or("no exit code".into(), |c| format!("exit code {c}")),
                log.display()
            )),
            Err(e) => Installed::Failed(format!("can't run {}: {e}", file.display())),
        }
    }

    fn replaces_agent(&self) -> bool {
        true
    }
}

/// Whether Setup installed gannet to `app`, as `root` has it.
fn is_installed_in(root: &Key, app: &Path) -> bool {
    root.open(INSTALLED)
        .and_then(|key| key.get_string("InstallLocation"))
        .is_ok_and(|place| same_folder(Path::new(&place), app))
}

fn same_folder(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Best effort: the one that has just run may still be there for a moment,
/// and goes the next time.
fn delete_downloads(folder: &Path) {
    let delete = |entry: io::Result<fs::DirEntry>| -> io::Result<()> {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_string_lossy()
            .ends_with("-windows-x86_64-setup.exe")
        {
            fs::remove_file(entry.path())?;
        }
        Ok(())
    };
    if let Ok(entries) = fs::read_dir(folder) {
        for entry in entries {
            let _ = delete(entry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::scratch;

    /// The installer and this file have to agree.
    #[test]
    fn the_installer_is_the_one_meant() {
        let iss = include_str!("../../../installer/windows/gannet.iss");
        let id = INSTALLED.rsplit('\\').next().unwrap();
        let id = id.strip_suffix("_is1").unwrap();
        assert!(iss.contains(&format!("AppId={{{id}")), "{id}");
        assert!(iss.contains(&format!("#define BusyCode {BUSY}")));
        assert!(iss.contains("'/OPENWINDOW'"));
        let workflow = include_str!("../../../.github/workflows/release.yml");
        assert!(workflow.contains(r#""/DFileVersion=${{ github.ref_name }}""#));
        assert!(iss.contains("OutputBaseFilename=gannet-{#FileVersion}-windows-x86_64-setup"));
    }

    #[test]
    fn a_program_that_was_not_installed_is_left_alone() {
        let why = Setup::of_this_program(Path::new("nowhere")).unwrap_err();
        assert!(why.contains("not installed"), "{why}");
    }

    #[test]
    fn only_downloads_are_deleted() {
        let dir = scratch("downloads");
        let old = dir.join("gannet-v0.4.0-windows-x86_64-setup.exe");
        let log = dir.join("gannet-v0.4.0-windows-x86_64-setup.log");
        fs::write(&old, "x").unwrap();
        fs::write(&log, "x").unwrap();
        delete_downloads(&dir);
        assert!(!old.exists() && log.exists());
        delete_downloads(&dir.join("not there"));
        assert!(same_folder(&dir, &dir.join(".")));
        assert!(!same_folder(&dir, &dir.join("not there")));
        fs::remove_dir_all(dir).unwrap();
    }
}
