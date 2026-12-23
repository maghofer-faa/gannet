//! Paths as the picker walks them, and reading a folder without waiting
//! for it: each folder is read on a thread of its own, so a share that
//! does not answer holds up neither the window nor the next folder.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gannet_api::v1::PeerDir;
use tokio::sync::{mpsc, oneshot};

use super::contents::Entry;

/// What reading a folder tells, bit by bit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum News {
    /// Some of what is in it.
    Entries(Vec<Entry>),
    /// There is more, which is not told.
    Cut,
    /// All of it was told.
    Done,
    /// Free and total bytes where it is.
    Space(u64, u64),
    /// It is a file.
    IsFile,
    /// It can't be read, and why.
    Failed(String),
}

/// How long to gather entries before the first are shown; each later batch
/// takes twice as long, as sorting them anew does.
const FIRST_BATCH: Duration = Duration::from_millis(60);
const LONGEST_BATCH: Duration = Duration::from_secs(2);

/// Read what is in `path` in the background. Dropping the receiver ends it
/// as soon as the disk or server answers.
pub fn read(path: PathBuf) -> mpsc::UnboundedReceiver<News> {
    let (tell, news) = mpsc::unbounded_channel();
    let failed = tell.clone();
    let thread = std::thread::Builder::new().name("read-folder".into());
    if let Err(e) = thread.spawn(move || {
        let end = match read_here(&path, &tell) {
            Ok(end) => end,
            Err(e) => News::Failed(why(&e)),
        };
        let done = end == News::Done;
        let _ = tell.send(end);
        if done
            && server_of(&path).is_none()
            && let Ok((free, total)) = gannet_sys::direct::disk_space(&path)
        {
            let _ = tell.send(News::Space(free, total));
        }
    }) {
        let _ = failed.send(News::Failed(why(&e)));
    }
    news
}

fn read_here(path: &Path, tell: &mpsc::UnboundedSender<News>) -> io::Result<News> {
    if let Some(server) = server_of(path) {
        let shares = gannet_sys::places::shares(server)?;
        let entries = shares.into_iter().map(|name| Entry {
            name,
            dir: true,
            ..Entry::default()
        });
        let _ = tell.send(News::Entries(entries.collect()));
        return Ok(News::Done);
    }
    if !std::fs::metadata(path)?.is_dir() {
        return Ok(News::IsFile);
    }
    let mut batch = Vec::new();
    let mut wait = FIRST_BATCH;
    let mut since = Instant::now();
    for found in std::fs::read_dir(path)? {
        // One that vanished meanwhile is no reason to show none.
        let Ok(found) = found else { continue };
        batch.extend(entry(&found));
        if since.elapsed() >= wait {
            if tell
                .send(News::Entries(std::mem::take(&mut batch)))
                .is_err()
            {
                return Ok(News::Done);
            }
            wait = (wait * 2).min(LONGEST_BATCH);
            since = Instant::now();
        }
    }
    let _ = tell.send(News::Entries(batch));
    Ok(News::Done)
}

/// The news of a device's exports; `None`: it is gone.
pub fn exports_news(exports: Option<Vec<String>>) -> Vec<News> {
    let Some(exports) = exports else {
        return vec![News::Failed(
            "It can't be reached now, or shares nothing with this PC.".into(),
        )];
    };
    let folder = |name| Entry {
        name,
        dir: true,
        ..Entry::default()
    };
    vec![
        News::Entries(exports.into_iter().map(folder).collect()),
        News::Done,
    ]
}

/// The news of a device's folder, from its `answer`.
pub fn peer_news(answer: Result<PeerDir, String>) -> Vec<News> {
    let dir = match answer {
        Ok(dir) => dir,
        Err(why) => return vec![News::Failed(format!("Couldn't look inside: {why}"))],
    };
    let entries = dir.entries.into_iter().map(|e| Entry {
        name: e.name,
        dir: e.dir,
        size: e.size,
        changed: (e.mtime != 0).then_some(e.mtime),
        hidden: false,
    });
    let mut news = vec![News::Entries(entries.collect())];
    news.extend(dir.truncated.then_some(News::Cut));
    news.push(News::Done);
    news
}

fn entry(found: &std::fs::DirEntry) -> Option<Entry> {
    let name = found.file_name().to_string_lossy().into_owned();
    let mut meta = found.metadata().ok()?;
    let hidden = is_hidden(&name, &meta);
    if meta.is_symlink() {
        // What it leads to; one that leads nowhere is left out.
        meta = std::fs::metadata(found.path()).ok()?;
    }
    let changed = (meta.modified().ok())
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_nanos()).ok());
    Some(Entry {
        name,
        dir: meta.is_dir(),
        size: if meta.is_dir() { 0 } else { meta.len() },
        changed,
        hidden,
    })
}

#[cfg(windows)]
fn is_hidden(_: &str, meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    // FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM.
    meta.file_attributes() & (0x2 | 0x4) != 0
}

#[cfg(not(windows))]
fn is_hidden(name: &str, _: &std::fs::Metadata) -> bool {
    name.starts_with('.')
}

fn why(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => "It isn't there, or can't be reached.".into(),
        io::ErrorKind::PermissionDenied => "You don't have access to it.".into(),
        io::ErrorKind::Unsupported => "Type the share too: \\\\server\\share.".into(),
        _ => {
            let text = e.to_string();
            // "(os error 53)" says nothing to a person.
            text.split(" (os error").next().unwrap_or(&text).to_owned()
        }
    }
}

/// The server a path names without a share in it: `\\nas`.
pub fn server_of(path: &Path) -> Option<&str> {
    if !cfg!(windows) {
        return None;
    }
    let server = path.to_str()?.strip_prefix(r"\\")?.trim_end_matches('\\');
    (!server.is_empty() && !server.contains(['\\', '?', '.']) || is_address(server))
        .then_some(server)
}

/// `192.168.0.5`, `nas.local`: a dot is fine there, but `\\.\` is no server.
fn is_address(server: &str) -> bool {
    server.contains('.') && !server.starts_with('.') && !server.contains(['\\', '?'])
}

/// The folder above `path`; above a share, its server.
pub fn above(path: &Path) -> Option<PathBuf> {
    if server_of(path).is_some() {
        return None;
    }
    if let Some(up) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        return Some(up.to_owned());
    }
    let share = path.to_str()?.strip_prefix(r"\\")?;
    let server = share.split('\\').next()?;
    let up = PathBuf::from(format!(r"\\{server}"));
    server_of(&up).is_some().then_some(up)
}

/// The last part of `path`: `D:`, `\\nas`, a share's or folder's name.
pub fn name_of(path: &Path) -> String {
    if let Some(server) = server_of(path) {
        return format!(r"\\{server}");
    }
    if let Some(name) = path.file_name() {
        return name.to_string_lossy().into_owned();
    }
    let text = path.to_string_lossy();
    let trimmed = text.trim_end_matches('\\');
    match trimmed.strip_prefix(r"\\") {
        // A share; the server is the part before it.
        Some(share) => match share.split_once('\\') {
            Some((_, name)) => name.to_owned(),
            None => trimmed.to_owned(),
        },
        None if trimmed.is_empty() => text.into_owned(),
        None => trimmed.to_owned(),
    }
}

/// The path meant by `text`, typed or pasted while in `here`: quotes around
/// it, `~`, `D:` and slashes either way are all right.
pub fn typed(text: &str, here: &Path) -> Option<PathBuf> {
    let text = text.trim().trim_matches('"').trim();
    if text.is_empty() {
        return None;
    }
    let home = || {
        gannet_sys::places::user_folders()
            .into_iter()
            .find(|(f, _)| *f == gannet_sys::places::UserFolder::Home)
            .map(|(_, p)| p)
    };
    if let Some(rest) = text.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with(['/', '\\']))
        && let Some(home) = home()
    {
        let rest = rest.trim_start_matches(['/', '\\']);
        return Some(if rest.is_empty() {
            home
        } else {
            home.join(rest)
        });
    }
    if !cfg!(windows) {
        return Some(here.join(text));
    }
    let mut text = text.replace('/', "\\");
    if text.len() == 2 && text.ends_with(':') {
        text.push('\\');
    }
    // `D:\scans\` and `D:\scans` are one; `D:\` keeps its separator.
    while text.len() > 3 && text.ends_with('\\') {
        text.pop();
    }
    // A server alone is no whole path to `join`.
    Some(if text.starts_with(r"\\") {
        text.into()
    } else {
        here.join(text)
    })
}

/// Whether `text` from the clipboard is a path to go to, not a word to
/// look for.
pub fn is_path(text: &str) -> bool {
    let text = text.trim().trim_matches('"');
    let path = Path::new(text);
    !text.contains(['\n', '\r']) && (path.is_absolute() || server_of(path).is_some())
}

/// Do `work` on a thread of its own, as a disk or server may take its time
/// to answer.
pub fn elsewhere<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> oneshot::Receiver<T> {
    let (tell, answer) = oneshot::channel();
    let _ = std::thread::Builder::new()
        .name("ask-disk".into())
        .spawn(move || tell.send(work()));
    answer
}

/// Make a folder `name` in `here`, in the background.
pub fn make(here: PathBuf, name: String) -> oneshot::Receiver<Result<(), String>> {
    elsewhere(move || {
        std::fs::create_dir(here.join(&name)).map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => format!("There is a {name} here already."),
            io::ErrorKind::PermissionDenied => "You can't make folders here.".into(),
            _ => why(&e),
        })
    })
}

/// What is wrong with `name` for a folder, if anything.
pub fn bad_name(name: &str) -> Option<&'static str> {
    let name = name.trim();
    if name.is_empty() {
        return Some("Type a name.");
    }
    if name == "." || name == ".." {
        return Some("Type another name.");
    }
    if name.contains('/') {
        return Some("A name can't have / in it.");
    }
    if cfg!(windows)
        && (name.contains(['\\', ':', '*', '?', '"', '<', '>', '|']) || name.ends_with('.'))
    {
        return Some("A name can't have \\ : * ? \" < > | in it, or a dot at its end.");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::super::place::Place;
    use super::*;

    fn labels(p: &str) -> Vec<String> {
        let crumbs = Place::Here(p.into()).crumbs();
        crumbs.into_iter().map(|(l, _)| l).collect()
    }

    fn all(path: PathBuf) -> (Vec<Entry>, Option<News>, bool) {
        let mut news = read(path);
        let (mut entries, mut end, mut space) = (Vec::new(), None, false);
        while let Some(n) = news.blocking_recv() {
            match n {
                News::Entries(e) => entries.extend(e),
                News::Space(free, total) => space = total > 0 && free <= total,
                other => end = Some(other),
            }
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        (entries, end, space)
    }

    #[test]
    fn a_folder_is_read_with_its_space() {
        let dir = std::env::temp_dir().join(format!("gannet-picker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), b"12345").unwrap();
        let (entries, end, space) = all(dir.clone());
        assert_eq!(end, Some(News::Done));
        assert!(space);
        let seen: Vec<_> = entries
            .iter()
            .map(|e| (e.name.as_str(), e.dir, e.size, e.hidden))
            .collect();
        assert_eq!(seen, [("a.txt", false, 5, false), ("sub", true, 0, false)]);
        assert!(entries.iter().all(|e| e.changed.is_some()));

        assert_eq!(all(dir.join("a.txt")).1, Some(News::IsFile));
        assert!(matches!(all(dir.join("gone")).1, Some(News::Failed(_))));

        let made = |name: &str| make(dir.clone(), name.into()).blocking_recv().unwrap();
        assert_eq!(made("new"), Ok(()));
        assert!(dir.join("new").is_dir());
        assert_eq!(made("new"), Err("There is a new here already.".into()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn up_from_a_share_is_its_server() {
        let up = |p: &str| above(Path::new(p)).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(up(r"D:\scans\reel").as_deref(), Some(r"D:\scans"));
        assert_eq!(up(r"D:\scans").as_deref(), Some(r"D:\"));
        assert_eq!(up(r"D:\"), None);
        assert_eq!(up(r"\\nas\film\in").as_deref(), Some(r"\\nas\film\"));
        assert_eq!(up(r"\\nas\film\").as_deref(), Some(r"\\nas"));
        assert_eq!(up(r"\\nas\film").as_deref(), Some(r"\\nas"));
        assert_eq!(up(r"\\10.0.0.5\film").as_deref(), Some(r"\\10.0.0.5"));
        assert_eq!(up(r"\\nas"), None);
        assert_eq!(server_of(Path::new(r"\\nas\film")), None);
        assert_eq!(server_of(Path::new(r"\\?\C:\x")), None);
        assert_eq!(server_of(Path::new(r"\\.\pipe")), None);

        assert_eq!(labels(r"D:\scans\reel"), ["D:", "scans", "reel"]);
        assert_eq!(labels(r"\\nas\film\in"), [r"\\nas", "film", "in"]);
        assert_eq!(labels(r"\\nas"), [r"\\nas"]);
    }

    #[cfg(windows)]
    #[test]
    fn typed_paths_are_understood() {
        let here = Path::new(r"D:\scans");
        let go = |t: &str| typed(t, here).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(go(r#" "E:\out\" "#).as_deref(), Some(r"E:\out"));
        assert_eq!(go("e:").as_deref(), Some(r"e:\"));
        assert_eq!(go("E:/a/b").as_deref(), Some(r"E:\a\b"));
        assert_eq!(go("reel").as_deref(), Some(r"D:\scans\reel"));
        assert_eq!(go(r"\\nas\").as_deref(), Some(r"\\nas"));
        assert_eq!(go("  "), None);
        assert!(typed("~", here).unwrap().is_dir());
        assert!(is_path(r#""D:\a b""#) && is_path(r"\\nas\film"));
        assert!(!is_path("reel 42") && !is_path("D:\\a\nD:\\b"));
        assert_eq!(bad_name("a:b").is_some(), bad_name("").is_some());
        assert_eq!(bad_name("reel 042"), None);
    }

    #[cfg(unix)]
    #[test]
    fn up_ends_at_the_root() {
        assert_eq!(labels("/mnt/a"), ["/", "mnt", "a"]);
        assert_eq!(above(Path::new("/")), None);
        assert_eq!(typed("b/c", Path::new("/a")), Some("/a/b/c".into()));
        assert!(is_path("/mnt/a") && !is_path("reel"));
    }
}
