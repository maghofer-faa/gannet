//! Files & Filters: the files a transfer from this PC would copy, and the
//! filters that pick them.
//!
//! Primary task: untick what should not be copied in a tree of the folders,
//! or narrow it down by rules (file types, a frame range, size, date), and
//! see at once what that does: counts before and after, and the files, with
//! why each one is left out. Typed patterns are under Advanced. The agent
//! lists the sources in the background; counts update while it does, and
//! nothing waits for it. Apply puts the filters on the draft; Cancel (or
//! Escape) keeps it as it was.

use std::rc::Rc;
use std::time::Duration;

use gannet_api::copy::{Picks, api_picks, parse_size};
use gannet_api::v1::{PickList, PreviewPage, PreviewRequest};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    calendar::Date,
    checkbox::Checkbox,
    date_picker::{DatePicker, DatePickerEvent, DatePickerState, DateTime},
    h_flex,
    input::{Input, InputEvent, InputState},
    list::ListItem,
    tree::{TreeEvent, TreeState, tree},
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, Window, div,
    prelude::FluentBuilder as _, px,
};

use jiff::civil::Weekday;

use crate::agent_link::AgentLink;
use crate::copy_form::{Field, FormValues, whole_day};
use crate::files_tree::{OpenFolders, Place, Row, Rows};
use crate::model::{files_text, human_bytes, thousands, with_empty_folders};

/// Typing waits this long before the counts are asked for again.
const TYPING_PAUSE: Duration = Duration::from_millis(250);
/// While the sources are being listed, ask again this often.
const POLL_EVERY: Duration = Duration::from_millis(400);
/// Files shown at first, and added by Show more.
const PAGE: u64 = 200;
/// File types shown as chips.
const MAX_TYPES: usize = 16;

/// The filter fields typed into: the frame range, the rest under Advanced.
const FIELDS: [Field; 5] = [
    Field::Frames,
    Field::Exclude,
    Field::Include,
    Field::MinSize,
    Field::MaxSize,
];
/// The fields under Advanced.
const ADVANCED: [Field; 4] = [
    Field::Exclude,
    Field::Include,
    Field::MinSize,
    Field::MaxSize,
];
/// Sizes offered, as the field takes them.
const SIZES: [(&str, &str); 5] = [
    ("", "Any"),
    ("1M", "1 MB"),
    ("10M", "10 MB"),
    ("100M", "100 MB"),
    ("1G", "1 GB"),
];
/// Ages offered, as the field takes them.
const AGES: [(&str, &str); 3] = [
    ("", "Any time"),
    ("7d", "Last 7 days"),
    ("30d", "Last 30 days"),
];

/// Whether size field text `a` and `b` mean the same.
fn same_size(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    match (a.is_empty(), b.is_empty()) {
        (false, false) => parse_size(a).is_ok_and(|a| parse_size(b).is_ok_and(|b| a == b)),
        (a, b) => a == b,
    }
}

/// What a draft's Files & Filters lists: files and folders on this PC, or
/// a folder of another PC's export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewSource {
    pub sources: Vec<String>,
    pub from: String,
    /// That PC's fingerprint, if known.
    pub device: String,
    pub root: String,
    pub sub_path: String,
}

impl PreviewSource {
    /// What draft values `v` copy or send, once there is something to list.
    pub fn of(v: &FormValues) -> Option<Self> {
        if v.local {
            return (!v.local_sources.is_empty()).then(|| Self {
                sources: v.local_sources.clone(),
                from: String::new(),
                device: String::new(),
                root: String::new(),
                sub_path: String::new(),
            });
        }
        let (from, root) = (v.get(Field::Peer).trim(), v.get(Field::Export).trim());
        (!from.is_empty() && !root.is_empty()).then(|| Self {
            sources: Vec::new(),
            from: from.to_owned(),
            device: v.peer_device.clone(),
            root: root.to_owned(),
            sub_path: v.get(Field::SubPath).trim().to_owned(),
        })
    }

    /// The preview request for it, with what is ticked in each source.
    pub fn request(
        &self,
        filter: Option<gannet_api::v1::Filter>,
        picks: &[Picks],
        show: u32,
        offset: u64,
        limit: u32,
    ) -> PreviewRequest {
        PreviewRequest {
            sources: self.sources.clone(),
            filter,
            show,
            offset,
            limit,
            from: self.from.clone(),
            device: self.device.clone(),
            root: self.root.clone(),
            sub_path: self.sub_path.clone(),
            source_picks: picks
                .iter()
                .map(|p| PickList {
                    picks: api_picks(p),
                })
                .collect(),
            ..PreviewRequest::default()
        }
    }

    fn cancel(&self) -> gannet_api::v1::PreviewCancel {
        gannet_api::v1::PreviewCancel {
            sources: self.sources.clone(),
            from: self.from.clone(),
            device: self.device.clone(),
            root: self.root.clone(),
            sub_path: self.sub_path.clone(),
        }
    }
}

/// Called with the filters when the user applies them.
pub type OnApply = Rc<dyn Fn(FormValues, &mut Window, &mut App)>;

/// The dialog's state.
pub struct FilesDialog {
    link: AgentLink,
    source: PreviewSource,
    /// The draft's values with the filters as edited here.
    values: FormValues,
    inputs: Vec<(Field, Entity<InputState>)>,
    /// First and last day a file was changed.
    from: Entity<DatePickerState>,
    until: Entity<DatePickerState>,
    /// Advanced is open.
    advanced: bool,
    tree: Entity<TreeState>,
    open: OpenFolders,
    rows: Rc<Rows>,
    errors: Vec<(Field, String)>,
    /// Files listed: 0 all, 1 copied, 2 left out.
    show: u32,
    page: Option<PreviewPage>,
    /// Rows wanted in the list.
    want: u64,
    /// Bumped on every change, so a late answer is ignored.
    generation: u64,
    fetch_error: Option<String>,
    /// Counting was stopped by the user.
    stopped: bool,
    on_apply: OnApply,
    _subscriptions: Vec<Subscription>,
}

impl std::fmt::Debug for FilesDialog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilesDialog")
            .field("source", &self.source)
            .field("show", &self.show)
            .finish_non_exhaustive()
    }
}

impl FilesDialog {
    /// A dialog for `values` (a draft copying files on this PC).
    pub fn new(
        link: AgentLink,
        values: FormValues,
        on_apply: OnApply,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let mut inputs = Vec::new();
        let mut subscriptions = Vec::new();
        for field in FIELDS {
            let placeholder = match field {
                Field::Frames => "e.g. 1001-2000",
                Field::Exclude => "e.g. *.tmp; thumbs/**",
                Field::Include => "e.g. *.dpx",
                Field::MinSize => "e.g. 10M",
                Field::MaxSize => "e.g. 2G",
                _ => "",
            };
            let text = values.get(field).to_owned();
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            input.update(cx, |i, cx| i.set_value(text, window, cx));
            subscriptions.push(cx.subscribe_in(
                &input,
                window,
                move |this: &mut Self, input, event: &InputEvent, window, cx| {
                    if let InputEvent::Change = event {
                        let text = input.read(cx).value().to_string();
                        if this.values.get(field) != text {
                            this.values.set(field, text);
                            this.changed(TYPING_PAUSE, window, cx);
                        }
                    }
                },
            ));
            inputs.push((field, input));
        }
        let mut day = |field: Field, window: &mut Window, cx: &mut Context<'_, Self>| {
            let picker = cx.new(|cx| {
                DatePickerState::new(window, cx)
                    .date_format("%Y-%m-%d")
                    .first_day_of_week(Weekday::Monday)
            });
            subscriptions.push(cx.subscribe_in(
                &picker,
                window,
                move |this: &mut Self, _, event: &DatePickerEvent, window, cx| {
                    let DatePickerEvent::Change(DateTime::Single(at)) = event else {
                        return;
                    };
                    this.set_day(field, at.map(|at| at.date()), window, cx);
                },
            ));
            picker
        };
        let from = day(Field::NewerThan, window, cx);
        let until = day(Field::OlderThan, window, cx);
        let tree = cx.new(|cx| TreeState::new(cx));
        // Reached with Tab; its rows' checkboxes are not.
        let _ = tree.focus_handle(cx).tab_stop(true);
        subscriptions.push(
            cx.subscribe_in(&tree, window, |this, _, event, window, cx| {
                match event {
                    TreeEvent::Expanded(id) => this.open.set(id, true),
                    TreeEvent::Collapsed(id) => this.open.set(id, false),
                }
                this.changed(Duration::ZERO, window, cx);
            }),
        );
        let advanced = !values.get(Field::Include).trim().is_empty()
            || values.get(Field::Exclude).split(';').any(|p| {
                // Anything but a file type, which has its chip.
                let p = p.trim();
                !p.is_empty()
                    && !p
                        .strip_prefix("*.")
                        .is_some_and(|e| !e.contains(['*', '/']))
            })
            || [Field::MinSize, Field::MaxSize]
                .iter()
                .any(|f| !SIZES.iter().any(|(s, _)| same_size(s, values.get(*f))));
        let mut this = Self {
            link,
            source: PreviewSource::of(&values).unwrap_or(PreviewSource {
                sources: values.local_sources.clone(),
                from: String::new(),
                device: String::new(),
                root: String::new(),
                sub_path: String::new(),
            }),
            open: OpenFolders::new(values.source_keys().len()),
            values,
            inputs,
            from,
            until,
            advanced,
            tree,
            rows: Rc::default(),
            errors: Vec::new(),
            show: 0,
            page: None,
            want: PAGE,
            generation: 0,
            fetch_error: None,
            stopped: false,
            on_apply,
            _subscriptions: subscriptions,
        };
        this.show_days(window, cx);
        this.changed(Duration::ZERO, window, cx);
        this
    }

    /// The filters as edited.
    pub fn values(&self) -> &FormValues {
        &self.values
    }

    /// The folder tree.
    pub fn tree(&self) -> &Entity<TreeState> {
        &self.tree
    }

    /// The agent's last answer.
    pub fn page(&self) -> Option<&PreviewPage> {
        self.page.as_ref()
    }

    /// Show all files (0), the copied ones (1) or those left out (2).
    pub fn set_show(&mut self, show: u32, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.show = show;
        self.want = PAGE;
        self.changed(Duration::ZERO, window, cx);
    }

    /// Leave out the file type `ext`, or copy it again.
    pub fn toggle_type(&mut self, ext: &str, window: &mut Window, cx: &mut Context<'_, Self>) {
        let out = !self.values.type_left_out(ext);
        self.values.set_type_left_out(ext, out);
        self.show_field(Field::Exclude, window, cx);
        self.changed(Duration::ZERO, window, cx);
    }

    /// Tick or untick a file or folder of the tree, with all that is in it.
    pub fn tick(
        &mut self,
        place: &Place,
        ticked: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let ix = place.source as usize;
        let Some(key) = self.values.source_keys().get(ix).cloned() else {
            return;
        };
        let mut picks = self.values.picks.get(&key).cloned().unwrap_or_default();
        picks.set(&place.path, ticked);
        self.values.set_picks(key, picks);
        self.changed(Duration::ZERO, window, cx);
    }

    /// Space: tick or untick the row selected in the tree.
    fn tick_selected(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let id = self.tree.read(cx).selected_item().map(|i| i.id.clone());
        match id.and_then(|id| self.rows.get(&id).cloned()) {
            Some(Row::Entry(place, _)) => {
                let picks = self.values.source_picks();
                let on = picks
                    .get(place.source as usize)
                    .is_none_or(|p| p.ticked(&place.path) && !p.mixed(&place.path));
                self.tick(&place, !on, window, cx);
            }
            Some(Row::More(folder, _)) => {
                self.open.show_more(&folder);
                self.changed(Duration::ZERO, window, cx);
            }
            None => {}
        }
    }

    /// Only files changed from (or, for the other field, until) this day.
    pub fn set_day(
        &mut self,
        field: Field,
        day: Option<jiff::civil::Date>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        // The last day counts in full: before the day after it.
        let day = match field {
            Field::OlderThan => day.and_then(|d| d.tomorrow().ok()),
            _ => day,
        };
        self.values
            .set(field, day.map(|d| d.to_string()).unwrap_or_default());
        self.changed(Duration::ZERO, window, cx);
    }

    /// Put the days the filter has into the date pickers.
    fn show_days(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let from = whole_day(self.values.get(Field::NewerThan));
        let until = whole_day(self.values.get(Field::OlderThan)).and_then(|d| d.yesterday().ok());
        for (picker, day) in [(&self.from, from), (&self.until, until)] {
            picker.update(cx, |p, cx| p.set_date(Date::Single(day), window, cx));
        }
    }

    /// Set a field from a preset.
    fn set_preset(
        &mut self,
        field: Field,
        text: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.values.set(field, text);
        if field == Field::NewerThan {
            self.values.set(Field::OlderThan, "");
            self.show_days(window, cx);
        } else {
            self.show_field(field, window, cx);
        }
        self.changed(Duration::ZERO, window, cx);
    }

    /// Clear every filter.
    pub fn reset(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.values.clear_filters();
        for field in FIELDS {
            self.show_field(field, window, cx);
        }
        self.show_days(window, cx);
        self.changed(Duration::ZERO, window, cx);
    }

    /// Put the filters on the draft and close.
    pub fn apply(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if !self.errors.is_empty() {
            return;
        }
        (self.on_apply)(self.values.clone(), window, cx);
        window.close_dialog(cx);
    }

    /// Put `field`'s value into its input (after a change made here).
    fn show_field(&mut self, field: Field, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Some((_, input)) = self.inputs.iter().find(|(f, _)| *f == field) {
            let text = self.values.get(field).to_owned();
            input.update(cx, |i, cx| i.set_value(text, window, cx));
        }
    }

    /// The filters changed: ask for the counts after `delay`.
    fn changed(&mut self, delay: Duration, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.generation += 1;
        let generation = self.generation;
        match self.values.filter_of() {
            Ok(_) => self.errors.clear(),
            Err(e) => {
                self.errors = e;
                cx.notify();
                return;
            }
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation == generation {
                    this.fetch(generation, window, cx);
                }
            });
        })
        .detach();
    }

    fn request(&self, offset: u64, limit: u64) -> Option<PreviewRequest> {
        let filter = self.values.filter_of().ok()?;
        let mut request = self.source.request(
            filter.to_api(),
            &self.values.source_picks(),
            self.show,
            offset,
            u32::try_from(limit).unwrap_or(u32::MAX),
        );
        if self.show == 0 && offset == 0 {
            request.tree = true;
            request.folders = self.open.wanted();
        }
        Some(request)
    }

    /// Whether the files show as a tree (an older agent sends none).
    fn has_tree(&self) -> bool {
        self.show == 0 && self.page.as_ref().is_some_and(|p| !p.sources.is_empty())
    }

    /// Show the page's tree, keeping the row selected.
    fn show_tree(&mut self, cx: &mut Context<'_, Self>) {
        let Some(page) = self.page.as_ref().filter(|p| !p.sources.is_empty()) else {
            return;
        };
        let (items, rows) = self.open.build(page);
        self.rows = Rc::new(rows);
        self.tree.update(cx, |tree, cx| {
            let selected = tree.selected_item().map(|i| i.id.clone());
            tree.set_items(items, cx);
            let ix = selected.and_then(|id| tree.index_of(&id));
            tree.set_selected_index(ix, cx);
        });
    }

    /// Ask for the counts and the rows wanted; while the sources are being
    /// listed, ask again.
    fn fetch(&mut self, generation: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        let want = self.want;
        // The agent pages at most 500 rows.
        let requests: Vec<_> = (0..want)
            .step_by(500)
            .filter_map(|offset| self.request(offset, (want - offset).min(500)))
            .map(|r| self.link.preview(r))
            .collect();
        cx.spawn_in(window, async move |this, cx| {
            let mut page: Option<PreviewPage> = None;
            let mut error = None;
            for answer in requests {
                match answer.await {
                    Ok(Ok(p)) => match page.as_mut() {
                        Some(first) => first.entries.extend(p.entries),
                        None => page = Some(p),
                    },
                    Ok(Err(e)) => error = Some(e),
                    Err(_) => error = Some("the connection to the agent has ended".into()),
                }
            }
            let again = this
                .update(cx, |this, cx| {
                    if this.generation != generation {
                        return false;
                    }
                    this.fetch_error = error;
                    let again = page.as_ref().is_some_and(|p| !p.complete) && !this.stopped;
                    if page.is_some() {
                        this.page = page;
                        this.show_tree(cx);
                    }
                    cx.notify();
                    again
                })
                .unwrap_or(false);
            if again {
                cx.background_executor().timer(POLL_EVERY).await;
                let _ = this.update_in(cx, |this, window, cx| {
                    if this.generation == generation {
                        this.fetch(generation, window, cx);
                    }
                });
            }
        })
        .detach();
    }

    /// Stop listing the sources; the counts so far stay.
    fn stop(&mut self, cx: &mut Context<'_, Self>) {
        self.stopped = true;
        self.generation += 1;
        self.link.cancel_preview(self.source.cancel());
        cx.notify();
    }

    fn error_of(&self, field: Field) -> Option<String> {
        self.errors
            .iter()
            .find(|(f, _)| *f == field)
            .map(|(_, e)| e.clone())
    }

    /// A labelled input for `field`.
    fn field(&self, field: Field, label: &'static str, cx: &Context<'_, Self>) -> AnyElement {
        let input = self
            .inputs
            .iter()
            .find(|(f, _)| *f == field)
            .map(|(_, i)| i.clone())
            .expect("every field has an input");
        v_flex()
            .gap_1()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(label),
            )
            .child(
                Input::new(&input)
                    .id(SharedString::from(format!("files-{}", field.index())))
                    .small(),
            )
            .when_some(self.error_of(field), |this, e| {
                this.child(crate::ui::field_error(
                    format!("files-error-{}", field.index()),
                    e,
                    cx,
                ))
            })
            .into_any_element()
    }

    fn render_filters(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let heading = |text: &'static str| {
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let types = self
            .page
            .as_ref()
            .map(|p| p.extensions.clone())
            .unwrap_or_default();
        let more_types = types.len().saturating_sub(MAX_TYPES);
        let chips = types.into_iter().take(MAX_TYPES).map(|t| {
            let ext = t.extension.clone();
            let out = !ext.is_empty() && self.values.type_left_out(&ext);
            let name = if ext.is_empty() {
                "no type".to_owned()
            } else {
                format!(".{ext}")
            };
            Checkbox::new(SharedString::from(format!("files-type-{ext}")))
                .label(format!("{name}  {}", thousands(t.files)))
                .tooltip(if ext.is_empty() {
                    "Files without a type; leave them out with a pattern".to_owned()
                } else {
                    format!("Copy .{ext} files")
                })
                .checked(!out)
                .disabled(ext.is_empty())
                .on_click(cx.listener(move |this, _: &bool, window, cx| {
                    this.toggle_type(&ext, window, cx);
                }))
        });
        v_flex()
            .id("files-filters")
            .h_full()
            .w(px(320.))
            .flex_none()
            .gap_4()
            .pr_2()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .gap_2()
                    .child(heading("File types"))
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_x_4()
                            .gap_y_1()
                            .children(chips)
                            .when(self.page.is_none(), |this| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("Counting…"),
                                )
                            }),
                    )
                    .when(more_types > 0, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("and {more_types} more types")),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(heading("Frame range"))
                    .child(self.field(Field::Frames, "First-last frame, from the file names", cx))
                    .child(
                        Checkbox::new("files-keep-other")
                            .label("Keep sound, ALE, CDL and other files")
                            .checked(!self.values.frames_only)
                            .on_click(cx.listener(|this, checked: &bool, window, cx| {
                                this.values.frames_only = !*checked;
                                this.changed(Duration::ZERO, window, cx);
                            })),
                    ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(heading("Size"))
                    .child(self.size_presets(Field::MinSize, "At least", cx))
                    .child(self.size_presets(Field::MaxSize, "At most", cx)),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(heading("Modified"))
                    .child(self.age_presets(cx))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(self.day_picker("From", &self.from, cx))
                            .child(self.day_picker("Until", &self.until, cx)),
                    )
                    .children(self.time_note().map(|note| {
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(note)
                    })),
            )
            .child(
                v_flex()
                    .gap_2()
                    .items_start()
                    .child(
                        Button::new("files-advanced")
                            .xsmall()
                            .ghost()
                            .icon(if self.advanced {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .label("Advanced")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.advanced = !this.advanced;
                                cx.notify();
                            })),
                    )
                    .when(self.advanced || self.advanced_errors(), |this| {
                        this.child(
                            v_flex()
                                .w_full()
                                .gap_2()
                                .child(self.field(
                                    Field::Exclude,
                                    "Leave out names (patterns, separated by ;)",
                                    cx,
                                ))
                                .child(self.field(
                                    Field::Include,
                                    "Only these names (patterns)",
                                    cx,
                                ))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_start()
                                        .child(self.field(
                                            Field::MinSize,
                                            "Exact size, at least",
                                            cx,
                                        ))
                                        .child(self.field(Field::MaxSize, "At most", cx)),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }

    /// Whether a field under Advanced has something wrong.
    fn advanced_errors(&self) -> bool {
        self.errors.iter().any(|(f, _)| ADVANCED.contains(f))
    }

    /// The sizes offered for `field`; another one set shows as its own.
    fn size_presets(
        &self,
        field: Field,
        label: &'static str,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let now = self.values.get(field).trim().to_owned();
        let own = !SIZES.iter().any(|(s, _)| same_size(s, &now));
        h_flex()
            .gap_1()
            .child(
                div()
                    .w(px(52.))
                    .flex_none()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(label),
            )
            .children(SIZES.map(|(size, name)| {
                Button::new(SharedString::from(format!(
                    "files-size-{}-{size}",
                    field.index()
                )))
                .xsmall()
                .map(|b| pick(b, same_size(size, &now)))
                .label(name)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_preset(field, size, window, cx);
                }))
            }))
            .when(own, |this| {
                let text = parse_size(&now).map_or(now, human_bytes);
                this.child(div().min_w_0().truncate().text_xs().child(text))
            })
            .into_any_element()
    }

    /// The ages offered.
    fn age_presets(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let from = self.values.get(Field::NewerThan).trim().to_owned();
        let open_end = self.values.get(Field::OlderThan).trim().is_empty();
        h_flex()
            .gap_1()
            .children(AGES.map(|(age, name)| {
                Button::new(SharedString::from(format!("files-age-{age}")))
                    .xsmall()
                    .map(|b| pick(b, open_end && from == age))
                    .label(name)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_preset(Field::NewerThan, age, window, cx);
                    }))
            }))
            .into_any_element()
    }

    /// A labelled date picker.
    fn day_picker(
        &self,
        label: &'static str,
        state: &Entity<DatePickerState>,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        v_flex()
            .gap_1()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(label),
            )
            .child(
                DatePicker::new(state)
                    .small()
                    .cleanable(true)
                    .placeholder("Any day"),
            )
            .into_any_element()
    }

    /// A time of day an earlier job was filtered by, which the date pickers
    /// can't show.
    fn time_note(&self) -> Option<String> {
        let at = |field| {
            let text = self.values.get(field).trim();
            let shown = text.is_empty()
                || whole_day(text).is_some()
                || AGES.iter().any(|(age, _)| *age == text);
            (!shown).then(|| text.replace('T', " "))
        };
        match (at(Field::NewerThan), at(Field::OlderThan)) {
            (None, None) => None,
            (Some(from), None) => Some(format!("Set now: from {from}")),
            (None, Some(before)) => Some(format!("Set now: before {before}")),
            (Some(from), Some(before)) => Some(format!("Set now: from {from}, before {before}")),
        }
    }

    /// The sources and their folders, to tick what is copied.
    fn render_tree(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let sem = crate::palette::semantic(cx);
        let (attention, track) = (sem.attention, sem.track);
        let rows = self.rows.clone();
        let picks = Rc::new(self.values.source_picks());
        let view = cx.entity().downgrade();
        let (gray, white, border) = (
            theme.muted_foreground,
            theme.primary_foreground,
            theme.border,
        );
        div()
            .id("files-tree")
            .test_support()
            .flex_1()
            .min_h_0()
            .border_1()
            .border_color(border)
            .bg(track)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "space" && this.tree.focus_handle(cx).is_focused(window) {
                    cx.stop_propagation();
                    this.tick_selected(window, cx);
                }
            }))
            .child(tree(&self.tree, move |ix, item, selected, _, _| {
                // In a selected row all is white: other colors don't read on
                // the accent.
                let ink = |color| if selected { white } else { color };
                let muted = ink(gray);
                let row = (ListItem::new(ix).px_2().py_0p5().text_sm())
                    .when(selected, |this| this.text_color(white));
                let indent = px(16. * item.depth() as f32);
                match rows.get(&item.item().id) {
                    Some(Row::Entry(place, e)) => {
                        let picks = picks.get(place.source as usize);
                        let ticked = picks.is_none_or(|p| p.ticked(&place.path));
                        let mixed = picks.is_some_and(|p| p.mixed(&place.path));
                        let (view, to) = (view.clone(), place.clone());
                        // Unticked says itself why; a rule needs saying.
                        let why = (!e.dir && ticked && !e.why.is_empty()).then(|| e.why.clone());
                        let facts = if !e.dir {
                            human_bytes(e.bytes)
                        } else if e.files == 0 && e.empty_folders > 0 {
                            with_empty_folders(String::new(), 0, e.empty_folders)
                        } else if e.included == e.files {
                            format!(
                                "{} \u{b7} {}",
                                with_empty_folders(files_text(e.files), e.files, e.empty_folders),
                                human_bytes(e.bytes)
                            )
                        } else {
                            format!(
                                "{} of {} \u{b7} {}",
                                thousands(e.included),
                                files_text(e.files),
                                human_bytes(e.included_bytes)
                            )
                        };
                        row.child(
                            h_flex()
                                .w_full()
                                .gap_2()
                                .pl(indent)
                                .when(e.included == 0 && e.included_empty_folders == 0, |this| {
                                    this.text_color(muted)
                                })
                                .child(div().w(px(14.)).flex_none().when(e.dir, |this| {
                                    this.child(
                                        Icon::new(if item.is_expanded() {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .xsmall()
                                        .text_color(muted),
                                    )
                                }))
                                .child(
                                    // The box has the color of a selected row: an outline
                                    // sets it off.
                                    div()
                                        .flex_none()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(if selected {
                                            white.opacity(0.6)
                                        } else {
                                            gpui_kit::transparent_black()
                                        })
                                        .child(
                                            Checkbox::new(SharedString::from(format!(
                                                "files-tick-{}",
                                                place.id()
                                            )))
                                            .accessibility_label(format!("Copy {}", e.name))
                                            .tab_stop(false)
                                            // Ticked, but a rule leaves it out.
                                            .disabled(why.is_some())
                                            .checked(ticked)
                                            .indeterminate(mixed)
                                            .on_click(move |ticked: &bool, window, cx| {
                                                // The row itself opens the folder.
                                                cx.stop_propagation();
                                                let ticked = *ticked;
                                                let _ = view.update(cx, |this, cx| {
                                                    this.tick(&to, ticked, window, cx);
                                                });
                                            }),
                                        ),
                                )
                                .when(e.dir, |this| {
                                    this.child(
                                        Icon::new(IconName::Folder).small().text_color(muted),
                                    )
                                })
                                .child(div().flex_1().min_w_0().truncate().child(e.name.clone()))
                                .when_some(why, |this, why| {
                                    this.child(
                                        div()
                                            .flex_none()
                                            .text_xs()
                                            .text_color(ink(attention))
                                            .child(why),
                                    )
                                })
                                .child(div().flex_none().text_xs().text_color(muted).child(facts)),
                        )
                    }
                    Some(Row::More(folder, left)) => {
                        let (view, folder) = (view.clone(), folder.clone());
                        row.child(
                            h_flex().pl(indent).child(
                                Button::new(SharedString::from(format!(
                                    "files-more-{}",
                                    folder.id()
                                )))
                                .xsmall()
                                .ghost()
                                .label(format!("Show more ({} left)", thousands(*left)))
                                .on_click(
                                    move |_, window, cx| {
                                        cx.stop_propagation();
                                        let _ = view.update(cx, |this, cx| {
                                            this.open.show_more(&folder);
                                            this.changed(Duration::ZERO, window, cx);
                                        });
                                    },
                                ),
                            ),
                        )
                    }
                    None => row,
                }
            }))
            .into_any_element()
    }

    fn render_files(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let attention = crate::palette::semantic(cx).attention;
        let (all, copied) = self.page.as_ref().map_or((0, 0), |p| (p.files, p.included));
        let tab = |show: u32, label: String| {
            crate::ui::choice(
                SharedString::from(format!("files-show-{show}")),
                label,
                self.show == show,
            )
            .on_click(cx.listener(move |this, _, window, cx| this.set_show(show, window, cx)))
        };
        let entries = self
            .page
            .as_ref()
            .map(|p| p.entries.clone())
            .unwrap_or_default();
        let more = self
            .page
            .as_ref()
            .is_some_and(|p| p.shown > p.entries.len() as u64);
        let empty = self.page.as_ref().is_some_and(|p| p.entries.is_empty());
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .gap_2()
            .child(
                h_flex()
                    .gap_1()
                    .child(tab(0, format!("All {}", thousands(all))))
                    .child(tab(1, format!("Copied {}", thousands(copied))))
                    .child(tab(2, format!("Left out {}", thousands(all - copied)))),
            )
            .when(self.has_tree(), |this| this.child(self.render_tree(cx)))
            .when(!self.has_tree(), |this| {
                this.child(
                    v_flex()
                        .id("files-list")
                        .test_support()
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .border_1()
                        .border_color(theme.border)
                        .bg(crate::palette::semantic(cx).track)
                        .children(entries.into_iter().enumerate().map(|(ix, e)| {
                            h_flex()
                                .id(SharedString::from(format!("files-row-{ix}")))
                                .test_support()
                                .gap_2()
                                .px_2()
                                .py_0p5()
                                .text_sm()
                                .when(!e.included, |this| this.text_color(theme.muted_foreground))
                                .child(div().flex_1().min_w_0().truncate().child(e.path))
                                .when(!e.why.is_empty(), |this| {
                                    this.child(
                                        div()
                                            .flex_none()
                                            .text_xs()
                                            .text_color(attention)
                                            .child(e.why),
                                    )
                                })
                                .child(
                                    div()
                                        .flex_none()
                                        .w(px(72.))
                                        .text_right()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(human_bytes(e.size)),
                                )
                        }))
                        .when(empty, |this| {
                            this.child(
                                div()
                                    .p_3()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(match self.show {
                                        1 => "Nothing is copied with these filters.",
                                        2 => "Nothing is left out.",
                                        _ => "No files.",
                                    }),
                            )
                        })
                        .when(more, |this| {
                            this.child(
                                h_flex().p_1().child(
                                    Button::new("files-more")
                                        .xsmall()
                                        .ghost()
                                        .label("Show more")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.want += PAGE;
                                            this.changed(Duration::ZERO, window, cx);
                                        })),
                                ),
                            )
                        }),
                )
            })
            .children(self.render_notes(cx))
            .into_any_element()
    }

    /// What to know about the source whatever the filters say: entries that
    /// can't be copied, by name.
    fn render_notes(&self, cx: &Context<'_, Self>) -> Option<AnyElement> {
        let page = self.page.as_ref()?;
        let notes = crate::model::source_notes(page);
        if notes.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let attention = crate::palette::semantic(cx).attention;
        let muted = theme.muted_foreground;
        Some(
            v_flex()
                .id("files-notes")
                .test_support()
                .flex_none()
                .max_h_32()
                .overflow_y_scroll()
                .px_2()
                .py_1()
                .gap_0p5()
                .border_1()
                .border_color(theme.border)
                .text_xs()
                .children(notes.into_iter().map(|(title, named, total)| {
                    let more = total.saturating_sub(named.len() as u64);
                    v_flex()
                        .child(
                            div()
                                .text_color(attention)
                                .child(format!("{title} ({})", thousands(total))),
                        )
                        .children(named.into_iter().map(|(path, why)| {
                            h_flex()
                                .gap_2()
                                .items_start()
                                .child(div().w_2_5().flex_none().child(path))
                                .child(div().flex_1().min_w_0().text_color(muted).child(why))
                        }))
                        .when(more > 0, |this| {
                            this.child(
                                div()
                                    .text_color(muted)
                                    .child(format!("and {} more", thousands(more))),
                            )
                        })
                }))
                .into_any_element(),
        )
    }

    /// Before → after, and how the listing goes.
    fn summary(&self) -> String {
        let Some(p) = &self.page else {
            return "Counting the files…".to_owned();
        };
        let files =
            |n: u64, empty: u64| with_empty_folders(format!("{} files", thousands(n)), n, empty);
        let mut text = format!(
            "{} \u{b7} {}  \u{2192}  {} \u{b7} {} copied",
            files(p.files, p.empty_folders),
            human_bytes(p.bytes),
            files(p.included, p.included_empty_folders),
            human_bytes(p.included_bytes)
        );
        if !p.complete {
            text.push_str(if self.stopped {
                " (counting stopped)"
            } else {
                " (still counting…)"
            });
        }
        text
    }
}

/// One of a few values offered: the one set has the color of a selected row.
fn pick(button: Button, on: bool) -> Button {
    if on {
        button.primary()
    } else {
        button.outline()
    }
}

impl Render for FilesDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        // In a low window the buttons still show without scrolling.
        let height = (crate::ui::content_size(window).height - px(115.)).clamp(px(320.), px(540.));
        let border = cx.theme().border;
        let counting = self.page.as_ref().is_none_or(|p| !p.complete) && !self.stopped;
        let error = self
            .fetch_error
            .clone()
            .or_else(|| self.page.as_ref().map(|p| p.error.clone()))
            .filter(|e| !e.is_empty());
        v_flex()
            .id("files-dialog")
            .w_full()
            .h(height)
            .gap_3()
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .gap_4()
                    .child(self.render_filters(cx))
                    .child(self.render_files(cx)),
            )
            .when_some(error, |this, e| {
                this.child(crate::ui::field_error("files-fetch-error", e, cx))
            })
            .child(
                h_flex()
                    .gap_2()
                    .pt_2()
                    .border_t_1()
                    .border_color(border)
                    .child(
                        div()
                            .id("files-summary")
                            .test_support()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .child(self.summary()),
                    )
                    .when(counting && self.page.is_some(), |this| {
                        this.child(
                            Button::new("files-stop")
                                .small()
                                .ghost()
                                .label("Stop counting")
                                .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                        )
                    })
                    .child(
                        Button::new("files-reset")
                            .small()
                            .ghost()
                            .label("Reset")
                            .tooltip("Clear every filter")
                            .disabled(self.values.filters_set() == 0 && !self.values.frames_only)
                            .on_click(cx.listener(|this, _, window, cx| this.reset(window, cx))),
                    )
                    .child(
                        Button::new("files-cancel")
                            .small()
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("files-apply")
                            .small()
                            .primary()
                            .label("Apply")
                            .disabled(!self.errors.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
                    ),
            )
    }
}

/// Open Files & Filters for `values` (copying files on this PC), titled
/// after `name`; `on_apply` gets the values with the filters chosen.
pub fn open(
    link: AgentLink,
    name: String,
    values: FormValues,
    on_apply: OnApply,
    window: &mut Window,
    cx: &mut App,
) -> Entity<FilesDialog> {
    let view = cx.new(|cx| FilesDialog::new(link, values, on_apply, window, cx));
    let content = view.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title(format!("Files & Filters \u{b7} {name}"))
            .w(px(980.))
            .child(content.clone())
    });
    view
}
