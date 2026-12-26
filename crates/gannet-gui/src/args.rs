//! What the window's program is started with.

use std::ffi::OsString;
use std::path::PathBuf;

/// What to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Task {
    /// Open the window.
    Window,
    /// Only start the agent installed beside it, if none runs (what the
    /// installer runs at logon).
    StartAgent,
    /// Copy the files on the clipboard into this folder, without a window.
    Paste(PathBuf),
    /// Open the window with the files on the clipboard; the target is chosen
    /// there.
    PasteSomewhere,
    /// Wait for the shortcut that pastes, without a window.
    PasteKey,
}

/// The command line, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    /// The agent's pipe or socket, if not the user's own.
    pub api: Option<PathBuf>,
    /// What to do.
    pub task: Task,
    /// The job the window shows at first.
    pub job: Option<u64>,
    /// Windows started it for a click in Explorer's menu, and waits until it
    /// takes that.
    pub for_click: bool,
}

/// How the program is used.
pub const USAGE: &str = if cfg!(windows) {
    "usage: gannet-gui [--api PATH] [--job ID | --paste [FOLDER] | --paste-key] | --start-agent"
} else if cfg!(target_os = "linux") {
    "usage: gannet-gui [--api PATH] [--job ID | --paste [FOLDER]] | --start-agent"
} else {
    "usage: gannet-gui [--api PATH] [--job ID] | --start-agent"
};

impl Args {
    /// Read `args` (without the program's name). `None` if they make no
    /// sense.
    pub fn read(args: impl IntoIterator<Item = OsString>) -> Option<Self> {
        let mut read = Self {
            api: None,
            task: Task::Window,
            job: None,
            for_click: false,
        };
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            // One thing to do, and only options before it.
            if read.task != Task::Window || read.job.is_some() {
                return None;
            }
            match arg.to_str()? {
                "--api" if read.api.is_none() => read.api = Some(args.next()?.into()),
                "--start-agent" if read.api.is_none() => read.task = Task::StartAgent,
                "--job" => read.job = Some(args.next()?.to_str()?.parse().ok()?),
                "--paste-key" if cfg!(windows) => read.task = Task::PasteKey,
                "--paste" if cfg!(any(windows, target_os = "linux")) => {
                    read.task = match args.next() {
                        Some(folder) => Task::Paste(folder_of(folder)),
                        None => Task::PasteSomewhere,
                    };
                }
                // What Windows adds when a click on "Copy with gannet…"
                // starts the program.
                "-Embedding" if cfg!(windows) => read.for_click = true,
                _ => return None,
            }
        }
        Some(read)
    }
}

/// The folder in an argument. In `"D:\"`, as menus write a drive, the
/// backslash belongs to the quote for the rules Windows programs go by, and
/// what arrives is `D:"`. No name has a quote in it.
fn folder_of(arg: OsString) -> PathBuf {
    match arg.to_str().and_then(|a| a.strip_suffix('"')) {
        Some(cut) if cfg!(windows) => format!("{cut}\\").into(),
        _ => arg.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(args: &[&str]) -> Option<Args> {
        Args::read(args.iter().map(OsString::from))
    }

    fn task(args: &[&str]) -> Option<Task> {
        read(args).map(|a| a.task)
    }

    #[test]
    fn the_window_opens_unless_told_otherwise() {
        assert_eq!(task(&[]), Some(Task::Window));
        assert_eq!(task(&["--start-agent"]), Some(Task::StartAgent));
        let shown = read(&["--api", "pipe", "--job", "7"]).unwrap();
        assert_eq!(shown.api, Some("pipe".into()));
        assert_eq!((shown.task, shown.job), (Task::Window, Some(7)));
        for wrong in [
            &["--api"][..],
            &["--job", "x"],
            &["--nonsense"],
            &["--start-agent", "--job", "7"],
            &["C:\\reel"],
        ] {
            assert_eq!(read(wrong), None, "{wrong:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_paste_names_its_folder_or_none() {
        let into = |p: &str| Some(Task::Paste(p.into()));
        assert_eq!(task(&["--paste", r"D:\reels\one"]), into(r"D:\reels\one"));
        assert_eq!(task(&["--paste", r"\\nas\in"]), into(r"\\nas\in"));
        // `"D:\"` on the command line.
        assert_eq!(task(&["--paste", "D:\""]), into(r"D:\"));
        assert_eq!(task(&["--paste"]), Some(Task::PasteSomewhere));
        assert_eq!(task(&["--paste-key"]), Some(Task::PasteKey));
        assert_eq!(task(&["-Embedding"]), Some(Task::Window));
        assert_eq!(task(&["--paste", "a", "b"]), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_paste_takes_a_folder_as_it_is_on_linux() {
        let into = |p: &str| Some(Task::Paste(p.into()));
        assert_eq!(task(&["--paste", "/data/reel 1"]), into("/data/reel 1"));
        // A name may have a quote in it here.
        assert_eq!(task(&["--paste", "/data/5\""]), into("/data/5\""));
        assert_eq!(task(&["--paste"]), Some(Task::PasteSomewhere));
        assert_eq!(task(&["--paste-key"]), None);
    }
}
