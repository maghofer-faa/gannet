//! Picking files and folders in a dialog of the window's own instead of the
//! system's: on this PC, or in what another PC exports.
//!
//! Primary task: get to a folder and take it, or what is in it. The keys go
//! to the list and the letters to the filter, so typing the start of a name
//! and Enter walks down a tree without the mouse; a path can be typed or
//! pasted as well. Image sequences are one row each. Folders are read in the
//! background ([`folder`]): a share that does not answer holds up nothing.
//! A [`Place`] is a folder here or there; the rest is the same for both.

pub mod contents;
pub mod folder;
pub mod frames;
pub mod place;

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gannet_sys::places::{self, Drive, DriveKind, UserFolder};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Entity, Focusable as _,
    InteractiveElement as _, IntoElement, KeyBinding, MouseButton, NavigationDirection,
    ParentElement as _, Render, ScrollStrategy, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, TestSupportExt as _, UniformListScrollHandle, Window, actions,
    div, prelude::FluentBuilder as _, px, uniform_list,
};

use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use self::contents::{Contents, How, Row, SortBy};
use self::folder::News;
pub use self::place::{Device, Place, There};
use crate::agent_link::AgentLink;
use crate::model::{files_text, human_bytes, local_time, thousands};
use crate::remote_view::RemoteView;

actions!(
    file_picker,
    [
        Up,
        Down,
        ExtendUp,
        ExtendDown,
        PageUp,
        PageDown,
        First,
        Last,
        Open,
        Accept,
        Above,
        Previous,
        Next,
        TypePath,
        Paste,
        Reload,
        ToggleHidden,
        All,
        Fold,
        Unfold,
        Leave,
        LeaveOrBack
    ]
);

/// The key contexts: the whole picker, and its filter, where the keys that
/// move in the list would otherwise move in the text.
const KEY_CONTEXT: &str = "FilePicker";
const IN_FILTER: &str = "PickerFilter > Input";
const IN_ANY_INPUT: &str = "FilePicker > Input";

const ROW: f32 = 24.;
/// Rows a page key moves by.
const PAGE: isize = 14;
/// Reading takes this long before the list says so, and before it says what
/// it is waiting for.
const SAY_READING: Duration = Duration::from_millis(300);
const SAY_WAITING: Duration = Duration::from_secs(4);
/// A place that took longer than this to fail is not looked for further up.
const GIVE_UP_AFTER: Duration = Duration::from_secs(2);

/// A key with Ctrl, or Cmd on macOS.
macro_rules! main_key {
    ($key:literal) => {
        if cfg!(target_os = "macos") {
            concat!("cmd-", $key)
        } else {
            concat!("ctrl-", $key)
        }
    };
}

/// The picker's keys. Bound after GPUI Kit's own, so these win in the filter.
pub fn bind_keys(cx: &mut App) {
    let any = Some(KEY_CONTEXT);
    let filter = Some(IN_FILTER);
    let (back, forward) = if cfg!(target_os = "macos") {
        ("cmd-[", "cmd-]")
    } else {
        ("alt-left", "alt-right")
    };
    cx.bind_keys([
        KeyBinding::new("up", Up, filter),
        KeyBinding::new("down", Down, filter),
        KeyBinding::new("shift-up", ExtendUp, filter),
        KeyBinding::new("shift-down", ExtendDown, filter),
        KeyBinding::new("pageup", PageUp, filter),
        KeyBinding::new("pagedown", PageDown, filter),
        KeyBinding::new("home", First, filter),
        KeyBinding::new("end", Last, filter),
        KeyBinding::new("left", Fold, filter),
        KeyBinding::new("right", Unfold, filter),
        KeyBinding::new("enter", Open, filter),
        KeyBinding::new("backspace", LeaveOrBack, filter),
        KeyBinding::new(main_key!("a"), All, filter),
        KeyBinding::new(main_key!("v"), Paste, filter),
        KeyBinding::new(main_key!("h"), ToggleHidden, filter),
        KeyBinding::new(main_key!("enter"), Accept, any),
        KeyBinding::new(main_key!("enter"), Accept, Some(IN_ANY_INPUT)),
        KeyBinding::new("escape", Leave, any),
        KeyBinding::new("escape", Leave, Some(IN_ANY_INPUT)),
        KeyBinding::new("alt-up", Above, any),
        KeyBinding::new(back, Previous, any),
        KeyBinding::new(forward, Next, any),
        KeyBinding::new(back, Previous, filter),
        KeyBinding::new(forward, Next, filter),
        KeyBinding::new(main_key!("l"), TypePath, any),
        KeyBinding::new("f4", TypePath, any),
        KeyBinding::new("f5", Reload, any),
    ]);
}

/// Which folder is remembered for the next time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remember {
    /// The one files were added from.
    From,
    /// The one a target was picked in.
    To,
    /// The one a checksum list was picked in.
    Lists,
}

/// What is picked, and what the dialog calls it.
#[derive(Debug, Clone)]
pub struct Ask {
    /// The dialog's title: "Copy to".
    pub title: SharedString,
    /// The button that takes it: "Copy here".
    pub button: SharedString,
    /// One folder, no files. The words before its path in the footer:
    /// "Copy to". `None` picks files and folders, as many as wanted.
    pub folder: Option<SharedString>,
    /// One file, and no folder.
    pub one_file: bool,
    /// Where to start; else where it was the last time.
    pub start: Option<Place>,
    pub remember: Option<Remember>,
}

impl Ask {
    /// Files and folders to add to a transfer.
    pub fn sources() -> Self {
        Self {
            title: "Add to the transfer".into(),
            button: "Add".into(),
            folder: None,
            one_file: false,
            start: None,
            remember: Some(Remember::From),
        }
    }

    /// One file.
    pub fn file(title: impl Into<SharedString>, button: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            button: button.into(),
            one_file: true,
            remember: None,
            ..Self::sources()
        }
    }

    /// What to copy from another PC, starting in `there`.
    pub fn from_device(there: There) -> Self {
        Self {
            title: "Choose what to copy".into(),
            button: "Choose".into(),
            start: Some(Place::There(there)),
            ..Self::sources()
        }
    }

    /// One folder; `words` come before its path.
    pub fn folder(
        title: impl Into<SharedString>,
        button: impl Into<SharedString>,
        words: impl Into<SharedString>,
    ) -> Self {
        Self {
            title: title.into(),
            button: button.into(),
            folder: Some(words.into()),
            one_file: false,
            start: None,
            remember: None,
        }
    }

    /// Start in `folder`, if it says one.
    pub fn starting(mut self, folder: &str) -> Self {
        let folder = Path::new(folder.trim());
        self.start = (folder.is_absolute()).then(|| Place::Here(folder.to_owned()));
        self
    }

    pub fn remembering(mut self, what: Remember) -> Self {
        self.remember = Some(what);
        self
    }

    fn first(&self, cx: &App) -> Place {
        if let Some(start) = &self.start {
            return start.clone();
        }
        let prefs = crate::prefs::current(cx);
        let last = self.remember.and_then(|what| match what {
            Remember::From => prefs.browse_from,
            Remember::To => prefs.browse_to,
            Remember::Lists => prefs.browse_lists,
        });
        Place::Here(
            last.map(PathBuf::from)
                .or_else(|| {
                    let folders = places::user_folders();
                    (folders.into_iter()).find_map(|(f, p)| (f == UserFolder::Home).then_some(p))
                })
                .unwrap_or_else(|| PathBuf::from(if cfg!(windows) { r"C:\" } else { "/" })),
        )
    }
}

/// What was picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picked {
    /// Files and folders of this PC.
    Here(Vec<PathBuf>),
    /// Something of another PC.
    There(There, Taken),
}

/// What is taken of a place on another PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Taken {
    /// It is a folder, and all of it is.
    Folder,
    /// It is a file.
    File,
    /// These files and folders in it.
    These(Vec<String>),
}

/// Called with what was picked.
type OnPick = Rc<dyn Fn(Picked, &mut Window, &mut App)>;

/// The other PCs, for picking from those too.
#[derive(Debug, Clone)]
pub struct Others {
    /// What asks them for a folder.
    pub link: AgentLink,
    /// Which there are.
    pub remote: Entity<RemoteView>,
}

/// How far reading the folder is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reading {
    /// Since when, and whether that is long enough to say so.
    Begun(Instant, Wait),
    Done,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    Short,
    Noticeable,
    Long,
}

/// A row to go to once it is read.
#[derive(Debug, Clone)]
enum Find {
    /// The folder one came up from: the keyboard is on it.
    Mark(String),
    /// A file whose path was typed, or a folder just made.
    Select(String),
}

/// A drive in the side list, with what was found out about it since.
#[derive(Debug, Clone)]
struct DriveRow {
    drive: Drive,
    label: Option<String>,
    space: Option<(u64, u64)>,
}

impl DriveRow {
    /// "D: Scans", "Y: exchange".
    fn name(&self) -> String {
        let name = folder::name_of(&self.drive.path);
        let share = (self.drive.share.as_deref()).map(|s| folder::name_of(Path::new(s)));
        match share.or_else(|| self.label.clone()) {
            Some(label) if cfg!(windows) => format!("{name} {label}"),
            _ => name,
        }
    }
}

/// The dialog's state.
pub struct FilePicker {
    ask: Ask,
    others: Option<Others>,
    here: Place,
    back: Vec<Place>,
    forward: Vec<Place>,
    contents: Contents,
    reading: Reading,
    /// The device has more in the folder than it told.
    cut: bool,
    /// Free and total bytes where `here` is.
    space: Option<(u64, u64)>,
    find: Option<Find>,
    /// Nothing was shown yet: a folder that is gone gives way to the one
    /// above it.
    settling: bool,
    filter: Entity<InputState>,
    /// The path as text, while it is being typed.
    path: Option<Entity<InputState>>,
    /// The new folder's name, while it is being typed.
    naming: Option<Entity<InputState>>,
    /// What went wrong with the last thing done here.
    note: Option<String>,
    folders: Vec<(UserFolder, PathBuf)>,
    drives: Vec<DriveRow>,
    scroll: UniformListScrollHandle,
    on_pick: OnPick,
    _reading: Vec<Task<()>>,
    _side: Vec<Task<()>>,
    _input: Option<Subscription>,
    _filter: Subscription,
    _others: Option<Subscription>,
}

impl std::fmt::Debug for FilePicker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilePicker")
            .field("ask", &self.ask)
            .field("here", &self.here)
            .field("reading", &self.reading)
            .finish_non_exhaustive()
    }
}

impl FilePicker {
    fn new(
        ask: Ask,
        others: Option<Others>,
        on_pick: OnPick,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Type to filter"));
        let typed = cx.subscribe_in(
            &filter,
            window,
            |this: &mut Self, input, event: &InputEvent, _, cx| {
                if let InputEvent::Change = event {
                    let text = input.read(cx).value().to_string();
                    this.contents.set_filter(&text);
                    this.show_cursor(ScrollStrategy::Nearest);
                    cx.notify();
                }
            },
        );
        let here = ask.first(cx);
        // Devices come and go while it is open.
        let came = (others.as_ref()).map(|o| cx.observe(&o.remote, |_, _, cx| cx.notify()));
        let mut this = Self {
            contents: Contents::new(ask.folder.is_some()),
            ask,
            others,
            here,
            back: Vec::new(),
            forward: Vec::new(),
            reading: Reading::Done,
            cut: false,
            space: None,
            find: None,
            settling: true,
            filter,
            path: None,
            naming: None,
            note: None,
            folders: places::user_folders()
                .into_iter()
                .filter(|(f, _)| *f != UserFolder::Home || !cfg!(windows))
                .collect(),
            drives: Vec::new(),
            scroll: UniformListScrollHandle::new(),
            on_pick,
            _reading: Vec::new(),
            _side: Vec::new(),
            _input: None,
            _filter: typed,
            _others: came,
        };
        this.read(window, cx);
        this.find_drives(cx);
        this
    }

    /// The folder shown.
    pub fn here(&self) -> &Place {
        &self.here
    }

    /// What is in it.
    pub fn contents(&self) -> &Contents {
        &self.contents
    }

    /// Whether all of it was read.
    pub fn is_read(&self) -> bool {
        self.reading == Reading::Done
    }

    /// List the drives, then ask each for its name and free space, all at
    /// once: one that does not answer holds up only its own.
    fn find_drives(&mut self, cx: &mut Context<'_, Self>) {
        let drives = folder::elsewhere(places::drives);
        self._side.push(cx.spawn(async move |this, cx| {
            let Ok(drives) = drives.await else { return };
            let _ = this.update(cx, |this, cx| {
                for drive in &drives {
                    this.ask_drive(drive.clone(), cx);
                }
                this.drives = (drives.into_iter())
                    .map(|drive| DriveRow {
                        drive,
                        label: None,
                        space: None,
                    })
                    .collect();
                cx.notify();
            });
        }));
    }

    fn ask_drive(&mut self, drive: Drive, cx: &mut Context<'_, Self>) {
        let path = drive.path.clone();
        let found = folder::elsewhere(move || {
            let label = (drive.share.is_none()).then(|| places::drive_label(&drive.path));
            let space = gannet_sys::direct::disk_space(&drive.path).ok();
            (label.flatten(), space.filter(|(_, total)| *total > 0))
        });
        self._side.push(cx.spawn(async move |this, cx| {
            let Ok((label, space)) = found.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(row) = this.drives.iter_mut().find(|d| d.drive.path == path) {
                    (row.label, row.space) = (label, space);
                    cx.notify();
                }
            });
        }));
    }

    /// Show `to`; the folder left can be gone back to.
    pub fn go(&mut self, to: Place, window: &mut Window, cx: &mut Context<'_, Self>) {
        if to != self.here {
            self.back.push(std::mem::replace(&mut self.here, to));
            self.forward.clear();
        }
        self.show_folder(None, window, cx);
    }

    /// Read `here` anew and show it from its top, or from what to `find`.
    fn show_folder(&mut self, find: Option<Find>, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.find = find;
        self.settling = false;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.read(window, cx);
        self.focus_filter(window, cx);
    }

    /// Letters go to the filter again.
    fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.path = None;
        self.naming = None;
        self._input = None;
        let filter = self.filter.read(cx).focus_handle(cx);
        window.focus(&filter, cx);
        cx.notify();
    }

    fn read(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.contents.clear();
        self.note = None;
        self.space = None;
        self.cut = false;
        self.filter
            .update(cx, |input, cx| input.set_value("", window, cx));
        let begun = Instant::now();
        self.reading = Reading::Begun(begun, Wait::Short);
        let mut news = match &self.here {
            Place::Here(path) => folder::read(path.clone()),
            Place::There(there) => self.ask_there(there, cx),
        };
        // Replacing the tasks ends those for the folder left.
        self._reading = vec![
            cx.spawn_in(window, async move |this, cx| {
                while let Some(news) = news.recv().await {
                    let told = this.update_in(cx, |this, window, cx| this.told(news, window, cx));
                    if told.is_err() {
                        break;
                    }
                }
            }),
            cx.spawn(async move |this, cx| {
                let waits = [
                    (SAY_READING, Wait::Noticeable),
                    (SAY_WAITING - SAY_READING, Wait::Long),
                ];
                for (time, wait) in waits {
                    cx.background_executor().timer(time).await;
                    let _ = this.update(cx, |this, cx| {
                        if let Reading::Begun(_, w) = &mut this.reading {
                            *w = wait;
                            cx.notify();
                        }
                    });
                }
            }),
        ];
        cx.notify();
    }

    /// The devices to pick from.
    fn devices(&self, cx: &App) -> Vec<Device> {
        (self.others.as_ref()).map_or_else(Vec::new, |o| o.remote.read(cx).sources())
    }

    /// Ask a device what is in `there`.
    fn ask_there(&self, there: &There, cx: &Context<'_, Self>) -> UnboundedReceiver<News> {
        let (tell, news) = unbounded_channel();
        if there.root.is_empty() {
            // Known already.
            let exports = (self.devices(cx).into_iter())
                .find(|d| d.address == there.address)
                .map(|d| d.exports);
            for n in folder::exports_news(exports) {
                let _ = tell.send(n);
            }
        } else if let Some(others) = &self.others {
            let answer = others.link.peer_dir(
                there.address.clone(),
                there.fingerprint.clone(),
                there.root.clone(),
                there.path.clone(),
            );
            cx.background_spawn(async move {
                let answer =
                    (answer.await).unwrap_or_else(|_| Err("gannet's agent is gone".into()));
                for n in folder::peer_news(answer) {
                    let _ = tell.send(n);
                }
            })
            .detach();
        }
        news
    }

    /// Something about the folder was read.
    fn told(&mut self, news: News, window: &mut Window, cx: &mut Context<'_, Self>) {
        match news {
            News::Entries(entries) => {
                self.contents.add(entries);
                self.find_row();
            }
            News::Done => {
                self.reading = Reading::Done;
                self.find = None;
                self.settling = false;
            }
            News::Cut => self.cut = true,
            News::Space(free, total) => self.space = Some((free, total)),
            News::IsFile => {
                let name = self.here.name();
                if let Some(up) = self.here.above() {
                    self.here = up;
                    self.show_folder(Some(Find::Select(name)), window, cx);
                }
            }
            News::Failed(why) => {
                let took = match self.reading {
                    Reading::Begun(at, _) => at.elapsed(),
                    _ => Duration::ZERO,
                };
                match self.here.above() {
                    Some(up) if self.settling && took < GIVE_UP_AFTER => {
                        self.here = up;
                        self.read(window, cx);
                    }
                    _ => self.reading = Reading::Failed(why),
                }
            }
        }
        cx.notify();
    }

    fn find_row(&mut self) {
        let found = match &self.find {
            Some(Find::Mark(name)) => self.contents.mark(name),
            Some(Find::Select(name)) => self.contents.select_name(name),
            None => false,
        };
        if found {
            self.find = None;
            self.show_cursor(ScrollStrategy::Center);
        }
    }

    fn show_cursor(&self, how: ScrollStrategy) {
        if let Some(ix) = self.contents.cursor() {
            self.scroll.scroll_to_item(ix, how);
        }
    }

    /// The folder above.
    fn up(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Some(up) = self.here.above() {
            let from = self.here.name();
            self.back.push(std::mem::replace(&mut self.here, up));
            self.forward.clear();
            self.show_folder(Some(Find::Mark(from)), window, cx);
        }
    }

    /// Back to the folder shown before, or forward again.
    fn step_history(&mut self, back: bool, window: &mut Window, cx: &mut Context<'_, Self>) {
        let (from, to) = if back {
            (&mut self.back, &mut self.forward)
        } else {
            (&mut self.forward, &mut self.back)
        };
        let Some(place) = from.pop() else { return };
        // Coming back to a folder above, one sees where one was.
        let below = self.here.below(&place).map(Find::Mark);
        to.push(std::mem::replace(&mut self.here, place));
        self.show_folder(below, window, cx);
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let at = self.contents.cursor().map(|ix| {
            let row = &self.contents.rows()[ix];
            self.contents.entry(row.members()[0]).name.clone()
        });
        self.show_folder(at.map(Find::Mark), window, cx);
    }

    /// The path as text, to type or change.
    fn type_path(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let text = self.here.text();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(text));
        self._input = Some(cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, input, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    let text = input.read(cx).value().to_string();
                    match this.here.typed(&text) {
                        Some(to) => this.go(to, window, cx),
                        None => this.focus_filter(window, cx),
                    }
                }
            },
        ));
        input.update(cx, |i, cx| i.select_all(window, cx));
        window.focus(&input.read(cx).focus_handle(cx), cx);
        self.naming = None;
        self.path = Some(input);
        cx.notify();
    }

    /// Ask for the name of a new folder in this one.
    fn name_folder(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Name of the new folder"));
        self._input = Some(cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => this.make_folder(window, cx),
                InputEvent::Change => {
                    this.note = None;
                    cx.notify();
                }
                _ => {}
            },
        ));
        window.focus(&input.read(cx).focus_handle(cx), cx);
        self.note = None;
        self.path = None;
        self.naming = Some(input);
        cx.notify();
    }

    fn make_folder(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(name) = (self.naming.as_ref()).map(|i| i.read(cx).value().trim().to_owned())
        else {
            return;
        };
        if let Some(why) = folder::bad_name(&name) {
            self.note = Some(why.to_owned());
            cx.notify();
            return;
        }
        let Place::Here(folder) = &self.here else {
            return;
        };
        let here = self.here.clone();
        let made = folder::make(folder.clone(), name.clone());
        self._side.push(cx.spawn_in(window, async move |this, cx| {
            let made = (made.await).unwrap_or_else(|_| Err("It couldn't be made.".into()));
            let _ = this.update_in(cx, |this, window, cx| {
                if this.here != here {
                    return;
                }
                match made {
                    Ok(()) => this.show_folder(Some(Find::Select(name)), window, cx),
                    Err(why) => {
                        this.note = Some(why);
                        cx.notify();
                    }
                }
            });
        }));
    }

    /// Go to the path in the clipboard, or put its text in the filter.
    fn paste(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let text = cx.read_from_clipboard().and_then(|c| c.text());
        match text.filter(|t| folder::is_path(t)) {
            Some(text) => {
                if let Some(to) = self.here.typed(&text) {
                    self.go(to, window, cx);
                }
            }
            None => cx.propagate(),
        }
    }

    /// Open the folder the keyboard is on, else take what is selected.
    fn open_or_accept(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let folder = match self.contents.one_folder() {
            Some(entry) => Some(entry.name.clone()),
            // One came up from it, and goes back down.
            None if self.contents.selection().is_empty() => (self.contents.cursor())
                .map(|ix| &self.contents.rows()[ix])
                .filter(|row| self.contents.is_dir(row))
                .map(|row| self.contents.name(row).to_owned()),
            None => None,
        };
        match folder {
            Some(name) => self.go(self.here.join(&name), window, cx),
            None => self.accept(window, cx),
        }
    }

    /// What the button takes now: what is selected, else the folder shown.
    /// `None` while there is nothing to take.
    pub fn picked(&self) -> Option<Picked> {
        let selected = self.contents.selection();
        if !self.can_pick(selected.is_empty()) {
            return None;
        }
        let names = || selected.iter().map(|e| e.name.clone());
        Some(match &self.here {
            Place::Here(path) if selected.is_empty() => Picked::Here(vec![path.clone()]),
            Place::Here(path) => Picked::Here(names().map(|n| path.join(n)).collect()),
            Place::There(there) => match &selected[..] {
                // One is asked for by its own path.
                [one] if one.dir => Picked::There(there.join(&one.name), Taken::Folder),
                [one] => Picked::There(there.join(&one.name), Taken::File),
                [] => Picked::There(there.clone(), Taken::Folder),
                _ => Picked::There(there.clone(), Taken::These(names().collect())),
            },
        })
    }

    /// Whether the button has something to take, with nothing selected or
    /// with what is.
    fn can_pick(&self, nothing: bool) -> bool {
        if self.ask.one_file {
            return matches!(&self.contents.selection()[..], [one] if !one.dir);
        }
        if nothing {
            let failed = matches!(self.reading, Reading::Failed(_));
            // Not a whole drive by mistake.
            let whole = (self.here.here()).is_some_and(|p| p.parent().is_none())
                && self.ask.folder.is_none();
            // What was typed fits nothing: the folder isn't meant either.
            let none_fit = self.contents.rows().is_empty() && !self.contents.filter().is_empty();
            !failed && !whole && !none_fit && !self.here.is_list()
        } else {
            // More of its frames may still turn up.
            (self.is_read() || !self.contents.frames_selected()) && self.why_not().is_none()
        }
    }

    /// Why what is selected in a device's folder can't be taken.
    fn why_not(&self) -> Option<&'static str> {
        let Place::There(there) = &self.here else {
            return None;
        };
        let selected = self.contents.selection().len();
        if there.root.is_empty() && selected > 1 {
            Some("A transfer takes from one of these at a time.")
        } else if self.cut && selected > 0 && self.contents.maybe_partial() {
            Some("Not all files here are listed. Go up and take the whole folder.")
        } else {
            None
        }
    }

    /// Take it and close.
    pub fn accept(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(picked) = self.picked() else { return };
        if let (Some(what), Place::Here(here)) = (self.ask.remember, &self.here) {
            let here = Some(here.to_string_lossy().into_owned());
            crate::prefs::update(cx, |p| match what {
                Remember::From => p.browse_from = here,
                Remember::To => p.browse_to = here,
                Remember::Lists => p.browse_lists = here,
            });
        }
        let on_pick = self.on_pick.clone();
        window.close_dialog(cx);
        // Not from within the picker's own update.
        window.defer(cx, move |window, cx| on_pick(picked, window, cx));
    }

    /// Escape: leave the path or name being typed, then the filter; the
    /// dialog closes when there is neither.
    fn leave(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.path.is_some() || self.naming.is_some() {
            self.note = None;
            self.focus_filter(window, cx);
        } else if !self.contents.filter().is_empty() {
            self.contents.set_filter("");
            self.filter
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.focus_filter(window, cx);
        } else {
            cx.propagate();
        }
    }

    /// Whether left, right, Home, End and Ctrl+A belong to the list: the
    /// text has none to move in.
    fn keys_free(&self) -> bool {
        self.contents.filter().is_empty()
    }

    fn step(&mut self, by: isize, through: bool, cx: &mut Context<'_, Self>) {
        self.contents.step(by, through);
        self.show_cursor(ScrollStrategy::Nearest);
        cx.notify();
    }

    /// Home and End, which move in the text if there is some.
    fn first_or_last(&mut self, last: bool, cx: &mut Context<'_, Self>) {
        if self.keys_free() {
            self.contents.go_to_end(last);
            self.show_cursor(ScrollStrategy::Nearest);
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    fn set_unfolded(&mut self, ix: usize, unfold: bool, cx: &mut Context<'_, Self>) {
        if unfold {
            self.contents.unfold(ix);
        } else {
            self.contents.fold(ix);
        }
        cx.notify();
    }

    fn fold_at_cursor(&mut self, unfold: bool, cx: &mut Context<'_, Self>) {
        match self.contents.cursor().filter(|_| self.keys_free()) {
            Some(ix) => {
                self.set_unfolded(ix, unfold, cx);
                self.show_cursor(ScrollStrategy::Nearest);
            }
            None => cx.propagate(),
        }
    }

    fn toggle_hidden(&mut self, cx: &mut Context<'_, Self>) {
        self.contents.show_hidden(!self.contents.shows_hidden());
        cx.notify();
    }

    fn click_row(
        &mut self,
        ix: usize,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.contents.selectable(ix) {
            return;
        }
        let keys = event.modifiers();
        if event.click_count() == 2 && !keys.secondary(cx) && !keys.shift {
            self.contents.select(ix, How::Alone);
            self.open_or_accept(window, cx);
            return;
        }
        let how = if keys.shift {
            How::Through
        } else if keys.secondary(cx) {
            How::Toggle
        } else {
            How::Alone
        };
        self.contents.select(ix, how);
        self.focus_filter(window, cx);
    }

    /// What is selected, in words, and more about it in gray.
    fn summary(&self) -> (String, String) {
        let selected = self.contents.selection();
        if let Some(words) = &self.ask.folder {
            let to = match selected.first() {
                Some(folder) => self.here.join(&folder.name),
                None if !self.can_pick(true) => return (String::new(), String::new()),
                None => self.here.clone(),
            };
            let free = self.space.map(|(free, _)| free);
            return (
                format!("{words} {}", to.text()),
                free.map_or(String::new(), |f| format!("{} free", human_bytes(f))),
            );
        }
        if self.ask.one_file {
            return match &selected[..] {
                [one] if !one.dir => (one.name.clone(), human_bytes(one.size)),
                _ => (String::new(), "Select a file".into()),
            };
        }
        if selected.is_empty() {
            return match self.can_pick(true) {
                true => (
                    format!("All of {}", self.here.name()),
                    "or select what to add".into(),
                ),
                false => (String::new(), "Select what to add".into()),
            };
        }
        if let Some(why) = self.why_not() {
            return (String::new(), why.into());
        }
        let dirs = selected.iter().filter(|e| e.dir).count();
        let files = selected.len() - dirs;
        let folders = format!(
            "{} folder{}",
            thousands(dirs as u64),
            if dirs == 1 { "" } else { "s" }
        );
        let what = match (dirs, files) {
            (0, _) => files_text(files as u64),
            (_, 0) => folders,
            _ => format!("{folders} and {}", files_text(files as u64)),
        };
        let size = human_bytes(selected.iter().map(|e| e.size).sum());
        let more = match (dirs, files) {
            (_, 0) => String::new(),
            (0, _) => size,
            (1, _) => format!("{size} and the folder"),
            _ => format!("{size} and the folders"),
        };
        (format!("{what} selected"), more)
    }

    /// The place in the side list that `here` is in: the deepest one.
    fn side_place(&self, cx: &App) -> Option<Place> {
        let here = match &self.here {
            Place::Here(path) => path,
            Place::There(there) => return Some(Place::There(there.top())),
        };
        let depth = |p: &Path| p.components().count();
        (crate::favorites::current(cx).places().iter())
            .map(PathBuf::from)
            .chain(self.folders.iter().map(|(_, p)| p.clone()))
            .chain(self.drives.iter().map(|d| d.drive.path.clone()))
            .filter(|p| here.starts_with(p))
            // The first of equals: a favorite before the drive it is.
            .reduce(|best, p| if depth(&p) > depth(&best) { p } else { best })
            .map(Place::Here)
    }
}

/// The color folders have in the list.
fn folder_color(cx: &App) -> gpui_kit::Hsla {
    crate::palette::semantic(cx).attention
}

/// How `crumbs` fit in `room` characters: the first, then as many of the
/// last as there is room for. Says how many after the first are left out.
fn crumbs_left_out(crumbs: &[(String, Place)], room: usize) -> usize {
    let long = |c: &(String, Place)| c.0.chars().count() + 3;
    let mut left = room.saturating_sub(crumbs.first().map_or(0, long) + 3);
    let fit = (crumbs.iter().skip(1).rev())
        .take_while(|c| {
            let fits = long(c) <= left;
            left = left.saturating_sub(long(c));
            fits
        })
        .count();
    // The folder shown is always there, cut short if need be.
    (crumbs.len().saturating_sub(1)).saturating_sub(fit.max(1))
}

impl FilePicker {
    /// Back, forward, up, the path, and the filter.
    fn render_bar(&self, room: usize, cx: &Context<'_, Self>) -> impl IntoElement {
        let folder = self.ask.folder.is_some();
        h_flex()
            .flex_none()
            .gap_2()
            .child(
                h_flex()
                    .flex_none()
                    .child(
                        Button::new("picker-back")
                            .small()
                            .ghost()
                            .icon(IconName::ArrowLeft)
                            .tooltip("Back (Alt+Left)")
                            .disabled(self.back.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.step_history(true, window, cx);
                            })),
                    )
                    .child(
                        Button::new("picker-forward")
                            .small()
                            .ghost()
                            .icon(IconName::ArrowRight)
                            .tooltip("Forward (Alt+Right)")
                            .disabled(self.forward.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.step_history(false, window, cx);
                            })),
                    )
                    .child(
                        Button::new("picker-up")
                            .small()
                            .ghost()
                            .icon(IconName::ArrowUp)
                            .tooltip("The folder above (Backspace)")
                            .disabled(self.here.above().is_none())
                            .on_click(cx.listener(|this, _, window, cx| this.up(window, cx))),
                    ),
            )
            .child(match &self.path {
                Some(input) => div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(input).small())
                    .into_any_element(),
                None => self.render_crumbs(room, cx),
            })
            .when(folder, |this| {
                this.child(
                    Button::new("picker-new-folder")
                        .small()
                        .label("New folder")
                        .disabled(!self.is_read() || self.here.is_list())
                        .on_click(cx.listener(|this, _, window, cx| this.name_folder(window, cx))),
                )
            })
            .child(
                div()
                    .key_context("PickerFilter")
                    .flex_none()
                    .w(px(180.))
                    .child(Input::new(&self.filter).small().cleanable(true)),
            )
    }

    /// The path, each folder in it a button.
    fn render_crumbs(&self, room: usize, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let crumbs = self.here.crumbs();
        let last = crumbs.len() - 1;
        let left_out = crumbs_left_out(&crumbs, room);
        let here = self.here.text();
        // Favorites are folders of this PC.
        let can_star = self.here.here().is_some();
        let starred = crate::favorites::current(cx).contains(&here);
        let mut parts: Vec<AnyElement> = Vec::new();
        for (ix, (name, to)) in crumbs.into_iter().enumerate() {
            // What is left out shows as one, and leads to the last of it.
            if (1..left_out).contains(&ix) {
                continue;
            }
            let name = if ix > 0 && ix == left_out {
                "\u{2026}".to_owned()
            } else {
                name
            };
            if ix > 0 {
                parts.push(
                    Icon::new(IconName::ChevronRight)
                        .xsmall()
                        .text_color(theme.muted_foreground)
                        .into_any_element(),
                );
            }
            parts.push(
                div()
                    .id(SharedString::from(format!("picker-crumb-{ix}")))
                    .test_support()
                    .aria_label(name.clone())
                    .px_1()
                    .map(|this| {
                        if ix == last {
                            this.flex_1().min_w_0().truncate()
                        } else {
                            this.flex_none()
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.list_hover))
                        }
                    })
                    .child(name)
                    .when(ix != last, |this| {
                        this.on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.go(to.clone(), window, cx);
                        }))
                    })
                    .into_any_element(),
            );
        }
        h_flex()
            .id("picker-path")
            .test_support()
            .aria_label(here.clone())
            .flex_1()
            .min_w_0()
            .h_6()
            .pl_1()
            .border_1()
            .border_color(theme.input)
            .bg(theme.background)
            .text_sm()
            .child(
                h_flex()
                    .id("picker-crumbs")
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .cursor_text()
                    // Beside the folders: the path is typed, as in a browser.
                    .on_click(cx.listener(|this, _, window, cx| this.type_path(window, cx)))
                    .children(parts),
            )
            .children(can_star.then(|| {
                Button::new("picker-star")
                    .xsmall()
                    .ghost()
                    .icon(
                        Icon::new(if starred {
                            IconName::StarFill
                        } else {
                            IconName::Star
                        })
                        .when(starred, |i| i.text_color(theme.primary)),
                    )
                    .tooltip(if starred {
                        "Remove from favorites"
                    } else {
                        "Add to favorites"
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.note = crate::favorites::toggle(cx, &here).err();
                        this.focus_filter(window, cx);
                    }))
            }))
            .child(
                Button::new("picker-type-path")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Pencil)
                    .tooltip("Type the path (Ctrl+L), or paste one (Ctrl+V)")
                    .on_click(cx.listener(|this, _, window, cx| this.type_path(window, cx))),
            )
            .into_any_element()
    }

    /// Favorites, the user's folders and the drives.
    fn render_side(&self, cx: &Context<'_, Self>) -> impl IntoElement {
        let theme = cx.theme();
        let at = self.side_place(cx);
        let mut shown = false;
        // The first that is it: a folder may be both a favorite and a drive.
        let mut is_at = |place: &Place| {
            let is = !shown && at.as_ref() == Some(place);
            shown |= is;
            is
        };
        let heading = |text: &'static str| {
            div()
                .flex_none()
                .px_2()
                .pt_2()
                .pb_1()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(text)
        };
        // Gray does not read on the accent.
        let dim = |at: bool| {
            if at {
                theme.primary_foreground
            } else {
                theme.muted_foreground
            }
        };
        let favorites = crate::favorites::current(cx).places();
        let mut rows: Vec<AnyElement> = Vec::new();
        if !favorites.is_empty() {
            rows.push(heading("Favorites").into_any_element());
        }
        for (ix, place) in favorites.iter().enumerate() {
            let path = Place::Here(place.into());
            let (name, at) = (path.name(), is_at(&path));
            rows.push(
                self.side_row(format!("picker-favorite-{ix}"), &path, at, cx)
                    .child(Icon::new(IconName::StarFill).xsmall().text_color(dim(at)))
                    .child(div().flex_1().min_w_0().truncate().child(name))
                    .into_any_element(),
            );
        }
        rows.push(heading("This PC").into_any_element());
        for (which, path) in &self.folders {
            let (name, icon) = match which {
                UserFolder::Home => ("Home", IconName::House),
                UserFolder::Desktop => ("Desktop", IconName::Monitor),
                UserFolder::Documents => ("Documents", IconName::FileText),
                UserFolder::Downloads => ("Downloads", IconName::Download),
            };
            let path = Place::Here(path.clone());
            rows.push(
                self.side_row(format!("picker-place-{name}"), &path, is_at(&path), cx)
                    .child(Icon::new(icon).xsmall())
                    .child(name)
                    .into_any_element(),
            );
        }
        for (ix, row) in self.drives.iter().enumerate() {
            let path = Place::Here(row.drive.path.clone());
            let at = is_at(&path);
            rows.push(
                self.side_row(format!("picker-drive-{ix}"), &path, at, cx)
                    .child(Icon::new(drive_icon(row.drive.kind)).xsmall())
                    .child(div().flex_1().min_w_0().truncate().child(row.name()))
                    .children(row.space.map(|(free, _)| {
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(dim(at))
                            .child(format!("{} free", human_bytes(free)))
                    }))
                    .children(row.space.map(|(free, total)| used_bar(free, total, cx)))
                    .into_any_element(),
            );
        }
        if self.others.is_some() {
            rows.push(heading("Devices").into_any_element());
        }
        let devices = self.devices(cx);
        if self.others.is_some() && devices.is_empty() {
            rows.push(
                div()
                    .px_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("None shares a folder with this PC now")
                    .into_any_element(),
            );
        }
        for (ix, device) in devices.iter().enumerate() {
            let top = Place::There(There::exports_of(device));
            // One export: straight into it.
            let to = match &device.exports[..] {
                [one] => top.join(one),
                _ => top.clone(),
            };
            rows.push(
                self.side_row(format!("picker-device-{ix}"), &to, is_at(&top), cx)
                    .child(Icon::new(IconName::MonitorDown).xsmall())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(device.name.clone()),
                    )
                    .into_any_element(),
            );
        }
        v_flex()
            .id("picker-side")
            .flex_none()
            .w(px(210.))
            .h_full()
            .pb_2()
            .border_r_1()
            .border_color(theme.border)
            .text_sm()
            .overflow_y_scrollbar()
            .children(rows)
    }

    /// A place in the side list; a click goes there.
    fn side_row(
        &self,
        id: String,
        to: &Place,
        at: bool,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement + gpui_kit::ParentElement + use<> {
        let theme = cx.theme();
        let whole = SharedString::from(to.text());
        let to = to.clone();
        h_flex()
            .id(SharedString::from(id))
            .test_support()
            .relative()
            .flex_none()
            .h(px(26.))
            .px_2()
            .gap_2()
            .cursor_pointer()
            .map(|this| {
                if at {
                    this.bg(theme.list_active)
                        .text_color(theme.primary_foreground)
                } else {
                    this.hover(|s| s.bg(theme.list_hover))
                }
            })
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(whole.clone()).build(window, cx)
            })
            .on_click(cx.listener(move |this, _, window, cx| this.go(to.clone(), window, cx)))
    }

    /// The columns' names; a click sorts by one.
    fn render_head(&self, cx: &Context<'_, Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (sort, descending) = self.contents.sorted_by();
        let column = |id: &'static str, name: &'static str, by: SortBy| {
            h_flex()
                .id(id)
                .test_support()
                .gap_1()
                .cursor_pointer()
                .hover(|s| s.text_color(theme.foreground))
                .child(name)
                .when(sort == by, |this| {
                    this.child(
                        Icon::new(if descending {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronUp
                        })
                        .xsmall(),
                    )
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.contents.sort_by(by);
                    this.show_cursor(ScrollStrategy::Nearest);
                    this.focus_filter(window, cx);
                }))
        };
        let shows_hidden = self.contents.shows_hidden();
        let reading = matches!(self.reading, Reading::Begun(_, w) if w != Wait::Short)
            && !self.contents.is_empty();
        h_flex()
            .flex_none()
            .h(px(26.))
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(column("picker-sort-name", "Name", SortBy::Name))
            .when(reading, |this| {
                this.child(format!(
                    "Reading\u{2026} {} so far",
                    thousands(self.contents.len() as u64)
                ))
            })
            .when(self.cut, |this| {
                this.child(format!(
                    "Only {} of its files are listed",
                    thousands(self.contents.len() as u64)
                ))
            })
            .child(div().flex_1())
            // A device doesn't say which are hidden.
            .children(self.here.here().is_some().then(|| {
                Button::new("picker-hidden")
                    .xsmall()
                    .ghost()
                    .icon(if shows_hidden {
                        IconName::Eye
                    } else {
                        IconName::EyeOff
                    })
                    .tooltip(if shows_hidden {
                        "Leave out hidden files (Ctrl+H)"
                    } else {
                        "Show hidden files (Ctrl+H)"
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_hidden(cx);
                        this.focus_filter(window, cx);
                    }))
            }))
            .child(
                column("picker-sort-size", "Size", SortBy::Size)
                    .w(px(80.))
                    .justify_end(),
            )
            .child(
                column("picker-sort-changed", "Changed", SortBy::Changed)
                    .w(px(124.))
                    .ml_2(),
            )
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Vec<AnyElement> {
        range
            .filter(|ix| *ix < self.contents.rows().len())
            .map(|ix| self.render_row(ix, cx))
            .collect()
    }

    fn render_row(&self, ix: usize, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let contents = &self.contents;
        let row = &contents.rows()[ix];
        let dir = contents.is_dir(row);
        let name = contents.name(row).to_owned();
        let (size, changed) = contents.totals(row);
        let selected = contents.is_selected(row);
        let can = contents.selectable(ix);
        // In a selected row all is white: other colors don't read on the accent.
        let ink = |color| {
            if selected {
                theme.primary_foreground
            } else {
                color
            }
        };
        let muted = ink(theme.muted_foreground);
        let (icon, color) = match row {
            Row::Frames(_) => (IconName::Film, ink(theme.primary)),
            Row::One(_) if dir => (IconName::Folder, ink(folder_color(cx))),
            Row::One(_) => (IconName::File, muted),
        };
        let fold = |id: &'static str, icon, tip: &'static str, unfold| {
            Button::new((id, ix))
                .xsmall()
                .ghost()
                .icon(icon)
                .tooltip(tip)
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.set_unfolded(ix, unfold, cx);
                    this.focus_filter(window, cx);
                }))
        };
        h_flex()
            .id(SharedString::from(format!("picker-row-{ix}")))
            .test_support()
            .aria_label(name.clone())
            .w_full()
            .h(px(ROW))
            .px_2()
            .gap_2()
            .text_sm()
            .map(|this| {
                if selected {
                    this.bg(theme.tokens.table_active)
                        .text_color(theme.primary_foreground)
                } else {
                    this.when(ix % 2 == 1, |this| this.bg(theme.list_even))
                        .when(can, |this| this.hover(|s| s.bg(theme.list_hover)))
                }
            })
            // Where the keyboard is, also when that is not selected.
            .border_1()
            .border_color(if contents.cursor() == Some(ix) && !selected {
                theme.list_active_border
            } else {
                gpui_kit::transparent_black()
            })
            .when(!can, |this| this.text_color(muted.opacity(0.7)))
            .child(
                Icon::new(icon)
                    .small()
                    .text_color(if can { color } else { muted.opacity(0.7) }),
            )
            .child(div().min_w_0().truncate().child(name))
            .when_some(
                match row {
                    Row::Frames(f) => Some(frames::frames_text(f)),
                    Row::One(_) => None,
                },
                |this, text| {
                    this.child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(if can {
                                ink(theme.link)
                            } else {
                                muted.opacity(0.7)
                            })
                            .child(text),
                    )
                    .child(fold(
                        "picker-unfold",
                        IconName::ChevronRight,
                        "Show each file (Right)",
                        true,
                    ))
                },
            )
            .when(contents.is_opener(ix), |this| {
                this.child(fold(
                    "picker-fold",
                    IconName::ChevronDown,
                    "Show as one sequence (Left)",
                    false,
                ))
            })
            .child(div().flex_1())
            .child(
                div()
                    .flex_none()
                    .w(px(80.))
                    .text_right()
                    .text_color(muted)
                    .when(!dir, |this| this.child(human_bytes(size))),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(124.))
                    .ml_2()
                    .text_color(muted)
                    .children(changed.map(local_time)),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.click_row(ix, event, window, cx);
            }))
            .into_any_element()
    }

    /// Why the list has no rows.
    fn empty_text(&self) -> Option<String> {
        if !self.contents.rows().is_empty() {
            return None;
        }
        match &self.reading {
            Reading::Failed(why) => Some(why.clone()),
            Reading::Begun(_, Wait::Short) => None,
            Reading::Begun(_, Wait::Noticeable) => Some("Reading\u{2026}".into()),
            Reading::Begun(_, Wait::Long) => {
                let whom = self.here.crumbs().swap_remove(0).0;
                Some(format!(
                    "Still waiting for {whom} to answer. You can go somewhere else meanwhile."
                ))
            }
            Reading::Done if !self.contents.filter().is_empty() => {
                let text = self.contents.filter().trim();
                Some(format!(
                    "Nothing here has \u{201c}{text}\u{201d} in its name."
                ))
            }
            Reading::Done => Some(match self.contents.hidden() {
                0 => "This folder is empty.".into(),
                n => format!("Nothing here but {} hidden.", files_text(n as u64)),
            }),
        }
    }

    /// The new folder's name, above the list.
    fn render_naming(
        &self,
        input: &Entity<InputState>,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement {
        h_flex()
            .flex_none()
            .px_2()
            .py_1()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                Icon::new(IconName::Folder)
                    .small()
                    .text_color(folder_color(cx)),
            )
            .child(div().w(px(260.)).child(Input::new(input).small()))
            .child(
                Button::new("picker-make-folder")
                    .small()
                    .label("Make folder")
                    .on_click(cx.listener(|this, _, window, cx| this.make_folder(window, cx))),
            )
            .children(
                (self.note.clone())
                    .map(|note| crate::ui::field_error("picker-name-error", note, cx)),
            )
    }

    fn render_foot(&self, cx: &Context<'_, Self>) -> impl IntoElement {
        let (what, more) = self.summary();
        let can = self.can_pick(self.contents.selection().is_empty());
        let note = self.note.clone().filter(|_| self.naming.is_none());
        h_flex()
            .flex_none()
            .gap_2()
            .child(
                h_flex()
                    .id("picker-summary")
                    .test_support()
                    .aria_label(what.clone())
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .text_sm()
                    .map(|this| match note {
                        Some(note) => this.child(crate::ui::field_error("picker-note", note, cx)),
                        None => this
                            .when(!what.is_empty(), |this| {
                                this.child(div().min_w_0().truncate().child(what))
                            })
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(more),
                            ),
                    }),
            )
            .child(
                Button::new("picker-cancel")
                    .small()
                    .label("Cancel")
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            )
            .child(
                Button::new("picker-accept")
                    .small()
                    .primary()
                    .label(self.ask.button.clone())
                    .tooltip("Ctrl+Enter")
                    .disabled(!can)
                    .on_click(cx.listener(|this, _, window, cx| this.accept(window, cx))),
            )
    }
}

fn drive_icon(kind: DriveKind) -> IconName {
    match kind {
        DriveKind::Fixed => IconName::HardDrive,
        DriveKind::Removable => IconName::Usb,
        DriveKind::Network => IconName::Network,
        DriveKind::Optical => IconName::Disc,
    }
}

/// How full a drive is, as a thin line under its row.
fn used_bar(free: u64, total: u64, cx: &App) -> impl IntoElement + use<> {
    let sem = crate::palette::semantic(cx);
    let used = 1. - (free as f64 / total.max(1) as f64) as f32;
    let color = if used > 0.95 {
        sem.attention
    } else {
        sem.local
    };
    div()
        .absolute()
        .left(px(28.))
        .right_2()
        .bottom(px(1.))
        .h(px(2.))
        .bg(sem.track)
        .child(
            div()
                .h_full()
                .w(gpui_kit::relative(used.clamp(0., 1.)))
                .bg(color),
        )
}

impl Render for FilePicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let border = cx.theme().border;
        let size = crate::ui::content_size(window);
        let height = (size.height - px(115.)).clamp(px(320.), px(620.));
        // What the path has: the dialog without its buttons and the filter.
        let beside = if self.ask.folder.is_some() {
            470.
        } else {
            380.
        };
        let room = f32::from(size.width.min(px(WIDTH)) - px(beside)) / 7.;
        let empty = self.empty_text();
        let failed = matches!(self.reading, Reading::Failed(_));
        let rows = self.contents.rows().len();
        v_flex()
            .id("file-picker")
            .key_context(KEY_CONTEXT)
            .w_full()
            .h(height)
            .gap_3()
            .on_action(cx.listener(|this, _: &Up, _, cx| this.step(-1, false, cx)))
            .on_action(cx.listener(|this, _: &Down, _, cx| this.step(1, false, cx)))
            .on_action(cx.listener(|this, _: &ExtendUp, _, cx| this.step(-1, true, cx)))
            .on_action(cx.listener(|this, _: &ExtendDown, _, cx| this.step(1, true, cx)))
            .on_action(cx.listener(|this, _: &PageUp, _, cx| this.step(-PAGE, false, cx)))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| this.step(PAGE, false, cx)))
            .on_action(cx.listener(|this, _: &First, _, cx| this.first_or_last(false, cx)))
            .on_action(cx.listener(|this, _: &Last, _, cx| this.first_or_last(true, cx)))
            .on_action(cx.listener(|this, _: &Fold, _, cx| this.fold_at_cursor(false, cx)))
            .on_action(cx.listener(|this, _: &Unfold, _, cx| this.fold_at_cursor(true, cx)))
            .on_action(cx.listener(|this, _: &Open, window, cx| this.open_or_accept(window, cx)))
            .on_action(cx.listener(|this, _: &Accept, window, cx| this.accept(window, cx)))
            .on_action(cx.listener(|this, _: &Above, window, cx| this.up(window, cx)))
            .on_action(cx.listener(|this, _: &LeaveOrBack, window, cx| {
                if this.keys_free() {
                    this.up(window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &Previous, window, cx| {
                this.step_history(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &Next, window, cx| {
                this.step_history(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &TypePath, window, cx| this.type_path(window, cx)))
            .on_action(cx.listener(|this, _: &Paste, window, cx| this.paste(window, cx)))
            .on_action(cx.listener(|this, _: &Reload, window, cx| this.reload(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleHidden, _, cx| this.toggle_hidden(cx)))
            .on_action(cx.listener(|this, _: &Leave, window, cx| this.leave(window, cx)))
            .on_action(cx.listener(|this, _: &All, _, cx| {
                if this.keys_free() {
                    this.contents.select_all();
                    cx.notify();
                } else {
                    cx.propagate();
                }
            }))
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, _, window, cx| this.step_history(true, window, cx)),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, _, window, cx| this.step_history(false, window, cx)),
            )
            .child(self.render_bar(room.max(10.) as usize, cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .border_1()
                    .border_color(border)
                    .child(self.render_side(cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(self.render_head(cx))
                            .children(
                                (self.naming.as_ref()).map(|input| self.render_naming(input, cx)),
                            )
                            .child(match empty {
                                Some(text) => v_flex()
                                    .id("picker-empty")
                                    .test_support()
                                    .aria_label(text.clone())
                                    .flex_1()
                                    .p_4()
                                    .gap_2()
                                    .items_start()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(text)
                                    .when(failed, |this| {
                                        this.child(
                                            Button::new("picker-again")
                                                .small()
                                                .label("Try again")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.reload(window, cx);
                                                })),
                                        )
                                    })
                                    .into_any_element(),
                                None => div()
                                    .relative()
                                    .flex_1()
                                    .min_h_0()
                                    .child(
                                        uniform_list(
                                            "picker-rows",
                                            rows,
                                            cx.processor(Self::render_rows),
                                        )
                                        .size_full()
                                        .track_scroll(&self.scroll),
                                    )
                                    .vertical_scrollbar(&self.scroll)
                                    .into_any_element(),
                            }),
                    ),
            )
            .child(self.render_foot(cx))
    }
}

/// The dialog's width, where the window has it.
const WIDTH: f32 = 1000.;

/// Open the picker for `ask` on this PC; `on_pick` gets what was picked.
pub fn open(
    ask: Ask,
    window: &mut Window,
    cx: &mut App,
    on_pick: impl Fn(Vec<PathBuf>, &mut Window, &mut App) + 'static,
) -> Entity<FilePicker> {
    show(ask, None, window, cx, move |picked, window, cx| {
        // Without `Others` nothing else can be.
        if let Picked::Here(paths) = picked {
            on_pick(paths, window, cx);
        }
    })
}

/// Open the picker for `ask`, with the devices of `others` in its side list.
pub fn show(
    ask: Ask,
    others: Option<Others>,
    window: &mut Window,
    cx: &mut App,
    on_pick: impl Fn(Picked, &mut Window, &mut App) + 'static,
) -> Entity<FilePicker> {
    let title = ask.title.clone();
    let view = cx.new(|cx| FilePicker::new(ask, others, Rc::new(on_pick), window, cx));
    let content = view.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title(title.clone())
            .w(px(WIDTH))
            // Enter is the picker's own.
            .on_ok(|_, _, _| false)
            .child(content.clone())
    });
    // The dialog took the focus.
    view.update(cx, |picker, cx| picker.focus_filter(window, cx));
    view
}
