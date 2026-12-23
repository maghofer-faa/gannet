//! The main window: the transfers as a table, and the selected one below it.
//!
//! Primary task: see what the local agent is copying, start a copy (New
//! transfer), look into one (select its row) and stop one, with the toolbar
//! acting on the selected row. The window owns no copy state of its own;
//! it shows the agent's jobs and sends Submit and Cancel. Closing it leaves
//! running jobs alone.

use std::time::Duration;

mod cards;
mod pane;
mod selection;
mod table;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
    alert::Alert,
    button::{Button, ButtonVariants as _},
    empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle},
    h_flex,
    resizable::{ResizableState, resizable_panel, v_resizable},
    status_bar::StatusBar,
    tab::{Tab, TabBar},
    table::{DataTable, TableEvent, TableState},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement,
    KeyBinding, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Task, TestSupportExt as _, Window, actions, div, prelude::FluentBuilder as _,
};

use gpui_kit::{AnyElement, ClipboardItem};

use crate::agent_link::AgentLink;
use crate::agent_update::{self, AgentUpdater, Outcome};
use crate::copy_form::FormValues;
use crate::favorites::Favorites;
use crate::job_detail::{DetailEvent, JobDetail};
use crate::model::{
    Connection, JobFilter, JobRow, RowStatus, access_denied_help, clears, ended_unix, info_line,
    is_running, live_summary, start_hint, this_account,
};
use crate::new_copy::{self, NewCopyForm};
use crate::prefs::{self, Prefs, WindowPlace};
use crate::recent::{self, RecentPeers};
use crate::remote_view::RemoteView;
use crate::settings_view::{self, SettingsPanel};
use crate::updates::{Finder, Updater, Updates};
use gannet_api::v1::JobStatus;

/// How often the window looks for news from the agent link: at most about
/// ten redraws a second, however often the agent reports.
const REFRESH_EVERY: Duration = Duration::from_millis(100);

actions!(
    gannet,
    [
        /// Open the New copy sheet.
        NewCopy,
        /// Open the Settings sheet.
        OpenSettings,
        /// Close the pane below the table.
        CloseDetail,
        /// Open or close the pane below the table.
        TogglePanel,
        /// Select the row above.
        SelectPrevious,
        /// Select the row below.
        SelectNext,
        /// Open the pane on the selected row.
        OpenSelected,
        /// Paste a path as the target of the draft in hand.
        PastePath,
        /// Start the draft in hand.
        StartDraft,
        /// Take the selected rows out of the list.
        DeleteSelected,
        /// Select every row shown.
        SelectAll,
    ]
);

/// Starts the agent and says whether it answers; runs off the main thread.
pub type AgentStarter = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

/// When a target folder was last asked about: a drive may come back, and
/// space is used up.
#[derive(Debug, Clone, Copy)]
struct SpaceAsked {
    at: std::time::Instant,
    waiting: bool,
}

/// How often a shown target folder is asked about again.
const SPACE_AGAIN: std::time::Duration = std::time::Duration::from_secs(5);

/// A running agent that is older than this window.
#[derive(Debug)]
struct OldAgent {
    version: String,
    /// Where it listens (empty: it does not).
    listen: String,
    /// What keeps it from being replaced now, as far as it says.
    waits_for: Option<&'static str>,
    state: OldAgentState,
    /// When to try next, if nothing keeps it.
    next: std::time::Instant,
}

#[derive(Debug, PartialEq, Eq)]
enum OldAgentState {
    /// Replaced once nothing keeps it.
    Waiting,
    /// Being replaced now.
    Replacing,
    /// For the user to restart.
    ByHand,
    /// It could not be replaced, and why.
    Failed(String),
}

/// How long nothing must be going on before an older agent is replaced, and
/// how long to wait when another PC was still connected to it.
const REPLACE_AFTER: Duration = Duration::from_secs(3);

/// A tooltip naming a command's shortcut: `New copy (Ctrl+N)`.
fn shortcut_hint(command: &str, key: &str) -> String {
    let modifier = if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl+"
    };
    format!("{command} ({modifier}{key})")
}

/// The window's two tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowTab {
    /// Copies on this PC.
    Local = 0,
    /// This PC on the network and the PCs nearby.
    Remote = 1,
}

/// The key context of the window's content.
const KEY_CONTEXT: &str = "JobsView";

/// The window's shortcuts: Ctrl+N (Cmd+N on macOS) New copy, Ctrl+, Settings,
/// Escape closes the pane below the table.
pub fn bind_keys(cx: &mut App) {
    let (new_copy, settings, panel) = if cfg!(target_os = "macos") {
        ("cmd-n", "cmd-,", "cmd-\\")
    } else {
        ("ctrl-n", "ctrl-,", "ctrl-\\")
    };
    cx.bind_keys([
        KeyBinding::new(new_copy, NewCopy, Some(KEY_CONTEXT)),
        KeyBinding::new(settings, OpenSettings, Some(KEY_CONTEXT)),
        KeyBinding::new("escape", CloseDetail, Some(KEY_CONTEXT)),
        KeyBinding::new(panel, TogglePanel, Some(KEY_CONTEXT)),
        KeyBinding::new("up", SelectPrevious, Some(KEY_CONTEXT)),
        KeyBinding::new("down", SelectNext, Some(KEY_CONTEXT)),
        KeyBinding::new("enter", OpenSelected, Some(KEY_CONTEXT)),
        KeyBinding::new("delete", DeleteSelected, Some(KEY_CONTEXT)),
        // The key a Mac's keyboard calls delete.
        #[cfg(target_os = "macos")]
        KeyBinding::new("backspace", DeleteSelected, Some(KEY_CONTEXT)),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-a"
            } else {
                "ctrl-a"
            },
            SelectAll,
            Some(KEY_CONTEXT),
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-v"
            } else {
                "ctrl-v"
            },
            PastePath,
            Some(KEY_CONTEXT),
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-enter"
            } else {
                "ctrl-enter"
            },
            StartDraft,
            Some(KEY_CONTEXT),
        ),
    ]);
}

/// The window's root view.
pub struct JobsView {
    link: AgentLink,
    /// The rows, one per job or draft, as filtered.
    cards: std::rc::Rc<[cards::Card]>,
    /// The rows the filter leaves out.
    filtered_out: Vec<cards::Card>,
    /// The table that shows them.
    table: Entity<TableState<table::Transfers>>,
    /// The table's selection is being cleared by the window, not by Escape.
    clearing: bool,
    /// A column was made wider or narrower: the widths are the user's.
    columns_set: bool,
    /// How the window is divided between the table and the pane.
    panes: Entity<ResizableState>,
    new_copy: Entity<NewCopyForm>,
    detail: Entity<JobDetail>,
    /// The speed graph of the job shown.
    graph: Entity<crate::speed_graph::GraphView>,
    settings: Entity<SettingsPanel>,
    updates: Entity<Updates>,
    remote: Entity<RemoteView>,
    tab: WindowTab,
    connection: Connection,
    /// What the link could not do, from its snapshot.
    error: Option<String>,
    /// What this window could not do (send, take a dropped target…); a
    /// snapshot does not replace it, the next edit or its × does.
    problem: Option<String>,
    info: Option<SharedString>,
    host: Option<SharedString>,
    has_jobs: bool,
    seen_revision: Option<u64>,
    /// Copies on this PC that run or wait now, and those that ended since
    /// the last time none did: when the last one ends, one notice tells.
    local_active: std::collections::BTreeSet<u64>,
    /// Which jobs the list shows, how many each filter has, and the live
    /// total while copies run.
    filter: JobFilter,
    filter_counts: [usize; 4],
    summary: Option<String>,
    /// Finished rows that Clear finished would take away, and any that
    /// Clear all would.
    clearable: bool,
    deletable: bool,
    /// Files from another program are being dragged over the window.
    files_over: bool,
    /// The window stays above all others (the title bar's pin).
    pinned: bool,
    /// The size the window was opened with, until it first changes.
    opened: Option<gpui_kit::Size<gpui_kit::Pixels>>,
    /// The height the desktop added to that by itself.
    added_title_bar: gpui_kit::Pixels,
    /// The selected row, which the toolbar and the pane are about.
    selected_id: Option<u64>,
    /// All selected rows, it included, while there are several.
    marked: std::collections::BTreeSet<u64>,
    /// The row a Shift click selects from.
    anchor: Option<u64>,
    /// It as last listed, whatever the filter leaves out.
    shown: Option<cards::Card>,
    /// It has been in the list, at this place: once it is gone, the row
    /// there is selected. (A job just started is not listed yet.)
    selected_at: Option<usize>,
    local_ended: Vec<JobStatus>,
    /// The notice to show, once the window can.
    finished_notice: Option<(&'static str, String, bool, Option<String>)>,
    /// The pane below the table is open.
    detail_open: bool,
    /// Saves the window's place once it stops moving.
    save_place: Option<Task<()>>,
    _refresh: Task<()>,
    _detail_events: gpui_kit::Subscription,
    _remote_events: gpui_kit::Subscription,
    /// Copies other PCs made from this one while the window was open: the
    /// last state seen, whether it ended, and when (seconds).
    outbound_seen: std::collections::BTreeMap<u64, (gannet_api::v1::Outbound, bool, u64)>,
    /// Per draft: whether its Source and Target tiles show a device
    /// before one is picked.
    tile_modes: std::collections::HashMap<u64, (bool, bool)>,
    /// The draft whose target path is being typed.
    editing_dest: Option<u64>,
    /// Target folders with a star, and the draft whose To shows them.
    favorites_open: Option<u64>,
    /// What each local draft copies, counted by the agent.
    counts: std::collections::HashMap<u64, cards::DraftCount>,
    files_dialog: Option<Entity<crate::files_dialog::FilesDialog>>,
    /// Narrows a tile's device list (shown when there are many devices).
    device_search: Entity<gpui_kit::component::input::InputState>,
    _device_search: gpui_kit::Subscription,
    /// What a Source tile shows of a device's export, per draft.
    /// Free and total space where a target folder is, by its path, and the
    /// paths asked about.
    disk_space: std::collections::HashMap<String, crate::agent_link::TargetSpace>,
    space_asked: std::collections::HashMap<String, SpaceAsked>,
    /// Starts the agent beside the window, where that can be done.
    starter: Option<AgentStarter>,
    /// Replaces an older agent, where the window can.
    updater: Option<AgentUpdater>,
    /// The agent, while it is older than this window.
    old_agent: Option<OldAgent>,
    starting_agent: bool,
    /// Copies set up but not started, and the one the panel shows.
    drafts: crate::drafts::Drafts,
    panel_draft: Option<u64>,
    /// The draft being started; its job takes its place.
    starting: Option<u64>,
    _form_events: Vec<gpui_kit::Subscription>,
    _window: Vec<gpui_kit::Subscription>,
    _table: gpui_kit::Subscription,
    _favorites: gpui_kit::Subscription,
    /// The rows of the draft shown, and the sources they were made of.
    source_rows: std::cell::RefCell<cards::SourceRows>,
    focus: FocusHandle,
}

impl std::fmt::Debug for JobsView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobsView")
            .field("connection", &self.connection)
            .finish_non_exhaustive()
    }
}

impl JobsView {
    /// Create the view for an already started agent link, with the GUI's
    /// usual list of recent senders.
    pub fn new(link: AgentLink, window: &mut Window, cx: &mut Context<'_, Self>) -> Self {
        Self::with_recent(link, RecentPeers::load(recent::default_path()), window, cx)
    }

    /// Create the view with `recent` as the list of recent senders.
    pub fn with_recent(
        link: AgentLink,
        recent: RecentPeers,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        // Drafts are kept beside the recent senders, and only when those are
        // kept on disk (tests keep neither, or keep both in a folder of
        // their own).
        let drafts_path = recent.path().map(|p| p.with_file_name("drafts.json"));
        cx.set_global(Favorites::load(
            recent.path().map(|p| p.with_file_name("favorites.txt")),
        ));
        let new_copy = cx.new(|cx| NewCopyForm::new(link.clone(), recent, window, cx));
        let detail = cx.new(|_| JobDetail::new(link.clone()));
        let graph = cx.new(|_| crate::speed_graph::GraphView::default());
        let updates = cx.new(|_| Updates::new());
        let settings = cx.new(|cx| SettingsPanel::new(link.clone(), updates.clone(), window, cx));
        let remote = cx.new(|cx| RemoteView::new(link.clone(), window, cx));
        bind_keys(cx);
        crate::picker::bind_keys(cx);
        let refresh = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(REFRESH_EVERY).await;
                let alive = this.update_in(cx, |this, window, cx| {
                    this.refresh(cx);
                    this.ask_counts(cx);
                    this.ask_disk_space(cx);
                    this.keep_selection(window, cx);
                    this.show_finished(window, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let detail_events = cx.subscribe_in(
            &detail,
            window,
            |this: &mut Self, _, event: &DetailEvent, window, cx| match event {
                // Unless you have gone on to something else meanwhile.
                DetailEvent::Moved { from, to } => {
                    if this.selected_id == Some(*from) {
                        this.select(*to, window, cx);
                    }
                }
            },
        );
        // Send… and Copy from… on a device start a draft with it.
        let remote_events = cx.subscribe_in(
            &remote,
            window,
            |this: &mut Self, _, event: &crate::remote_view::RemoteEvent, window, cx| match event {
                crate::remote_view::RemoteEvent::CopyFrom(peer) => {
                    this.tab = WindowTab::Local;
                    this.new_draft(FormValues::default(), window, cx);
                    if let Some(id) = this.panel_draft {
                        this.copy_from_device(id, peer, window, cx);
                    }
                }
                crate::remote_view::RemoteEvent::SendTo(target) => {
                    this.tab = WindowTab::Local;
                    let values = FormValues {
                        local: true,
                        send_to: Some(target.clone()),
                        ..FormValues::default()
                    };
                    this.new_draft(values, window, cx);
                }
                crate::remote_view::RemoteEvent::OpenSettings => {
                    settings_view::open_network(&this.settings, window, cx);
                }
            },
        );
        // The draft shown follows the form; a started one leaves the list
        // and the panel shows its job.
        let drafts = crate::drafts::Drafts::load(drafts_path);
        // The target path is typed only while its field has focus.
        let dest_input = new_copy
            .read(cx)
            .input(crate::copy_form::Field::Dest)
            .clone();
        let device_search = cx.new(|cx| {
            gpui_kit::component::input::InputState::new(window, cx).placeholder("Find a device")
        });
        let device_search_events = cx.subscribe(
            &device_search,
            |_: &mut Self, _, _: &gpui_kit::component::input::InputEvent, cx| cx.notify(),
        );
        let form_events = vec![
            cx.subscribe_in(
                &dest_input,
                window,
                |this: &mut Self, _, event: &gpui_kit::component::input::InputEvent, window, cx| {
                    use gpui_kit::component::input::InputEvent;
                    if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. })
                        && this.editing_dest.take().is_some()
                    {
                        // The field is gone; the shortcuts keep working.
                        if matches!(event, InputEvent::PressEnter { .. }) {
                            this.focus.focus(window, cx);
                        }
                        cx.notify();
                    }
                    // Ctrl+Enter in the target field starts the draft.
                    if let InputEvent::PressEnter {
                        secondary: true, ..
                    } = event
                        && let Some(id) = this.panel_draft
                    {
                        this.start_draft(id, window, cx);
                    }
                },
            ),
            cx.observe(&new_copy, |this: &mut Self, form, cx| {
                if let Some(id) = this.panel_draft {
                    // Something to fix: the pane says what.
                    this.detail_open |= form.read(cx).problem().is_some();
                    let values = form.read(cx).values().clone();
                    this.drafts.set(id, &values);
                    this.seen_revision = None;
                    this.refresh(cx);
                }
            }),
            cx.subscribe_in(
                &new_copy,
                window,
                |this: &mut Self, _, event: &new_copy::NewCopyEvent, window, cx| match event {
                    new_copy::NewCopyEvent::Started(job) => {
                        // The job takes the place of its draft, unless you
                        // have gone on to something else.
                        let Some(id) = this.starting.take() else {
                            this.select(*job, window, cx);
                            return;
                        };
                        if this.panel_draft == Some(id) {
                            this.panel_draft = None;
                        }
                        this.drafts.remove(id);
                        if this.selected_id == Some(id) {
                            this.select(*job, window, cx);
                        } else {
                            this.seen_revision = None;
                            this.refresh(cx);
                        }
                    }
                },
            ),
        ];
        crate::palette::apply(window, cx);
        let watch_window = vec![
            cx.observe_window_bounds(window, |this: &mut Self, window, cx| {
                this.window_moved(window, cx);
            }),
        ];
        let weak = cx.weak_entity();
        let table = cx.new(|cx| {
            let mut rows = table::Transfers::new(weak, link.clone());
            rows.fit(f32::from(crate::ui::content_size(window).width));
            TableState::new(rows, window, cx)
                .loop_selection(false)
                .col_selectable(false)
                .col_movable(false)
                .sortable(false)
                // Those clicks select several rows, which the window does.
                .select_on_modifier_click(false)
        });
        let favorites = cx.observe_global::<Favorites>(|_, cx| cx.notify());
        let table_events = cx.subscribe_in(&table, window, Self::table_event);
        // Shortcuts work from the start, before anything was clicked.
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let mut view = Self {
            link,
            cards: std::rc::Rc::new([]),
            filtered_out: Vec::new(),
            table,
            clearing: false,
            columns_set: false,
            panes: cx.new(|_| ResizableState::default()),
            new_copy,
            detail,
            graph,
            settings,
            updates,
            remote,
            tab: WindowTab::Local,
            connection: Connection::Connecting,
            error: None,
            problem: None,
            info: None,
            host: None,
            has_jobs: false,
            seen_revision: None,
            local_active: Default::default(),
            filter: JobFilter::All,
            filter_counts: [0; 4],
            summary: None,
            clearable: false,
            deletable: false,
            files_over: false,
            pinned: false,
            selected_id: None,
            marked: Default::default(),
            anchor: None,
            shown: None,
            selected_at: None,
            local_ended: Vec::new(),
            finished_notice: None,
            detail_open: true,
            save_place: None,
            _refresh: refresh,
            _detail_events: detail_events,
            _remote_events: remote_events,
            outbound_seen: Default::default(),
            tile_modes: Default::default(),
            editing_dest: None,
            favorites_open: None,
            counts: Default::default(),
            files_dialog: None,
            device_search,
            _device_search: device_search_events,
            disk_space: Default::default(),
            space_asked: Default::default(),
            starter: None,
            starting_agent: false,
            updater: None,
            old_agent: None,
            drafts,
            panel_draft: None,
            starting: None,
            _form_events: form_events,
            _window: watch_window,
            opened: None,
            added_title_bar: gpui_kit::px(0.),
            _table: table_events,
            _favorites: favorites,
            source_rows: Default::default(),
            focus,
        };
        view.refresh(cx);
        view
    }

    /// The window is opened this large.
    pub fn opened_at(&mut self, size: gpui_kit::Size<gpui_kit::Pixels>) {
        self.opened = Some(size);
    }

    /// The height the window has beyond what was asked for, seen at its first
    /// change of size: COSMIC first plans it with a title bar of its own, and
    /// leaves it that much higher when gannet draws the bar itself. Remembering
    /// that height would make the window grow at every start.
    fn note_added_title_bar(&mut self, now: gpui_kit::Size<gpui_kit::Pixels>) {
        let Some(asked) = self.opened.filter(|asked| *asked != now) else {
            return;
        };
        self.opened = None;
        let added = now.height - asked.height;
        if now.width == asked.width && added > gpui_kit::px(0.) && added <= ADDED_TITLE_BAR {
            self.added_title_bar = added;
        }
    }

    /// The window was moved or resized: fit the columns, and remember the
    /// place once it stops changing.
    fn window_moved(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if !self.columns_set {
            let width = f32::from(crate::ui::content_size(window).width);
            self.table.update(cx, |t, cx| {
                t.delegate_mut().fit(width);
                t.refresh(cx);
                cx.notify();
            });
        }
        let (maximized, bounds) = match window.window_bounds() {
            gpui_kit::WindowBounds::Windowed(b) => (false, b),
            gpui_kit::WindowBounds::Maximized(b) | gpui_kit::WindowBounds::Fullscreen(b) => {
                (true, b)
            }
        };
        if cfg!(target_os = "linux") && !maximized {
            self.note_added_title_bar(bounds.size);
        }
        let place = WindowPlace {
            x: f32::from(bounds.origin.x),
            y: f32::from(bounds.origin.y),
            width: f32::from(bounds.size.width),
            height: f32::from(bounds.size.height - self.added_title_bar),
        };
        let prefs = cx.default_global::<Prefs>();
        prefs.window = Some(place);
        prefs.maximized = maximized;
        // A drag moves the window many times a second: write once at the end.
        self.save_place = Some(cx.spawn(async move |_, cx| {
            cx.background_executor().timer(SAVE_PLACE_AFTER).await;
            cx.update(|cx| prefs::current(cx).save());
        }));
    }

    /// The connection state shown in the header.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// The agent info line in the header, once the agent answered.
    pub fn info(&self) -> Option<&SharedString> {
        self.info.as_ref()
    }

    /// The New copy form (kept between openings of its sheet).
    pub fn new_copy_form(&self) -> &Entity<NewCopyForm> {
        &self.new_copy
    }

    /// The job detail (kept between openings of its pane).
    pub fn job_detail(&self) -> &Entity<JobDetail> {
        &self.detail
    }

    /// The Settings panel (kept between openings of its sheet).
    pub fn settings_panel(&self) -> &Entity<SettingsPanel> {
        &self.settings
    }

    /// Show transfer `id` in the pane below the table.
    pub fn open_detail(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.detail_open = true;
        self.select(id, window, cx);
    }

    /// Select transfer `id` alone; the pane shows it if it is open.
    pub fn select(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.marked.clear();
        self.anchor = Some(id);
        self.select_current(id, window, cx);
    }

    /// Make `id` the row the pane and the keyboard are about, whatever else
    /// is selected.
    fn select_current(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.selected_id != Some(id) {
            self.selected_id = Some(id);
            self.selected_at = None;
            self.shown = None;
        }
        self.show_selected(window, cx);
    }

    /// Point the pane at the selected row: the form at a draft, the detail
    /// at a job.
    fn show_selected(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        // The form holds the selected draft also while the pane is closed:
        // Ctrl+Enter starts it, Ctrl+V sets its target.
        let id = self.selected_id;
        let draft = id.filter(|id| crate::drafts::is_draft(*id));
        if self.panel_draft != draft {
            self.favorites_open = None;
            self.leave_draft(cx);
            if let Some(values) = draft.and_then(|id| self.drafts.get(id)) {
                let values = values.values.clone();
                self.new_copy
                    .update(cx, |form, cx| form.load(values, window, cx));
                self.panel_draft = draft;
            }
        }
        let job = id.filter(|id| self.detail_open && draft.is_none() && !cards::has_no_detail(*id));
        if self.detail.read(cx).id() != job {
            let known = job.and_then(|id| self.link.snapshot().jobs.get(&id).cloned());
            self.detail.update(cx, |d, cx| match job {
                Some(id) => d.show(id, known, cx),
                None => d.clear(cx),
            });
        }
        self.seen_revision = None;
        self.refresh(cx);
        self.scroll_to_selected(cx);
    }

    /// While the pane is open it shows a row: once the selected one is gone,
    /// the one that took its place.
    fn keep_selection(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.selected_id.is_some() && (self.shown.is_some() || self.selected_at.is_none()) {
            return;
        }
        let at = self.selected_at.unwrap_or(0);
        match self.cards.get(at).or(self.cards.last()) {
            Some(card) if self.detail_open => {
                let id = card.row.id;
                self.select(id, window, cx);
            }
            _ if self.selected_id.is_some() => {
                self.selected_id = None;
                self.selected_at = None;
                self.show_selected(window, cx);
            }
            _ => {}
        }
    }

    /// Close the pane; the table gets the whole window.
    pub fn close_detail(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        // Focus may have been in the pane: give it back to the window, so
        // its shortcuts keep working.
        self.focus.focus(window, cx);
        self.detail_open = false;
        self.show_selected(window, cx);
    }

    /// What was done in the table.
    fn table_event(
        &mut self,
        table: &Entity<TableState<table::Transfers>>,
        event: &TableEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match event {
            // The rows changed since: this place is another job's now. The
            // table was told where the selected one is.
            TableEvent::SelectRow(ix) if table.read(cx).selected_row() != Some(*ix) => {}
            TableEvent::SelectRow(ix) => {
                let id = self.cards.get(*ix).map(|c| c.row.id);
                if let Some(id) = id.filter(|id| self.selected_id != Some(*id)) {
                    self.select(id, window, cx);
                }
            }
            TableEvent::RightClickedRow(Some(ix)) => {
                match self.cards.get(*ix).map(|c| c.row.id) {
                    // Its menu is for all that are selected.
                    Some(id) if self.marked.contains(&id) => self.select_current(id, window, cx),
                    Some(id) => self.select(id, window, cx),
                    None => {}
                }
            }
            // Two quick Ctrl clicks are not a double click.
            TableEvent::DoubleClickedRow(_) if self.several_selected() => {}
            // The click has selected it.
            TableEvent::DoubleClickedRow(_) => {
                if let Some(id) = self.selected_id {
                    self.open_detail(id, window, cx);
                }
            }
            TableEvent::ClearSelection if std::mem::take(&mut self.clearing) => {}
            // Escape in the table: the favorites, the pane, the selection.
            TableEvent::ClearSelection if self.close_favorites(cx) => {}
            TableEvent::ClearSelection if self.detail_open => self.close_detail(window, cx),
            TableEvent::ClearSelection => {
                self.selected_id = None;
                self.marked.clear();
                self.show_selected(window, cx);
            }
            TableEvent::ColumnWidthsChanged(widths) => {
                self.columns_set = true;
                self.table
                    .update(cx, |t, _| t.delegate_mut().set_widths(widths));
            }
            _ => {}
        }
    }

    /// Run ended job `id` again from where it stopped. A detail showing
    /// it moves to the new job; an error shows above the list.
    pub fn resume(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        let answer = self.link.resume(id);
        let link = self.link.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(new) => {
                    if this.selected_id == Some(id) {
                        this.select(new, window, cx);
                    }
                }
                Err(e) => link.set_error(format!("Couldn't resume job {id}: {e}")),
            });
        })
        .detach();
    }

    /// Stop transfer `id`: a job after asking, something sent by taking it
    /// back, another PC's copy at once.
    pub fn cancel_row(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        let listed = self.cards.iter().find(|c| c.row.id == id);
        let Some(card) = listed
            .or(self.shown.as_ref().filter(|c| c.row.id == id))
            .filter(|c| pane::can_cancel(c))
        else {
            return;
        };
        if card.job.is_none() || card.row.status == RowStatus::Waiting {
            self.stop(card);
        } else if card.is_check() {
            pane::confirm_cancel_check(self.link.clone(), id, card.name(), window, cx);
        } else {
            pane::confirm_cancel(self.link.clone(), id, card.name(), window, cx);
        }
    }

    /// Open Save checksums for finished job `id`.
    pub fn save_checksums(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        let listed = self.cards.iter().find(|c| c.row.id == id);
        let Some(card) = listed
            .or(self.shown.as_ref().filter(|c| c.row.id == id))
            .filter(|c| pane::can_save_checksums(c))
        else {
            return;
        };
        crate::checksums_dialog::open(self.link.clone(), id, &card.name(), window, cx);
    }

    /// Check files…: pick a checksum list, then say where its files are.
    pub fn check_files(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let this = cx.weak_entity();
        crate::check_dialog::pick_list(None, window, cx, move |list, window, cx| {
            let _ = this.update(cx, |this, cx| {
                this.open_check(list, String::new(), window, cx);
            });
        });
    }

    /// Check what check `id` did once more: the same list and folder, which
    /// can be changed first.
    pub fn check_again(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        let check = (self.link.snapshot().jobs.get(&id)).and_then(|j| j.check.clone());
        if let Some(check) = check {
            self.open_check(check.manifest, check.folder, window, cx);
        }
    }

    /// The dialog that starts a check; the check it starts is selected.
    fn open_check(
        &mut self,
        list: String,
        folder: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let this = cx.weak_entity();
        let started = move |id, window: &mut Window, cx: &mut App| {
            let _ = this.update(cx, |this, cx| {
                this.tab = WindowTab::Local;
                if !this.filter.keeps(RowStatus::Running) {
                    this.filter = JobFilter::All;
                }
                this.open_detail(id, window, cx);
                cx.notify();
            });
        };
        crate::check_dialog::open(self.link.clone(), list, folder, window, cx, started);
    }

    /// Open New copy filled in like job `id`: same sender, source and
    /// destination, so the copy can be run again or changed first.
    pub fn copy_again(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        let job = self.link.snapshot().jobs.get(&id).cloned();
        let Some(job) = job.filter(|j| !crate::model::is_check(j)) else {
            return;
        };
        self.new_draft(FormValues::default(), window, cx);
        self.new_copy
            .update(cx, |form, cx| form.fill_from(&job, window, cx));
    }

    /// Open New copy on these files and folders of this PC (dropped onto
    /// the window).
    pub fn copy_here(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let values = FormValues {
            local: true,
            local_sources: paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            ..FormValues::default()
        };
        self.drop_empty_draft(cx);
        self.new_draft(values, window, cx);
    }

    /// A new transfer for each selection that arrives (**Copy with gannet…**
    /// in Explorer's menu), and the window comes to the front with it.
    pub fn copy_what_comes(
        &mut self,
        mut selections: tokio::sync::mpsc::UnboundedReceiver<Vec<std::path::PathBuf>>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        cx.spawn_in(window, async move |this, cx| {
            while let Some(paths) = selections.recv().await {
                let shown = this.update_in(cx, |this, window, cx| {
                    this.copy_here(paths, window, cx);
                    window.activate_window();
                });
                if shown.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// The draft shown, if nothing was set in it, gives way to a new one.
    fn drop_empty_draft(&mut self, cx: &mut Context<'_, Self>) {
        let Some(id) = self.panel_draft else { return };
        self.leave_draft(cx);
        if self.drafts.get(id).is_some_and(|d| !d.has_content()) {
            self.drafts.remove(id);
        }
    }

    /// Files dropped onto a favorite: copied there at once with
    /// the form's options; if the form has a question, it opens instead.
    pub fn copy_to(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        dest: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        // A draft that starts at once; if the form has a question (or it
        // moves), it stays open as a draft.
        self.drop_empty_draft(cx);
        self.new_draft(FormValues::default(), window, cx);
        self.new_copy.update(cx, |form, cx| {
            form.copy_now(paths, &dest, window, cx);
        });
    }

    /// A new draft with `values` (the saved defaults applied to its
    /// options), shown in the pane.
    pub fn new_draft(
        &mut self,
        values: FormValues,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let mut values = FormValues {
            local: values.local
                || values.local_sources.is_empty()
                    && values.get(crate::copy_form::Field::Peer).is_empty(),
            ..values
        };
        prefs::current(cx)
            .defaults
            .unwrap_or_default()
            .apply(&mut values);
        let id = self.drafts.add(values);
        self.tab = WindowTab::Local;
        // It is no use to set it up out of sight.
        if !self.filter.keeps(RowStatus::Draft) {
            self.filter = JobFilter::All;
        }
        self.open_detail(id, window, cx);
        // Keys stay with the window (Ctrl+V pastes a target path).
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Keep what the panel's draft holds, and stop showing it.
    fn leave_draft(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(id) = self.panel_draft.take() {
            let values = self.new_copy.read(cx).values().clone();
            self.drafts.set(id, &values);
        }
    }

    /// Remove draft `id` (never started). A notice offers to undo it, unless
    /// nothing had been set.
    pub fn delete_draft(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.delete_rows(vec![id], window, cx);
    }

    /// Take draft `id` out of the list without a word: it was sent.
    fn forget_draft(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.take_draft(id, cx);
        self.seen_revision = None;
        self.refresh(cx);
        self.keep_selection(window, cx);
    }

    /// Take draft `id` out of the drafts, with what the form holds of it.
    fn take_draft(&mut self, id: u64, cx: &mut Context<'_, Self>) -> Option<crate::drafts::Draft> {
        if self.panel_draft == Some(id) {
            let values = self.new_copy.read(cx).values().clone();
            self.drafts.set(id, &values);
            self.panel_draft = None;
        }
        let gone = self.drafts.get(id).cloned();
        self.drafts.remove(id);
        gone
    }

    /// The drafts, newest first.
    pub fn drafts(&self) -> &[crate::drafts::Draft] {
        self.drafts.list()
    }

    /// The draft the pane shows.
    pub fn shown_draft(&self) -> Option<u64> {
        self.panel_draft
    }

    /// Whether files dragged over the window have a draft's Source and
    /// Target to go to.
    fn draft_takes_files(&self) -> bool {
        self.detail_open && self.panel_draft.is_some()
    }

    /// While files are dragged over the Local tab: a frame that takes them
    /// to a new draft, and the favorites, which take them at once.
    /// With a draft open it lies over the table only (`beside_draft`), so
    /// that the draft's tiles stay free.
    fn render_drop_overlay(&self, beside_draft: bool, cx: &Context<'_, Self>) -> impl IntoElement {
        let theme = cx.theme();
        // As many as fit, three in a row.
        let all = crate::favorites::current(cx).places();
        let dests = &all[..all.len().min(if beside_draft { 6 } else { 9 })];
        let more = all.len() - dests.len();
        let columns = dests.len().clamp(1, 3) as u16;
        let target = |id: SharedString| {
            div()
                .id(id)
                .test_support()
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .drag_over::<gpui_kit::ExternalPaths>(|style, _, _, cx| {
                    style
                        .border_color(cx.theme().primary)
                        .bg(cx.theme().drop_target)
                })
        };
        div()
            .id("drop-overlay")
            .test_support()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme.overlay)
            .when(beside_draft, |this| this.p_2())
            .child(
                v_flex()
                    .map(|this| match beside_draft {
                        true => this.size_full().gap_2().p_2(),
                        false => this.w(gpui_kit::rems(36.)).gap_3().p_4(),
                    })
                    .rounded_xl()
                    .bg(theme.popover)
                    .border_1()
                    .border_color(theme.border)
                    .shadow_lg()
                    .child(
                        target("drop-new-copy".into())
                            .map(|this| match beside_draft {
                                true => this.flex_1().min_h_0().flex().flex_col().justify_center(),
                                false => this.py_8(),
                            })
                            .border_dashed()
                            .border_color(theme.primary)
                            .child(
                                div()
                                    .flex()
                                    .map(|this| match beside_draft {
                                        true => this.justify_center(),
                                        false => this.flex_col(),
                                    })
                                    .items_center()
                                    .gap_1()
                                    .child(Icon::new(IconName::ArrowDown).text_color(theme.primary))
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child(match beside_draft {
                                                true => "Drop for a new transfer",
                                                false => "Drop to copy",
                                            }),
                                    )
                                    .child(
                                        div().text_sm().text_color(theme.muted_foreground).child(
                                            match beside_draft {
                                                true => "or on From or To below",
                                                false => "Then choose where it goes",
                                            },
                                        ),
                                    ),
                            )
                            .on_drop(cx.listener(
                                |this, paths: &gpui_kit::ExternalPaths, window, cx| {
                                    this.files_over = false;
                                    cx.stop_propagation();
                                    this.copy_here(paths.paths().to_vec(), window, cx);
                                },
                            )),
                    )
                    .when(!dests.is_empty(), |this| {
                        this.when(!beside_draft, |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(match more {
                                        0 => "Or drop onto a favorite to copy there now".to_owned(),
                                        n => format!(
                                            "Or drop onto a favorite to copy there now ({n} more under To)"
                                        ),
                                    }),
                            )
                        })
                        .child(div().grid().grid_cols(columns).gap_2().children(
                            dests.iter().enumerate().map(|(i, dest)| {
                                let to = dest.clone();
                                target(SharedString::from(format!("drop-favorite-{i}")))
                                    .min_w_0()
                                    .map(|this| match beside_draft {
                                        true => this.px_2().py_0p5(),
                                        false => this.p_3(),
                                    })
                                    .child(
                                        div()
                                            .flex()
                                            .map(|this| match beside_draft {
                                                true => this.items_center().gap_1p5(),
                                                false => this.flex_col().gap_0p5(),
                                            })
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .child("Copy here"),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .truncate()
                                                    .child(crate::model::short_path(dest)),
                                            ),
                                    )
                                    .on_drop(cx.listener(
                                        move |this, paths: &gpui_kit::ExternalPaths, window, cx| {
                                            this.files_over = false;
                                            cx.stop_propagation();
                                            this.copy_to(
                                                paths.paths().to_vec(),
                                                to.clone(),
                                                window,
                                                cx,
                                            );
                                        },
                                    ))
                            }),
                        ))
                    }),
            )
    }

    /// The tab shown.
    pub fn tab(&self) -> WindowTab {
        self.tab
    }

    /// The Remote tab's view.
    pub fn remote_view(&self) -> &Entity<RemoteView> {
        &self.remote
    }

    /// Whether the detail pane is open.
    pub fn is_detail_open(&self) -> bool {
        self.detail_open
    }

    /// Bring the selected row into view.
    fn scroll_to_selected(&self, cx: &mut Context<'_, Self>) {
        let id = self.selected_id;
        if let Some(ix) = self.cards.iter().position(|c| Some(c.row.id) == id) {
            self.table.update(cx, |t, cx| t.scroll_to_row(ix, cx));
        }
    }

    /// Select the row `step` places from the selected one (the first or last
    /// when none is); the pane follows.
    fn select_step(&mut self, step: isize, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(last) = self.cards.len().checked_sub(1) else {
            return;
        };
        let at = self
            .cards
            .iter()
            .position(|c| Some(c.row.id) == self.selected_id);
        let ix = match at {
            Some(ix) => ix.saturating_add_signed(step).min(last),
            None if step < 0 => last,
            None => 0,
        };
        self.select(self.cards[ix].row.id, window, cx);
    }

    /// Every row, those the filter leaves out last.
    fn every_card(&self) -> impl Iterator<Item = &cards::Card> {
        self.cards.iter().chain(&self.filtered_out)
    }

    /// The rows shown, in order.
    pub fn row_ids(&self) -> Vec<u64> {
        self.cards.iter().map(|c| c.row.id).collect()
    }

    /// The selected row.
    pub fn selected(&self) -> Option<u64> {
        self.selected_id
    }

    /// Whether the agent reports any jobs.
    pub fn has_jobs(&self) -> bool {
        self.has_jobs
    }

    /// Take the link's latest snapshot if it changed since the last look.
    fn refresh(&mut self, cx: &mut Context<'_, Self>) {
        self.replace_old_agent(cx);
        let revision = self.link.revision();
        if self.seen_revision == Some(revision) {
            return;
        }
        let snapshot = self.link.snapshot();
        self.note_old_agent(&snapshot);
        self.seen_revision = Some(snapshot.revision);
        self.connection = snapshot.connection.clone();
        self.error = snapshot.error.clone();
        self.remote.update(cx, |r, cx| {
            r.update(&snapshot, cx);
        });
        // Kept while the agent does not answer: it may just be stopped.
        if let Some(info) = &snapshot.info {
            let service = !info.service.is_empty();
            self.updates.update(cx, |u, cx| u.set_service(service, cx));
        }
        self.host = snapshot
            .info
            .as_ref()
            .filter(|_| snapshot.connection == Connection::Connected)
            // This PC's name; the machine name of an agent from before
            // identities.
            .map(|i| {
                if i.device_name.is_empty() {
                    i.hostname.clone().into()
                } else {
                    i.device_name.clone().into()
                }
            });
        // Remember how the agent runs, to say how to start it if it stops.
        // (An agent from before M3 step 8 reports no account and no service.)
        if let Some(info) = snapshot.info.as_ref().filter(|i| !i.account.is_empty())
            && prefs::current(cx).agent_service.as_deref() != Some(info.service.as_str())
        {
            let service = info.service.clone();
            prefs::update(cx, |p| p.agent_service = Some(service));
        }
        self.info = snapshot
            .info
            .as_ref()
            .filter(|_| snapshot.connection == Connection::Connected)
            .map(|i| info_line(i).into());
        if let Some(id) = self.detail.read(cx).id() {
            let job = snapshot.jobs.get(&id);
            let cancelling = snapshot.cancelling.contains(&id);
            self.detail
                .update(cx, |d, cx| d.update(job, cancelling, cx));
        }
        // Rows that were deleted or that Clear finished took away stay away;
        // the rest are counted for each filter, and the chosen one decides
        // what shows.
        let kept = prefs::current(cx);
        let cleared = kept.cleared_before.unwrap_or(0);
        let removed: std::collections::HashSet<String> = kept.removed.into_iter().collect();
        self.track_local(&snapshot, &removed);
        // Offers waiting for an answer first, then drafts, what this PC sent
        // and what other PCs copy from it (newest first), then the jobs.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let live: std::collections::BTreeSet<u64> =
            snapshot.outbound.iter().map(|o| o.id).collect();
        for o in &snapshot.outbound {
            // When it ended: the first time it was seen ended.
            let at = match self.outbound_seen.get(&o.id) {
                Some((_, true, at)) => *at,
                _ => now,
            };
            self.outbound_seen.insert(o.id, (o.clone(), o.ended, at));
        }
        for (id, seen) in self.outbound_seen.iter_mut() {
            if !live.contains(id) && !seen.1 {
                seen.1 = true;
                seen.2 = now;
            }
        }
        let mut extra: std::collections::HashMap<u64, cards::Card> = Default::default();
        let mut order: Vec<u64> = Vec::new();
        if let Some(drops) = &snapshot.drops {
            for offer in crate::remote_view::offer_cards(drops) {
                let c = cards::offer_card(&offer);
                order.push(c.row.id);
                extra.insert(c.row.id, c);
            }
        }
        let offers_end = order.len();
        let mut sent: Vec<&gannet_api::v1::SentDrop> = snapshot
            .drops
            .as_ref()
            .map(|d| d.sent.iter().collect())
            .unwrap_or_default();
        sent.sort_by_key(|d| std::cmp::Reverse(d.created_unix));
        let mut later: Vec<(u64, u64)> = Vec::new();
        for d in sent {
            let mut c = cards::sent_card(d);
            c.outbound = snapshot
                .outbound
                .iter()
                .find(|o| !o.drop_token.is_empty() && o.drop_token == d.token)
                .cloned();
            later.push((d.created_unix, c.row.id));
            extra.insert(c.row.id, c);
        }
        for (o, ended, at) in self.outbound_seen.values() {
            // A drop's copy shows on the drop's own card.
            if !o.drop_token.is_empty() {
                continue;
            }
            let c = cards::outbound_card(o, *ended);
            later.push((o.started_unix.max(if *ended { *at } else { 0 }), c.row.id));
            extra.insert(c.row.id, c);
        }
        later.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        let mut rows: Vec<JobRow> = order[..offers_end]
            .iter()
            .map(|id| extra[id].row.clone())
            .collect();
        rows.extend(self.drafts.list().iter().map(|d| {
            let mut row = crate::drafts::row(d);
            if let Some(name) = snapshot.name_at(&row.from) {
                row.from = name;
            }
            row
        }));
        rows.extend(later.iter().map(|(_, id)| extra[id].row.clone()));
        rows.extend(snapshot.rows());
        let ended_at = |id: u64| -> Option<u64> {
            match extra.get(&id) {
                Some(c) if c.sent.is_some() => c.sent.as_ref().map(|d| d.created_unix),
                Some(c) if c.outbound.is_some() => self
                    .outbound_seen
                    .values()
                    .find(|(o, ..)| cards::outbound_id(o.id) == id)
                    .map(|(_, _, at)| *at),
                Some(_) => None,
                None => snapshot.jobs.get(&id).and_then(ended_unix),
            }
        };
        rows.retain(|r| !(clears(r.status) && ended_at(r.id).is_some_and(|at| at <= cleared)));
        if !removed.is_empty() {
            // One that was stopped is listed until it has ended.
            rows.retain(|r| {
                let key = match extra.get(&r.id) {
                    Some(card) => selection::key_of(card),
                    None => snapshot.jobs.get(&r.id).map(selection::job_key),
                };
                selection::is_active(r.status) || !key.is_some_and(|k| removed.contains(&k))
            });
        }
        // What needs a decision first, then copies not finished, then what is
        // being set up, then what has ended, the latest first.
        let rank = |r: &JobRow| match extra.get(&r.id) {
            Some(c) if c.offer.is_some() => 0,
            Some(c) if c.ended => 3,
            _ => r.status.rank(),
        };
        rows.sort_by_key(|r| match rank(r) {
            3 => (3, std::cmp::Reverse(ended_at(r.id).unwrap_or(0))),
            // What copies now before what waits its turn.
            n => (
                n,
                std::cmp::Reverse(u64::from(r.status == RowStatus::Running)),
            ),
        });
        self.has_jobs = !rows.is_empty();
        self.clearable = rows.iter().any(|r| clears(r.status));
        self.filter_counts =
            JobFilter::ALL.map(|f| rows.iter().filter(|r| f.keeps(r.status)).count());
        self.summary = live_summary(&snapshot);
        let all: Vec<cards::Card> = rows
            .into_iter()
            .map(|row| match extra.get(&row.id) {
                Some(c) => cards::Card {
                    when: ended_at(row.id).filter(|_| rank(&row) == 3),
                    ..c.clone()
                },
                None => cards::Card {
                    when: ended_at(row.id).filter(|_| rank(&row) == 3),
                    job: snapshot.jobs.get(&row.id).cloned(),
                    pace: snapshot.pace.get(&row.id).cloned(),
                    graph: snapshot.graphs.get(&row.id).cloned(),
                    draft: self.drafts.get(row.id).map(|d| d.values.clone()),
                    sent: None,
                    outbound: None,
                    ended: false,
                    offer: None,
                    row,
                },
            })
            .collect();
        self.shown = all
            .iter()
            .find(|c| Some(c.row.id) == self.selected_id)
            .cloned();
        if let Some(card) = &self.shown
            && let Some(graph) = &card.graph
        {
            let id = card.row.id;
            self.graph.update(cx, |g, cx| g.show(id, graph, cx));
        }
        self.deletable = all.iter().any(selection::can_delete);
        let filter = self.filter;
        let (listed, filtered_out): (Vec<_>, Vec<_>) =
            all.into_iter().partition(|c| filter.keeps(c.row.status));
        self.cards = listed.into();
        self.filtered_out = filtered_out;
        // Only what is seen is selected.
        self.marked
            .retain(|id| self.cards.iter().any(|c| c.row.id == *id));
        if self.marked.len() < 2 {
            self.marked.clear();
        }
        let at = self
            .cards
            .iter()
            .position(|c| Some(c.row.id) == self.selected_id);
        if self.shown.is_some() {
            self.selected_at = at.or(self.selected_at).or(Some(0));
        }
        let rows = self.cards.clone();
        let marked = self.marked.clone();
        let selected = at.map(|ix| rows[ix].row.id);
        let clearing = &mut self.clearing;
        self.table.update(cx, |t, cx| {
            t.delegate_mut().set_rows(rows, selected, marked);
            match at {
                Some(ix) if t.selected_row() != Some(ix) => {
                    // Selecting a row forgets that its menu is opening.
                    let menu = t.right_clicked_row().filter(|row| *row == ix);
                    t.set_selected_row(ix, cx);
                    if menu.is_some() {
                        t.set_right_clicked_row(menu, cx);
                    }
                }
                // Not listed (filtered out, or just started): nobody asked
                // to deselect it.
                None if t.selected_row().is_some() => {
                    *clearing = true;
                    t.clear_selection(cx);
                }
                _ => {}
            }
            cx.notify();
        });
        cx.notify();
    }

    /// Ask the agent whether each draft's target folder is there and how
    /// much space it has, again every few seconds; and the space for the
    /// running job in the pane.
    fn ask_disk_space(&mut self, cx: &mut Context<'_, Self>) {
        let now = std::time::Instant::now();
        let paths: std::collections::HashSet<String> = self
            .drafts
            .list()
            .iter()
            .filter(|d| d.values.send_to.is_none())
            .map(|d| {
                d.values
                    .get(crate::copy_form::Field::Dest)
                    .trim()
                    .to_owned()
            })
            .chain(
                self.shown
                    .as_ref()
                    .filter(|_| self.detail_open)
                    .and_then(|c| c.job.as_ref())
                    .filter(|j| is_running(j) && !crate::model::is_check(j))
                    .map(|j| j.dest.trim().to_owned()),
            )
            // The favorites, while they are shown.
            .chain(
                crate::favorites::current(cx)
                    .places()
                    .iter()
                    .filter(|_| self.detail_open && self.favorites_shown())
                    .cloned(),
            )
            .filter(|p| std::path::Path::new(p).is_absolute())
            .collect();
        self.space_asked.retain(|p, _| paths.contains(p));
        self.disk_space.retain(|p, _| paths.contains(p));
        for path in paths {
            if self
                .space_asked
                .get(&path)
                .is_some_and(|a| a.waiting || now.duration_since(a.at) < SPACE_AGAIN)
            {
                continue;
            }
            self.space_asked.insert(
                path.clone(),
                SpaceAsked {
                    at: now,
                    waiting: true,
                },
            );
            let answer = self.link.disk_space(path.clone());
            cx.spawn(async move |this, cx| {
                let answer = answer.await;
                let _ = this.update(cx, |this, cx| {
                    let Some(asked) = this.space_asked.get_mut(&path) else {
                        return;
                    };
                    asked.waiting = false;
                    asked.at = std::time::Instant::now();
                    let before = this.disk_space.get(&path).copied();
                    // No answer (an old or lost agent): nothing is known.
                    let after = answer.ok().and_then(Result::ok);
                    if after != before {
                        match after {
                            Some(space) => this.disk_space.insert(path, space),
                            None => this.disk_space.remove(&path),
                        };
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    /// Let the window start the agent with `starter` when none answers.
    pub fn set_agent_starter(&mut self, starter: AgentStarter) {
        self.starter = Some(starter);
    }

    /// Let the window replace an older agent with `updater`.
    pub fn set_agent_updater(&mut self, updater: AgentUpdater) {
        self.updater = Some(updater);
    }

    /// Look for new versions of gannet with `finder`, now and then, and
    /// install them with `updater`.
    pub fn look_for_updates(
        &mut self,
        finder: Finder,
        updater: Updater,
        cx: &mut Context<'_, Self>,
    ) {
        self.updates
            .update(cx, |u, cx| u.start(finder, updater, cx));
    }

    /// Whether the agent is known, and not older than this window.
    pub fn agent_is_current(&self) -> bool {
        self.info.is_some() && self.old_agent.is_none()
    }

    /// Remember whether the agent is older than this window, and what keeps
    /// it from being replaced.
    fn note_old_agent(&mut self, snapshot: &crate::model::Snapshot) {
        let replacing = self
            .old_agent
            .as_ref()
            .is_some_and(|o| o.state == OldAgentState::Replacing);
        if replacing {
            // It goes away and another one comes; the updater says how it
            // went.
            return;
        }
        let Some(info) = snapshot
            .info
            .as_ref()
            .filter(|_| snapshot.connection == Connection::Connected)
            .filter(|i| agent_update::is_older(&i.version, agent_update::WINDOW_VERSION))
        else {
            // A failure stays to be read while no agent answers.
            if snapshot.connection == Connection::Connected && snapshot.info.is_some() {
                self.old_agent = None;
            }
            return;
        };
        let waits_for = agent_update::waits_for(snapshot);
        let soon = std::time::Instant::now() + REPLACE_AFTER;
        match self
            .old_agent
            .as_mut()
            .filter(|o| o.version == info.version)
        {
            Some(old) => {
                old.listen.clone_from(&info.listen);
                if old.waits_for.is_some() && waits_for.is_none() {
                    old.next = soon;
                }
                old.waits_for = waits_for;
            }
            None => {
                self.old_agent = Some(OldAgent {
                    version: info.version.clone(),
                    listen: info.listen.clone(),
                    waits_for,
                    // A service is its administrator's.
                    state: if info.service.is_empty() {
                        OldAgentState::Waiting
                    } else {
                        OldAgentState::ByHand
                    },
                    next: soon,
                });
            }
        }
    }

    /// Replace the older agent once nothing keeps it.
    fn replace_old_agent(&mut self, cx: &mut Context<'_, Self>) {
        let (Some(updater), Some(old)) = (self.updater.clone(), self.old_agent.as_mut()) else {
            return;
        };
        if old.state != OldAgentState::Waiting
            || old.waits_for.is_some()
            || self.connection != Connection::Connected
            || std::time::Instant::now() < old.next
        {
            return;
        }
        old.state = OldAgentState::Replacing;
        let listen = old.listen.clone();
        cx.notify();
        let run = cx
            .background_executor()
            .spawn(async move { updater(&listen) });
        cx.spawn(async move |this, cx| {
            let outcome = run.await;
            let _ = this.update(cx, |this, cx| {
                // Look again at what the agent says now.
                this.seen_revision = None;
                match (outcome, this.old_agent.as_mut()) {
                    (Outcome::Updated, _) => {
                        this.old_agent = None;
                        this.link.forget_info();
                        // Once is enough, whatever the new one says it is.
                        this.updater = None;
                    }
                    (Outcome::Busy, Some(old)) => {
                        old.state = OldAgentState::Waiting;
                        old.next = std::time::Instant::now() + REPLACE_AFTER;
                    }
                    (Outcome::NotOurs, Some(old)) => old.state = OldAgentState::ByHand,
                    (Outcome::Failed(why), Some(old)) => {
                        eprintln!("gannet-gui: cannot update the agent: {why}");
                        old.state = OldAgentState::Failed(why);
                    }
                    (_, None) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// What the window says about an older agent.
    fn old_agent_notice(&self) -> Option<String> {
        let old = self.old_agent.as_ref()?;
        let window = agent_update::WINDOW_VERSION;
        let older = format!(
            "This window is gannet {window}, but the background agent is still {}.",
            old.version
        );
        Some(match &old.state {
            OldAgentState::Waiting if self.updater.is_some() => {
                let when = old
                    .waits_for
                    .unwrap_or("no other PC is connected to this one");
                format!("{older} It is updated by itself once {when}.")
            }
            OldAgentState::Replacing => {
                format!(
                    "Updating the background agent from {} to {window}…",
                    old.version
                )
            }
            OldAgentState::Failed(why) => format!(
                "{older} It could not be updated: {why}. Restart this PC and open gannet again."
            ),
            OldAgentState::Waiting | OldAgentState::ByHand => {
                format!("{older} Stop it, and start the one that came with this window.")
            }
        })
    }

    /// Start the agent (the Start agent button).
    fn start_agent(&mut self, cx: &mut Context<'_, Self>) {
        let Some(starter) = self.starter.clone().filter(|_| !self.starting_agent) else {
            return;
        };
        self.starting_agent = true;
        self.problem = None;
        cx.notify();
        let run = cx.background_executor().spawn(async move { starter() });
        cx.spawn(async move |this, cx| {
            let ok = run.await;
            let _ = this.update(cx, |this, cx| {
                this.starting_agent = false;
                if !ok {
                    this.problem = Some(
                        "The agent didn't start. Try again, or restart this PC if it keeps \
                         failing."
                            .into(),
                    );
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The button that starts the agent, where the window can: not when it
    /// runs as a service, which takes an administrator.
    fn render_start_agent(&self, cx: &Context<'_, Self>) -> Option<AnyElement> {
        self.can_start_agent(cx).then(|| {
            h_flex()
                .child(
                    Button::new("start-agent")
                        .small()
                        .primary()
                        .label("Start agent")
                        .loading(self.starting_agent)
                        .disabled(self.starting_agent)
                        .on_click(cx.listener(|this, _, _, cx| this.start_agent(cx))),
                )
                .into_any_element()
        })
    }

    fn can_start_agent(&self, cx: &App) -> bool {
        self.starter.is_some()
            && prefs::current(cx)
                .agent_service
                .as_deref()
                .is_none_or(str::is_empty)
    }

    /// Follow the copies on this PC; when the last running or waiting one
    /// ends, prepare one notice for all that ended meanwhile.
    fn track_local(
        &mut self,
        snapshot: &crate::model::Snapshot,
        removed: &std::collections::HashSet<String>,
    ) {
        let local = || snapshot.jobs.values().filter(|j| j.from == "local");
        let active: std::collections::BTreeSet<u64> =
            local().filter(|j| is_running(j)).map(|j| j.id).collect();
        for id in self.local_active.difference(&active) {
            // Gone from the list (resumed as a new job, or deleted here):
            // not an end.
            if let Some(job) = snapshot.jobs.get(id)
                && !removed.contains(&selection::job_key(job))
            {
                self.local_ended.push(job.clone());
            }
        }
        self.local_active = active;
        if self.local_active.is_empty() && !self.local_ended.is_empty() {
            let (title, text, ok) = finished_text(&self.local_ended);
            // One destination for all of them: offer to open it.
            let first = self.local_ended.first().map(|j| j.dest.clone());
            let one_dest = first.filter(|d| self.local_ended.iter().all(|j| j.dest == *d));
            self.finished_notice = Some((title, text, ok, one_dest));
            self.local_ended.clear();
        }
    }

    /// Show the prepared notice: in the window, and from the system too
    /// when the window is not in front.
    fn show_finished(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        use gpui_kit::component::WindowExt as _;
        use gpui_kit::component::notification::{Notification, NotificationDelivery};
        let Some((title, text, ok, dest)) = self.finished_notice.take() else {
            return;
        };
        let note = if ok {
            Notification::success(text)
        } else {
            Notification::warning(text)
        };
        let note = match dest {
            Some(dest) => note
                .action(move |_, _, _| {
                    let dest = dest.clone();
                    Button::new("finished-open-folder")
                        .small()
                        .outline()
                        .label("Open folder")
                        .on_click(move |_, _, cx| cx.open_with_system(std::path::Path::new(&dest)))
                })
                // Goes by itself: it lies over the list's buttons, and the
                // card opens the folder too.
                .autohide(true),
            None => note,
        };
        let delivery = if window.is_window_active() {
            NotificationDelivery::InApp
        } else {
            NotificationDelivery::InAppAndSystem
        };
        window.push_notification(
            note.title(title).id::<CopiesFinished>().delivery(delivery),
            cx,
        );
    }

    /// Show only the jobs `filter` keeps.
    pub fn set_filter(
        &mut self,
        filter: JobFilter,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.filter = filter;
        self.seen_revision = None;
        self.refresh(cx);
        // The pane shows one of them.
        let listed = |id| self.cards.iter().any(|c| c.row.id == id);
        if self.detail_open
            && !self.selected_id.is_some_and(listed)
            && let Some(id) = self.cards.first().map(|c| c.row.id)
        {
            self.select(id, window, cx);
        }
    }

    /// Take finished copies (done or cancelled) out of the list; they stay
    /// in the agent's history and reports.
    pub fn clear_finished(&mut self, cx: &mut Context<'_, Self>) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        prefs::update(cx, |p| p.cleared_before = Some(now));
        self.seen_revision = None;
        self.refresh(cx);
    }

    /// The toolbar: New transfer, what applies to the selected row, and
    /// which rows show.
    fn render_toolbar(&self, window: &Window, cx: &Context<'_, Self>) -> impl IntoElement {
        let width = crate::ui::content_size(window).width;
        let narrow = width < window.rem_size() * NARROW_REMS;
        // The folder says enough by itself.
        let tight = width < window.rem_size() * TIGHT_REMS;
        let connected = self.connection == Connection::Connected;
        // They are about one row.
        let one = connected && !self.several_selected();
        let card = self.shown.as_ref().filter(|_| one);
        let id = card.map_or(0, |c| c.row.id);
        let status = card.map(|c| c.row.status);
        // A command for the selected row: always in its place, so that it
        // can be found, and dimmed where it does not apply.
        let tool = |id: &'static str, icon: IconName, label: &'static str, on: bool| {
            Button::new(id)
                .small()
                .map(|b| {
                    if narrow || (tight && id == "tool-open-folder") {
                        b.tooltip(label)
                    } else {
                        b.label(label)
                    }
                })
                .icon(icon)
                .disabled(!on)
        };
        let can_pause = card.is_some_and(|c| {
            c.job.is_some() && c.row.running && !c.row.cancelling && !c.is_check()
        });
        let folder = card
            .filter(|c| c.job.is_some())
            .map(|c| std::path::PathBuf::from(&c.row.dest));
        let pause = self.link.clone();
        let selected = JobFilter::ALL.iter().position(|f| *f == self.filter);
        h_flex()
            .id("toolbar")
            .flex_none()
            .gap_1p5()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                Button::new("new-copy")
                    .small()
                    .icon(IconName::Plus)
                    .label(if narrow { "New" } else { "New transfer" })
                    .tooltip(shortcut_hint("New transfer", "N"))
                    .disabled(!connected)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.new_draft(FormValues::default(), window, cx);
                    })),
            )
            .child(
                Button::new("check-files")
                    .small()
                    .label(if narrow { "Check…" } else { "Check files…" })
                    .tooltip("Compare files with a list of their checksums")
                    .disabled(!connected)
                    .on_click(cx.listener(|this, _, window, cx| this.check_files(window, cx))),
            )
            .child(
                tool("tool-pause", IconName::Pause, "Pause", can_pause)
                    .on_click(move |_, _, _| pause.pause(id)),
            )
            .child(
                tool(
                    "tool-resume",
                    IconName::Play,
                    "Resume",
                    card.is_some_and(|c| c.row.resumable),
                )
                .when_some(status.filter(|_| !narrow), |b, s| {
                    b.tooltip(pane::resume_word(s))
                })
                .on_click(cx.listener(move |this, _, window, cx| this.resume(id, window, cx))),
            )
            .child(
                tool(
                    "tool-cancel",
                    IconName::Close,
                    "Cancel",
                    card.is_some_and(pane::can_cancel),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.cancel_row(id, window, cx))),
            )
            .child(
                tool(
                    "tool-open-folder",
                    IconName::FolderOpen,
                    "Open folder",
                    folder.is_some(),
                )
                .on_click(move |_, _, cx| {
                    if let Some(folder) = &folder {
                        cx.open_with_system(folder);
                    }
                }),
            )
            .child(div().flex_1())
            .when(self.has_jobs, |this| {
                this.child(
                    TabBar::new("job-filter")
                        .segmented()
                        .xsmall()
                        .selected_index(selected.unwrap_or(0))
                        .children(
                            JobFilter::ALL
                                .iter()
                                .zip(self.filter_counts)
                                .map(|(f, n)| Tab::new().label(format!("{} {n}", f.label()))),
                        )
                        .on_click(cx.listener(|this, ix: &usize, window, cx| {
                            this.set_filter(JobFilter::ALL[*ix], window, cx);
                        })),
                )
                .child(
                    Button::new("clear-finished")
                        .small()
                        .label(if narrow { "Clear" } else { "Clear finished" })
                        .tooltip("Take done and cancelled transfers out of the list")
                        .disabled(!self.clearable)
                        .on_click(cx.listener(|this, _, _, cx| this.clear_finished(cx))),
                )
                .child(
                    Button::new("clear-all")
                        .small()
                        .label("Clear all")
                        .tooltip("Take every transfer out of the list; the files stay")
                        .disabled(!self.deletable)
                        .on_click(cx.listener(|this, _, window, cx| this.clear_all(window, cx))),
                )
            })
    }

    /// The table, and below it the pane for the selected row.
    fn render_transfers(&self, window: &Window, cx: &Context<'_, Self>) -> AnyElement {
        let table = DataTable::new(&self.table)
            .accessibility_label("Transfers")
            .bordered(false)
            .stripe(true)
            .with_size(gpui_kit::component::Size::Size(gpui_kit::px(
                table::ROW_HEIGHT,
            )));
        if !self.detail_open {
            return table.into_any_element();
        }
        v_resizable("table-and-pane")
            .with_state(&self.panes)
            .child(
                resizable_panel()
                    .size_range(MIN_TABLE..gpui_kit::Pixels::MAX)
                    .child(
                        div()
                            .relative()
                            .size_full()
                            .child(table)
                            .when(self.files_over && self.draft_takes_files(), |this| {
                                this.child(self.render_drop_overlay(true, cx))
                            }),
                    ),
            )
            .child(
                resizable_panel()
                    .size(crate::ui::content_size(window).height * PANE_SHARE)
                    .size_range(MIN_PANE..gpui_kit::Pixels::MAX)
                    .child(self.render_pane(f32::from(crate::ui::content_size(window).width), cx)),
            )
            .into_any_element()
    }

    /// The bottom line: the agent, and what goes on.
    fn render_status_bar(&self, cx: &Context<'_, Self>) -> impl IntoElement {
        let theme = cx.theme();
        let sem = crate::palette::semantic(cx);
        let color = match self.connection {
            Connection::Connected => sem.done,
            Connection::Connecting => sem.attention,
            Connection::AgentNotRunning | Connection::AccessDenied => sem.failed,
        };
        let state = self.connection.label();
        // This PC's name; version, listen address and exports on hover.
        let host = match &self.host {
            Some(host) => host.clone(),
            None => SharedString::from(self.link.endpoint().to_string()),
        };
        let info = self.info.clone().unwrap_or_else(|| state.into());
        let rule = || div().flex_none().w(gpui_kit::px(1.)).h_3().bg(theme.border);
        let waiting = self.filter_counts[2];
        StatusBar::new()
            .left(
                h_flex()
                    .id("connection")
                    .test_support()
                    .aria_label(state)
                    .gap_1p5()
                    .child(div().flex_none().size_2().rounded_full().bg(color))
                    .when(self.connection != Connection::Connected, |this| {
                        this.child(state)
                    })
                    .child(host)
                    .tooltip(move |window, cx| Tooltip::new(info.clone()).build(window, cx)),
            )
            .when_some(self.summary.clone(), |this, summary| {
                this.left(rule()).left(
                    div()
                        .id("live-summary")
                        .test_support()
                        .truncate()
                        .child(summary),
                )
            })
            .when(waiting > 0, |this| {
                this.left(rule())
                    .left(
                        div()
                            .flex_none()
                            .text_color(sem.attention)
                            .child(match waiting {
                                1 => "1 needs you".to_owned(),
                                n => format!("{n} need you"),
                            }),
                    )
            })
    }

    fn render_header(&self, window: &Window, cx: &Context<'_, Self>) -> impl IntoElement {
        let theme = cx.theme();
        let tab = |id: &'static str, label: String, tab: WindowTab| {
            crate::ui::choice(id, label, self.tab == tab).on_click(cx.listener(
                move |this, _, window, cx| {
                    if tab == WindowTab::Remote {
                        // Where received transfers go may have changed in
                        // Settings meanwhile.
                        this.remote.update(cx, |r, cx| r.load_settings(window, cx));
                    }
                    this.tab = tab;
                    // The table had the focus and is gone: the shortcuts go
                    // on working.
                    this.focus.focus(window, cx);
                    cx.notify();
                },
            ))
        };
        // Something waits for you: say so from either tab.
        let count = |name: &str, n: usize| match n {
            0 => name.to_owned(),
            n => format!("{name} ({n})"),
        };
        let bar = h_flex()
            .flex_1()
            .min_w_0()
            // The library's bar grows with what is in it, and would push the
            // window's own buttons out.
            .max_w(crate::ui::content_size(window).width - crate::ui::title_bar_kept(window, cx))
            .overflow_hidden()
            .gap_3()
            .pr_2()
            .child(
                h_flex()
                    .gap_2()
                    .flex_none()
                    .child(gpui_kit::img(app_icon()).size_4().flex_none())
                    .child(div().text_sm().child("gannet")),
            )
            // Transfers of this PC; this PC on the network and the PCs
            // nearby.
            .child(undraggable(
                "window-tabs-area",
                h_flex()
                    .gap_1()
                    .child(tab(
                        "tab-transfers",
                        count("Transfers", self.filter_counts[2]),
                        WindowTab::Local,
                    ))
                    .child(tab(
                        "tab-devices",
                        count("Devices & Exports", self.remote.read(cx).waiting_count()),
                        WindowTab::Remote,
                    )),
            ))
            .child(div().flex_1())
            .child({
                let panel = self.settings.clone();
                undraggable(
                    "settings-area",
                    Button::new("settings")
                        .small()
                        .ghost()
                        .icon(IconName::Settings)
                        .label("Settings")
                        .tooltip(shortcut_hint("Settings", ","))
                        .disabled(self.connection != Connection::Connected)
                        .on_click(move |_, window, cx| settings_view::open(&panel, window, cx)),
                )
            })
            // Keep gannet above other windows while copies are watched.
            .when(crate::pin::SUPPORTED, |this| {
                this.child(undraggable(
                    "pin-area",
                    Button::new("pin")
                        .small()
                        .ghost()
                        .icon(gpui_kit::assets::IconName::Pin)
                        .selected(self.pinned)
                        .tooltip(if self.pinned {
                            "Stop keeping gannet on top"
                        } else {
                            "Keep gannet on top"
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            let on = !this.pinned;
                            if crate::pin::set_on_top(window, on) {
                                this.pinned = on;
                                cx.notify();
                            }
                        })),
                ))
            });
        gpui_kit::component::TitleBar::new()
            .border_b_1()
            .border_color(theme.border)
            .child(bar)
    }

    /// Open the pane on the selected row (or the first), or close it.
    pub fn toggle_panel(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.detail_open {
            self.close_detail(window, cx);
            return;
        }
        let id = self
            .selected_id
            .filter(|id| self.cards.iter().any(|c| c.row.id == *id))
            .or_else(|| self.cards.first().map(|c| c.row.id));
        if let Some(id) = id {
            self.open_detail(id, window, cx);
        }
    }

    /// The command that starts the agent, with a Copy button.
    fn render_command(&self, command: String, cx: &Context<'_, Self>) -> AnyElement {
        let copy = command.clone();
        h_flex()
            .gap_2()
            .child(
                div()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(cx.theme().muted)
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_sm()
                    .child(command),
            )
            .child(
                Button::new("copy-start-command")
                    .small()
                    .outline()
                    .label("Copy")
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                    }),
            )
            .into_any_element()
    }

    /// The first screen's three ways to start, each a new draft with the
    /// right tiles.
    fn render_start_choices(&self, cx: &Context<'_, Self>) -> impl IntoElement {
        use gpui_kit::assets::IconName as Asset;
        let choice = |id: &'static str, icon: Asset, title: &'static str, what: &'static str| {
            Button::new(id)
                .outline()
                .h_auto()
                .flex_1()
                .min_w(gpui_kit::rems(13.))
                .p_4()
                .child(
                    v_flex()
                        .w_full()
                        .gap_2()
                        .items_center()
                        .child(Icon::new(icon).large().text_color(cx.theme().primary))
                        .child(
                            div()
                                .text_base()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(title),
                        )
                        .child(
                            div()
                                .w_full()
                                .text_xs()
                                .text_center()
                                .whitespace_normal()
                                .text_color(cx.theme().muted_foreground)
                                .child(what),
                        ),
                )
        };
        let drop_area = h_flex()
            .w_full()
            .justify_center()
            .py_4()
            .rounded_lg()
            .border_1()
            .border_dashed()
            .border_color(cx.theme().border)
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child("Or drop files and folders anywhere in this window");
        h_flex()
            .w(gpui_kit::rems(46.))
            .max_w_full()
            .gap_3()
            .flex_wrap()
            .items_stretch()
            .child(
                choice(
                    "start-copy",
                    Asset::FolderInput,
                    "Copy on this PC",
                    "From one folder or drive to another",
                )
                .tooltip(shortcut_hint("New transfer", "N"))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.new_draft(FormValues::default(), window, cx);
                })),
            )
            .child(
                choice(
                    "start-send",
                    Asset::MonitorUp,
                    "Send to a device",
                    "Its user accepts it first",
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.new_device_draft(true, window, cx);
                })),
            )
            .child(
                choice(
                    "start-get",
                    Asset::MonitorDown,
                    "Get from a device",
                    "From a folder it shares, to this PC",
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.new_device_draft(false, window, cx);
                })),
            )
            .child(drop_area)
    }

    fn render_body(&self, window: &Window, cx: &Context<'_, Self>) -> impl IntoElement {
        let (hint, command) = if self.can_start_agent(cx) {
            (
                "Nothing is lost: copies that weren't finished can go on once it runs.".to_owned(),
                None,
            )
        } else {
            start_hint(prefs::current(cx).agent_service.as_deref())
        };
        let access_help = access_denied_help(&this_account());
        // The empty states: what is wrong and the next step.
        let empty = match (&self.connection, self.has_jobs) {
            (Connection::AgentNotRunning, false) => Some((
                "gannet's background agent isn't running",
                hint.clone(),
                command.clone(),
            )),
            (Connection::AccessDenied, _) => {
                Some(("This account may not use the agent", access_help, None))
            }
            (Connection::Connected, false) => Some((
                "Copy files between folders and PCs",
                "Every file is checked as it is copied, and closing gannet never stops a copy."
                    .to_owned(),
                None,
            )),
            _ => None,
        };
        // Lost the agent while showing jobs: keep the last list, greyed, and
        // say so above it.
        let lost = self.connection == Connection::AgentNotRunning && self.has_jobs;
        v_flex()
            .flex_1()
            .min_h_0()
            .child(self.render_toolbar(window, cx))
            .when_some(
                self.problem.clone().or(self.error.clone()),
                |this, error| {
                    this.child(
                        div().id("problem").test_support().px_4().pt_3().child(
                            Alert::error("cancel-error", error)
                                .small()
                                .on_close(cx.listener(|this, _, _, cx| {
                                    this.problem = None;
                                    this.error = None;
                                    this.link.clear_error();
                                    cx.notify();
                                })),
                        ),
                    )
                },
            )
            .when_some(self.old_agent_notice(), |this, notice| {
                this.child(
                    div()
                        .id("old-agent")
                        .test_support()
                        .px_4()
                        .pt_3()
                        .child(Alert::info("old-agent-notice", notice).small()),
                )
            })
            .when(lost, |this| {
                this.child(
                    v_flex()
                        .id("agent-lost")
                        .test_support()
                        .gap_2()
                        .px_4()
                        .py_3()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(
                            h_flex()
                                .gap_2()
                                .text_sm()
                                .child(
                                    Icon::new(IconName::TriangleAlert)
                                        .small()
                                        .text_color(cx.theme().warning),
                                )
                                .child(div().flex_1().min_w_0().child(format!(
                                    "gannet's background agent isn't running; the list shows the \
                                     last state. {hint}"
                                ))),
                        )
                        .children(command.clone().map(|c| self.render_command(c, cx)))
                        .children(self.render_start_agent(cx)),
                )
            })
            .map(|this| match empty {
                Some((title, description, command)) => this.child(
                    Empty::new()
                        .flex_1()
                        .header(
                            EmptyHeader::new()
                                .title(EmptyTitle::new().child(title))
                                .description(EmptyDescription::new().child(description)),
                        )
                        .children(command.map(|c| self.render_command(c, cx)))
                        .when(self.connection == Connection::AgentNotRunning, |this| {
                            this.children(self.render_start_agent(cx))
                        })
                        // A first run: the way to start, with its shortcut.
                        .when(
                            self.connection == Connection::Connected && !self.has_jobs,
                            |this| this.child(self.render_start_choices(cx)),
                        ),
                ),
                None => this.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .when(lost, |this| this.opacity(0.6))
                        .child(self.render_transfers(window, cx)),
                ),
            })
            .text_color(cx.theme().foreground)
    }
}

impl Render for JobsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        v_flex()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &NewCopy, window, cx| {
                if this.connection == Connection::Connected {
                    this.new_draft(FormValues::default(), window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                if this.connection == Connection::Connected {
                    settings_view::open(&this.settings, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &TogglePanel, window, cx| {
                this.toggle_panel(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseDetail, window, cx| {
                if this.close_favorites(cx) {
                } else if this.detail_open {
                    this.close_detail(window, cx);
                } else if this.selected_id.take().is_some() {
                    this.marked.clear();
                    this.show_selected(window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &SelectPrevious, window, cx| {
                this.select_step(-1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectNext, window, cx| {
                this.select_step(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &DeleteSelected, window, cx| {
                this.delete_selected(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectAll, window, cx| {
                this.select_all(window, cx);
            }))
            .on_action(cx.listener(|this, _: &PastePath, window, cx| {
                // A path copied from Explorer or Finder: the target of the
                // draft in hand.
                let text = cx
                    .read_from_clipboard()
                    .and_then(|c| c.text())
                    .map(|t| t.trim().trim_matches('"').to_owned());
                let draft = this
                    .panel_draft
                    .or(this.selected_id.filter(|id| crate::drafts::is_draft(*id)));
                if let (Some(id), Some(path)) = (draft, text)
                    && std::path::Path::new(&path).is_absolute()
                {
                    this.set_target_folder(id, path, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &StartDraft, window, cx| {
                // Which of them would be a guess.
                if this.several_selected() {
                    return;
                }
                let draft = this
                    .panel_draft
                    .or(this.selected_id.filter(|id| crate::drafts::is_draft(*id)));
                if let Some(id) = draft {
                    this.start_draft(id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenSelected, window, cx| {
                if let Some(id) = this.selected_id {
                    this.open_detail(id, window, cx);
                }
            }))
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .text_sm()
            // Figures of the same width, so live speeds and counts hold still.
            .font_features(gpui_kit::FontFeatures(std::sync::Arc::new(vec![(
                "tnum".into(),
                1,
            )])))
            .child(self.render_header(window, cx))
            .child(self.updates.clone())
            .child(
                h_flex().flex_1().min_h_0().items_stretch().child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        // Files dropped onto the Local tab: a copy on this PC.
                        // While they are dragged, the overlay offers where.
                        .relative()
                        .when(self.tab == WindowTab::Local, |this| {
                            this.on_drag_move::<gpui_kit::ExternalPaths>(cx.listener(
                                |this, _, _, cx| {
                                    if !this.files_over {
                                        this.files_over = true;
                                        cx.notify();
                                    }
                                },
                            ))
                            .on_file_drop_exit(cx.listener(|this, _, _, cx| {
                                this.files_over = false;
                                cx.notify();
                            }))
                            .on_drop(cx.listener(
                                |this, paths: &gpui_kit::ExternalPaths, window, cx| {
                                    this.files_over = false;
                                    this.copy_here(paths.paths().to_vec(), window, cx);
                                },
                            ))
                        })
                        .map(|this| {
                            // The Remote tab needs the agent; without it the
                            // body says why, on either tab.
                            if self.tab == WindowTab::Remote
                                && self.connection == Connection::Connected
                            {
                                this.child(self.remote.clone())
                            } else {
                                this.child(self.render_body(window, cx))
                            }
                        })
                        .when(
                            self.tab == WindowTab::Local
                                && self.connection == Connection::Connected
                                && self.files_over
                                && !self.draft_takes_files(),
                            |this| this.child(self.render_drop_overlay(false, cx)),
                        ),
                ),
            )
            .child(self.render_status_bar(cx))
    }
}

/// Below these widths (in rem) the toolbar leaves out words: first that of
/// Open folder, then those of all commands for a row.
const TIGHT_REMS: f32 = 80.;
const NARROW_REMS: f32 = 73.;

/// The pane's share of the window's height until it is dragged, and the least
/// of each part.
const PANE_SHARE: f32 = 0.57;
const MIN_PANE: gpui_kit::Pixels = gpui_kit::px(190.);
const MIN_TABLE: gpui_kit::Pixels = gpui_kit::px(110.);

/// The most a title bar adds to the window's height.
const ADDED_TITLE_BAR: gpui_kit::Pixels = gpui_kit::px(48.);

/// How long the window must rest before its place is saved.
const SAVE_PLACE_AFTER: Duration = Duration::from_millis(500);

/// Identifies the notice about what finished, so a new one replaces it.
struct CopiesFinished;

/// What the notice says about `ended`: its title, its text, and whether all
/// went well.
fn finished_text(ended: &[JobStatus]) -> (&'static str, String, bool) {
    let (checks, copies): (Vec<JobStatus>, Vec<JobStatus>) =
        ended.iter().cloned().partition(crate::model::is_check);
    match (&checks[..], &copies[..]) {
        ([], _) => {
            let (text, ok) = copies_text(&copies);
            ("Copies finished", text, ok)
        }
        (_, []) => {
            let (text, ok) = checks_text(&checks);
            let title = match checks.len() {
                1 => "Check finished",
                _ => "Checks finished",
            };
            (title, text, ok)
        }
        _ => {
            let (copied, copies_ok) = copies_text(&copies);
            let (checked, checks_ok) = checks_text(&checks);
            let text = format!("{copied} {checked}");
            ("Transfers finished", text, copies_ok && checks_ok)
        }
    }
}

/// What came out of the checks `ended`, and whether all were good.
fn checks_text(ended: &[JobStatus]) -> (String, bool) {
    if let [one] = ended {
        let row = JobRow::new(one, false);
        let text = format!("{}: {}.", crate::model::detail_title(one).0, row.progress);
        return (text, row.status == RowStatus::Done);
    }
    let count = |s: RowStatus| {
        (ended.iter())
            .filter(|j| RowStatus::of(j, false) == s)
            .count()
    };
    let good = count(RowStatus::Done);
    let bad = count(RowStatus::DoneWithErrors);
    let other = ended.len() - good - bad;
    let text = [
        (good, "with all files OK"),
        (bad, "with problems"),
        (other, "without a result"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, how)| format!("{n} check{} {how}", if n == 1 { "" } else { "s" }))
    .collect::<Vec<_>>()
    .join(", ");
    (format!("{text}."), good == ended.len())
}

/// The same for copies.
fn copies_text(ended: &[JobStatus]) -> (String, bool) {
    let rows: Vec<RowStatus> = ended.iter().map(|j| RowStatus::of(j, false)).collect();
    let count = |s: RowStatus| rows.iter().filter(|&&r| r == s).count();
    let done = count(RowStatus::Done);
    let files: u64 = ended
        .iter()
        .filter(|j| RowStatus::of(j, false) == RowStatus::Done)
        .map(|j| j.files_total)
        .sum();
    let bytes: u64 = ended
        .iter()
        .filter(|j| RowStatus::of(j, false) == RowStatus::Done)
        .map(|j| j.bytes_total)
        .sum();
    let plural = |n: usize, one: &str, many: &str| {
        if n == 1 {
            format!("1 {one}")
        } else {
            format!("{n} {many}")
        }
    };
    let mut parts = Vec::new();
    if done > 0 {
        let took = match ended {
            [one] => crate::model::took(one).map(|t| format!(" in {t}")),
            _ => None,
        };
        parts.push(format!(
            "{} done{} ({}, {} verified)",
            plural(done, "copy", "copies"),
            took.unwrap_or_default(),
            plural(
                usize::try_from(files).unwrap_or(usize::MAX),
                "file",
                "files"
            ),
            crate::model::human_bytes(bytes)
        ));
    }
    let problems = count(RowStatus::DoneWithErrors) + count(RowStatus::Failed);
    if problems > 0 {
        parts.push(format!(
            "{} with problems",
            plural(problems, "copy", "copies")
        ));
    }
    let decide = count(RowStatus::NeedsDecision);
    if decide > 0 {
        parts.push(format!(
            "{} waiting for a decision",
            plural(decide, "copy", "copies")
        ));
    }
    let stopped = count(RowStatus::Paused) + count(RowStatus::Cancelled);
    if stopped > 0 {
        parts.push(format!("{} stopped", plural(stopped, "copy", "copies")));
    }
    let ok = problems == 0 && decide == 0;
    (format!("{}.", parts.join(", ")), ok)
}

/// The app's icon for the title bar; replace `assets/icon/gannet-64.png`
/// (and `gannet.ico` for the window and taskbar) to change it.
fn app_icon() -> std::sync::Arc<gpui_kit::Image> {
    static ICON: std::sync::OnceLock<std::sync::Arc<gpui_kit::Image>> = std::sync::OnceLock::new();
    ICON.get_or_init(|| {
        std::sync::Arc::new(gpui_kit::Image::from_bytes(
            gpui_kit::ImageFormat::Png,
            include_bytes!("../assets/icon/gannet-64.png").to_vec(),
        ))
    })
    .clone()
}

/// `element` in the title bar, taking its own clicks: on Windows the bar
/// is the window's caption, and a press that reaches it would start
/// moving the window instead of pressing the button.
fn undraggable(id: &'static str, element: impl IntoElement) -> gpui_kit::Stateful<gpui_kit::Div> {
    div().id(id).occlude().child(element)
}
