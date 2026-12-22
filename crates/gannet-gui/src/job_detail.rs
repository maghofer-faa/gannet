//! A job's detail, in a pane beside the list opened by clicking its row:
//! what needs a decision, the files that need attention, what the job did,
//! Cancel and the report.
//!
//! Primary task: after a copy, see whether anything needs attention and
//! settle it, so what needs action comes first: conflicts with their
//! decisions, then failed and flagged files with their reasons, then the
//! facts. The view is one component with its own title and close button,
//! so it can later sit in a window of its own as well.
//!
//! Failed and flagged files are listed with their reasons;
//! conflicts (`--on-conflict ask`) can be decided here: Overwrite, Skip or
//! Rename, for the selected conflicts or all of them, which runs the job
//! again with those decisions and shows the new job. The detail follows the
//! agent's live status while it is open.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use gannet_api::v1::{ConflictPolicy, JobReport, JobState, JobStatus};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    alert::Alert,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, ClipboardItem, Context, EventEmitter, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, Window, div, prelude::FluentBuilder as _, px,
};

use crate::agent_link::AgentLink;
use crate::model::{conflict_lines, detail_facts, is_running, source_location};

/// The tabs of the pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PanelTab {
    /// Where the job stands: progress, speed, decisions, counts.
    #[default]
    Status,
    /// What it copies and where: paths, Copy or Move, existing files,
    /// filters.
    Setup,
    /// How it checks and copies: verification, metadata, streams.
    Options,
    /// Every file and where it stands.
    Files,
    /// What happened, with times.
    Log,
}

impl PanelTab {
    /// Every tab, in order.
    pub const ALL: [Self; 5] = [
        Self::Files,
        Self::Status,
        Self::Setup,
        Self::Options,
        Self::Log,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::Status => "tab-details",
            Self::Setup => "tab-setup",
            Self::Options => "tab-options",
            Self::Files => "tab-files",
            Self::Log => "tab-log",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Status => "Details",
            Self::Setup => "Setup",
            Self::Options => "Options",
            Self::Files => "Files",
            Self::Log => "Log",
        }
    }
}

/// What the detail asks of the window around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetailEvent {
    /// Job `from` runs again, as job `to`.
    Moved { from: u64, to: u64 },
}

impl EventEmitter<DetailEvent> for JobDetail {}

/// Most entries listed per section; the rest are counted.
const LIST_MAX: usize = 200;

/// The job report, fetched on request.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Report {
    Hidden,
    Loading,
    Shown(JobReport),
    Failed(String),
}

/// Files fetched per page.
const FILES_PAGE: u32 = 500;

/// Most files the agent gives at once.
const FILES_MAX: u32 = 5000;

/// While a copy runs its files are fetched again this often, or less often
/// when fetching them takes long (at most a fifth of the time goes to it).
const FILES_EVERY: Duration = Duration::from_millis(400);

/// The Files tab's list, fetched from the agent.
#[derive(Debug, Default)]
struct FileList {
    /// The job, filter and job state it was fetched for.
    for_key: Option<(u64, bool, i32)>,
    /// While the job runs: time to fetch it again, and the timer that says
    /// so.
    due: bool,
    timer: Option<gpui_kit::Task<()>>,
    /// Fetched at least once for the job and filter.
    fetched: bool,
    /// Where the list is scrolled to.
    scroll: gpui_kit::ScrollHandle,
    problems_only: bool,
    loading: bool,
    /// "Show more" was pressed and its files are on their way.
    loading_more: bool,
    files: Vec<gannet_api::v1::JobFile>,
    total: u32,
    error: Option<String>,
}

impl FileList {
    /// Take the first `page` of the list. Scrolled to the top, it shows what
    /// is being copied, so the page replaces it. Scrolled down, someone is
    /// reading: the rows stay where they are and only their state changes.
    fn take_first(&mut self, page: gannet_api::v1::JobFiles, running: bool) {
        self.total = page.total;
        let reading = self.scroll.offset().y < px(-8.);
        if !(running && reading) || self.files.is_empty() {
            self.files = page.files;
            return;
        }
        let mut new: HashMap<String, _> = page
            .files
            .into_iter()
            .map(|f| (f.path.clone(), f))
            .collect();
        for f in &mut self.files {
            if let Some(n) = new.remove(&f.path) {
                *f = n;
            }
        }
    }

    /// Add the next `page`. The order may have changed since the last one,
    /// so files listed already are left out.
    fn take_more(&mut self, page: gannet_api::v1::JobFiles) {
        self.total = page.total;
        let known: HashSet<String> = self.files.iter().map(|f| f.path.clone()).collect();
        self.files
            .extend(page.files.into_iter().filter(|f| !known.contains(&f.path)));
    }
}

/// The detail of one job; lives as long as the window and is pointed at
/// a job when its row is clicked.
pub struct JobDetail {
    link: AgentLink,
    id: Option<u64>,
    job: Option<JobStatus>,
    cancelling: bool,
    selected: BTreeSet<String>,
    resolving: bool,
    resolve_error: Option<String>,
    /// The tab shown.
    tab: PanelTab,
    /// The tab last chosen, kept from one job to the next.
    chosen_tab: PanelTab,
    /// Resume was pressed and the agent has not answered yet.
    resuming: bool,
    resume_error: Option<String>,
    report: Report,
    /// The report was put on the clipboard (until another job shows).
    report_copied: bool,
    files: FileList,
}

impl std::fmt::Debug for JobDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobDetail")
            .field("id", &self.id)
            .field("resolving", &self.resolving)
            .finish_non_exhaustive()
    }
}

impl JobDetail {
    /// A detail that shows no job yet.
    pub fn new(link: AgentLink) -> Self {
        Self {
            link,
            id: None,
            job: None,
            cancelling: false,
            selected: BTreeSet::new(),
            resolving: false,
            resolve_error: None,
            resuming: false,
            tab: PanelTab::Files,
            chosen_tab: PanelTab::Files,
            resume_error: None,
            report: Report::Hidden,
            report_copied: false,
            files: FileList::default(),
        }
    }

    /// The Files tab's list as fetched: the files and how many match.
    pub fn files(&self) -> (&[gannet_api::v1::JobFile], u32) {
        (&self.files.files, self.files.total)
    }

    /// Where the Files tab's list is scrolled to.
    pub fn files_scroll(&self) -> &gpui_kit::ScrollHandle {
        &self.files.scroll
    }

    /// Show tab `tab`.
    pub fn set_tab(&mut self, tab: PanelTab, cx: &mut Context<'_, Self>) {
        self.tab = tab;
        self.chosen_tab = tab;
        self.refresh_files(cx);
        cx.notify();
    }

    /// Fetch the files again if the Files tab shows and what they were
    /// fetched for changed (another job or filter, a new state), and every
    /// moment while the job runs.
    fn refresh_files(&mut self, cx: &mut Context<'_, Self>) {
        let (Some(id), Some(job), PanelTab::Files) = (self.id, &self.job, self.tab) else {
            return;
        };
        let due = is_running(job) && self.files.due;
        let key = (id, self.files.problems_only, job.state);
        if (self.files.for_key == Some(key) && !due) || self.files.loading {
            return;
        }
        self.files.for_key = Some(key);
        self.files.due = false;
        self.load_files(0, cx);
    }

    /// Fetch files from `offset` (0: replace the list, else add to it).
    fn load_files(&mut self, offset: u32, cx: &mut Context<'_, Self>) {
        let Some(id) = self.id else { return };
        self.files.loading = true;
        self.files.loading_more |= offset > 0;
        let problems_only = self.files.problems_only;
        let asked = Instant::now();
        // Again as many as are shown.
        let shown = u32::try_from(self.files.files.len()).unwrap_or(u32::MAX);
        let limit = if offset == 0 {
            shown.clamp(FILES_PAGE, FILES_MAX)
        } else {
            FILES_PAGE
        };
        let answer = self.link.files(gannet_api::v1::JobFilesRequest {
            job: id,
            offset,
            limit,
            problems_only,
        });
        cx.spawn(async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
            let _ = this.update(cx, |this, cx| {
                this.files.loading = false;
                if offset > 0 {
                    this.files.loading_more = false;
                }
                if this.id != Some(id) || this.files.problems_only != problems_only {
                    // Shown something else meanwhile: fetch for that.
                    this.files.for_key = None;
                    this.refresh_files(cx);
                    return;
                }
                match result {
                    Ok(page) => {
                        if offset == 0 {
                            let running = this.job.as_ref().is_some_and(is_running);
                            this.files.take_first(page, running);
                        } else {
                            this.files.take_more(page);
                        }
                        this.files.error = None;
                    }
                    Err(e) => this.files.error = Some(format!("Couldn't list the files: {e}")),
                }
                this.files.fetched = true;
                let pause = FILES_EVERY.max(asked.elapsed() * 4);
                this.files.timer = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(pause).await;
                    let _ = this.update(cx, |this, cx| {
                        this.files.due = true;
                        this.refresh_files(cx);
                    });
                }));
                // The job may have ended while this was on its way.
                this.refresh_files(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// The job shown.
    pub fn id(&self) -> Option<u64> {
        self.id
    }

    /// The latest status of the job shown, once the agent reported it.
    pub fn job(&self) -> Option<&JobStatus> {
        self.job.as_ref()
    }

    /// Conflicts ticked for the next decision.
    pub fn selected(&self) -> &BTreeSet<String> {
        &self.selected
    }

    /// The report, once fetched.
    pub fn report(&self) -> Option<&JobReport> {
        match &self.report {
            Report::Shown(r) => Some(r),
            _ => None,
        }
    }

    /// Stop showing a job.
    pub fn clear(&mut self, cx: &mut Context<'_, Self>) {
        self.id = None;
        self.job = None;
        self.selected.clear();
        self.resolve_error = None;
        self.resume_error = None;
        self.report = Report::Hidden;
        self.report_copied = false;
        self.files = FileList::default();
        cx.notify();
    }

    /// Show job `id` (its status follows with the next [`JobDetail::update`]).
    pub fn show(&mut self, id: u64, job: Option<JobStatus>, cx: &mut Context<'_, Self>) {
        if self.id != Some(id) {
            self.selected.clear();
            self.resolve_error = None;
            self.resume_error = None;
            self.report = Report::Hidden;
            self.report_copied = false;
            self.files = FileList::default();
        }
        self.id = Some(id);
        self.job = job;
        self.choose_tab();
        self.refresh_files(cx);
        cx.notify();
    }

    /// Show the tab last chosen, or Details for a job that left something to
    /// decide or to look at.
    fn choose_tab(&mut self) {
        let look = self.job.as_ref().is_some_and(|j| {
            !is_running(j)
                && !(j.conflicts.is_empty() && j.failed.is_empty() && j.flagged.is_empty())
        });
        self.tab = if look {
            PanelTab::Status
        } else {
            self.chosen_tab
        };
    }

    /// Take the agent's latest status of the job shown.
    pub fn update(
        &mut self,
        job: Option<&JobStatus>,
        cancelling: bool,
        cx: &mut Context<'_, Self>,
    ) {
        if self.job.as_ref() != job || self.cancelling != cancelling {
            let was_ended = self.job.as_ref().is_some_and(|j| !is_running(j));
            self.job = job.cloned();
            self.cancelling = cancelling;
            if !was_ended {
                self.choose_tab();
            }
            if let Some(j) = &self.job {
                self.selected.retain(|p| j.conflicts.contains(p));
            }
            self.refresh_files(cx);
            cx.notify();
        }
    }

    /// Decide the selected conflicts (all, if none is selected): the job
    /// runs again with `decision`, and the detail moves to the new job.
    pub fn resolve(
        &mut self,
        decision: ConflictPolicy,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(id) = self.id else { return };
        if self.resolving {
            return;
        }
        self.resolving = true;
        self.resolve_error = None;
        cx.notify();
        let answer = self
            .link
            .resolve(id, decision, self.selected.iter().cloned().collect());
        cx.spawn_in(window, async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
            let _ = this.update(cx, |this, cx| {
                this.resolving = false;
                match result {
                    Ok(new) => cx.emit(DetailEvent::Moved { from: id, to: new }),
                    Err(e) => this.resolve_error = Some(format!("Couldn't run the job again: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Run the shown job again from where it stopped; the detail moves to
    /// the new job.
    pub fn resume(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(id) = self.id else { return };
        if self.resuming {
            return;
        }
        self.resuming = true;
        self.resume_error = None;
        cx.notify();
        let answer = self.link.resume(id);
        cx.spawn_in(window, async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
            let _ = this.update(cx, |this, cx| {
                this.resuming = false;
                match result {
                    Ok(new) => cx.emit(DetailEvent::Moved { from: id, to: new }),
                    Err(e) => this.resume_error = Some(format!("Couldn't resume: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn load_report(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.fetch_report(false, window, cx);
    }

    /// Put the job's report (JSON) on the clipboard.
    fn copy_report(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Report::Shown(r) = &self.report {
            cx.write_to_clipboard(ClipboardItem::new_string(r.json.clone()));
            self.report_copied = true;
            cx.notify();
            return;
        }
        self.fetch_report(true, window, cx);
    }

    fn fetch_report(&mut self, copy: bool, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(id) = self.id else { return };
        let before = std::mem::replace(&mut self.report, Report::Loading);
        if copy && matches!(before, Report::Hidden) {
            self.report = Report::Hidden;
        }
        cx.notify();
        let answer = self.link.report(id);
        cx.spawn_in(window, async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
            let _ = this.update(cx, |this, cx| {
                if this.id == Some(id) && copy {
                    match result {
                        Ok(r) => {
                            cx.write_to_clipboard(ClipboardItem::new_string(r.json));
                            this.report_copied = true;
                        }
                        Err(e) => {
                            this.report = Report::Failed(format!("Couldn't copy the report: {e}"));
                        }
                    }
                    cx.notify();
                } else if this.id == Some(id) {
                    this.report = match result {
                        Ok(r) => Report::Shown(r),
                        Err(e) => Report::Failed(format!("Couldn't load the report: {e}")),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn render_files(
        &self,
        id: &'static str,
        title: &str,
        rows: Vec<(String, String)>,
        cx: &Context<'_, Self>,
    ) -> Option<AnyElement> {
        if rows.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let more = rows.len().saturating_sub(LIST_MAX);
        Some(
            section(id, format!("{title} ({})", rows.len()), cx)
                .children(rows.into_iter().take(LIST_MAX).map(|(path, why)| {
                    h_flex()
                        .min_h(FILE_ROW)
                        .gap_3()
                        .items_start()
                        .child(div().w_2_5().flex_none().child(path))
                        .when(!why.is_empty(), |this| {
                            this.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_color(theme.muted_foreground)
                                    .child(why),
                            )
                        })
                }))
                .when(more > 0, |this| this.child(more_line(more, cx)))
                .into_any_element(),
        )
    }

    fn render_conflicts(&self, job: &JobStatus, cx: &Context<'_, Self>) -> Option<AnyElement> {
        if job.conflicts.is_empty() {
            return None;
        }
        let ended = job.state == JobState::Done as i32;
        let n = self.selected.len();
        let scope = if n == 0 {
            format!("Applies to all {}", job.conflicts.len())
        } else {
            format!("Applies to {n} selected")
        };
        let more = job.conflicts.len().saturating_sub(LIST_MAX);
        let decide = |id: &'static str, label: &'static str, decision: ConflictPolicy| {
            let button = Button::new(id).small().label(label);
            // Overwrite replaces what is there: it reads as destructive.
            let button = if decision == ConflictPolicy::Overwrite {
                button.danger()
            } else {
                button.outline()
            };
            button
                .disabled(!ended || self.resolving)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.resolve(decision, window, cx);
                }))
        };
        let theme = cx.theme();
        let dim = theme.muted_foreground;
        let attention = crate::palette::semantic(cx).attention;
        let detail_of = |path: &str| job.conflict_files.iter().find(|c| c.path == path);
        let side = |text: String| {
            div()
                .flex_none()
                .w(CONFLICT_SIDE)
                .text_color(dim)
                .child(text)
        };
        Some(
            section(
                "conflicts",
                format!(
                    "{} there already and different. Nothing changes until you choose.",
                    match job.conflicts.len() {
                        1 => "1 file is".to_owned(),
                        n => format!("{} files are", crate::model::thousands(n as u64)),
                    }
                ),
                cx,
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .child(
                        decide("resolve-rename", "Rename", ConflictPolicy::Rename)
                            .tooltip("Copy it, and keep the one there as \"name (old).ext\""),
                    )
                    .child(
                        decide("resolve-skip", "Skip", ConflictPolicy::Skip)
                            .tooltip("Leave the one there as it is"),
                    )
                    .child(
                        decide("resolve-overwrite", "Replace", ConflictPolicy::Overwrite)
                            .tooltip("Copy it over the one there"),
                    )
                    .child(div().flex_1().text_color(dim).child(scope))
                    .child({
                        let all: Vec<String> = job.conflicts.clone();
                        let every = n == all.len();
                        Button::new("conflicts-select-all")
                            .small()
                            .ghost()
                            .label(if every { "Select none" } else { "Select all" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if every {
                                    this.selected.clear();
                                } else {
                                    this.selected.extend(all.iter().cloned());
                                }
                                cx.notify();
                            }))
                    }),
            )
            .child(
                h_flex()
                    .h(FILE_ROW)
                    .border_b_1()
                    .border_color(theme.border)
                    .text_color(theme.table_head_foreground)
                    .child(div().flex_1().min_w_0().child("File"))
                    .child(div().flex_none().w(CONFLICT_SIDE).child("Source"))
                    .child(div().flex_none().w(CONFLICT_SIDE).child("Already there"))
                    .child(div().flex_none().w(CONFLICT_TAG).child("Difference")),
            )
            .children(job.conflicts.iter().take(LIST_MAX).map(|path| {
                let p = path.clone();
                let check = Checkbox::new(SharedString::from(format!("conflict-{path}")))
                    .label(path.clone())
                    .checked(self.selected.contains(path))
                    .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                        if *checked {
                            this.selected.insert(p.clone());
                        } else {
                            this.selected.remove(&p);
                        }
                        cx.notify();
                    }));
                h_flex()
                    .min_h(FILE_ROW)
                    .child(div().flex_1().min_w_0().pr_2().child(check))
                    // Both sides, so the choice needs no guessing.
                    .when_some(
                        detail_of(path).map(conflict_lines),
                        |this, (tag, source, existing)| {
                            this.child(side(source)).child(side(existing)).child(
                                div()
                                    .id(SharedString::from(format!("conflict-tag-{path}")))
                                    .test_support()
                                    .flex_none()
                                    .w(CONFLICT_TAG)
                                    .text_color(attention)
                                    .child(tag),
                            )
                        },
                    )
            }))
            .when(more > 0, |this| this.child(more_line(more, cx)))
            .when_some(self.resolve_error.clone(), |this, e| {
                this.child(Alert::error("resolve-error", e).small())
            })
            .into_any_element(),
        )
    }

    fn render_report(&self, job: &JobStatus, cx: &Context<'_, Self>) -> Option<AnyElement> {
        if is_running(job) || job.report_path.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let path = job.report_path.clone();
        let buttons = h_flex()
            .gap_2()
            .when(!matches!(self.report, Report::Shown(_)), |this| {
                this.child(
                    Button::new("show-report")
                        .small()
                        .outline()
                        .label("Show report")
                        .loading(self.report == Report::Loading)
                        .on_click(cx.listener(|this, _, window, cx| this.load_report(window, cx))),
                )
            })
            .child(
                Button::new("copy-report")
                    .small()
                    .ghost()
                    .label(if self.report_copied {
                        "Copied"
                    } else {
                        "Copy report"
                    })
                    .tooltip("The report as JSON, for a ticket or an email")
                    .on_click(cx.listener(|this, _, window, cx| this.copy_report(window, cx))),
            )
            .child(
                Button::new("reveal-report")
                    .small()
                    .ghost()
                    .label("Show in folder")
                    .tooltip(path.clone())
                    .on_click(move |_, _, cx| cx.reveal_path(std::path::Path::new(&path))),
            );
        let shown = match &self.report {
            Report::Shown(r) => Some(
                div()
                    .p_2()
                    .bg(theme.muted)
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .whitespace_normal()
                    .child(r.json.clone())
                    .into_any_element(),
            ),
            Report::Failed(e) => Some(
                Alert::error("report-error", e.clone())
                    .small()
                    .into_any_element(),
            ),
            Report::Hidden | Report::Loading => None,
        };
        Some(
            section("report", "Report".into(), cx)
                .child(buttons)
                .children(shown)
                .into_any_element(),
        )
    }
}

impl JobDetail {
    /// The Setup tab: where from and where to, Copy or Move, existing files
    /// and filters, as the job was started.
    fn render_setup(&self, job: &JobStatus, cx: &Context<'_, Self>) -> AnyElement {
        tab_body("detail-setup")
            .child(self.render_paths(job, cx))
            .child(fact_rows("setup-facts", crate::model::setup_facts(job), cx))
            .into_any_element()
    }

    /// Source and destination in full, each with Copy path, and Reveal for
    /// the destination folder.
    fn render_paths(&self, job: &JobStatus, cx: &Context<'_, Self>) -> impl IntoElement {
        let theme = cx.theme();
        let row = |id: &'static str, label: &'static str, path: String, reveal: bool| {
            let copy = path.clone();
            let open = path.clone();
            h_flex()
                .id(id)
                .gap_2()
                .child(
                    div()
                        .w(px(140.))
                        .flex_none()
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
                .child(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        // Break long paths after a separator, not inside a name.
                        .child(crate::model::breakable_path(&path)),
                )
                .when(reveal, |this| {
                    this.child(
                        Button::new(SharedString::from(format!("{id}-reveal")))
                            .xsmall()
                            .ghost()
                            .icon(IconName::FolderOpen)
                            .tooltip("Open folder")
                            .on_click(move |_, _, cx| {
                                cx.open_with_system(std::path::Path::new(&open));
                            }),
                    )
                })
                .child(
                    Button::new(SharedString::from(format!("{id}-copy")))
                        .xsmall()
                        .ghost()
                        .icon(IconName::Copy)
                        .tooltip("Copy path")
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                        }),
                )
        };
        v_flex()
            .gap_1()
            .child(row("detail-source", "From", source_location(job), false))
            .child(row("detail-dest", "To", job.dest.clone(), true))
    }
}

impl JobDetail {
    /// Which files the Files tab lists, and how many, at the right of the
    /// tabs.
    fn render_files_filter(&self, cx: &Context<'_, Self>) -> impl IntoElement {
        let list = &self.files;
        let choice = |id: &'static str, label: &'static str, problems: bool| {
            crate::ui::choice(id, label, list.problems_only == problems).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.files.problems_only = problems;
                    this.files.for_key = None;
                    this.files.fetched = false;
                    this.files.scroll.set_offset(gpui_kit::Point::default());
                    this.refresh_files(cx);
                    cx.notify();
                },
            ))
        };
        // Not while it is only fetched again, or this would flicker.
        let count = if list.loading && !list.fetched && list.files.is_empty() {
            "Loading…".to_owned()
        } else if list.total as usize > list.files.len() {
            format!(
                "{} of {} files",
                crate::model::thousands(list.files.len() as u64),
                crate::model::thousands(u64::from(list.total))
            )
        } else {
            crate::model::files_text(u64::from(list.total))
        };
        h_flex()
            .gap_1()
            .child(
                div()
                    .id("files-count")
                    .test_support()
                    .pr_1()
                    .text_color(cx.theme().muted_foreground)
                    .child(count),
            )
            .child(choice("files-all", "All files", false))
            .child(choice("files-problems", "Needs a look", true))
    }

    /// The Files tab: every file with its size and where it stands, or
    /// only the ones that need a look.
    fn render_file_list(&self, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let list = &self.files;
        let first_load = list.loading && !list.fetched;
        let empty = (!first_load && list.files.is_empty() && list.error.is_none()).then(|| {
            div()
                .p_2()
                .text_color(theme.muted_foreground)
                .child(if list.problems_only {
                    "Nothing needs a look."
                } else {
                    "No files yet. They are listed once the copy has scanned its source."
                })
        });
        let more = list.total as usize - list.files.len().min(list.total as usize);
        v_flex()
            .id("detail-files")
            .flex_1()
            .min_h_0()
            .child(file_head(cx))
            .child(
                v_flex()
                    .id("files-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&list.scroll)
                    .when_some(list.error.clone(), |this, e| {
                        this.child(Alert::error("files-error", e).small())
                    })
                    .children(empty)
                    .children(
                        list.files
                            .iter()
                            .enumerate()
                            .map(|(ix, f)| file_row(ix, f, cx)),
                    )
                    .when(more > 0, |this| {
                        this.child(
                            div().p_2().child(
                                Button::new("files-more")
                                    .small()
                                    .ghost()
                                    .label(format!(
                                        "Show {} more",
                                        crate::model::thousands(
                                            more.min(FILES_PAGE as usize) as u64
                                        )
                                    ))
                                    .loading(list.loading_more)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let offset = this.files.files.len() as u32;
                                        this.load_files(offset, cx);
                                        cx.notify();
                                    })),
                            ),
                        )
                    }),
            )
            .into_any_element()
    }
}

/// The columns of the Files tab beside the file's path.
const FILE_MARK: gpui_kit::Pixels = px(26.);
const FILE_SIZE: gpui_kit::Pixels = px(84.);
const FILE_STATE: gpui_kit::Pixels = px(148.);
const FILE_HASH: gpui_kit::Pixels = px(240.);
const FILE_ROW: gpui_kit::Pixels = px(23.);

/// The heading of the Files tab.
fn file_head(cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    h_flex()
        .flex_none()
        .h(FILE_ROW)
        .pr_3()
        .border_b_1()
        .border_color(theme.border)
        .text_color(theme.table_head_foreground)
        .child(div().flex_none().w(FILE_MARK))
        .child(div().flex_1().min_w_0().child("File"))
        .child(div().flex_none().w(FILE_SIZE).text_right().child("Size"))
        .child(div().flex_none().w(FILE_STATE).pl_4().child("Status"))
        .child(div().flex_none().w(FILE_HASH).child("Checksum"))
}

/// A side of a conflict: its size and when it was changed.
const CONFLICT_SIDE: gpui_kit::Pixels = px(180.);
/// How the two sides differ.
const CONFLICT_TAG: gpui_kit::Pixels = px(130.);

/// One file of the Files tab: its path, size, state and checksum (and why,
/// when it needs a look).
fn file_row(
    ix: usize,
    f: &gannet_api::v1::JobFile,
    cx: &Context<'_, JobDetail>,
) -> impl IntoElement {
    let theme = cx.theme();
    let sem = crate::palette::semantic(cx);
    // In place under its final name, and it matched the sender's hash.
    let copied = f.state == "done";
    let copying = f.state == "copying";
    let dim = theme.muted_foreground;
    let (label, color) = match f.state.as_str() {
        "done" => ("Copied", sem.done),
        "verified" => ("Verified", dim),
        "copying" => ("Copying", theme.link),
        "pending" => ("Waiting", dim),
        "failed" => ("Failed", sem.failed),
        "changed" => ("Changed", sem.attention),
        "conflict" => ("Differs", sem.attention),
        "kept" => ("Kept", dim),
        _ => ("", dim),
    };
    // How far it is, from an agent that says so.
    let share = crate::model::file_share(f);
    let reading_back = share.is_some_and(|(_, back)| back);
    let mark = |id: &str, icon: IconName, color| {
        div()
            .id(SharedString::from(format!("{id}-{}", f.path)))
            .test_support()
            .child(Icon::new(icon).with_size(px(12.)).text_color(color))
    };
    let full = SharedString::from(format!("XXH3-128 {}", f.hash));
    v_flex()
        .flex_none()
        .pr_3()
        .when(ix % 2 == 1, |this| this.bg(theme.table_even))
        .child(
            h_flex()
                .h(FILE_ROW)
                .child(
                    h_flex()
                        .flex_none()
                        .w(FILE_MARK)
                        .justify_center()
                        .when(copied, |this| {
                            this.child(mark("file-copied", IconName::Check, sem.done))
                        })
                        .when(copying, |this| {
                            let color = if reading_back { sem.done } else { theme.link };
                            this.child(mark("file-copying", IconName::Play, color))
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .when(!copied && !copying, |this| this.text_color(dim))
                        .child(f.path.clone()),
                )
                .child(
                    div()
                        .flex_none()
                        .w(FILE_SIZE)
                        .text_right()
                        .child(crate::model::human_bytes(f.size)),
                )
                .child(
                    div()
                        .flex_none()
                        .w(FILE_STATE)
                        .pl_4()
                        .pr_3()
                        .text_color(color)
                        .child(match share {
                            None => label.into_any_element(),
                            Some((share, back)) => {
                                let percent = format!("{:.0}%", (share * 100.).floor());
                                let (id, text, color) = if back {
                                    let text = format!("Reading back {percent}");
                                    ("file-reading", text, sem.reading_back)
                                } else {
                                    ("file-bar", percent, theme.progress_bar)
                                };
                                div()
                                    .id(SharedString::from(format!("{id}-{}", f.path)))
                                    .test_support()
                                    .child(crate::ui::bar(share, text, color, cx))
                                    .into_any_element()
                            }
                        }),
                )
                .child(
                    div()
                        .flex_none()
                        .w(FILE_HASH)
                        .when(!f.hash.is_empty(), |this| {
                            this.child(
                                div()
                                    .id(SharedString::from(format!("file-hash-{}", f.path)))
                                    .test_support()
                                    .truncate()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_size(theme.mono_font_size)
                                    .text_color(dim)
                                    .child(f.hash.clone())
                                    .tooltip(move |window, cx| {
                                        gpui_kit::component::tooltip::Tooltip::new(full.clone())
                                            .build(window, cx)
                                    }),
                            )
                        }),
                ),
        )
        .when(!f.note.is_empty(), |this| {
            this.child(
                div()
                    .pl(FILE_MARK)
                    .pb_1()
                    .text_xs()
                    .text_color(dim)
                    .child(f.note.clone()),
            )
        })
}

/// The Log tab: what happened to the job, oldest first.
fn render_log(job: &JobStatus, cx: &Context<'_, JobDetail>) -> AnyElement {
    let theme = cx.theme();
    if job.log.is_empty() {
        return tab_body("detail-log")
            .test_support()
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Nothing logged. Agents before this version keep no log."),
            )
            .into_any_element();
    }
    tab_body("detail-log")
        .test_support()
        .gap_1()
        .children(job.log.iter().map(|line| {
            let color = match line.level.as_str() {
                "error" => theme.danger,
                "warn" => theme.warning,
                _ => theme.foreground,
            };
            let at = i64::try_from(line.unix_ms)
                .unwrap_or(i64::MAX)
                .saturating_mul(1_000_000);
            h_flex()
                .gap_3()
                .items_start()
                .text_sm()
                .child(
                    div()
                        .flex_none()
                        .w(px(64.))
                        .text_xs()
                        .pt(px(2.))
                        .text_color(theme.muted_foreground)
                        .child(crate::model::clock_time(at)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(color)
                        .child(crate::model::breakable_path(&line.text)),
                )
        }))
        .into_any_element()
}

/// The scrolling body of a panel tab.
fn tab_body(id: &'static str) -> gpui_kit::Stateful<gpui_kit::Div> {
    v_flex()
        .id(id)
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p_2()
        .gap_3()
}

/// Label and value rows, labels in one column.
fn fact_rows(
    id: &'static str,
    facts: Vec<(&'static str, String)>,
    cx: &Context<'_, JobDetail>,
) -> impl IntoElement {
    let theme = cx.theme();
    v_flex()
        .id(id)
        .gap_1()
        .children(facts.into_iter().map(|(label, value)| {
            h_flex()
                .gap_2()
                .items_start()
                .text_sm()
                .child(
                    div()
                        .w(px(140.))
                        .flex_none()
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(value))
        }))
}

fn section(
    id: &'static str,
    title: String,
    cx: &Context<'_, JobDetail>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    v_flex()
        .id(id)
        .gap_1()
        .child(div().pb_1().text_color(cx.theme().foreground).child(title))
}

fn more_line(more: usize, cx: &Context<'_, JobDetail>) -> impl IntoElement {
    div()
        .pt_1()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(format!("and {more} more; the report lists all"))
}

impl Render for JobDetail {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let Some(job) = self.job.clone() else {
            return v_flex()
                .size_full()
                .child(div().p_2().text_color(cx.theme().muted_foreground).child(
                    if self.id.is_some() {
                        "Waiting for the agent…"
                    } else {
                        "Select a job to see it here."
                    },
                ))
                .into_any_element();
        };
        let facts = detail_facts(&job);
        let failed: Vec<_> = job
            .failed
            .iter()
            .map(|f| (f.path.clone(), f.reason.clone()))
            .collect();
        let flagged: Vec<_> = job
            .flagged
            .iter()
            .map(|f| (f.path.clone(), f.reason.clone()))
            .collect();
        let renamed: Vec<_> = job
            .renamed
            .iter()
            .map(|r| (r.path.clone(), format!("old file kept as {}", r.new_path)))
            .collect();
        let kept: Vec<_> = job
            .kept
            .iter()
            .map(|k| (k.clone(), String::new()))
            .collect();
        let status_body = v_flex()
            .id("detail-body")
            .test_support()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_2()
            .gap_3()
            .when(!job.error.is_empty(), |this| {
                this.child(Alert::error("job-error", job.error.clone()).small())
            })
            // What needs a decision or a look, first.
            .children(self.render_conflicts(&job, cx))
            .children(self.render_files("failed", "Failed", failed, cx))
            .children(self.render_files("flagged", "Changed during the copy", flagged, cx))
            // What the job did.
            .child(fact_rows("facts", facts, cx))
            .children(self.render_files("renamed", "Renamed", renamed, cx))
            .children(self.render_files("kept", "Kept as they were", kept, cx))
            .children(
                self.render_files(
                    "not-moved",
                    "Originals not deleted",
                    job.not_moved
                        .iter()
                        .map(|f| (f.path.clone(), f.reason.clone()))
                        .collect(),
                    cx,
                ),
            )
            .children(self.render_report(&job, cx));
        let body = match self.tab {
            PanelTab::Status => status_body.into_any_element(),
            PanelTab::Setup => self.render_setup(&job, cx),
            PanelTab::Options => tab_body("detail-options")
                .child(fact_rows(
                    "options-facts",
                    crate::model::option_facts(&job),
                    cx,
                ))
                .into_any_element(),
            PanelTab::Files => self.render_file_list(cx),
            PanelTab::Log => render_log(&job, cx),
        };
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .id("panel-tabs")
                    .flex_none()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .children(PanelTab::ALL.map(|t| {
                        crate::ui::choice(t.id(), t.label(), t == self.tab)
                            .on_click(cx.listener(move |this, _, _, cx| this.set_tab(t, cx)))
                    }))
                    .child(div().flex_1())
                    .when(self.tab == PanelTab::Files, |this| {
                        this.child(self.render_files_filter(cx))
                    }),
            )
            .child(body)
            .into_any_element()
    }
}
