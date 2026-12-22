//! gannet as an AppImage: one file, which the update replaces.
//!
//! The running window keeps the old file, which Linux deletes once nobody
//! uses it any more: when the window closes, as what was started from it does
//! not hold on to it (`gannet_sys::inherited`). Copies go on: the agent runs
//! from a file of its own. The new window replaces that agent once it has
//! nothing to do.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::{Installed, Installer, Progress, Release};

/// What an AppImage sets for the program in it, which is not for the next.
const ITS_OWN: [&str; 4] = ["APPIMAGE", "APPDIR", "ARGV0", "OWD"];

/// The AppImage this program runs from.
#[derive(Debug)]
pub(crate) struct AppImage {
    /// The file itself, not a link to it.
    file: PathBuf,
}

impl AppImage {
    pub(crate) fn of_this_program() -> Result<Self, &'static str> {
        let exe = std::env::current_exe().unwrap_or_default();
        Self::of(
            &exe,
            std::env::var_os("APPIMAGE"),
            std::env::var_os("APPDIR"),
        )
    }

    /// The one that program `exe` runs from, going by what AppImages set.
    fn of(
        exe: &Path,
        appimage: Option<OsString>,
        appdir: Option<OsString>,
    ) -> Result<Self, &'static str> {
        const NOT_ONE: &str =
            "This gannet is not an AppImage, so it is updated by replacing its files.";
        // Both are also set for whatever is started from another AppImage,
        // such as a terminal: that one is not to be replaced.
        let inside = appdir
            .and_then(|dir| fs::canonicalize(dir).ok())
            .is_some_and(|dir| fs::canonicalize(exe).is_ok_and(|exe| exe.starts_with(dir)));
        let file = appimage
            .filter(|_| inside)
            .and_then(|file| fs::canonicalize(file).ok())
            .filter(|file| file.is_file())
            .ok_or(NOT_ONE)?;
        let folder = file.parent().ok_or(NOT_ONE)?;
        rustix::fs::access(folder, rustix::fs::Access::WRITE_OK)
            .map_err(|_| "The folder with this AppImage is read-only.")?;
        Ok(Self { file })
    }

    fn put_in_place(&self, new: &Path) -> io::Result<()> {
        // It may be more than rwx for the owner; keep what it is.
        let mode = fs::metadata(&self.file)?.permissions().mode();
        fs::set_permissions(new, fs::Permissions::from_mode(mode | 0o500))?;
        fs::rename(new, &self.file)
    }
}

impl Installer for AppImage {
    /// Beside the old one, so that it can take its place in one step.
    fn fetch(&self, release: &Release, progress: &Progress) -> Result<PathBuf, String> {
        let name = format!("gannet-v{}-linux-x86_64.AppImage", release.version);
        let file = self.file.with_file_name(format!(".{name}.part"));
        release.fetch(&name, &file, progress)?;
        // Better to learn now than from a window that does not open.
        let runs = fs::set_permissions(&file, fs::Permissions::from_mode(0o700))
            .and_then(|()| says_its_version(&file));
        let why = match runs {
            Ok(said) if said.contains(&release.version.to_string()) => return Ok(file),
            Ok(_) => "the new version does not start on this system".to_owned(),
            Err(e) => format!("the new version does not start: {e}"),
        };
        let _ = fs::remove_file(&file);
        Err(why)
    }

    /// Never: this touches neither the agent nor its copies.
    fn busy(&self) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn install(&self, file: &Path) -> Installed {
        if let Err(e) = self.put_in_place(file) {
            let _ = fs::remove_file(file);
            return Installed::Failed(format!("can't replace {}: {e}", self.file.display()));
        }
        let mut window = command(&self.file);
        // Outlives this window and the terminal it came from.
        window.process_group(0);
        match window.spawn() {
            Ok(_) => Installed::Done,
            Err(e) => Installed::Failed(format!("can't open {}: {e}", self.file.display())),
        }
    }

    fn replaces_agent(&self) -> bool {
        false
    }
}

/// What the AppImage `file` answers to `gannet --version`.
fn says_its_version(file: &Path) -> io::Result<String> {
    let mut tries = 0;
    let output = loop {
        match command(file).args(["gannet", "--version"]).output() {
            // Another program started at this moment holds it open, until it
            // gets going itself.
            Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy && tries < 50 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            output => break output?,
        }
    };
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn command(file: &Path) -> Command {
    let mut command = Command::new(file);
    command.stdin(Stdio::null());
    for name in ITS_OWN {
        command.env_remove(name);
    }
    command
}

#[cfg(test)]
mod tests {
    use sha2::{Digest as _, Sha256};

    use super::*;
    use crate::testing::{Site, scratch};

    /// A stand-in for the AppImage of `version`: says so, and notes down
    /// when its window is opened, and with what of an AppImage's variables.
    fn program(version: &str) -> String {
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = gannet ]; then echo \"gannet {version}\"; exit; fi\n\
             echo \"window {version} $APPIMAGE$APPDIR\" > \"$(dirname \"$0\")/opened.new\"\n\
             mv \"$(dirname \"$0\")/opened.new\" \"$(dirname \"$0\")/opened\"\n"
        )
    }

    fn release(content: &str) -> (Site, Release) {
        const NAME: &str = "gannet-v0.4.0-linux-x86_64.AppImage";
        let sum: String = Sha256::digest(content)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let sums = format!("{sum}  {NAME}\n");
        let site = Site::with(&[
            (NAME, content.as_bytes()),
            ("SHA256SUMS.txt", sums.as_bytes()),
        ]);
        let release = site.source().latest().unwrap();
        (site, release)
    }

    /// An installed AppImage, reached through a link.
    fn installed(dir: &Path) -> (PathBuf, AppImage) {
        let file = dir.join("my gannet.AppImage");
        fs::write(&file, program("0.3.0")).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.join("gannet");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let mounted = dir.join("mounted");
        fs::create_dir_all(mounted.join("usr/bin")).unwrap();
        let exe = mounted.join("usr/bin/gannet-gui");
        fs::write(&exe, "").unwrap();
        let app = AppImage::of(&exe, Some(link.into()), Some(mounted.into())).unwrap();
        (file, app)
    }

    #[test]
    fn the_file_is_replaced_and_the_new_window_opens() {
        let dir = scratch("appimage");
        let (file, app) = installed(&dir);
        let (_site, release) = release(&program("0.4.0"));
        let new = app.fetch(&release, &Progress::default()).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), program("0.3.0"));
        assert_eq!(app.install(&new), Installed::Done);
        assert_eq!(fs::read_to_string(&file).unwrap(), program("0.4.0"));
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(!new.exists());
        assert!(dir.join("gannet").is_symlink());
        let opened = dir.join("opened");
        for _ in 0..500 {
            if opened.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(fs::read_to_string(opened).unwrap(), "window 0.4.0 \n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn one_that_does_not_start_replaces_nothing() {
        let dir = scratch("appimage-broken");
        let (file, app) = installed(&dir);
        for broken in ["#!/bin/sh\nexit 1\n", "#!/nowhere/sh\n", &program("0.2.0")] {
            let (_site, release) = release(broken);
            let why = app.fetch(&release, &Progress::default()).unwrap_err();
            assert!(why.contains("does not start"), "{why}");
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), program("0.3.0"));
        let left = fs::read_dir(&dir).unwrap().count();
        assert_eq!(left, 3, "the file, the link and what it runs from");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_the_appimage_this_runs_from_is_replaced() {
        let dir = scratch("appimage-other");
        let (file, _) = installed(&dir);
        let mounted = dir.join("mounted");
        let of = |exe: &Path, appimage: Option<&Path>, appdir: Option<&Path>| {
            AppImage::of(exe, appimage.map(Into::into), appdir.map(Into::into))
        };
        // Started from a terminal that is an AppImage itself.
        let elsewhere = std::env::current_exe().unwrap();
        assert!(of(&elsewhere, Some(&file), Some(&mounted)).is_err());
        let exe = mounted.join("usr/bin/gannet-gui");
        assert!(of(&exe, None, None).is_err());
        assert!(of(&exe, None, Some(&mounted)).is_err());
        assert!(of(&exe, Some(&dir.join("gone")), Some(&mounted)).is_err());
        assert!(of(&exe, Some(&file), Some(&mounted)).is_ok());
        // A folder where nothing can be changed (by anyone but root).
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let read_only = of(&exe, Some(&file), Some(&mounted));
        let writable = fs::write(dir.join("probe"), "").is_ok();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(read_only.is_ok(), writable);
        fs::remove_dir_all(dir).unwrap();
    }
}
