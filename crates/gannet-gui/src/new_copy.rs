//! The New copy sheet: describe a copy from a sender, or of files and
//! folders on this PC, into a folder on this PC and hand it to the agent.
//!
//! Primary task: pick where from (another PC or this one), what, and the
//! destination, start. Options
//! and filters are there but out of the way (filters fold up). Fields are
//! checked with the `gannet copy` parsers when Start copy is pressed; each
//! error shows under its field, and nothing typed is lost. The form keeps
//! its values between openings, so the next copy starts from the last one.

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, IndexPath, Placement, Sizable as _,
    WindowExt as _,
    alert::Alert,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    form::{field, v_form},
    h_flex,
    input::{Input, InputEvent, InputState},
    select::{Select, SelectEvent, SelectState},
    spinner::Spinner,
    tab::{Tab, TabBar},
    v_flex,
};
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, PathPromptOptions, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div, prelude::FluentBuilder as _, px,
};

use crate::agent_link::AgentLink;
use crate::copy_form::{Field, FormValues, POLICIES, policy_help};
use crate::model::human_bytes;
use crate::recent::RecentPeers;
use crate::source_browser::{Contents, Place, SourceBrowser};

/// The form's state; lives as long as the window, so values survive
/// closing the sheet.
pub struct NewCopyForm {
    link: AgentLink,
    inputs: Vec<Entity<InputState>>,
    policy: Entity<SelectState<Vec<&'static str>>>,
    values: FormValues,
    errors: Vec<(Field, String)>,
    /// Shown inside a draft card, whose tiles and chips already hold the
    /// sources, the destination, the existing-files policy and Move.
    compact: bool,
    filters_open: bool,
    /// The verification and other options are unfolded.
    options_open: bool,
    /// Destinations used lately, newest first.
    recent_dests: RecentPeers,
    submitting: bool,
    submit_error: Option<String>,
    recent: RecentPeers,
    last_job: Option<u64>,
    browser: Option<SourceBrowser>,
    _subscriptions: Vec<Subscription>,
}

/// What the form tells the window around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewCopyEvent {
    /// The copy was handed to the agent; the newest job's ID.
    Started(u64),
}

impl gpui_kit::EventEmitter<NewCopyEvent> for NewCopyForm {}

impl std::fmt::Debug for NewCopyForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewCopyForm")
            .field("values", &self.values)
            .field("submitting", &self.submitting)
            .finish_non_exhaustive()
    }
}

impl NewCopyForm {
    /// A blank form; `recent` suggests senders.
    pub fn new(
        link: AgentLink,
        recent: RecentPeers,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        let inputs: Vec<_> = Field::ALL
            .iter()
            .map(|&f| {
                let input = cx.new(|cx| InputState::new(window, cx).placeholder(f.placeholder()));
                subscriptions.push(cx.subscribe_in(
                    &input,
                    window,
                    move |this: &mut Self, input, event: &InputEvent, window, cx| match event {
                        InputEvent::Change => {
                            this.values.set(f, input.read(cx).value().to_string());
                            // A field being corrected no longer shows its error.
                            this.errors.retain(|(e, _)| *e != f);
                            cx.notify();
                        }
                        InputEvent::PressEnter { .. } => this.submit(window, cx),
                        _ => {}
                    },
                ));
                input
            })
            .collect();
        let titles: Vec<&'static str> = POLICIES.iter().map(|(_, t)| *t).collect();
        let policy = cx.new(|cx| SelectState::new(titles, Some(IndexPath::default()), window, cx));
        subscriptions.push(cx.subscribe_in(
            &policy,
            window,
            |this: &mut Self, _, event: &SelectEvent<Vec<&'static str>>, _, cx| {
                let SelectEvent::Confirm(Some(title)) = event else {
                    return;
                };
                if let Some((p, _)) = POLICIES.iter().find(|(_, t)| t == title) {
                    this.values.on_conflict = *p;
                    cx.notify();
                }
            },
        ));
        Self {
            link,
            inputs,
            policy,
            // A copy on this PC is the common case; it comes first.
            values: FormValues {
                local: true,
                ..FormValues::default()
            },
            errors: Vec::new(),
            compact: false,
            filters_open: false,
            options_open: false,
            recent_dests: recent.sibling("recent-destinations.txt"),
            submitting: false,
            submit_error: None,
            recent,
            last_job: None,
            browser: None,
            _subscriptions: subscriptions,
        }
    }

    /// What the form holds now.
    /// Show only what a draft card's tiles and chips do not.
    pub fn set_compact(&mut self, compact: bool) {
        self.compact = compact;
    }

    pub fn values(&self) -> &FormValues {
        &self.values
    }

    /// The fields that failed the last check, with why.
    pub fn errors(&self) -> &[(Field, String)] {
        &self.errors
    }

    /// Whether a submit is waiting for the agent.
    pub fn is_submitting(&self) -> bool {
        self.submitting
    }

    /// Whether the form moves files on this PC instead of copying them.
    pub fn is_move(&self) -> bool {
        self.values.local && self.values.move_sources
    }

    /// Why the agent refused the last submit, if it did.
    pub fn submit_error(&self) -> Option<&str> {
        self.submit_error.as_deref()
    }

    /// The ID of the last job this form started.
    pub fn last_job(&self) -> Option<u64> {
        self.last_job
    }

    /// Senders offered as shortcuts.
    pub fn recent(&self) -> &RecentPeers {
        &self.recent
    }

    pub fn input(&self, f: Field) -> &Entity<InputState> {
        &self.inputs[f.index()]
    }

    fn set_text(&mut self, f: Field, text: &str, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.input(f)
            .update(cx, |i, cx| i.set_value(text.to_owned(), window, cx));
        self.values.set(f, text);
        self.errors.retain(|(e, _)| *e != f);
        cx.notify();
    }

    /// Fill in sender, source, destination and options as `job` had them
    /// (Copy again); a job from an agent that did not record its options
    /// leaves the form's options as they are.
    pub fn fill_from(
        &mut self,
        job: &gannet_api::v1::JobStatus,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(request) = &job.request {
            self.values.apply_options(request);
            for f in std::iter::once(Field::Streams).chain(Field::FILTERS) {
                let text = self.values.get(f).to_owned();
                self.set_text(f, &text, window, cx);
            }
        }
        if job.from == "local" {
            // A local copy: the source path again; its dest held the
            // folder's own name, which a new copy adds again.
            self.values.local = true;
            self.values.local_sources = vec![job.source.clone()];
            let dest = std::path::Path::new(&job.dest);
            let parent = match (
                dest.file_name(),
                std::path::Path::new(&job.source).file_name(),
            ) {
                (Some(d), Some(s)) if d == s => dest.parent().unwrap_or(dest),
                _ => dest,
            };
            self.set_text(Field::Dest, &parent.to_string_lossy(), window, cx);
            self.submit_error = None;
            self.browser = None;
            return;
        }
        self.values.local = false;
        let (export, sub) = job.source.split_once('/').unwrap_or((&job.source, ""));
        self.set_text(Field::Peer, &job.from, window, cx);
        self.set_text(Field::Export, export, window, cx);
        self.set_text(Field::SubPath, sub, window, cx);
        self.set_text(Field::Dest, &job.dest, window, cx);
        self.submit_error = None;
        self.browser = None;
    }

    /// A copy of `paths` on this PC (files dropped onto the window): they
    /// replace the sources, the rest of the form stays.
    /// The destinations used lately, newest first.
    pub fn recent_destinations(&self) -> Vec<String> {
        self.recent_dests.peers().iter().take(3).cloned().collect()
    }

    /// Copy `paths` (files on this PC) into `dest` at once, with the
    /// form's options (files dropped onto a recent destination). Returns
    /// whether it went out; if the form has something to say, it does not,
    /// and the caller shows the form.
    pub fn copy_now(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        dest: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        self.open_local(paths, cx);
        self.set_text(Field::Dest, dest, window, cx);
        // A move always shows the form first: originals are deleted.
        if self.values.move_sources {
            return false;
        }
        self.submit(window, cx);
        self.errors.is_empty()
    }

    pub fn open_local(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<'_, Self>) {
        self.values.local = true;
        self.values.local_sources = paths
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        self.errors.retain(|(e, _)| *e != Field::Sources);
        self.submit_error = None;
        self.browser = None;
        cx.notify();
    }

    /// Copy from another PC (`false`) or of files on this PC (`true`).
    pub fn set_local(&mut self, local: bool, cx: &mut Context<'_, Self>) {
        self.values.local = local;
        self.errors.clear();
        self.submit_error = None;
        cx.notify();
    }

    /// Ask for files (or folders) and add them to the sources.
    fn add_sources(&mut self, folders: bool, window: &mut Window, cx: &mut Context<'_, Self>) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: !folders,
            directories: folders,
            multiple: true,
            prompt: Some("Copy".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = answer.await {
                let _ = this.update(cx, |this, cx| {
                    for p in paths {
                        let p = p.to_string_lossy().into_owned();
                        if !this.values.local_sources.contains(&p) {
                            this.values.local_sources.push(p);
                        }
                    }
                    this.errors.retain(|(e, _)| *e != Field::Sources);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// The sources list with Add files…, Add folders… and a remove button
    /// per row.
    fn render_sources(&self, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let rows = self.values.local_sources.iter().enumerate().map(|(i, p)| {
            let path = std::path::Path::new(p);
            let folder = path.is_dir();
            h_flex()
                .gap_2()
                .child(
                    gpui_kit::component::Icon::new(if folder {
                        IconName::Folder
                    } else {
                        IconName::File
                    })
                    .xsmall()
                    .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .child(p.clone()),
                )
                .child(
                    Button::new(SharedString::from(format!("source-remove-{i}")))
                        .xsmall()
                        .ghost()
                        .icon(IconName::Close)
                        .tooltip("Leave out")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if i < this.values.local_sources.len() {
                                this.values.local_sources.remove(i);
                                cx.notify();
                            }
                        })),
                )
        });
        v_flex()
            .gap_1()
            .when(self.values.local_sources.is_empty(), |this| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Nothing yet. Add files or folders, or drop them onto the window."),
                )
            })
            .children(rows)
            .child(
                h_flex()
                    .gap_2()
                    .pt_1()
                    .child(
                        Button::new("add-files")
                            .small()
                            .outline()
                            .label("Add files…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_sources(false, window, cx);
                            })),
                    )
                    .child(
                        Button::new("add-folders")
                            .small()
                            .outline()
                            .label("Add folders…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_sources(true, window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    /// Start over on sender `peer`, browsing its exports (Copy from… on a
    /// PC in the Remote tab).
    pub fn browse_peer(&mut self, peer: &str, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.values.local = false;
        self.set_text(Field::Peer, peer, window, cx);
        self.set_text(Field::Export, "", window, cx);
        self.set_text(Field::SubPath, "", window, cx);
        self.submit_error = None;
        self.browser = None;
        self.toggle_browser(window, cx);
    }

    /// Check the form and, if it is complete, ask the agent to start the
    /// copy. On success the sheet closes and the job shows in the list.
    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.submitting {
            return;
        }
        self.submit_error = None;
        let spec = match self.values.spec() {
            Ok(spec) => spec,
            Err(errors) => {
                // Open the filters if that is where something is wrong.
                if errors.iter().any(|(f, _)| Field::FILTERS.contains(f)) {
                    self.filters_open = true;
                }
                self.errors = errors;
                cx.notify();
                return;
            }
        };
        self.errors.clear();
        self.submitting = true;
        cx.notify();
        // One job per source for a local copy, one for a copy from a sender.
        let answers: Vec<_> = spec
            .requests()
            .into_iter()
            .map(|r| self.link.submit(r))
            .collect();
        let peer = (!self.values.local).then_some(spec.from);
        let dest = spec.dest.display().to_string();
        cx.spawn_in(window, async move |this, cx| {
            let mut last = None;
            let mut failed = None;
            for answer in answers {
                match answer
                    .await
                    .unwrap_or_else(|_| Err("the connection to the agent has ended".into()))
                {
                    Ok(id) => last = Some(id),
                    Err(e) => failed = Some(e),
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.submitting = false;
                if let Some(id) = last {
                    this.last_job = Some(id);
                    if let Some(peer) = &peer {
                        this.recent.remember(peer);
                    }
                    this.recent_dests.remember(&dest);
                }
                match (failed, last) {
                    (None, Some(id)) => {
                        let _ = window;
                        cx.emit(NewCopyEvent::Started(id));
                    }
                    (Some(e), _) => {
                        this.submit_error = Some(format!("Couldn't start the copy: {e}"));
                    }
                    (None, None) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Show `values` (another draft's), replacing what the form holds.
    pub fn load(&mut self, values: FormValues, window: &mut Window, cx: &mut Context<'_, Self>) {
        for f in Field::ALL {
            if f == Field::Sources {
                continue;
            }
            let text = values.get(f).to_owned();
            self.input(f)
                .update(cx, |i, cx| i.set_value(text, window, cx));
        }
        let ix = POLICIES.iter().position(|(p, _)| *p == values.on_conflict);
        self.policy.update(cx, |s, cx| {
            s.set_selected_index(ix.map(|i| IndexPath::default().row(i)), window, cx);
        });
        self.values = values;
        self.errors.clear();
        self.submit_error = None;
        self.browser = None;
        cx.notify();
    }

    /// Whether the form can start a copy, or what is still missing.
    pub fn readiness(&self) -> Result<(), String> {
        match self.values.spec() {
            Ok(_) => Ok(()),
            Err(errors) => Err(errors
                .first()
                .map(|(f, why)| format!("{}: {why}", f.label()))
                .unwrap_or_default()),
        }
    }

    /// Keep the form's job-agnostic options as the defaults for new drafts.
    pub fn save_as_default(&mut self, cx: &mut Context<'_, Self>) {
        let defaults = crate::copy_form::Defaults::of(&self.values);
        crate::prefs::update(cx, |p| p.defaults = Some(defaults));
        cx.notify();
    }

    /// Put the saved defaults (or the built-in ones) back into the form.
    pub fn reset_to_default(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let mut values = self.values.clone();
        crate::prefs::current(cx)
            .defaults
            .unwrap_or_default()
            .apply(&mut values);
        self.load(values, window, cx);
    }

    /// The source browser, while it is open.
    pub fn source_browser(&self) -> Option<&SourceBrowser> {
        self.browser.as_ref()
    }

    /// Open the source browser on the sender in the Sender field (at the
    /// export and folder the form names), or close it.
    fn toggle_browser(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.browser.take().is_some() {
            cx.notify();
            return;
        }
        let peer = match gannet_api::copy::parse_peer(self.values.get(Field::Peer)) {
            Ok(peer) => peer,
            Err(e) => {
                self.errors.retain(|(f, _)| *f != Field::Peer);
                self.errors.push((Field::Peer, e));
                cx.notify();
                return;
            }
        };
        let b = SourceBrowser::new(
            peer,
            self.values.get(Field::Export),
            self.values.get(Field::SubPath),
        );
        let place = b.place.clone();
        self.browser = Some(b);
        self.browse_to(place, window, cx);
    }

    /// Move the source browser to `place` and ask the sender what is there.
    fn browse_to(&mut self, place: Place, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(b) = &mut self.browser else { return };
        let generation = b.go(place.clone());
        let peer = b.peer.clone();
        cx.notify();
        match place {
            Place::Exports => {
                let answer = self.link.peer_exports(peer);
                cx.spawn_in(window, async move |this, cx| {
                    let contents = match answer.await {
                        Ok(Ok(names)) => Contents::Exports(names),
                        Ok(Err(e)) => Contents::Failed(e),
                        Err(_) => Contents::Failed("the connection to the agent has ended".into()),
                    };
                    let _ = this.update(cx, |this, cx| this.browsed(generation, contents, cx));
                })
                .detach();
            }
            Place::Dir { root, path } => {
                let answer = self.link.peer_dir(peer, root, path.join("/"));
                cx.spawn_in(window, async move |this, cx| {
                    let contents = match answer.await {
                        Ok(Ok(dir)) => Contents::Dir(dir),
                        Ok(Err(e)) => Contents::Failed(e),
                        Err(_) => Contents::Failed("the connection to the agent has ended".into()),
                    };
                    let _ = this.update(cx, |this, cx| this.browsed(generation, contents, cx));
                })
                .detach();
            }
        }
    }

    fn browsed(&mut self, generation: u64, contents: Contents, cx: &mut Context<'_, Self>) {
        if let Some(b) = &mut self.browser
            && b.answer(generation, contents)
        {
            cx.notify();
        }
    }

    /// Take the browser's folder as the source and close the browser.
    fn use_browsed(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some((export, folder)) = self.browser.as_ref().and_then(|b| b.place.source()) else {
            return;
        };
        self.set_text(Field::Export, &export, window, cx);
        self.set_text(Field::SubPath, &folder, window, cx);
        self.browser = None;
        cx.notify();
    }

    fn render_browser(&self, b: &SourceBrowser, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let crumbs = b.place.crumbs();
        let last = crumbs.len() - 1;
        let trail = h_flex()
            .gap_1()
            .flex_wrap()
            .children(crumbs.into_iter().enumerate().map(|(i, (label, place))| {
                h_flex()
                    .gap_1()
                    .when(i > 0, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("/"),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("crumb-{i}")))
                            .xsmall()
                            .ghost()
                            .label(label)
                            .disabled(i == last)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.browse_to(place.clone(), window, cx);
                            })),
                    )
            }));
        // A folder is a button that opens it; a file is listed, muted.
        let row = |id: String, name: String, detail: String, folder: bool| -> AnyElement {
            let line = h_flex()
                .w_full()
                .gap_2()
                .child(
                    gpui_kit::component::Icon::new(if folder {
                        IconName::Folder
                    } else {
                        IconName::File
                    })
                    .xsmall()
                    .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_left()
                        .text_sm()
                        .when(!folder, |this| this.text_color(theme.muted_foreground))
                        .child(name.clone()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(detail),
                );
            if folder {
                let target = b.place.child(&name);
                Button::new(SharedString::from(id))
                    .ghost()
                    .small()
                    .w_full()
                    .child(line)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.browse_to(target.clone(), window, cx);
                    }))
                    .into_any_element()
            } else {
                div().px_3().py_1().child(line).into_any_element()
            }
        };
        let body: AnyElement = match &b.contents {
            Contents::Loading => h_flex()
                .gap_2()
                .p_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child(format!("Asking {}…", b.peer))
                .into_any_element(),
            Contents::Failed(e) => {
                Alert::error("browse-error", format!("Couldn't browse {}: {e}", b.peer))
                    .small()
                    .into_any_element()
            }
            Contents::Exports(names) if names.is_empty() => {
                empty_line("The sender exports nothing.", cx)
            }
            Contents::Exports(names) => v_flex()
                .children(
                    names
                        .iter()
                        .map(|n| row(format!("browse-entry-{n}"), n.clone(), String::new(), true)),
                )
                .into_any_element(),
            Contents::Dir(dir) if dir.entries.is_empty() => empty_line("This folder is empty.", cx),
            Contents::Dir(dir) => v_flex()
                .children(dir.entries.iter().map(|e| {
                    let detail = if e.dir {
                        String::new()
                    } else {
                        human_bytes(e.size)
                    };
                    row(
                        format!("browse-entry-{}", e.name),
                        e.name.clone(),
                        detail,
                        e.dir,
                    )
                }))
                .when(dir.truncated, |this| {
                    this.child(empty_line(
                        &format!("Only the first {} entries are shown.", dir.entries.len()),
                        cx,
                    ))
                })
                .into_any_element(),
        };
        let in_export = b.place.source().is_some();
        v_flex()
            .gap_2()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .child(trail)
            .child(
                v_flex()
                    .id("browse-list")
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .child(body),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        // Start copy is the sheet's one primary button.
                        Button::new("browse-use")
                            .small()
                            .outline()
                            .label("Use this folder")
                            .disabled(!in_export)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.use_browsed(window, cx)),
                            ),
                    )
                    .when(!in_export, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Open an export to copy from it."),
                        )
                    }),
            )
            .into_any_element()
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = answer.await
                && let Some(dir) = paths.into_iter().next()
            {
                let _ = this.update_in(cx, |this, window, cx| {
                    let dir = dir.to_string_lossy().into_owned();
                    this.set_text(Field::Dest, &dir, window, cx);
                    crate::ui::set_path(this.input(Field::Dest), &dir, window, cx);
                });
            }
        })
        .detach();
    }

    fn error(&self, f: Field) -> Option<SharedString> {
        self.errors
            .iter()
            .find(|(e, _)| *e == f)
            .map(|(_, why)| SharedString::from(field_message(why)))
    }

    /// A labelled text field with its error under it.
    fn text_field(&self, f: Field) -> gpui_kit::component::form::Field {
        field()
            .label(f.label())
            .when_some(self.error(f), |this, e| this.error(e))
            .child(Input::new(self.input(f)).id(field_id(f)).small())
    }

    fn render_recent(&self, cx: &Context<'_, Self>) -> impl IntoElement {
        let peers: Vec<String> = self.recent.peers().iter().take(4).cloned().collect();
        h_flex()
            .gap_1()
            .flex_wrap()
            .when(!peers.is_empty(), |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("Recent:"),
                )
            })
            .children(peers.into_iter().map(|peer| {
                let text = peer.clone();
                Button::new(SharedString::from(format!("recent-{peer}")))
                    .xsmall()
                    .ghost()
                    .label(peer)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_text(Field::Peer, &text, window, cx);
                    }))
            }))
    }
}

impl NewCopyForm {
    /// The destinations used lately, as one-click choices under the field.
    fn render_recent_dests(&self, cx: &Context<'_, Self>) -> impl IntoElement {
        let dests: Vec<String> = self.recent_dests.peers().iter().take(3).cloned().collect();
        h_flex()
            .gap_1()
            .flex_wrap()
            .children(dests.into_iter().enumerate().map(|(i, dest)| {
                let text = dest.clone();
                Button::new(SharedString::from(format!("recent-dest-{i}")))
                    .xsmall()
                    .outline()
                    .label(crate::model::short_path(&dest))
                    .tooltip(dest)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_text(Field::Dest, &text, window, cx);
                    }))
            }))
    }

    /// What the folded options are set to, in one line.
    fn options_summary(&self) -> String {
        let v = &self.values;
        let streams = match v.get(Field::Streams).trim() {
            "" => "streams: auto".to_owned(),
            n => format!("{n} streams"),
        };
        let mut parts = vec![streams];
        if v.verify {
            parts.push("read back".into());
        }
        if v.compare_hash {
            parts.push("compare by contents".into());
        }
        if v.keep_created || v.keep_attributes {
            parts.push("keep metadata".into());
        }
        if v.no_auto_resume {
            parts.push("no auto-resume".into());
        }
        parts.join(" · ")
    }
}

impl Render for NewCopyForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let filters_set = self.values.filters_set();
        let filters_label = if filters_set == 0 {
            "Filters".to_owned()
        } else {
            format!("Filters ({filters_set})")
        };
        let options = [
            (
                "compare-hash",
                "Compare existing files by contents (slower)",
                self.values.compare_hash,
            ),
            (
                "keep-created",
                "Keep creation times",
                self.values.keep_created,
            ),
            (
                "keep-attributes",
                "Keep attributes",
                self.values.keep_attributes,
            ),
            (
                "verify",
                "Read every file back before committing it",
                self.values.verify,
            ),
            (
                "auto-resume",
                "Continue by itself if the agent restarts",
                !self.values.no_auto_resume,
            ),
        ];
        let local = self.values.local;
        let compact = self.compact;
        v_flex()
            .gap_4()
            .when(!compact, |this| {
                this.child(
                    TabBar::new("copy-mode")
                        .segmented()
                        .small()
                        .selected_index(usize::from(!local))
                        .child(Tab::new().label("From this PC"))
                        .child(Tab::new().label("From another PC"))
                        .on_click(cx.listener(|this, ix: &usize, _, cx| {
                            this.set_local(*ix == 0, cx);
                        })),
                )
            })
            .child(
                v_form()
                    .small()
                    .when(local && !compact, |this| {
                        this.child(
                            field()
                                .label(Field::Sources.label())
                                .when_some(self.error(Field::Sources), |this, e| this.error(e))
                                .child(self.render_sources(cx)),
                        )
                    })
                    .when(!local && !compact, |this| {
                        this.child(
                            field()
                                .label(Field::Peer.label())
                                .when_some(self.error(Field::Peer), |this, e| this.error(e))
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            Input::new(self.input(Field::Peer))
                                                .id(field_id(Field::Peer))
                                                .small(),
                                        )
                                        .child(self.render_recent(cx)),
                                ),
                        )
                        .child(
                            field()
                                .label(Field::Export.label())
                                .when_some(self.error(Field::Export), |this, e| this.error(e))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            div().flex_1().min_w_0().child(
                                                Input::new(self.input(Field::Export))
                                                    .id(field_id(Field::Export))
                                                    .small(),
                                            ),
                                        )
                                        .child(
                                            Button::new("browse-source")
                                                .small()
                                                .outline()
                                                .label(if self.browser.is_some() {
                                                    "Close browser"
                                                } else {
                                                    "Browse sender…"
                                                })
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.toggle_browser(window, cx);
                                                })),
                                        ),
                                ),
                        )
                    })
                    .when(!local && !compact, |this| {
                        this.when_some(self.browser.as_ref(), |this, b| {
                            this.child(field().child(self.render_browser(b, cx)))
                        })
                    })
                    .when(!local && !compact, |this| {
                        this.child(self.text_field(Field::SubPath))
                    })
                    .when(!compact, |this| {
                        this.child(
                            field()
                                .label(Field::Dest.label())
                                .when_some(self.error(Field::Dest), |this, e| this.error(e))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            div().flex_1().min_w_0().child(
                                                Input::new(self.input(Field::Dest))
                                                    .id(field_id(Field::Dest))
                                                    .small(),
                                            ),
                                        )
                                        .child(
                                            Button::new("browse-dest")
                                                .small()
                                                .outline()
                                                .label("Browse…")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.browse(window, cx);
                                                })),
                                        ),
                                )
                                .child(self.render_recent_dests(cx)),
                        )
                    })
                    .when(!compact, |this| {
                        this.child(
                            field()
                                .label("Existing files")
                                .description(policy_help(self.values.on_conflict))
                                .child(
                                    Select::new(&self.policy)
                                        .id("policy")
                                        .small()
                                        .accessibility_label("Existing files"),
                                ),
                        )
                    }),
            )
            .when(local && !compact, |this| {
                let moving = self.values.move_sources;
                this.child(
                    v_flex()
                        .gap_1()
                        .child(
                            Checkbox::new("move")
                                .label("Move instead of copy")
                                .text_sm()
                                .checked(moving)
                                .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                    this.values.move_sources = *checked;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .pl_6()
                                .text_xs()
                                .text_color(if moving {
                                    cx.theme().warning
                                } else {
                                    cx.theme().muted_foreground
                                })
                                .child("Each original is deleted only after its copy is verified."),
                        ),
                )
            })
            // Inside a draft card the options are on the card itself.
            .when(!compact, |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("toggle-options")
                                .small()
                                .ghost()
                                .icon(if self.options_open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .label("Verification and options")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.options_open = !this.options_open;
                                    cx.notify();
                                })),
                        )
                        .when(!self.options_open, |this| {
                            this.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(self.options_summary()),
                            )
                        }),
                )
            })
            .when(self.options_open && !compact, |this| {
                this.child(
                    v_form().small().child(
                        self.text_field(Field::Streams)
                            .description("Leave empty to let the agent pick while copying."),
                    ),
                )
            })
            .when(self.options_open && !compact, |this| {
                this.child(v_flex().gap_2().children(options.into_iter().map(
                    |(id, label, checked)| {
                        Checkbox::new(id)
                            .label(label)
                            .text_sm()
                            .checked(checked)
                            .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                                let v = &mut this.values;
                                match id {
                                    "compare-hash" => v.compare_hash = *checked,
                                    "keep-created" => v.keep_created = *checked,
                                    "keep-attributes" => v.keep_attributes = *checked,
                                    "verify" => v.verify = *checked,
                                    "auto-resume" => v.no_auto_resume = !*checked,
                                    _ => {}
                                }
                                cx.notify();
                            }))
                    },
                )))
            })
            // These options (and the existing-files policy and exclude
            // patterns) as what every new draft starts with.
            .when(self.options_open && !compact, |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("options-save-default")
                                .small()
                                .outline()
                                .label("Save as default")
                                .tooltip(
                                    "New jobs start with these options, the existing-files \
                                     policy and the exclude patterns; never sources or destination",
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.save_as_default(cx))),
                        )
                        .child(
                            Button::new("options-reset-default")
                                .small()
                                .ghost()
                                .label("Reset to default")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reset_to_default(window, cx);
                                })),
                        ),
                )
            })
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        h_flex().child(
                            Button::new("toggle-filters")
                                .small()
                                .ghost()
                                .icon(if self.filters_open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .label(filters_label)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.filters_open = !this.filters_open;
                                    cx.notify();
                                })),
                        ),
                    )
                    .when(self.filters_open, |this| {
                        this.child(
                            v_form()
                                .small()
                                .child(
                                    self.text_field(Field::Include)
                                        .description("Separate patterns with ;"),
                                )
                                .child(self.text_field(Field::Exclude))
                                .child(self.text_field(Field::Frames).description(
                                    "The frame number is the last number in the file name.",
                                ))
                                .child(self.text_field(Field::MinSize))
                                .child(self.text_field(Field::MaxSize))
                                .child(
                                    self.text_field(Field::NewerThan)
                                        .description("Dates and times are UTC."),
                                )
                                .child(self.text_field(Field::OlderThan)),
                        )
                    }),
            )
            .when_some(self.submit_error.clone(), |this, e| {
                this.child(Alert::error("submit-error", e).small())
            })
    }
}

/// Element ID of a field's input (also how tests find it).
pub fn field_id(f: Field) -> SharedString {
    SharedString::from(format!("field-{}", f.index()))
}

/// A parser's message as a sentence under its field. The value it quotes
/// first (`"x": …`) is the field's own text, so it is left out.
fn field_message(why: &str) -> String {
    let why = match why.strip_prefix('"').and_then(|r| r.split_once("\": ")) {
        Some((_, rest)) => rest,
        None => why,
    };
    let mut c = why.chars();
    let mut text: String = match c.next() {
        Some(first) => first.to_uppercase().chain(c).collect(),
        None => return String::new(),
    };
    if !text.ends_with('.') {
        text.push('.');
    }
    text
}

/// The sheet's pinned footer: Cancel and Start copy, following the form.
pub struct NewCopyActions {
    form: Entity<NewCopyForm>,
    _observe: Subscription,
}

impl std::fmt::Debug for NewCopyActions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewCopyActions").finish_non_exhaustive()
    }
}

impl NewCopyActions {
    fn new(form: Entity<NewCopyForm>, cx: &mut Context<'_, Self>) -> Self {
        let observe = cx.observe(&form, |_, _, cx| cx.notify());
        Self {
            form,
            _observe: observe,
        }
    }
}

impl Render for NewCopyActions {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let submitting = self.form.read(cx).is_submitting();
        let moving = self.form.read(cx).is_move();
        let form = self.form.clone();
        h_flex()
            .w_full()
            .justify_end()
            .gap_2()
            .child(
                Button::new("new-copy-cancel")
                    .small()
                    .label("Cancel")
                    .on_click(|_, window, cx| window.close_sheet(cx)),
            )
            .child(
                Button::new("new-copy-start")
                    .small()
                    .primary()
                    .label(if moving { "Start move" } else { "Start copy" })
                    .loading(submitting)
                    .disabled(submitting)
                    .on_click(move |_, window, cx| {
                        form.update(cx, |form, cx| form.submit(window, cx));
                    }),
            )
    }
}

/// Open the New copy sheet for `form` (kept by the caller between uses).
pub fn open(form: &Entity<NewCopyForm>, window: &mut Window, cx: &mut gpui_kit::App) {
    let actions = cx.new(|cx| NewCopyActions::new(form.clone(), cx));
    let content = form.clone();
    window.open_sheet_at(Placement::Right, cx, move |sheet, _, _| {
        sheet
            .title("New copy")
            .size(gpui_kit::rems(crate::SHEET_WIDTH))
            .child(content.clone())
            .footer(actions.clone())
    });
    // Start typing in the first empty one of the main fields.
    let main: &[Field] = if form.read(cx).values().local {
        &[Field::Dest]
    } else {
        &[Field::Peer, Field::Export, Field::Dest]
    };
    let first = main
        .iter()
        .copied()
        .find(|f| form.read(cx).values().get(*f).trim().is_empty())
        .unwrap_or(main[0]);
    let input = form.read(cx).input(first).clone();
    input.update(cx, |i, cx| i.focus(window, cx));
}

fn empty_line(text: &str, cx: &Context<'_, NewCopyForm>) -> AnyElement {
    div()
        .p_2()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text.to_owned())
        .into_any_element()
}

#[cfg(test)]
mod tests {
    #[test]
    fn field_messages_are_sentences_without_the_value() {
        use super::field_message;
        assert_eq!(
            field_message("\"x\": expected host:port, e.g. a:1"),
            "Expected host:port, e.g. a:1."
        );
        assert_eq!(
            field_message("size \"10Q\": unknown unit"),
            "Size \"10Q\": unknown unit."
        );
    }
}
