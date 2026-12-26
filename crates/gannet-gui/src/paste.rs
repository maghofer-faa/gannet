//! "Paste with gannet": copies the files on the clipboard into a folder.
//!
//! It is what the shortcut (Ctrl+Shift+V, unless changed), the entry in a
//! folder's context menu and a file manager's own command run
//! (`gannet-gui --paste FOLDER`). No window opens: an icon beside the clock
//! says how far the copy is, and goes when it is done. Only when the user has
//! something to decide, or something went wrong, does gannet's window open,
//! with that transfer.

use std::path::{Path, PathBuf};

use gannet_api::copy::CopySpec;
use gannet_api::v1::{JobState, JobStatus};

use crate::copy_form::{Defaults, Field, FormValues};
use crate::model::RowStatus;

/// The name a program with an open window holds ([`gannet_sys::mark`]).
pub const WINDOW_MARK: &str = "gannet.window";
/// What Windows starts [`run_key`] under at logon. The installer knows it
/// too.
pub const LOGON_NAME: &str = "gannet paste key";

/// The copy that pasting `paths` into `dest` makes, with the options new
/// transfers start with. Files that were cut are moved.
///
/// Whatever those options say, a file that is there already and differs is
/// left alone, and the user asked: nobody sees a form before this copy
/// starts.
pub fn spec(
    paths: &[PathBuf],
    cut: bool,
    dest: &Path,
    defaults: Option<&Defaults>,
) -> Result<CopySpec, String> {
    let mut form = FormValues {
        local: true,
        local_sources: paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        ..FormValues::default()
    };
    if let Some(defaults) = defaults {
        defaults.apply(&mut form);
    }
    form.on_conflict = gannet_api::copy::ConflictPolicy::Ask;
    form.move_sources = cut;
    // As in the window: originals go only once the copies were read back.
    form.verify |= cut;
    form.set(Field::Dest, dest.to_string_lossy());
    form.spec()
        .map_err(|errors| crate::new_copy::errors_text(&errors))
}

/// How a pasted copy ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// Everything is there.
    Done,
    /// The user has to look: files that differ, or something failed.
    Look,
    /// Paused or stopped by the user, or put off by the agent.
    Left,
}

/// How `job` ended; `None` while it runs.
pub fn end_of(job: &JobStatus) -> Option<End> {
    match RowStatus::of(job, false) {
        RowStatus::Running | RowStatus::Queued | RowStatus::Waiting => None,
        RowStatus::Done => Some(End::Done),
        RowStatus::DoneWithErrors | RowStatus::NeedsDecision | RowStatus::Failed => Some(End::Look),
        _ if job.state == JobState::Unspecified as i32 => None,
        _ => Some(End::Left),
    }
}

/// The folder open in Arke's window `window`, from what Arke says about all
/// of them (its integration API, format 1). `None` for a page that is no
/// folder on this PC, such as search results or a server.
pub fn arke_folder(state: &str, window: usize) -> Option<PathBuf> {
    let state: serde_json::Value = serde_json::from_str(state).ok()?;
    let handle = |w: &serde_json::Value| {
        let text = w.get("hwnd")?.as_str()?;
        usize::from_str_radix(text.strip_prefix("0x")?, 16).ok()
    };
    let active = |of: &serde_json::Value, what: &str| {
        let all = of.get(what)?.as_array()?;
        all.iter().find(|x| x["active"] == true).cloned()
    };
    let windows = state.get("windows")?.as_array()?;
    let shown = windows.iter().find(|w| handle(w) == Some(window))?;
    let pane = active(&active(shown, "tabs")?, "panes")?;
    let location = pane.get("location")?;
    if location.get("kind")? != "folder" {
        return None;
    }
    Some(location.get("path")?.as_str()?.into())
}

#[cfg(any(windows, target_os = "linux"))]
pub use here::{run, tell};
#[cfg(windows)]
pub use key::{change_keys, ensure_key, hand_to_window, key_on, press_key, run_key, set_key};

#[cfg(any(windows, target_os = "linux"))]
mod here {
    use std::path::Path;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use gannet_api::Endpoint;
    use gannet_api::v1::{JobRef, JobStatus};
    use gannet_sys::clipboard;
    use gannet_sys::tray::Tray;
    use tokio_stream::StreamExt as _;

    use super::{End, WINDOW_MARK, end_of, spec};
    use crate::model::JobRow;
    use crate::one_window::{self, Ask};
    use crate::prefs::{self, Prefs};

    /// A copy that is over sooner shows no icon.
    const ICON_AFTER: Duration = Duration::from_secs(2);
    /// One that took this long says that it is done.
    const NOTICE_AFTER: Duration = Duration::from_secs(10);
    /// How long the icon stays for its notice.
    const NOTICE_STAYS: Duration = Duration::from_secs(15);

    /// Say `text` in a small window of Windows' own, or a notice on Linux.
    pub fn tell(text: &str) {
        gannet_sys::tray::tell("gannet", text);
    }

    /// Paste what is on the clipboard into `dest` and stay until that is
    /// done. `api` is the agent's endpoint, if not the user's own. Returns
    /// whether everything arrived.
    pub fn run(dest: &Path, api: Option<&Path>) -> bool {
        paste(dest, api).unwrap_or_else(|why| {
            tell(&why);
            false
        })
    }

    fn paste(dest: &Path, api: Option<&Path>) -> Result<bool, String> {
        // The agent works in another folder.
        let dest = &std::path::absolute(dest).map_err(|e| e.to_string())?;
        let files = clipboard::files()
            .map_err(|e| format!("The clipboard can't be read: {e}"))?
            .ok_or("There are no files on the clipboard. Copy some first.")?;
        // Onto itself, there would be nothing to do.
        let place = |p: &Path| std::fs::canonicalize(p).ok();
        let here = place(dest);
        let mut paths = files.paths.clone();
        paths.retain(|p| here.is_none() || p.parent().and_then(place) != here);
        if paths.is_empty() {
            return Err("These files are in this folder already.".into());
        }
        let endpoint = match api {
            Some(api) => Endpoint(api.into()),
            None => Endpoint::default_for_user(),
        };
        if !crate::autostart::agent_answers(&endpoint)
            && (api.is_some() || !crate::autostart::ensure_agent(&endpoint))
        {
            return Err("gannet's agent isn't running. Open gannet to start it.".into());
        }
        let defaults = Prefs::load(prefs::default_path()).defaults;
        let spec = spec(&paths, files.cut, dest, defaults.as_ref())?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?
            .block_on(copy(spec, &endpoint, api))
            .inspect(|arrived| {
                if files.cut && *arrived {
                    // They are not there any more. If this fails, the next
                    // paste says so.
                    let _ = clipboard::clear(&files);
                }
            })
    }

    /// Start the copy and follow it. Returns whether everything arrived; an
    /// error is about what did not start.
    async fn copy(
        spec: gannet_api::copy::CopySpec,
        endpoint: &Endpoint,
        api: Option<&Path>,
    ) -> Result<bool, String> {
        let mut client = gannet_api::connect(endpoint)
            .await
            .map_err(|e| format!("gannet's agent doesn't answer: {e}"))?;
        // One, or more if two sources have the same name.
        let (mut ids, mut refused) = (Vec::new(), None);
        for request in spec.requests() {
            match client.submit_job(request).await {
                Ok(started) => ids.push(started.into_inner().id),
                Err(status) => refused = Some(gannet_api::status_text(&status)),
            }
        }
        let started = Instant::now();
        let mut icon = None;
        let mut ended = Vec::new();
        for id in ids {
            let Ok(answer) = client.watch_job(JobRef { id }).await else {
                continue;
            };
            let mut news = answer.into_inner();
            let mut last = None;
            loop {
                // Also without news: an icon that is late still has to come.
                match tokio::time::timeout(Duration::from_millis(500), news.next()).await {
                    Ok(Some(Ok(job))) => last = Some(job),
                    // Over, or the agent has ended and goes on with it later.
                    Ok(Some(Err(_)) | None) => break,
                    Err(_) => {}
                }
                let Some(job) = &last else { continue };
                if end_of(job).is_some() {
                    break;
                }
                let tip = tip(job);
                match &icon {
                    None if started.elapsed() >= ICON_AFTER => {
                        let api = api.map(Path::to_owned);
                        icon = Tray::show(&tip, move || {
                            let _ = open_window(api.as_deref(), Some(id));
                        })
                        .ok();
                    }
                    None => {}
                    Some(icon) => icon.say(&tip),
                }
            }
            ended.extend(last);
        }
        let done = !ended.is_empty() && ended.iter().all(|j| end_of(j) == Some(End::Done));
        say_how(&ended, done, started.elapsed(), icon, api);
        match refused {
            None => Ok(done),
            Some(why) => Err(format!("Couldn't start the copy: {why}")),
        }
    }

    /// Tell how the copies ended, if that is worth a word.
    fn say_how(
        ended: &[JobStatus],
        done: bool,
        took: Duration,
        icon: Option<Tray>,
        api: Option<&Path>,
    ) {
        // An open window tells it itself.
        if gannet_sys::mark::held(WINDOW_MARK) {
            return;
        }
        let look = ended.iter().find(|j| end_of(j) == Some(End::Look));
        if let Some(job) = look {
            drop(icon);
            let _ = open_window(api, Some(job.id));
            return;
        }
        if let (true, Some(icon)) = (done && took >= NOTICE_AFTER, icon) {
            let (title, text, ok) = crate::jobs_view::finished_text(ended);
            icon.notice(title, &text, !ok, NOTICE_STAYS);
        }
    }

    /// "gannet: 34% · 2 min left", and where to.
    fn tip(job: &JobStatus) -> String {
        format!("gannet: {}\n{}", JobRow::new(job, false).progress, job.dest)
    }

    /// Open gannet's window, or bring the one that is open to the front, with
    /// transfer `job` if one is given.
    fn open_window(api: Option<&Path>, job: Option<u64>) -> std::io::Result<()> {
        let ask = Ask {
            job,
            ..Ask::default()
        };
        if api.is_none() && one_window::hand_over(&ask) {
            return Ok(());
        }
        let mut args: Vec<std::ffi::OsString> = Vec::new();
        if let Some(job) = job {
            args.extend(["--job".into(), job.to_string().into()]);
        }
        start(api, args)
    }

    /// Start this program again with `args`, and let its window come to the
    /// front.
    pub(super) fn start(
        api: Option<&Path>,
        args: impl IntoIterator<Item = std::ffi::OsString>,
    ) -> std::io::Result<()> {
        let mut command = Command::new(this_program()?);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            // The terminal this was started from may close.
            command.process_group(0);
        }
        if let Some(api) = api {
            command.arg("--api").arg(api);
        }
        let _child = command.args(args).spawn()?;
        #[cfg(windows)]
        gannet_sys::paste_key::let_to_front(_child.id());
        Ok(())
    }

    /// What starts this program. What is in an AppImage is gone once this one
    /// ends.
    fn this_program() -> std::io::Result<std::path::PathBuf> {
        match std::env::var_os("APPIMAGE") {
            Some(image) if cfg!(target_os = "linux") => Ok(image.into()),
            _ => std::env::current_exe(),
        }
    }
}

/// The shortcut that pastes.
#[cfg(windows)]
mod key {
    use std::path::{Path, PathBuf};

    use gannet_sys::paste_key::Front;

    use super::here::{start, tell};
    use super::{LOGON_NAME, WINDOW_MARK, arke_folder};
    use crate::prefs::{self, Prefs};
    use crate::shortcut::Shortcut;

    /// The keys to wait for.
    fn keys_kept() -> Shortcut {
        let prefs = Prefs::load(prefs::default_path());
        prefs.paste_keys.unwrap_or_default()
    }

    /// Wait for the shortcut in a file manager until told to stop, and paste
    /// for each. Returns at once if another gannet does already.
    pub fn run_key(api: Option<PathBuf>) -> std::io::Result<()> {
        gannet_sys::paste_key::run(keys_kept().keys(), move |front| {
            press_key(front, api.as_deref());
        })
    }

    /// The shortcut was pressed in `front`.
    pub fn press_key(front: Front, api: Option<&Path>) {
        let folder = match front {
            Front::Explorer(folder) => folder,
            Front::Arke(window, state) => state.and_then(|s| arke_folder(&s, window)),
        };
        let mut args: Vec<std::ffi::OsString> = vec!["--paste".into()];
        args.extend(folder.map(PathBuf::into_os_string));
        if let Err(e) = start(api, args) {
            tell(&format!("gannet can't be started: {e}"));
        }
    }

    /// Give the open window the files on the clipboard, for a new transfer.
    /// `false` if there is no window to take them.
    pub fn hand_to_window(paths: &[PathBuf]) -> bool {
        gannet_sys::mark::held(WINDOW_MARK) && crate::explorer_menu::hand_over(paths).is_ok()
    }

    /// Whether the shortcut is on.
    pub fn key_on() -> bool {
        gannet_sys::logon::has(LOGON_NAME)
    }

    /// Turn the shortcut `keys` on or off, now and at each logon.
    pub fn set_key(on: bool, keys: &Shortcut) -> Result<(), String> {
        if !on {
            gannet_sys::logon::remove(LOGON_NAME).map_err(|e| e.to_string())?;
            return gannet_sys::paste_key::stop().map_err(|e| e.to_string());
        }
        // One that runs already may be an earlier program, or know other keys.
        gannet_sys::paste_key::stop().map_err(|e| e.to_string())?;
        can_be_had(keys)?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let command = format!("\"{}\" --paste-key", exe.display());
        gannet_sys::logon::set(LOGON_NAME, &command).map_err(|e| e.to_string())?;
        ensure_key().map_err(|e| e.to_string())
    }

    /// Paste with `keys` from now on; what waits for them starts again if the
    /// shortcut is on. If they can't be had, the ones before stay.
    pub fn change_keys(keys: &Shortcut, cx: &mut gpui_kit::App) -> Result<(), String> {
        gannet_sys::paste_key::stop().map_err(|e| e.to_string())?;
        let had = can_be_had(keys);
        if had.is_ok() {
            let changed = (*keys != Shortcut::default()).then(|| keys.clone());
            prefs::update(cx, |p| p.paste_keys = changed);
        }
        let started = if key_on() { ensure_key() } else { Ok(()) };
        had.and(started.map_err(|e| e.to_string()))
    }

    fn can_be_had(keys: &Shortcut) -> Result<(), String> {
        if gannet_sys::paste_key::free(keys.keys()) {
            return Ok(());
        }
        Err(format!(
            "Another program uses {keys} everywhere, so gannet can't."
        ))
    }

    /// Start what waits for the keys, unless it runs.
    pub fn ensure_key() -> std::io::Result<()> {
        if gannet_sys::paste_key::running() {
            return Ok(());
        }
        start(None, ["--paste-key".into()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gannet_api::copy::ConflictPolicy;

    fn paths(all: &[&str]) -> Vec<PathBuf> {
        let root = if cfg!(windows) { r"C:\from" } else { "/from" };
        all.iter().map(|p| Path::new(root).join(p)).collect()
    }

    fn target() -> PathBuf {
        PathBuf::from(if cfg!(windows) { r"D:\to" } else { "/to" })
    }

    #[test]
    fn a_paste_never_replaces_a_file_without_asking() {
        let files = paths(&["a.mov", "reel 1"]);
        let plain = spec(&files, false, &target(), None).unwrap();
        assert_eq!(plain.local_sources, files);
        assert_eq!(plain.dest, target());
        assert_eq!(plain.on_conflict, ConflictPolicy::Ask);
        assert!(!plain.move_sources && !plain.verify);

        // Not even if new transfers are set to; the rest is as set.
        let defaults = Defaults {
            on_conflict: "overwrite".into(),
            save_checksums: true,
            ..Defaults::default()
        };
        let set = spec(&files, false, &target(), Some(&defaults)).unwrap();
        assert_eq!(set.on_conflict, ConflictPolicy::Ask);
        assert!(set.save_checksums);
    }

    #[test]
    fn cut_files_are_moved_after_reading_the_copies_back() {
        let cut = spec(&paths(&["a.mov"]), true, &target(), None).unwrap();
        assert!(cut.move_sources && cut.verify);
    }

    #[test]
    fn the_window_opens_only_if_there_is_something_to_look_at() {
        let job = |state: JobState| JobStatus {
            id: 1,
            state: state as i32,
            from: "local".into(),
            files_total: 2,
            verified: 2,
            ..JobStatus::default()
        };
        assert_eq!(end_of(&job(JobState::Queued)), None);
        assert_eq!(end_of(&job(JobState::Running)), None);
        assert_eq!(end_of(&job(JobState::Done)), Some(End::Done));
        assert_eq!(end_of(&job(JobState::Failed)), Some(End::Look));
        assert_eq!(end_of(&job(JobState::Paused)), Some(End::Left));
        assert_eq!(end_of(&job(JobState::Cancelled)), Some(End::Left));
        let differs = JobStatus {
            conflicts: vec!["a.mov".into()],
            ..job(JobState::Done)
        };
        assert_eq!(end_of(&differs), Some(End::Look));
    }

    #[test]
    fn arke_names_the_folder_of_the_pane_in_use() {
        // As in Arke's docs/integration.md.
        let state = r#"{"v":1,"windows":[
            {"hwnd":"0x1A2B3C","active":true,"tabs":[
                {"active":false,"panes":[
                    {"active":true,"location":{"kind":"home"}}]},
                {"active":true,"panes":[
                    {"active":false,"location":{"kind":"folder","path":"E:\\Backup"}},
                    {"active":true,"location":{"kind":"folder","path":"D:\\Work"}}]}]},
            {"hwnd":"0x99","active":false,"tabs":[
                {"active":true,"panes":[
                    {"active":true,"location":{"kind":"search","query":"x","path":"D:\\"}}]}]}]}"#;
        assert_eq!(arke_folder(state, 0x1A_2B3C), Some(r"D:\Work".into()));
        assert_eq!(arke_folder(state, 0x99), None, "search results");
        assert_eq!(arke_folder(state, 0x7), None, "no such window");
        assert_eq!(arke_folder("not JSON", 0x99), None);
    }
}
