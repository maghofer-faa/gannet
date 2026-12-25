//! What a row of the transfers table is about (a job, a draft, something
//! sent or offered, another PC's copy from this one), and setting up a
//! draft in the pane below.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gannet_api::v1::{CopyEnd, DropState, JobStatus, Outbound, SentDrop};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    radio::Radio,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    PathBuilder, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _,
    Window, canvas, div, linear_color_stop, linear_gradient, point, prelude::FluentBuilder as _,
    px,
};

use super::JobsView;
use crate::agent_link::TargetSpace;
use crate::copy_form::{Field, FormValues};
use crate::model::{JobRow, Pace, RowStatus, Snapshot, detail_title, ended_unix, human_bytes};
use crate::picker::{self, Ask, Others, Picked, Remember, There};
use crate::source_rows::{SourceRow, source_rows};
use crate::speed_graph::SpeedGraph;

/// What one row shows: its words, and what the pane needs besides (the job
/// itself, its speed, a draft's values).
#[derive(Debug, Clone)]
pub struct Card {
    /// When it ended (or was sent), in Unix seconds, once it has.
    pub when: Option<u64>,
    pub row: JobRow,
    pub job: Option<JobStatus>,
    pub pace: Option<Pace>,
    /// Its speed over the whole copy, as far as the window followed it.
    pub graph: Option<SpeedGraph>,
    pub draft: Option<FormValues>,
    /// Something this PC sent to another device.
    pub sent: Option<SentDrop>,
    /// Another PC copying from this one (for a sent drop: its copy).
    pub outbound: Option<Outbound>,
    /// Ended: no longer copying (an outbound copy that was seen running).
    pub ended: bool,
    /// Something another PC wants to send to this one.
    pub offer: Option<crate::remote_view::OfferCard>,
    /// For a transfer to several targets: the card of each. Its row and
    /// numbers are of all together then, and its job is that of the first,
    /// for what they have in common.
    pub targets: Rc<[Card]>,
}

/// A device a tile can pick.
#[derive(Debug, Clone)]
struct DeviceChoice {
    name: String,
    address: String,
    fingerprint: String,
    detail: String,
}

/// Sources, and the rows made of them.
pub type SourceRows = (Vec<String>, Rc<Vec<SourceRow>>);

/// Rows shown in From; more are only counted.
const MANY_SOURCES: usize = 200;

/// More devices than this in a tile: a search field shows.
const MANY_DEVICES: usize = 6;

/// What a draft copies, as the agent counted it, for its filters.
#[derive(Debug)]
pub struct DraftCount {
    pub key: String,
    pub page: Option<gannet_api::v1::PreviewPage>,
    pub asking: bool,
    pub asked: std::time::Instant,
}

/// Card ids of copies other PCs make from this one.
const OUT_BASE: u64 = 1 << 60;
/// Card ids of what other PCs offer.
const OFFER_BASE: u64 = 1 << 59;

/// The card id of outbound copy `id`.
pub fn outbound_id(id: u64) -> u64 {
    OUT_BASE | (id & (OUT_BASE - 1))
}

/// Whether card `id` has no detail to open (sent, outbound, offered).
pub fn has_no_detail(id: u64) -> bool {
    (OFFER_BASE..crate::drafts::DRAFT_BASE).contains(&id)
}

/// Whether everything the other PC fetches was sent to it.
pub fn sent_all(o: &Outbound) -> bool {
    // Without `wanted_known`, no bytes may mean that nothing is counted yet.
    (o.wanted_known || o.bytes_total > 0)
        && o.bytes_sent >= o.bytes_total
        && o.files_sent >= o.files_total
}

/// The PC that copies `o`, by name if it has one.
pub fn receiver_of(o: &Outbound) -> String {
    if o.device_name.is_empty() {
        o.address.clone()
    } else {
        o.device_name.clone()
    }
}

/// The name of what it copies.
pub fn item_of(o: &Outbound) -> String {
    if o.path.is_empty() {
        o.export.clone()
    } else {
        o.path.rsplit('/').next().unwrap_or(&o.path).to_owned()
    }
}

/// A card for another PC copying from this one; `ended` once it is no
/// longer listed.
pub fn outbound_card(o: &Outbound, ended: bool) -> Card {
    let done = sent_all(o);
    let end = CopyEnd::try_from(o.end).unwrap_or(CopyEnd::Unspecified);
    let (status, word) = match (ended, o.stopped, done) {
        (true, false, _) if end == CopyEnd::CopyDone => (RowStatus::Done, "Sent"),
        // Nothing this PC's user can do about it here, so not among what
        // needs them.
        (true, false, _) if end == CopyEnd::CopyProblems => {
            (RowStatus::Interrupted, "With problems")
        }
        (true, false, _) if end == CopyEnd::CopyFailed => (RowStatus::Interrupted, "Failed there"),
        (false, true, _) => (RowStatus::Cancelling, "Stopping"),
        (false, false, _) => (RowStatus::Running, "Sending"),
        (true, _, true) => (RowStatus::Done, "Sent"),
        (true, true, false) => (RowStatus::Cancelled, "Stopped"),
        (true, false, false) => (RowStatus::Interrupted, "Ended"),
    };
    let percent = if o.bytes_total == 0 {
        if done { 100.0 } else { 0.0 }
    } else {
        (o.bytes_sent as f64 * 100.0 / o.bytes_total as f64).min(100.0) as f32
    };
    let who = receiver_of(o);
    let what = format!(
        "{} of {} files · {} of {}",
        crate::model::thousands(o.files_sent),
        crate::model::thousands(o.files_total),
        human_bytes(o.bytes_sent),
        human_bytes(o.bytes_total)
    );
    let item = item_of(o);
    let row = JobRow {
        reading_back: false,
        saving_list: false,
        id: outbound_id(o.id),
        status,
        state: word,
        running: !ended,
        resumable: false,
        can_copy_again: false,
        cancelling: o.stopped && !ended,
        from: "This PC".into(),
        source: item,
        dest: who.clone(),
        dest_short: who,
        files: what.clone(),
        bytes: String::new(),
        percent,
        show_bar: !matches!(end, CopyEnd::CopyProblems | CopyEnd::CopyFailed),
        progress: what,
        progress_detail: if o.path.is_empty() {
            o.export.clone()
        } else {
            format!("{}/{}", o.export, o.path)
        },
        speed: String::new(),
        streams: String::new(),
        error: String::new(),
    };
    Card {
        when: None,
        row,
        job: None,
        pace: None,
        graph: None,
        draft: None,
        sent: None,
        outbound: Some(o.clone()),
        ended,
        offer: None,
        targets: Rc::default(),
    }
}

/// A card for an offer from another PC, waiting for this PC's answer.
pub fn offer_card(o: &crate::remote_view::OfferCard) -> Card {
    let row = JobRow {
        reading_back: false,
        saving_list: false,
        id: OFFER_BASE | (o.id & (OFFER_BASE - 1)),
        status: RowStatus::NeedsDecision,
        state: "Wants to send",
        running: false,
        resumable: false,
        can_copy_again: false,
        cancelling: false,
        from: o.from.clone(),
        source: o.item.clone(),
        dest: o.dest.clone(),
        dest_short: o.dest.clone(),
        files: o.what.clone(),
        bytes: String::new(),
        percent: 0.0,
        show_bar: false,
        progress: o.what.clone(),
        progress_detail: String::new(),
        speed: String::new(),
        streams: String::new(),
        error: o.error.clone(),
    };
    Card {
        when: None,
        row,
        job: None,
        pace: None,
        graph: None,
        draft: None,
        sent: None,
        outbound: None,
        ended: false,
        offer: Some(o.clone()),
        targets: Rc::default(),
    }
}

/// Card ids of what this PC sent: above job ids, below drafts.
const SENT_BASE: u64 = 1 << 61;

/// A card for `d`, sent to another device: its row (the state it is in,
/// for the filters) and the drop itself.
pub fn sent_card(d: &SentDrop) -> Card {
    // A stable id from the drop's token (FNV-1a).
    let hash = d.token.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    let id = SENT_BASE | (hash & (SENT_BASE - 1));
    let state = DropState::try_from(d.state).unwrap_or(DropState::Unspecified);
    let (status, word) = match state {
        DropState::DropPreparing => (RowStatus::Queued, "Preparing"),
        DropState::DropOffered => (RowStatus::Queued, "Waiting for them to accept"),
        DropState::DropCopying => (RowStatus::Running, "They are copying it"),
        DropState::DropDone => (RowStatus::Done, "Delivered"),
        DropState::DropDeclined => (RowStatus::Cancelled, "Declined"),
        DropState::DropCancelled => (RowStatus::Cancelled, "Taken back"),
        DropState::DropExpired => (RowStatus::Cancelled, "Not taken within a day"),
        DropState::DropFailed | DropState::Unspecified => (RowStatus::Failed, "Not sent"),
    };
    let what = if d.files == 0 {
        String::new()
    } else {
        format!(
            "{} file{} · {}",
            crate::model::thousands(d.files),
            if d.files == 1 { "" } else { "s" },
            human_bytes(d.bytes)
        )
    };
    let row = JobRow {
        reading_back: false,
        saving_list: false,
        id,
        status,
        state: word,
        running: matches!(
            state,
            DropState::DropPreparing | DropState::DropOffered | DropState::DropCopying
        ),
        resumable: false,
        can_copy_again: false,
        cancelling: false,
        from: "This PC".into(),
        source: d.item.clone(),
        dest: d.device_name.clone(),
        dest_short: d.device_name.clone(),
        files: what.clone(),
        bytes: String::new(),
        percent: 0.0,
        show_bar: false,
        progress: what,
        progress_detail: d.path.clone(),
        speed: String::new(),
        streams: String::new(),
        error: d.detail.clone(),
    };
    Card {
        when: None,
        row,
        job: None,
        pace: None,
        graph: None,
        draft: None,
        sent: Some(d.clone()),
        outbound: None,
        ended: false,
        offer: None,
        targets: Rc::default(),
    }
}

impl Card {
    /// The card of the agent's job that `row` is about.
    pub fn of_job(row: JobRow, snapshot: &Snapshot) -> Self {
        let job = snapshot.jobs.get(&row.id).cloned();
        let ended = job.as_ref().and_then(ended_unix);
        Self {
            when: ended.filter(|_| row.status.rank() == 3),
            pace: snapshot.pace.get(&row.id).cloned(),
            graph: snapshot.graphs.get(&row.id).cloned(),
            job,
            draft: None,
            sent: None,
            outbound: None,
            ended: false,
            offer: None,
            targets: Rc::default(),
            row,
        }
    }

    /// Where it comes from: a path on this PC, or the other PC.
    pub fn from(&self) -> String {
        if let Some(job) = self.job.as_ref().filter(|j| j.from == "local") {
            return job.source.clone();
        }
        if let Some(sent) = &self.sent {
            return sent.path.clone();
        }
        match self.draft.as_ref().map(|v| v.local_sources.as_slice()) {
            Some([one]) => one.clone(),
            _ => self.row.from.clone(),
        }
    }

    /// Where it goes: a folder on this PC, or the other PC.
    pub fn to(&self) -> String {
        if !self.targets.is_empty() {
            let mut text = self.row.dest_short.clone();
            if let Some(trouble) = super::targets::trouble(&self.targets) {
                text += &format!(", {trouble}");
            }
            return text;
        }
        match &self.draft {
            Some(v) if v.dests().len() != 1 => self.row.dest_short.clone(),
            Some(v) if v.send_to.is_some() => self.row.dest_short.clone(),
            _ => self.row.dest.clone(),
        }
    }

    /// Files done, and in all.
    pub fn files(&self) -> (u64, u64) {
        if !self.targets.is_empty() {
            // As far as those are that it is about now: the last of them.
            let now = |t: &&Self| t.row.status == self.row.status;
            let done = self.targets.iter().filter(now).map(|t| t.files().0).min();
            // All ended, each in its own way.
            let done = done.or(self.targets.iter().map(|t| t.files().0).max());
            let total = self.targets.iter().map(|t| t.files().1).max();
            return (done.unwrap_or(0), total.unwrap_or(0));
        }
        match (&self.job, &self.outbound, &self.sent) {
            (Some(j), ..) => (j.files_done, j.files_total),
            (_, Some(o), _) => (o.files_sent, o.files_total),
            (.., Some(d)) => (d.files, d.files),
            _ => (0, 0),
        }
    }

    /// Bytes in all.
    pub fn bytes(&self) -> u64 {
        if !self.targets.is_empty() {
            // Of the source, not of all the copies.
            return self.targets.iter().map(Self::bytes).max().unwrap_or(0);
        }
        match (&self.job, &self.outbound, &self.sent) {
            (Some(j), ..) => j.bytes_total,
            (_, Some(o), _) => o.bytes_total,
            (.., Some(d)) => d.bytes,
            _ => 0,
        }
    }

    /// Whether it checks files, and copies none.
    pub fn is_check(&self) -> bool {
        self.job.as_ref().is_some_and(crate::model::is_check)
    }

    /// Its name in the table, which says that a check is one.
    pub fn title(&self) -> String {
        if self.is_check() {
            format!("Check: {}", self.name())
        } else {
            self.name()
        }
    }

    /// Its name: the item copied, or the checksum list.
    pub fn name(&self) -> String {
        match &self.job {
            // Something sent here: the row knows its name.
            Some(job) if !job.source.starts_with("drop/") => detail_title(job).0,
            _ => self.row.source.clone(),
        }
    }
}

impl JobsView {
    /// Send draft `id`'s files and folders to `target`, one offer each;
    /// the draft goes once all are on their way, and stays (with why)
    /// when one is not.
    fn send_draft(
        &mut self,
        id: u64,
        sources: Vec<String>,
        target: crate::copy_form::SendTarget,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if sources.is_empty() {
            return;
        }
        if self.panel_draft == Some(id) {
            let values = self.new_copy.read(cx).values().clone();
            self.drafts.set(id, &values);
        }
        let filter = match self.drafts.get(id).map(|d| d.values.filter_of()) {
            Some(Ok(f)) => f,
            Some(Err(errors)) => {
                self.problem = Some(format!(
                    "Couldn't send to {}: {}",
                    target.name,
                    crate::new_copy::errors_text(&errors)
                ));
                cx.notify();
                return;
            }
            None => gannet_api::copy::FilterSpec::default(),
        };
        // Each with its own ticks; what has nothing ticked stays here.
        let picks = self
            .drafts
            .get(id)
            .map(|d| d.values.picks.clone())
            .unwrap_or_default();
        let sources: Vec<_> = sources
            .into_iter()
            .map(|path| {
                let picks = picks.get(&path).cloned().unwrap_or_default();
                (path, picks)
            })
            .filter(|(_, picks)| !picks.none_ticked())
            .collect();
        if sources.is_empty() {
            self.problem = Some(format!(
                "Couldn't send to {}: nothing is ticked in Files & Filters",
                target.name
            ));
            cx.notify();
            return;
        }
        let answers: Vec<_> = sources
            .iter()
            .map(|(path, picks)| {
                self.link
                    .drop_command(crate::agent_link::DropCommand::Send(Box::new(
                        gannet_api::v1::SendDropRequest {
                            path: path.clone(),
                            address: target.address.clone(),
                            fingerprint: target.fingerprint.clone(),
                            filter: filter.with_picks(picks).to_api(),
                        },
                    )))
            })
            .collect();
        self.problem = None;
        let to = target.name.clone();
        cx.spawn_in(window, async move |this, cx| {
            let mut failed = Vec::new();
            for answer in answers {
                if let Err(e) = answer
                    .await
                    .unwrap_or_else(|_| Err("the connection to the agent has ended".into()))
                {
                    failed.push(e);
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                if failed.is_empty() {
                    this.forget_draft(id, window, cx);
                } else {
                    // The same for each file and folder: said once.
                    failed.dedup();
                    this.problem = Some(format!("Couldn't send to {to}: {}", failed.join("; ")));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Copy again what job `id` copied, to a folder picked now.
    pub fn change_target(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.copy_again(id, window, cx);
        if let Some(draft) = self.panel_draft {
            self.browse_draft_dest(draft, true, window, cx);
        }
    }

    /// A draft, set up in the pane: where from and where to side by side,
    /// with an arrow between them, the options below, and Start at the
    /// bottom. The boxes take the height the options leave.
    pub(super) fn draft_pane(&self, card: &Card, width: f32, cx: &Context<'_, Self>) -> AnyElement {
        let between = (width * 0.11).clamp(76., 150.);
        // The characters that fit across one of the two boxes.
        let room = (((width - between) / 2. - 24.) / TILE_CHAR) as usize;
        let id = card.row.id;
        // The draft the form holds: its fields are the form's.
        let bound = self.panel_draft == Some(id);
        let values = if bound {
            self.new_copy.read(cx).values().clone()
        } else {
            card.draft.clone().unwrap_or_default()
        };
        let wrong = bound.then(|| self.new_copy.read(cx).problem()).flatten();
        let side = |head: AnyElement, body: AnyElement| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .child(div().flex_none().h(TILE_HEAD).child(head))
                .child(body)
        };
        v_flex()
            .id("draft-pane")
            .size_full()
            .child(
                v_flex()
                    .id("draft-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .py_1p5()
                    .gap_2()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_h(TILES_MIN)
                            .items_stretch()
                            .child(side(
                                self.source_head(id, &values, cx),
                                self.source_tile(id, &values, room, cx),
                            ))
                            .child(self.way_arrow(id, &values, between, cx))
                            .child(side(
                                self.dest_head(id, &values, cx),
                                self.dest_tile(id, &values, bound, room, cx),
                            )),
                    )
                    .child(self.draft_options(id, &values, cx))
                    .when_some(wrong, |this, why| {
                        this.child(
                            gpui_kit::component::alert::Alert::error("submit-error", why).small(),
                        )
                    }),
            )
            .child(self.draft_foot(card, &values, bound, cx))
            .into_any_element()
    }

    /// The arrow from From to To, with what happens on the way: gray until
    /// both are chosen.
    fn way_arrow(
        &self,
        id: u64,
        values: &FormValues,
        width: f32,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement + use<> {
        let sem = crate::palette::semantic(cx);
        let (from_device, _) = self.tile_devices(id, values);
        let ready = crate::drafts::missing(values).is_none();
        let color = match (ready, from_device, values.send_to.is_some()) {
            (false, ..) => sem.idle,
            (_, true, _) => sem.inbound,
            (_, _, true) => sem.outbound,
            _ => cx.theme().primary,
        };
        let what = match (
            values.send_to.is_some(),
            values.local && values.move_sources,
        ) {
            (true, _) => "Send",
            (_, true) => "Move",
            _ => "Copy",
        };
        v_flex()
            .id(SharedString::from(format!("way-{id}")))
            .test_support()
            .aria_label(what)
            .flex_none()
            .w(px(width))
            .px_3()
            // Beside the boxes, not the line above them.
            .pt(TILE_HEAD)
            .items_center()
            .justify_center()
            .gap_1()
            .child(
                div()
                    .text_color(if ready {
                        cx.theme().foreground
                    } else {
                        cx.theme().muted_foreground
                    })
                    .child(what),
            )
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| {
                        if let Some(path) = arrow(bounds) {
                            let fade = linear_gradient(
                                90.,
                                linear_color_stop(color.opacity(0.12), 0.),
                                linear_color_stop(color, 0.75),
                            );
                            window.paint_path(path, fade);
                        }
                    },
                )
                .w_full()
                .h(px(ARROW_HEIGHT)),
            )
    }

    /// The line at the bottom of From: what is copied, and Files & Filters.
    fn source_foot(&self, id: u64, values: &FormValues, cx: &Context<'_, Self>) -> AnyElement {
        let filters = values.filters_set();
        // One file has nothing to filter; no source, nothing to show.
        let listable = crate::files_dialog::PreviewSource::of(values).is_some();
        let single_file = !listable
            || values.local
                && matches!(values.local_sources.as_slice(),
                    [one] if std::path::Path::new(one).is_file());
        tile_foot(cx)
            .child(
                h_flex().flex_1().min_w_0().overflow_hidden().children(
                    listable
                        .then(|| self.count_line(id, filters > 0, cx))
                        .flatten(),
                ),
            )
            .children(listable.then(|| self.notes_line(id, cx)).flatten())
            .child(
                Button::new(SharedString::from(format!("chip-more-{id}")))
                    .small()
                    .label(if filters == 0 {
                        "Files & Filters…".to_owned()
                    } else {
                        format!("Files & Filters… ({filters})")
                    })
                    .disabled(single_file)
                    .tooltip(match (single_file, values.local) {
                        (true, true) => "Add a folder or several files to choose among them",
                        (true, false) => "Choose a device's folder first",
                        _ => "See the files and choose which to copy",
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_files(id, window, cx);
                    })),
            )
            .into_any_element()
    }

    /// The bottom line of a draft: what is still missing, and Start.
    fn draft_foot(
        &self,
        card: &Card,
        values: &FormValues,
        bound: bool,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let id = card.row.id;
        let missing = crate::drafts::missing(values).or_else(|| {
            self.is_target_gone(id, values)
                .then_some("target can't be reached")
        });
        let moving = values.local && values.move_sources;
        h_flex()
            .flex_none()
            .gap_1p5()
            .px_2()
            .py_1()
            .border_t_1()
            .border_color(theme.border)
            .child(div().flex_1())
            .when_some(missing, |this, why| {
                this.child(
                    div()
                        .id("draft-missing")
                        .test_support()
                        .flex_none()
                        .text_color(theme.muted_foreground)
                        .child(capitalized(why)),
                )
            })
            .when(values.send_to.is_none(), |this| {
                this.child(
                    Button::new(SharedString::from(format!("opt-default-{id}")))
                        .small()
                        .ghost()
                        .label("Save as default")
                        .tooltip(
                            "New transfers start with these options and the exclude \
                             patterns; never sources or target",
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(v) = this.drafts.get(id).map(|d| d.values.clone()) {
                                crate::prefs::update(cx, |p| {
                                    p.defaults = Some(crate::copy_form::Defaults::of(&v));
                                });
                            }
                        })),
                )
            })
            .child(
                Button::new(("draft-delete", id))
                    .small()
                    .label("Delete")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.delete_draft(id, window, cx);
                    })),
            )
            .child(
                Button::new("new-copy-start")
                    .small()
                    .primary()
                    .label(match (values.send_to.is_some(), moving) {
                        (true, _) => "Send",
                        (_, true) => "Start move",
                        _ => "Start",
                    })
                    .loading(bound && self.new_copy.read(cx).is_submitting())
                    .disabled(missing.is_some())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.start_draft(id, window, cx);
                    })),
            )
    }

    /// "Fits, 1.5 TB left after", once all sizes are known.
    fn fits(&self, id: u64, values: &FormValues) -> Option<String> {
        if values.send_to.is_some() {
            return None;
        }
        let page = self.counts.get(&id)?.page.as_ref()?;
        let needs = page.error.is_empty().then_some(page.included_bytes)?;
        let dests = values.dests();
        let mut left = 0;
        for dest in &dests {
            let TargetSpace::There { free, .. } = *self.disk_space.get(*dest)? else {
                return None;
            };
            left = free.checked_sub(needs)?;
        }
        Some(match dests.len() {
            1 => format!("Fits, {} left after", human_bytes(left)),
            _ => "Fits on all".to_owned(),
        })
    }

    /// "From" or "To" with its This PC | Device switch.
    fn side_head(
        &self,
        key: &'static str,
        id: u64,
        device: bool,
        device_blocked: Option<&'static str>,
        cx: &Context<'_, Self>,
    ) -> gpui_kit::Div {
        let target = key == "target";
        h_flex()
            .gap_1()
            .child(
                div()
                    .flex_none()
                    .w(px(36.))
                    .text_color(cx.theme().muted_foreground)
                    .child(if target { "To" } else { "From" }),
            )
            .child(
                crate::ui::choice(
                    SharedString::from(format!("{key}-here-{id}")),
                    "This PC",
                    !device,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_tile_mode(id, target, false, window, cx);
                })),
            )
            .child(
                crate::ui::choice(
                    SharedString::from(format!("{key}-device-{id}")),
                    "Device",
                    device,
                )
                .disabled(device_blocked.is_some() && !device)
                .when_some(device_blocked.filter(|_| !device), |b, why| b.tooltip(why))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_tile_mode(id, target, true, window, cx);
                })),
            )
            .child(div().flex_1())
    }

    /// From: this PC or a device, and what adds files.
    fn source_head(&self, id: u64, values: &FormValues, cx: &Context<'_, Self>) -> AnyElement {
        let (device, dst_device) = self.tile_devices(id, values);
        let blocked = (dst_device && values.send_to.is_some())
            .then_some("Clear the device on the right first: transfers always involve this PC");
        let head = self.side_head("source", id, device, blocked, cx);
        if device {
            let peer = values.get(Field::Peer).trim().to_owned();
            return head
                .when(!peer.is_empty(), |this| {
                    this.child(
                        Button::new(SharedString::from(format!("source-browse-{id}")))
                            .small()
                            .label("Browse…")
                            .tooltip("Pick what to copy from it")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.browse_device(id, window, cx);
                            })),
                    )
                })
                .into_any_element();
        }
        head.child(
            Button::new(SharedString::from(format!("draft-add-{id}")))
                .small()
                .label("Add…")
                .tooltip("Pick files and folders")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.add_to_draft(id, window, cx);
                })),
        )
        .into_any_element()
    }

    /// To: this PC or a device, and what picks a folder.
    fn dest_head(&self, id: u64, values: &FormValues, cx: &Context<'_, Self>) -> AnyElement {
        let (src_device, device) = self.tile_devices(id, values);
        let peer_picked = src_device && !values.get(Field::Peer).trim().is_empty();
        let blocked = peer_picked
            .then_some("Clear the device on the left first: transfers always involve this PC");
        let head = self.side_head("target", id, device, blocked, cx);
        if device {
            return head.into_any_element();
        }
        head.child(
            Button::new(SharedString::from(format!("dest-edit-{id}")))
                .small()
                .ghost()
                .icon(gpui_kit::assets::IconName::Pencil)
                .tooltip(crate::jobs_view::shortcut_hint(
                    match values.dests().len() {
                        0 | 1 => "Type the path, or paste one",
                        _ => "Type the path of the last target, or paste one more",
                    },
                    "V",
                ))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.favorites_open = None;
                    this.edit_dest(id, window, cx);
                })),
        )
        .child(
            Button::new(SharedString::from(format!("dest-favorites-{id}")))
                .small()
                .label("Favorites")
                .when(self.favorites_open == Some(id), |b| b.primary())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_favorites(id, cx);
                })),
        )
        .child(
            Button::new(SharedString::from(format!("dest-browse-{id}")))
                .small()
                .label("Add…")
                .tooltip("Pick a folder to copy to; several get the same files at once")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.browse_draft_dest(id, false, window, cx);
                })),
        )
        .into_any_element()
    }

    /// Switch a tile of draft `id` between this PC and a device. A
    /// transfer always involves this PC: a device on one side sends the
    /// other side back to this PC when nothing was picked there yet.
    fn set_tile_mode(
        &mut self,
        id: u64,
        target: bool,
        device: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.favorites_open = None;
        let modes = self.tile_modes.entry(id).or_default();
        if target {
            modes.1 = device;
            if device {
                modes.0 = false;
            }
        } else {
            modes.0 = device;
            if device {
                modes.1 = false;
            }
        }
        self.edit_draft(id, window, cx, move |d| {
            if target {
                if device {
                    d.local = true;
                } else {
                    d.send_to = None;
                }
            } else {
                d.local = !device;
                if device {
                    d.send_to = None;
                    d.move_sources = false;
                }
            }
        });
    }

    /// Whether the tiles of draft `id` show a device: (source, target).
    fn tile_devices(&self, id: u64, values: &FormValues) -> (bool, bool) {
        let (src, dst) = self.tile_modes.get(&id).copied().unwrap_or_default();
        (src || !values.local, dst || values.send_to.is_some())
    }

    /// The devices to pick from, with why one cannot be picked.
    fn device_choices(&self, target: bool, cx: &App) -> Vec<(DeviceChoice, Option<&'static str>)> {
        let remote = self.remote.read(cx);
        let visible = remote.is_visible();
        remote
            .rows()
            .into_iter()
            // A source must export something to this PC.
            .filter(|r| target || (r.exports_state == 1 && !r.exports.is_empty()))
            .filter_map(|r| {
                let address = r.send_to.clone()?;
                let why = if target && !visible {
                    Some("This PC is not visible: the other PC copies from it")
                } else if target {
                    r.cannot_send
                } else {
                    None
                };
                let detail = if target {
                    if r.trusted {
                        "Trusted · usually takes it at once".to_owned()
                    } else {
                        "Its user is asked to accept".to_owned()
                    }
                } else {
                    format!("Exports {}", r.exports.join(", "))
                };
                Some((
                    DeviceChoice {
                        name: r.name.clone(),
                        address,
                        fingerprint: r.fingerprint.clone(),
                        detail,
                    },
                    why,
                ))
            })
            .collect()
    }

    /// Why devices are missing from a Source tile's list, if any are.
    fn left_out_note(&self, cx: &App) -> Option<String> {
        let rows = self.remote.read(cx).rows();
        let checking = rows
            .iter()
            .filter(|r| r.exports_state == 0 && r.send_to.is_some())
            .count();
        let none = rows
            .iter()
            .filter(|r| r.exports_state == 1 && r.exports.is_empty())
            .count();
        let unreachable = rows
            .iter()
            .filter(|r| r.exports_state == 2 && r.found)
            .count();
        let mut parts = Vec::new();
        if checking > 0 {
            parts.push(format!("asking {checking} more…"));
        }
        if none > 0 {
            parts.push(format!(
                "{none} share{} nothing with this PC (trusted PCs may see more)",
                if none == 1 { "s" } else { "" }
            ));
        }
        if unreachable > 0 {
            parts.push(format!("{unreachable} can't be reached"));
        }
        (!parts.is_empty()).then(|| capitalized(&parts.join(" · ")))
    }

    /// A list of devices inside a tile; picking one calls `pick`.
    fn device_list(
        &self,
        key: &'static str,
        id: u64,
        choices: Vec<(DeviceChoice, Option<&'static str>)>,
        pick: fn(&mut Self, u64, DeviceChoice, &mut Window, &mut Context<'_, Self>),
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        if choices.is_empty() {
            return div()
                .px_2()
                .py_1()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("No devices found. Devices on this network show up here while they are visible.")
                .into_any_element();
        }
        // Many devices: a field narrows them by name.
        let many = choices.len() > MANY_DEVICES;
        let query = self.device_search.read(cx).value().trim().to_lowercase();
        let choices: Vec<_> = choices
            .into_iter()
            .enumerate()
            .filter(|(_, (d, _))| {
                !many || query.is_empty() || d.name.to_lowercase().contains(&query)
            })
            .collect();
        v_flex()
            .gap_0p5()
            .when(many, |this| {
                this.child(
                    div().pb_1().child(
                        gpui_kit::component::input::Input::new(&self.device_search)
                            .id(SharedString::from(format!("{key}-search-{id}")))
                            .small(),
                    ),
                )
            })
            .children(choices.into_iter().map(|(ix, (d, why))| {
                let choice = d.clone();
                h_flex()
                    .id(SharedString::from(format!("{key}-pick-{id}-{ix}")))
                    .test_support()
                    .aria_label(d.name.clone())
                    .gap_2()
                    .px_2()
                    .py_1()
                    .when(why.is_none(), |this| {
                        this.cursor_pointer()
                            .hover(|s| s.bg(theme.list_hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                pick(this, id, choice.clone(), window, cx);
                            }))
                    })
                    .when(why.is_some(), |this| this.opacity(0.5))
                    .child(crate::ui::online_dot(true, cx))
                    .child(
                        div()
                            .flex_none()
                            .max_w_1_2()
                            .truncate()
                            .child(d.name.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(why.map_or(d.detail.clone(), str::to_owned)),
                    )
            }))
            .into_any_element()
    }

    /// A new draft that starts with a device to pick: as the target
    /// (`send`), or as the source.
    pub fn new_device_draft(
        &mut self,
        send: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.new_draft(FormValues::default(), window, cx);
        if let Some(id) = self.panel_draft {
            self.set_tile_mode(id, send, true, window, cx);
        }
    }

    /// Make the device at `address` the source of draft `id`.
    pub(super) fn copy_from_device(
        &mut self,
        id: u64,
        address: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let known = self
            .device_choices(false, cx)
            .into_iter()
            .map(|(d, _)| d)
            .find(|d| d.address == address);
        match known {
            Some(d) => self.pick_source_device(id, d, window, cx),
            None => {
                let address = address.to_owned();
                self.edit_draft(id, window, cx, move |v| {
                    v.local = false;
                    v.set(Field::Peer, address);
                });
            }
        }
    }

    fn pick_source_device(
        &mut self,
        id: u64,
        d: DeviceChoice,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.edit_draft(id, window, cx, move |v| {
            v.local = false;
            v.send_to = None;
            v.move_sources = false;
            v.set_peer(d.address, d.fingerprint);
            v.set(Field::Export, "");
            v.set(Field::SubPath, "");
        });
        self.browse_device(id, window, cx);
    }

    fn pick_target_device(
        &mut self,
        id: u64,
        d: DeviceChoice,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.edit_draft(id, window, cx, move |v| {
            v.local = true;
            v.send_to = Some(crate::copy_form::SendTarget {
                name: d.name,
                address: d.address,
                fingerprint: d.fingerprint,
            });
        });
    }

    /// What is copied: files and folders on this PC (added, dropped, taken
    /// out), or an export of a device.
    fn source_tile(
        &self,
        id: u64,
        values: &FormValues,
        room: usize,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let (src_device, _) = self.tile_devices(id, values);
        let frame = tile_frame(("from-tile", id), cx).when(src_device, |t| {
            t.border_color(crate::palette::semantic(cx).inbound.opacity(0.5))
        });
        let foot = self.source_foot(id, values, cx);
        if !src_device {
            let rows = self.source_rows(&values.local_sources);
            let more = rows.len().saturating_sub(MANY_SOURCES);
            let list = tile_list(("from-list", id))
                .children(
                    (rows.iter().take(MANY_SOURCES).enumerate()).map(|(ix, row)| {
                        let gone = row.paths.clone();
                        self.source_row(id, ix, row, room, cx, move |v| {
                            v.local_sources.retain(|p| !gone.contains(p));
                        })
                    }),
                )
                .when(more > 0, |this| {
                    let more = crate::model::thousands(more as u64);
                    this.child(tile_hint(format!("and {more} more"), cx))
                })
                .child(tile_hint("Drop files or folders here", cx));
            return frame
                // Files and folders dropped here are added.
                .drag_over::<gpui_kit::ExternalPaths>(|style, _, _, cx| {
                    style
                        .border_color(cx.theme().primary)
                        .bg(cx.theme().primary.opacity(0.06))
                })
                .on_drop(
                    cx.listener(move |this, paths: &gpui_kit::ExternalPaths, window, cx| {
                        cx.stop_propagation();
                        this.files_over = false;
                        this.tile_modes.entry(id).or_default().0 = false;
                        this.add_sources(id, paths.paths(), window, cx);
                    }),
                )
                .child(list)
                .child(foot)
                .into_any_element();
        }
        frame
            .child(self.source_device(id, values, room, cx))
            .child(foot)
            .into_any_element()
    }

    /// A row of what is copied; `take_out` changes the draft when its button
    /// is clicked.
    fn source_row(
        &self,
        id: u64,
        ix: usize,
        row: &SourceRow,
        room: usize,
        cx: &Context<'_, Self>,
        take_out: impl Fn(&mut FormValues) + 'static,
    ) -> AnyElement {
        let theme = cx.theme();
        // Beside the name, the frames and the button.
        let beside =
            row.name.chars().count() + row.frames.as_ref().map_or(0, |f| f.chars().count() + 2);
        let left = room.saturating_sub(beside + 8);
        h_flex()
            .id(SharedString::from(format!("from-{id}-{ix}")))
            .test_support()
            .aria_label(row.name.clone())
            .h(TILE_ROW)
            .flex_none()
            .pl_2()
            .pr_1()
            .gap_2()
            .child(
                div()
                    .flex_none()
                    .max_w_1_2()
                    .truncate()
                    .child(row.name.clone()),
            )
            .children(row.frames.clone().map(|frames| {
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(theme.link)
                    .child(frames)
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(crate::model::fit_path(&row.parent, left)),
            )
            .child(
                Button::new(SharedString::from(format!("draft-{id}-source-{ix}")))
                    .xsmall()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Take it out")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.edit_draft(id, window, cx, &take_out);
                    })),
            )
            .into_any_element()
    }

    /// The rows for `sources`, made anew only when those changed.
    fn source_rows(&self, sources: &[String]) -> Rc<Vec<SourceRow>> {
        let mut last = self.source_rows.borrow_mut();
        if last.0 != sources {
            *last = (sources.to_vec(), Rc::new(source_rows(sources)));
        }
        last.1.clone()
    }

    /// A device to copy from, and what was picked there.
    fn source_device(
        &self,
        id: u64,
        values: &FormValues,
        room: usize,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let tile = tile_list(("from-list", id));
        let peer = values.get(Field::Peer).trim().to_owned();
        if peer.is_empty() {
            return tile
                .child(self.device_list(
                    "source",
                    id,
                    self.device_choices(false, cx),
                    Self::pick_source_device,
                    cx,
                ))
                .children(self.left_out_note(cx).map(|note| {
                    div()
                        .px_2()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(note)
                }))
                .into_any_element();
        }
        let known = (self.remote.read(cx).sources().into_iter()).find(|d| d.address == peer);
        let device_line = h_flex()
            .h(TILE_ROW)
            .flex_none()
            .pl_2()
            .pr_1()
            .gap_1p5()
            .child(crate::ui::online_dot(known.is_some(), cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(known.map_or(peer, |d| d.name)),
            )
            .child(
                Button::new(("from-other", id))
                    .xsmall()
                    .ghost()
                    .label("Another device")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.edit_draft(id, window, cx, |v| {
                            v.set(Field::Peer, "");
                            v.set(Field::Export, "");
                            v.set(Field::SubPath, "");
                        });
                    })),
            );
        let export = values.get(Field::Export).trim();
        if export.is_empty() {
            return tile
                .child(device_line)
                .child(tile_hint("Browse… picks what to copy from it", cx))
                .into_any_element();
        }
        let sub = values.get(Field::SubPath).trim().trim_matches('/');
        let folder = if sub.is_empty() {
            export.to_owned()
        } else {
            format!("{export}/{sub}")
        };
        let items = values.remote_items();
        let paths: Vec<String> = match &items {
            Some(items) => items.iter().map(|i| format!("{folder}/{i}")).collect(),
            None => vec![folder.clone()],
        };
        let rows = self.source_rows(&paths);
        let more = rows.len().saturating_sub(MANY_SOURCES);
        let inside = folder.len() + 1;
        let whole = items.is_none();
        tile.child(device_line)
            .children(
                (rows.iter().take(MANY_SOURCES).enumerate()).map(|(ix, row)| {
                    let paths = row.paths.clone();
                    self.source_row(id, ix, row, room, cx, move |v| {
                        let gone = if whole {
                            HashSet::new()
                        } else {
                            paths.iter().map(|p| p[inside..].to_owned()).collect()
                        };
                        v.drop_items(&gone);
                    })
                }),
            )
            .when(more > 0, |this| {
                let more = crate::model::thousands(more as u64);
                this.child(tile_hint(format!("and {more} more"), cx))
            })
            .into_any_element()
    }

    /// Where it goes: a folder on this PC (a favorite, browsed, pasted with
    /// Ctrl+V, dropped, or typed), or a device to send to.
    fn dest_tile(
        &self,
        id: u64,
        values: &FormValues,
        bound: bool,
        room: usize,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (_, dst_device) = self.tile_devices(id, values);
        let list = tile_list(("to-list", id));
        let frame = tile_frame(("to-tile", id), cx).when(dst_device, |t| {
            t.border_color(crate::palette::semantic(cx).outbound.opacity(0.5))
        });
        if dst_device {
            let list = match &values.send_to {
                Some(target) => list
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(crate::ui::online_dot(true, cx))
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(target.name.clone()),
                            ),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        "Lands in its receive folder, or its user picks one when \
                                 accepting.",
                    ))
                    .children(self.reachability_banner(cx))
                    .child(
                        Button::new(("dest-other", id))
                            .xsmall()
                            .ghost()
                            .label("Another device")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.edit_draft(id, window, cx, |v| v.send_to = None);
                            })),
                    ),
                None => list
                    .children(self.reachability_banner(cx))
                    .child(self.device_list(
                        "target",
                        id,
                        self.device_choices(true, cx),
                        Self::pick_target_device,
                        cx,
                    )),
            };
            return frame.child(list).into_any_element();
        }
        let dests = values.dests();
        let choosing = self.favorites_open == Some(id);
        let editing = bound && self.editing_dest == Some(id);
        let rows = if choosing {
            self.favorite_rows(id, values, room, cx)
        } else if dests.is_empty() {
            vec![
                tile_hint(
                    "Choose a folder with Favorites or Add…, drop one here, or paste its path. \
                     Several folders get the same files at once.",
                    cx,
                )
                .into_any_element(),
            ]
        } else {
            let several = dests.len() > 1;
            let problems = match several {
                true => self.target_problems(id, values),
                false => Vec::new(),
            };
            let row = |(ix, dest): (usize, &&str)| {
                let star = SharedString::from(format!("star-{id}-{ix}"));
                let problem = problems.iter().find(|(d, _)| d == dest);
                let gone = (*dest).to_owned();
                self.place_row(dest, room, star, false, problem.map(|(_, p)| p), cx)
                    .id(SharedString::from(format!("dest-{id}-{ix}")))
                    .test_support()
                    .aria_label((*dest).to_owned())
                    .child(
                        Button::new(SharedString::from(format!("dest-remove-{id}-{ix}")))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Close)
                            .tooltip("Take this target out")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.edit_draft(id, window, cx, |v| v.remove_dest(&gone));
                            })),
                    )
                    .into_any_element()
            };
            dests.iter().enumerate().map(row).collect()
        };
        let foot = (!choosing)
            .then(|| self.target_foot(id, values, cx))
            .flatten();
        frame
            // Folders dropped here are targets.
            .drag_over::<gpui_kit::ExternalPaths>(|style, paths, _, cx| {
                if paths.paths().iter().all(|p| p.is_dir()) {
                    style
                        .border_color(cx.theme().primary)
                        .bg(cx.theme().primary.opacity(0.06))
                } else {
                    style.border_color(crate::palette::semantic(cx).failed)
                }
            })
            .on_drop(
                cx.listener(move |this, paths: &gpui_kit::ExternalPaths, window, cx| {
                    cx.stop_propagation();
                    this.files_over = false;
                    let paths = paths.paths();
                    if paths.iter().all(|p| p.is_dir()) {
                        let text = |p: &std::path::PathBuf| p.to_string_lossy().into_owned();
                        let folders: Vec<String> = paths.iter().map(text).collect();
                        this.add_targets(id, &folders, window, cx);
                    } else {
                        this.problem =
                            Some("Files can't be a target: drop only folders there.".into());
                        cx.notify();
                    }
                }),
            )
            .child(
                list.when(editing, |this| {
                    this.child(
                        div().px_1().pb_1().child(
                            gpui_kit::component::input::Input::new(
                                self.new_copy.read(cx).input(Field::Dest),
                            )
                            .id(crate::new_copy::field_id(Field::Dest))
                            .small(),
                        ),
                    )
                })
                .children(rows),
            )
            .children(foot)
            .into_any_element()
    }

    /// A folder with its free space, in color if that is a problem, and its
    /// star.
    fn place_row(
        &self,
        place: &str,
        room: usize,
        star: SharedString,
        selected: bool,
        problem: Option<&TargetProblem>,
        cx: &Context<'_, Self>,
    ) -> gpui_kit::Div {
        let theme = cx.theme();
        let on_accent = selected.then_some(theme.primary_foreground);
        let sem = crate::palette::semantic(cx);
        let space = on_accent.or(problem.map(|p| match p {
            TargetProblem::Gone(_) => sem.failed,
            TargetProblem::Full { .. } => sem.attention,
        }));
        let starred = crate::favorites::current(cx).contains(place);
        let to = place.to_owned();
        h_flex()
            .h(TILE_ROW)
            .flex_none()
            .pl_2()
            .pr_1()
            .gap_2()
            .when_some(on_accent, |this, c| {
                this.bg(theme.list_active).text_color(c)
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(crate::model::fit_path(place, room.saturating_sub(20))),
            )
            .children(
                self.space_line(place, cx)
                    .map(|line| line.when_some(space, |this, c| this.text_color(c))),
            )
            // A path being typed is no folder yet.
            .when(std::path::Path::new(place).is_absolute(), |this| {
                this.child(
                    Button::new(star)
                        .xsmall()
                        .ghost()
                        .icon(
                            Icon::new(if starred {
                                IconName::StarFill
                            } else {
                                IconName::Star
                            })
                            .when(starred, |i| {
                                i.text_color(on_accent.unwrap_or(theme.primary))
                            }),
                        )
                        .tooltip(if starred {
                            "Remove from favorites"
                        } else {
                            "Add to favorites"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle_favorite(&to, cx);
                        })),
                )
            })
    }

    /// The favorites, to pick the target of draft `id` from with a click, or
    /// several with their ticks.
    fn favorite_rows(
        &self,
        id: u64,
        values: &FormValues,
        room: usize,
        cx: &Context<'_, Self>,
    ) -> Vec<AnyElement> {
        let theme = cx.theme();
        let places = crate::favorites::current(cx).places();
        if places.is_empty() {
            let text = "No favorites yet. Choose a target folder, then click the star beside it.";
            return vec![tile_hint(text, cx).into_any_element()];
        }
        let row = |(ix, place): (usize, &String)| {
            let to = place.clone();
            let whole = SharedString::from(place.clone());
            let selected = values.has_dest(place);
            let several = values.dests().len() > 1;
            let gone = self.disk_space.get(place) == Some(&TargetSpace::Gone);
            let tick = {
                let to = place.clone();
                gpui_kit::component::checkbox::Checkbox::new(SharedString::from(format!(
                    "favorite-tick-{ix}"
                )))
                .checked(selected)
                .disabled(gone && !selected)
                .tooltip(match (gone, selected) {
                    (true, false) => "It is not connected",
                    (_, true) => "Don't copy to it",
                    (false, false) => "Copy to it as well",
                })
                .on_click(cx.listener(move |this, _: &bool, window, cx| {
                    cx.stop_propagation();
                    this.toggle_target(id, &to, window, cx);
                }))
            };
            h_flex()
                .flex_none()
                .pl_2()
                .when(selected, |this| this.bg(theme.list_active))
                .child(tick)
                .child(
                    self.place_row(
                        place,
                        room.saturating_sub(4),
                        SharedString::from(format!("favorite-star-{ix}")),
                        selected,
                        None,
                        cx,
                    )
                    .flex_1()
                    .min_w_0()
                    .id(SharedString::from(format!("favorite-{ix}")))
                    .test_support()
                    .aria_label(place.clone())
                    .cursor_pointer()
                    .focusable()
                    .tab_stop(true)
                    .when(!selected, |this| {
                        this.focus_visible(|s| s.bg(theme.list_hover))
                            .hover(|s| s.bg(theme.list_hover))
                    })
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(whole.clone()).build(window, cx)
                    })
                    // One target: this one instead. Several: one more, or one less.
                    .on_click(cx.listener(move |this, _, window, cx| match several {
                        false => this.set_target_folder(id, to.clone(), window, cx),
                        true if gone && !selected => {}
                        true => this.toggle_target(id, &to, window, cx),
                    })),
                )
                .into_any_element()
        };
        places.iter().enumerate().map(row).collect()
    }

    /// Show the favorites in draft `id`'s To, or its target again.
    fn toggle_favorites(&mut self, id: u64, cx: &mut Context<'_, Self>) {
        self.editing_dest = None;
        self.favorites_open = (self.favorites_open != Some(id)).then_some(id);
        self.ask_disk_space(cx);
        cx.notify();
    }

    /// Show the target again instead of the favorites; whether they were
    /// shown.
    pub(super) fn close_favorites(&mut self, cx: &mut Context<'_, Self>) -> bool {
        let shown = self.detail_open && self.favorites_shown();
        if shown {
            self.favorites_open = None;
            cx.notify();
        }
        shown
    }

    /// Whether the draft in the pane shows the favorites.
    pub fn favorites_shown(&self) -> bool {
        self.favorites_open.is_some() && self.favorites_open == self.panel_draft
    }

    /// Give `place` a star, or take it away.
    pub fn toggle_favorite(&mut self, place: &str, cx: &mut Context<'_, Self>) {
        if let Err(e) = crate::favorites::toggle(cx, place) {
            self.problem = Some(e);
        }
        cx.notify();
    }

    /// Sending needs this PC reachable (the other PC copies from it): say
    /// so, with the fix, when it is not.
    fn reachability_banner(&self, cx: &Context<'_, Self>) -> Option<AnyElement> {
        let remote = self.remote.read(cx);
        let attention = crate::palette::semantic(cx).attention;
        let (text, button): (&str, AnyElement) = if !remote.is_visible() {
            (
                "This PC isn't visible, so the other PC can't copy from it.",
                Button::new("reach-visible")
                    .xsmall()
                    .outline()
                    .label("Make visible")
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.remote
                            .update(cx, |r, cx| r.set_visible(true, window, cx));
                    }))
                    .into_any_element(),
            )
        } else if remote.is_loopback_only() {
            (
                "This PC only listens to itself (127.0.0.1), so other PCs can't copy from it.",
                Button::new("reach-settings")
                    .xsmall()
                    .outline()
                    .label("Network settings…")
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        crate::settings_view::open_network(&this.settings, window, cx);
                    }))
                    .into_any_element(),
            )
        } else {
            // Finding this PC is no matter here: it asks the other one.
            let blocks = remote.firewall().is_some_and(|c| c.listening);
            let notice = (blocks)
                .then(|| remote.firewall_notice("reach-firewall", &self.remote.downgrade(), cx))
                .flatten()?;
            return Some(
                div()
                    .id("reach-banner")
                    .test_support()
                    .p_2()
                    .bg(attention.opacity(0.1))
                    .child(notice)
                    .into_any_element(),
            );
        };
        Some(
            h_flex()
                .id("reach-banner")
                .test_support()
                .flex_wrap()
                .gap_2()
                .p_2()
                .bg(attention.opacity(0.1))
                .child(
                    // Next to the button where both fit, above it where not.
                    div()
                        .flex_1()
                        .min_w(gpui_kit::rems(11.))
                        .text_xs()
                        .text_color(attention)
                        .child(text),
                )
                .child(button)
                .into_any_element(),
        )
    }

    /// Free space where `dest` is, once the agent told.
    fn space_line(&self, dest: &str, cx: &Context<'_, Self>) -> Option<gpui_kit::Div> {
        let (text, low) = match *self.disk_space.get(dest)? {
            TargetSpace::There { free, total, .. } => (
                format!("{} free", human_bytes(free)),
                total > 0 && free < total / 20,
            ),
            TargetSpace::Gone => ("not connected".to_owned(), false),
        };
        Some(
            div()
                .flex_none()
                .text_color(if low {
                    crate::palette::semantic(cx).attention
                } else {
                    cx.theme().muted_foreground
                })
                .child(text),
        )
    }

    /// What stands in the way of copying draft `id` to its targets, as far
    /// as the agent told: what can't be reached first.
    fn target_problems(&self, id: u64, values: &FormValues) -> Vec<(String, TargetProblem)> {
        if values.send_to.is_some() {
            return Vec::new();
        }
        let needs = (self.counts.get(&id))
            .and_then(|c| c.page.as_ref())
            .map(|p| p.included_bytes);
        let mut problems = Vec::new();
        let mut on_disk: HashMap<String, u64> = HashMap::new();
        for dest in values.dests() {
            // Targets on one disk need the room several times.
            let targets = (crate::model::disk_of(dest)).map_or(1, |disk| {
                let n = on_disk.entry(disk).or_default();
                *n += 1;
                *n
            });
            let problem = match (self.disk_space.get(dest), needs) {
                (Some(TargetSpace::Gone), _) => TargetProblem::Gone(place_of(dest)),
                (Some(&TargetSpace::There { free, .. }), Some(needs))
                    if needs.saturating_mul(targets) > free =>
                {
                    TargetProblem::Full {
                        needs: needs.saturating_mul(targets),
                        free,
                    }
                }
                _ => continue,
            };
            problems.push((dest.to_owned(), problem));
        }
        problems.sort_by_key(|(_, p)| matches!(p, TargetProblem::Full { .. }));
        problems
    }

    /// Whether a target of draft `id` can't be reached now.
    fn is_target_gone(&self, id: u64, values: &FormValues) -> bool {
        let problems = self.target_problems(id, values);
        matches!(problems.first(), Some((_, TargetProblem::Gone(_))))
    }

    /// The line at the bottom of To: what is wrong with a folder, or else
    /// where the files will be and whether they fit.
    fn target_foot(
        &self,
        id: u64,
        values: &FormValues,
        cx: &Context<'_, Self>,
    ) -> Option<AnyElement> {
        let sem = crate::palette::semantic(cx);
        let several = values.dests().len() > 1;
        let note = |key: &str, color: gpui_kit::Hsla, icon: IconName, text: String| {
            tile_foot(cx)
                .id(SharedString::from(format!("{key}-{id}")))
                .test_support()
                .aria_label(text.clone())
                .text_color(color)
                .child(Icon::new(icon).xsmall().flex_none())
                .child(div().flex_1().min_w_0().child(text))
        };
        if let Some((dest, problem)) = self.target_problems(id, values).into_iter().next() {
            let (color, text) = match problem {
                TargetProblem::Gone(place) => (
                    sem.failed,
                    match several {
                        true => format!("{place} can't be reached. Connect it, or take it out."),
                        false => format!(
                            "{place} can't be reached. Connect it, or choose another folder."
                        ),
                    },
                ),
                TargetProblem::Full { needs, free } => {
                    let (needs, free) = (human_bytes(needs), human_bytes(free));
                    let text = match several {
                        true => format!(
                            "May not fit in {}: {needs} to copy, {free} free.",
                            crate::model::short_path(&dest)
                        ),
                        false => format!("May not fit: {needs} to copy, {free} free."),
                    };
                    (sem.attention, text)
                }
            };
            let icon = IconName::TriangleAlert;
            return Some(note("target-problem", color, icon, text).into_any_element());
        }
        let same_disk = shared_disk(&values.dests()).map(|disk| {
            note(
                "target-same-disk",
                cx.theme().muted_foreground,
                IconName::Info,
                format!("Several targets are on one disk ({disk}): slower, and no second backup."),
            )
        });
        let landing = crate::drafts::landing(values)?;
        let new = matches!(
            self.disk_space.get(values.get(Field::Dest).trim()),
            Some(TargetSpace::There {
                new_folder: true,
                ..
            })
        ) && !several;
        let landing = match new {
            true => format!("{landing} · new folder"),
            false => landing,
        };
        Some(
            v_flex()
                .flex_none()
                .children(same_disk)
                .child(
                    tile_foot(cx)
                        .child(
                            div()
                                .id(SharedString::from(format!("target-landing-{id}")))
                                .test_support()
                                .aria_label(landing.clone())
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(landing),
                        )
                        .children(self.fits(id, values).map(|text| {
                            div()
                                .flex_none()
                                .text_color(cx.theme().muted_foreground)
                                .child(text)
                        })),
                )
                .into_any_element(),
        )
    }

    /// Make `path` the only target of draft `id`, unless it is inside what
    /// it copies.
    pub fn set_target_folder(
        &mut self,
        id: u64,
        path: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.may_be_target(id, &path, cx) {
            self.favorites_open = None;
            self.edit_targets(id, window, cx, |d| d.set_dest(&path));
        }
    }

    /// Copy draft `id` to `folders` as well.
    pub fn add_targets(
        &mut self,
        id: u64,
        folders: &[String],
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if folders.iter().all(|f| self.may_be_target(id, f, cx)) {
            self.favorites_open = None;
            self.edit_targets(id, window, cx, |d| {
                folders.iter().for_each(|f| d.add_dest(f));
            });
        }
    }

    /// Copy draft `id` to `place` as well, or no longer.
    fn toggle_target(
        &mut self,
        id: u64,
        place: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.may_be_target(id, place, cx) {
            self.edit_targets(id, window, cx, |d| match d.has_dest(place) {
                true => d.remove_dest(place),
                false => d.add_dest(place),
            });
        }
    }

    /// Whether `path` is outside of what draft `id` copies; says so if not.
    fn may_be_target(&mut self, id: u64, path: &str, cx: &mut Context<'_, Self>) -> bool {
        let inside = self.drafts.get(id).is_some_and(|d| {
            d.values.local
                && d.values
                    .local_sources
                    .iter()
                    .any(|s| std::path::Path::new(path).starts_with(s))
        });
        if inside {
            self.problem = Some("The target can't be inside what is copied.".into());
            cx.notify();
        }
        !inside
    }

    /// Change the folders draft `id` copies to: it no longer sends.
    fn edit_targets(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
        f: impl FnOnce(&mut FormValues),
    ) {
        self.tile_modes.entry(id).or_default().1 = false;
        self.edit_draft(id, window, cx, |d| {
            d.send_to = None;
            f(d);
        });
        self.ask_disk_space(cx);
    }

    /// Type the last target's path of draft `id`: its field shows, focused.
    fn edit_dest(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.open_detail(id, window, cx);
        self.editing_dest = Some(id);
        let input = self.new_copy.read(cx).input(Field::Dest).clone();
        input.update(cx, |i, cx| i.focus(window, cx));
        cx.notify();
    }

    /// The options, a line each: Copy or Move, what to do with files already
    /// there, the checks and what to keep.
    fn draft_options(&self, id: u64, values: &FormValues, cx: &Context<'_, Self>) -> AnyElement {
        let dim = cx.theme().muted_foreground;
        if values.send_to.is_some() {
            return div()
                .text_color(dim)
                .child(
                    "The other PC copies it with its own settings and checks every file \
                     against this PC's hash.",
                )
                .into_any_element();
        }
        let line = |label: &'static str| {
            h_flex()
                .min_h(px(24.))
                .gap_x_4()
                .gap_y_1()
                .flex_wrap()
                .child(div().flex_none().w(px(84.)).text_color(dim).child(label))
        };
        let local = values.local;
        let moving = values.move_sources;
        let kind = line("Files")
            .child(
                Radio::new(SharedString::from(format!("opt-copy-{id}")))
                    .label("Copy")
                    .checked(!moving)
                    .on_click(cx.listener(move |this, _: &bool, window, cx| {
                        this.edit_draft(id, window, cx, |d| d.move_sources = false);
                    })),
            )
            .child(
                Radio::new(SharedString::from(format!("opt-move-{id}")))
                    .label("Move")
                    .checked(moving)
                    .disabled(!local)
                    .tooltip(if local {
                        match values.dests().len() {
                            0 | 1 => "Delete each original once its copy is verified",
                            _ => "Delete the originals once every target has a verified copy",
                        }
                    } else {
                        "Move works for files on this PC"
                    })
                    .on_click(cx.listener(move |this, _: &bool, window, cx| {
                        // Moving deletes originals: read every copy back first.
                        this.edit_draft(id, window, cx, |d| {
                            d.move_sources = true;
                            d.verify = true;
                        });
                    })),
            );
        let policy = values.on_conflict;
        let policies = line("If files exist").children(crate::copy_form::POLICIES.into_iter().map(
            |(p, t)| {
                let radio = Radio::new(SharedString::from(format!("opt-policy-{}-{id}", p.name())))
                    .label(t)
                    .checked(p == policy)
                    .tooltip(crate::copy_form::policy_help(p))
                    .on_click(cx.listener(move |this, _: &bool, window, cx| {
                        this.edit_draft(id, window, cx, move |d| d.on_conflict = p);
                    }));
                // It replaces what is there: said in color once chosen.
                let replaces = p == gannet_api::copy::ConflictPolicy::Overwrite && p == policy;
                div()
                    .when(replaces, |this| {
                        this.text_color(crate::palette::semantic(cx).failed)
                    })
                    .child(radio)
            },
        ));
        let hash_matters = !matches!(
            policy,
            gannet_api::copy::ConflictPolicy::Overwrite | gannet_api::copy::ConflictPolicy::Skip
        );
        let check = |key: &'static str,
                     text: &'static str,
                     on: bool,
                     enabled: bool,
                     set: fn(&mut FormValues, bool)| {
            gpui_kit::component::checkbox::Checkbox::new(SharedString::from(format!(
                "opt-{key}-{id}"
            )))
            .label(text)
            .tooltip(crate::copy_form::option_help(key))
            .checked(on)
            .disabled(!enabled)
            .on_click(cx.listener(move |this, checked: &bool, window, cx| {
                let on = *checked;
                this.edit_draft(id, window, cx, move |d| set(d, on));
            }))
        };
        let checks = line("Options")
            .child(check(
                "verify",
                "Read back",
                values.verify,
                true,
                |d, on| {
                    d.verify = on;
                },
            ))
            .child(check(
                "hash",
                "Compare by contents",
                values.compare_hash,
                hash_matters,
                |d, on| d.compare_hash = on,
            ))
            .child(check(
                "created",
                "Keep created time",
                values.keep_created,
                true,
                |d, on| d.keep_created = on,
            ))
            .child(check(
                "attributes",
                "Keep attributes",
                values.keep_attributes,
                true,
                |d, on| d.keep_attributes = on,
            ))
            .child(check(
                "resume",
                "Auto-resume",
                !values.no_auto_resume,
                true,
                |d, on| d.no_auto_resume = !on,
            ))
            .child(check(
                "checksums",
                "Save checksums when done",
                values.save_checksums,
                true,
                |d, on| d.save_checksums = on,
            ));
        v_flex()
            .child(kind)
            .child(policies)
            .child(checks)
            .into_any_element()
    }

    /// Files & Filters for draft `id` (copying files on this PC).
    pub fn open_files(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.panel_draft == Some(id) {
            let values = self.new_copy.read(cx).values().clone();
            self.drafts.set(id, &values);
        }
        let Some(draft) = self.drafts.get(id).cloned() else {
            return;
        };
        let name = crate::drafts::row(&draft).source;
        let weak = cx.entity().downgrade();
        let on_apply: crate::files_dialog::OnApply = std::rc::Rc::new(move |chosen, window, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.edit_draft(id, window, cx, move |v| {
                    v.take_filters(&chosen);
                });
            });
        });
        let dialog =
            crate::files_dialog::open(self.link.clone(), name, draft.values, on_apply, window, cx);
        self.files_dialog = Some(dialog);
    }

    /// The Files & Filters dialog last opened.
    pub fn files_dialog(&self) -> Option<&gpui_kit::Entity<crate::files_dialog::FilesDialog>> {
        self.files_dialog.as_ref()
    }

    /// What draft `id` copies, as counted so far: "1,240 files · 5.2 GB",
    /// or "1,240 → 980 files" when `filtered`; or why they
    /// can't be.
    fn count_line(&self, id: u64, filtered: bool, cx: &App) -> Option<AnyElement> {
        let page = self.counts.get(&id)?.page.as_ref()?;
        let line = div()
            .id(SharedString::from(format!("draft-count-{id}")))
            .test_support()
            .min_w_0()
            .truncate();
        if !page.error.is_empty() {
            let why = SharedString::from(page.error.clone());
            return Some(
                line.text_color(crate::palette::semantic(cx).failed)
                    .child("Couldn't look inside")
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(why.clone()).build(window, cx)
                    })
                    .into_any_element(),
            );
        }
        let more = if page.complete { "" } else { "+" };
        // What was picked in a device's folder is all there is to it.
        let text = if page.included == page.files || !filtered {
            let files = match more {
                "" => crate::model::files_text(page.included),
                _ => format!("{}+ files", crate::model::thousands(page.included)),
            };
            let what =
                crate::model::with_empty_folders(files, page.included, page.included_empty_folders);
            format!("{what} \u{b7} {}", human_bytes(page.included_bytes))
        } else {
            format!(
                "{}{more} \u{2192} {} \u{b7} {}",
                crate::model::thousands(page.files),
                crate::model::with_empty_folders(
                    crate::model::files_text(page.included),
                    // With none of the files, "0 files" has to be said.
                    page.files,
                    page.included_empty_folders,
                ),
                human_bytes(page.included_bytes)
            )
        };
        Some(line.child(text).into_any_element())
    }

    /// What to know about a draft's source before it starts: entries that
    /// can't be copied. Files & Filters lists them.
    fn notes_line(&self, id: u64, cx: &App) -> Option<AnyElement> {
        let page = self.counts.get(&id)?.page.as_ref()?;
        let text = crate::model::source_notes_text(page)?;
        let lines = SharedString::from(crate::model::source_notes_lines(page, 8));
        Some(
            div()
                .id(SharedString::from(format!("draft-notes-{id}")))
                .test_support()
                .flex_none()
                .text_color(crate::palette::semantic(cx).attention)
                .child(text)
                .tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(lines.clone()).build(window, cx)
                })
                .into_any_element(),
        )
    }

    /// Count what each draft copying files on this PC takes, again when its
    /// sources or filters change; while the agent lists, ask again.
    pub(super) fn ask_counts(&mut self, cx: &mut Context<'_, Self>) {
        let now = std::time::Instant::now();
        let mut wanted = Vec::new();
        for d in self.drafts.list() {
            let v = &d.values;
            let Some(source) = crate::files_dialog::PreviewSource::of(v) else {
                continue;
            };
            let Ok(filter) = v.filter_of() else {
                continue;
            };
            let filter = filter.to_api();
            let picks = v.source_picks();
            let key = format!("{source:?}|{filter:?}|{picks:?}");
            let ask = match self.counts.get(&d.id) {
                None => true,
                Some(c) if c.key != key => true,
                Some(c) => {
                    !c.asking
                        && c.page.as_ref().is_some_and(|p| !p.complete)
                        && now.duration_since(c.asked) > std::time::Duration::from_millis(600)
                }
            };
            if ask {
                wanted.push((d.id, key, source, filter, picks));
            }
        }
        let ids: std::collections::HashSet<u64> = self.drafts.list().iter().map(|d| d.id).collect();
        self.counts.retain(|id, _| ids.contains(id));
        for (id, key, sources, filter, picks) in wanted {
            let changed = self.counts.get(&id).is_none_or(|c| c.key != key);
            let entry = self.counts.entry(id).or_insert_with(|| DraftCount {
                key: key.clone(),
                page: None,
                asking: false,
                asked: now,
            });
            if changed {
                entry.key = key.clone();
            }
            entry.asking = true;
            entry.asked = now;
            let answer = self.link.preview(sources.request(filter, &picks, 0, 0, 1));
            cx.spawn(async move |this, cx| {
                let result = answer.await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(c) = this.counts.get_mut(&id)
                        && c.key == key
                    {
                        c.asking = false;
                        if let Ok(Ok(page)) = result {
                            c.page = Some(page);
                        }
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    /// Change draft `id` with `f`; the form, if it holds the draft, follows.
    pub fn edit_draft(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
        f: impl FnOnce(&mut FormValues),
    ) {
        if self.panel_draft == Some(id) {
            // The form holds the latest values of the draft it shows.
            let values = self.new_copy.read(cx).values().clone();
            self.drafts.set(id, &values);
        }
        let Some(mut values) = self.drafts.get(id).map(|d| d.values.clone()) else {
            return;
        };
        f(&mut values);
        self.problem = None;
        self.drafts.set(id, &values);
        if self.panel_draft == Some(id) {
            self.new_copy
                .update(cx, |form, cx| form.load(values, window, cx));
        }
        self.seen_revision = None;
        self.refresh(cx);
    }

    /// Pick files and folders to add to draft `id`.
    fn add_to_draft(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        // Beside what was added last.
        let beside = (self.drafts.get(id))
            .and_then(|d| d.values.local_sources.last())
            .and_then(|p| std::path::Path::new(p).parent())
            .map_or(String::new(), |p| p.to_string_lossy().into_owned());
        // A transfer copies from one PC: the others are offered while
        // nothing of this one is in it, and it isn't sent to one.
        let open = (self.drafts.get(id))
            .is_some_and(|d| d.values.local_sources.is_empty() && d.values.send_to.is_none());
        self.pick_sources(id, Ask::sources().starting(&beside), open, window, cx);
    }

    /// Pick what draft `id` copies from its device.
    fn browse_device(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(v) = self.drafts.get(id).map(|d| d.values.clone()) else {
            return;
        };
        let address = v.get(Field::Peer).trim().to_owned();
        let known = (self.remote.read(cx).sources().into_iter()).find(|d| d.address == address);
        let mut root = v.get(Field::Export).trim().to_owned();
        if let (true, Some([one])) = (root.is_empty(), known.as_ref().map(|d| &d.exports[..])) {
            // One export: straight into it.
            root.clone_from(one);
        }
        let there = There {
            fingerprint: match &known {
                Some(d) => d.fingerprint.clone(),
                None => v.peer_device.clone(),
            },
            device: known.map_or_else(|| address.clone(), |d| d.name),
            address,
            root,
            path: (v.get(Field::SubPath).trim().trim_matches('/')).to_owned(),
        };
        self.pick_sources(id, Ask::from_device(there), true, window, cx);
    }

    fn pick_sources(
        &mut self,
        id: u64,
        ask: Ask,
        devices: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let others = devices.then(|| Others {
            link: self.link.clone(),
            remote: self.remote.clone(),
        });
        let this = cx.weak_entity();
        picker::show(ask, others, window, cx, move |picked, window, cx| {
            let _ = this.update(cx, |this, cx| match picked {
                Picked::Here(paths) => {
                    this.tile_modes.entry(id).or_default().0 = false;
                    this.add_sources(id, &paths, window, cx);
                }
                Picked::There(there, taken) => {
                    this.edit_draft(id, window, cx, |v| v.take_from(&there, taken));
                }
            });
        });
    }

    /// Add `paths` to what draft `id` copies, each once.
    fn add_sources(
        &mut self,
        id: u64,
        paths: &[std::path::PathBuf],
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.edit_draft(id, window, cx, |v| {
            v.local = true;
            let mut there: HashSet<String> = v.local_sources.iter().cloned().collect();
            for p in paths {
                let p = p.to_string_lossy().into_owned();
                if there.insert(p.clone()) {
                    v.local_sources.push(p);
                }
            }
        });
    }

    /// Pick a folder to copy draft `id` into, as well or `instead`.
    fn browse_draft_dest(
        &mut self,
        id: u64,
        instead: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let dest = if self.panel_draft == Some(id) {
            (self.new_copy.read(cx).values().get(Field::Dest)).to_owned()
        } else {
            String::new()
        };
        let ask = Ask::folder("Copy to", "Copy here", "Copy to")
            .starting(&dest)
            .remembering(Remember::To);
        let this = cx.weak_entity();
        picker::open(ask, window, cx, move |paths, window, cx| {
            let Some(dest) = paths.into_iter().next() else {
                return;
            };
            let dest = dest.to_string_lossy().into_owned();
            let _ = this.update(cx, |this, cx| match instead {
                true => this.set_target_folder(id, dest, window, cx),
                false => this.add_targets(id, &[dest], window, cx),
            });
        });
    }

    /// Start draft `id`. It gives way to its job; if the form finds
    /// something to fix, the pane says what.
    pub fn start_draft(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        let values = if self.panel_draft == Some(id) {
            Some(self.new_copy.read(cx).values().clone())
        } else {
            self.drafts.get(id).map(|d| d.values.clone())
        };
        // It would fail at once: the pane says what is wrong.
        if let Some(v) = &values
            && self.is_target_gone(id, v)
        {
            self.open_detail(id, window, cx);
            return;
        }
        if let Some(v) = &values
            && let Some(target) = v.send_to.clone()
        {
            self.send_draft(id, v.local_sources.clone(), target, window, cx);
            return;
        }
        // One of several that is too full: go on without it, once asked.
        if let Some(v) = &values
            && v.dests().len() > 1
        {
            let problems = self.target_problems(id, v);
            if !problems.is_empty() {
                self.ask_to_wait(id, v, &problems, window, cx);
                return;
            }
        }
        self.submit_draft(id, Vec::new(), window, cx);
    }

    /// Ask whether to start draft `id` with those of its targets that have
    /// room, and with the others once they have.
    fn ask_to_wait(
        &mut self,
        id: u64,
        values: &FormValues,
        full: &[(String, TargetProblem)],
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        use gpui_kit::component::WindowExt as _;
        let dests = values.dests();
        let waits: Vec<u64> = (dests.iter())
            .map(|d| {
                let problem = full.iter().find(|(f, _)| f == d);
                problem.map_or(0, |(_, p)| match p {
                    TargetProblem::Full { needs, .. } => *needs,
                    TargetProblem::Gone(_) => 0,
                })
            })
            .collect();
        let (title, rest) = match full {
            all if all.len() == dests.len() => (
                "Start once there is room?".to_owned(),
                "Nothing is copied to a target before it has room for all.",
            ),
            [(one, _)] => (
                format!("Start without {}?", crate::model::short_path(one)),
                "It is left out until there is room; the other targets start now.",
            ),
            many => (
                format!("Start without {} of the targets?", many.len()),
                "They are left out until there is room; the other targets start now.",
            ),
        };
        let lines: Vec<String> = (full.iter())
            .filter_map(|(dest, p)| match p {
                TargetProblem::Full { needs, free } => Some(format!(
                    "{}: {} to copy, {} free.",
                    crate::model::short_path(dest),
                    human_bytes(*needs),
                    human_bytes(*free)
                )),
                TargetProblem::Gone(_) => None,
            })
            .collect();
        let text = format!("{} {rest}", lines.join(" "));
        let this = cx.weak_entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (this, waits) = (this.clone(), waits.clone());
            alert
                .title(title.clone())
                .description(text.clone())
                .ok_text("Start")
                .cancel_text("Cancel")
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    let waits = waits.clone();
                    let _ = this.update(cx, |this, cx| this.submit_draft(id, waits, window, cx));
                    true
                })
        });
    }

    fn submit_draft(
        &mut self,
        id: u64,
        wait_for_free: Vec<u64>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.select(id, window, cx);
        self.starting = Some(id);
        self.new_copy.update(cx, |form, cx| {
            form.submit_waiting(wait_for_free, window, cx);
        });
        // Refused before it reached the agent.
        if !self.new_copy.read(cx).is_submitting() && self.panel_draft == Some(id) {
            self.starting = None;
        }
    }
}

/// When a finished card ended, at the right of its line.
pub(super) fn ended_time(
    card: &Card,
    cx: &App,
) -> Option<impl IntoElement + gpui_kit::Styled + use<>> {
    let secs = i64::try_from(card.when?).ok()?;
    Some(
        div()
            .id(SharedString::from(format!("ended-{}", card.row.id)))
            .test_support()
            .flex_none()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(crate::model::local_time(secs.checked_mul(1_000_000_000)?)),
    )
}

/// What stands in the way of a copy to a target folder.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TargetProblem {
    /// Its drive or share is not there: "Drive Q:".
    Gone(String),
    /// More to copy than there is room for. Files already there may need
    /// none, so it can still be started.
    Full { needs: u64, free: u64 },
}

/// The part of `path` that is connected or not: its drive or share.
fn place_of(path: &str) -> String {
    if let Some(share) = path.strip_prefix(r"\\") {
        let mut parts = share.split('\\').filter(|p| !p.is_empty());
        let server = parts.next().unwrap_or_default();
        return match parts.next() {
            Some(name) => format!(r"\\{server}\{name}"),
            None => format!(r"\\{server}"),
        };
    }
    match path.split_once(':') {
        Some((drive, _)) if drive.len() == 1 => format!("Drive {}:", drive.to_uppercase()),
        _ => "This folder".to_owned(),
    }
}

/// A disk that two of `dests` are on.
fn shared_disk(dests: &[&str]) -> Option<String> {
    let mut seen = HashSet::new();
    let mut disks = dests.iter().filter_map(|d| crate::model::disk_of(d));
    disks.find(|disk| !seen.insert(disk.to_lowercase()))
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// The height of a row in a From or To box.
const TILE_ROW: gpui_kit::Pixels = px(24.);

/// The width of a character there, on the generous side.
const TILE_CHAR: f32 = 7.4;

/// The line above a From or To box.
const TILE_HEAD: gpui_kit::Pixels = px(24.);

/// The least height of From and To, their lines above included; what is
/// left in the pane is theirs too.
const TILES_MIN: gpui_kit::Pixels = px(152.);

/// The height of the arrow between them.
const ARROW_HEIGHT: f32 = 36.;

/// An arrow across `bounds`, pointing right.
fn arrow(bounds: gpui_kit::Bounds<gpui_kit::Pixels>) -> Option<gpui_kit::Path> {
    let (left, right) = (bounds.left(), bounds.right());
    let (top, bottom, middle) = (bounds.top(), bounds.bottom(), bounds.center().y);
    let shaft = bounds.size.height * 0.19;
    let neck = right - bounds.size.height * 0.62;
    let mut path = PathBuilder::fill();
    path.add_polygon(
        &[
            point(left, middle - shaft),
            point(neck, middle - shaft),
            point(neck, top),
            point(right, middle),
            point(neck, bottom),
            point(neck, middle + shaft),
            point(left, middle + shaft),
        ],
        true,
    );
    path.build().ok()
}

/// The box below From or To: a list, and maybe a line at its bottom.
fn tile_frame(
    id: (&'static str, u64),
    cx: &App,
) -> impl IntoElement
+ gpui_kit::StatefulInteractiveElement
+ gpui_kit::ParentElement
+ gpui_kit::Styled
+ use<> {
    v_flex()
        .id(id)
        .test_support()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .border_1()
        .border_color(cx.theme().border)
        .bg(crate::palette::semantic(cx).track)
}

/// The list in a From or To box: it alone scrolls.
fn tile_list(id: (&'static str, u64)) -> gpui_kit::Stateful<gpui_kit::Div> {
    v_flex()
        .id(id)
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .py_1()
}

/// The line at the bottom of a From or To box.
fn tile_foot(cx: &App) -> gpui_kit::Div {
    h_flex()
        .flex_none()
        .min_h(px(32.))
        .gap_2()
        .pl_2()
        .pr_1()
        .py_0p5()
        .border_t_1()
        .border_color(cx.theme().border)
}

/// What can be done in a From or To box.
fn tile_hint(text: impl Into<SharedString>, cx: &App) -> impl IntoElement {
    div()
        .px_2()
        .py_1()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the other PC fetched decides whether its copy was sent, not all
    /// that is in the folder.
    #[test]
    fn a_copy_of_a_part_of_a_folder_counts_as_sent() {
        let card = |known, (files_total, bytes_total), (files_sent, bytes_sent)| {
            let o = Outbound {
                files_total,
                bytes_total,
                files_sent,
                bytes_sent,
                wanted_known: known,
                ..Default::default()
            };
            let row = outbound_card(&o, true).row;
            (row.state, row.percent)
        };
        assert_eq!(card(true, (3, 300), (3, 300)), ("Sent", 100.0));
        // The other PC had it all already.
        assert_eq!(card(true, (0, 0), (0, 0)), ("Sent", 100.0));
        assert_eq!(card(true, (4, 400), (1, 100)), ("Ended", 25.0));
        // All was sent, but the other PC could not use it.
        let failed = Outbound {
            wanted_known: true,
            end: CopyEnd::CopyFailed as i32,
            ..Default::default()
        };
        assert_eq!(outbound_card(&failed, true).row.state, "Failed there");
        // Gone before anything was counted.
        assert_eq!(card(false, (0, 0), (0, 0)), ("Ended", 0.0));
    }
}
