//! What a row of the transfers table is about (a job, a draft, something
//! sent or offered, another PC's copy from this one), and setting up a
//! draft in the pane below.

use std::collections::HashSet;
use std::rc::Rc;

use gannet_api::v1::{DropState, JobStatus, Outbound, SentDrop};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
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
use crate::model::{JobRow, Pace, RowStatus, SpeedGraph, detail_title, human_bytes};
use crate::picker::{self, Ask, Remember};
use crate::source_rows::{SourceRow, source_rows};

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
}

/// A device a tile can pick.
#[derive(Debug, Clone)]
struct DeviceChoice {
    name: String,
    address: String,
    fingerprint: String,
    detail: String,
    exports: Vec<String>,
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

/// Browsing a device's export in a Source tile: the folder shown and
/// what is in it.
#[derive(Debug, Clone, Default)]
pub struct TileBrowse {
    pub loading: bool,
    pub folders: Vec<String>,
    pub files: usize,
    pub error: Option<String>,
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

/// A card for another PC copying from this one; `ended` once it is no
/// longer listed.
pub fn outbound_card(o: &Outbound, ended: bool) -> Card {
    let done = o.bytes_total > 0 && o.bytes_sent >= o.bytes_total && o.files_sent >= o.files_total;
    let (status, word) = match (ended, o.stopped, done) {
        (false, true, _) => (RowStatus::Cancelling, "Stopping"),
        (false, false, _) => (RowStatus::Running, "Sending"),
        (true, _, true) => (RowStatus::Done, "Sent"),
        (true, true, false) => (RowStatus::Cancelled, "Stopped"),
        (true, false, false) => (RowStatus::Interrupted, "Ended"),
    };
    let percent = if o.bytes_total == 0 {
        0.0
    } else {
        (o.bytes_sent as f64 * 100.0 / o.bytes_total as f64).min(100.0) as f32
    };
    let who = if o.device_name.is_empty() {
        o.address.clone()
    } else {
        o.device_name.clone()
    };
    let what = format!(
        "{} of {} files · {} of {}",
        crate::model::thousands(o.files_sent),
        crate::model::thousands(o.files_total),
        human_bytes(o.bytes_sent),
        human_bytes(o.bytes_total)
    );
    let item = if o.path.is_empty() {
        o.export.clone()
    } else {
        o.path.rsplit('/').next().unwrap_or(&o.path).to_owned()
    };
    let row = JobRow {
        reading_back: false,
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
        show_bar: true,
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
    }
}

/// A card for an offer from another PC, waiting for this PC's answer.
pub fn offer_card(o: &crate::remote_view::OfferCard) -> Card {
    let row = JobRow {
        reading_back: false,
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
    }
}

impl Card {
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
        match &self.draft {
            Some(_) if self.row.dest.is_empty() => self.row.dest_short.clone(),
            Some(v) if v.send_to.is_some() => self.row.dest_short.clone(),
            _ => self.row.dest.clone(),
        }
    }

    /// Files done, and in all.
    pub fn files(&self) -> (u64, u64) {
        match (&self.job, &self.outbound, &self.sent) {
            (Some(j), ..) => (j.files_done, j.files_total),
            (_, Some(o), _) => (o.files_sent, o.files_total),
            (.., Some(d)) => (d.files, d.files),
            _ => (0, 0),
        }
    }

    /// Bytes in all.
    pub fn bytes(&self) -> u64 {
        match (&self.job, &self.outbound, &self.sent) {
            (Some(j), ..) => j.bytes_total,
            (_, Some(o), _) => o.bytes_total,
            (.., Some(d)) => d.bytes,
            _ => 0,
        }
    }

    /// Its name: the item copied.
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
            self.browse_draft_dest(draft, window, cx);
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
            _ => cx.theme().drag_border,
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
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .children(listable.then(|| self.count_line(id)).flatten()),
            )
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
            matches!(
                self.target_problem(id, values),
                Some(TargetProblem::Gone(_))
            )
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

    /// "Fits, 1.5 TB left after", once both sizes are known.
    fn fits(&self, id: u64, values: &FormValues) -> Option<String> {
        if values.send_to.is_some() {
            return None;
        }
        let needs = self.counts.get(&id)?.page.as_ref()?.included_bytes;
        let TargetSpace::There { free, .. } =
            *self.disk_space.get(values.get(Field::Dest).trim())?
        else {
            return None;
        };
        let left = free.checked_sub(needs)?;
        Some(format!("Fits, {} left after", human_bytes(left)))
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
            return head.into_any_element();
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
                    "Type the path, or paste one",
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
                .selected(self.favorites_open == Some(id))
                .when(self.favorites_open == Some(id), |b| b.primary())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_favorites(id, cx);
                })),
        )
        .child(
            Button::new(SharedString::from(format!("dest-browse-{id}")))
                .small()
                .label("Browse…")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.browse_draft_dest(id, window, cx);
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
                        exports: r.exports.clone(),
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

    /// Show what is in `export`/`sub` of the device at `peer` in draft
    /// `id`'s Source tile.
    fn browse_tile(
        &mut self,
        id: u64,
        peer: String,
        export: String,
        sub: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let (e, p) = (export.clone(), sub.clone());
        self.edit_draft(id, window, cx, move |v| {
            v.local = false;
            v.set(Field::Export, e);
            v.set(Field::SubPath, p);
        });
        self.load_tile(id, peer, export, sub, cx);
    }

    /// Ask what is in `export`/`sub` at `peer` for draft `id`'s Source tile.
    fn load_tile(
        &mut self,
        id: u64,
        peer: String,
        export: String,
        sub: String,
        cx: &mut Context<'_, Self>,
    ) {
        self.tile_browse.insert(
            id,
            TileBrowse {
                loading: true,
                ..Default::default()
            },
        );
        let answer = self.link.peer_dir(peer, export, sub);
        cx.spawn(async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
            let _ = this.update(cx, |this, cx| {
                let browse = match result {
                    Ok(dir) => TileBrowse {
                        loading: false,
                        folders: dir
                            .entries
                            .iter()
                            .filter(|e| e.dir)
                            .map(|e| e.name.clone())
                            .collect(),
                        files: dir.entries.iter().filter(|e| !e.dir).count(),
                        error: None,
                    },
                    Err(e) => TileBrowse {
                        loading: false,
                        error: Some(e),
                        ..Default::default()
                    },
                };
                this.tile_browse.insert(id, browse);
                cx.notify();
            });
        })
        .detach();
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
        let address = d.address.clone();
        let first = d.exports.first().cloned();
        self.edit_draft(id, window, cx, move |v| {
            v.local = false;
            v.send_to = None;
            v.move_sources = false;
            v.set(Field::Peer, address);
            v.set(Field::Export, "");
            v.set(Field::SubPath, "");
        });
        // One export: straight into it.
        if d.exports.len() == 1
            && let Some(export) = first
        {
            self.browse_tile(id, d.address, export, String::new(), window, cx);
        }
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
        let theme = cx.theme();
        let (src_device, _) = self.tile_devices(id, values);
        let frame = tile_frame(("from-tile", id), cx).when(src_device, |t| {
            t.border_color(crate::palette::semantic(cx).inbound.opacity(0.5))
        });
        let foot = self.source_foot(id, values, cx);
        if !src_device {
            let rows = self.source_rows(&values.local_sources);
            let more = rows.len().saturating_sub(MANY_SOURCES);
            let list = tile_list(("from-list", id))
                .children(rows.iter().take(MANY_SOURCES).enumerate().map(|(ix, row)| {
                    let name = row.name.clone();
                    // Beside the name, the frames and the button.
                    let beside = name.chars().count()
                        + row.frames.as_ref().map_or(0, |f| f.chars().count() + 2);
                    let left = room.saturating_sub(beside + 8);
                    let gone = row.paths.clone();
                    h_flex()
                        .h(TILE_ROW)
                        .flex_none()
                        .pl_2()
                        .pr_1()
                        .gap_2()
                        .child(div().flex_none().max_w_1_2().truncate().child(name))
                        .children(row.frames.clone().map(|frames| {
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(theme.drag_border)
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
                                    let gone = gone.clone();
                                    this.edit_draft(id, window, cx, move |v| {
                                        v.local_sources.retain(|p| !gone.contains(p));
                                    });
                                })),
                        )
                }))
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
            .child(self.source_device(id, values, cx))
            .child(foot)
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

    /// A device's export: picked and browsed right in From.
    fn source_device(&self, id: u64, values: &FormValues, cx: &Context<'_, Self>) -> AnyElement {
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
        let choice = self
            .device_choices(false, cx)
            .into_iter()
            .map(|(d, _)| d)
            .find(|d| d.address == peer);
        let name = choice.as_ref().map_or(peer.clone(), |d| d.name.clone());
        let exports = choice.map(|d| d.exports).unwrap_or_default();
        let export = values.get(Field::Export).trim().to_owned();
        let sub = values
            .get(Field::SubPath)
            .trim()
            .trim_matches('/')
            .to_owned();
        let device_line = h_flex()
            .px_2()
            .gap_1p5()
            .child(crate::ui::online_dot(true, cx))
            .child(div().flex_1().text_sm().truncate().child(name))
            .child(
                Button::new(("from-other", id))
                    .xsmall()
                    .ghost()
                    .label("Another device")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.tile_browse.remove(&id);
                        this.edit_draft(id, window, cx, |v| {
                            v.set(Field::Peer, "");
                            v.set(Field::Export, "");
                            v.set(Field::SubPath, "");
                        });
                    })),
            );
        if export.is_empty() {
            // Its exports to choose from.
            return tile
                .child(device_line)
                .child(
                    v_flex()
                        .gap_0p5()
                        .children(exports.into_iter().enumerate().map(|(ix, name)| {
                            let (p, n) = (peer.clone(), name.clone());
                            h_flex()
                                .id(SharedString::from(format!("export-{id}-{ix}")))
                                .test_support()
                                .aria_label(name.clone())
                                .gap_2()
                                .px_2()
                                .py_1()
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.list_hover))
                                .child(Icon::new(IconName::Folder).small())
                                .child(div().text_sm().child(name))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.browse_tile(
                                        id,
                                        p.clone(),
                                        n.clone(),
                                        String::new(),
                                        window,
                                        cx,
                                    );
                                }))
                        })),
                )
                .into_any_element();
        }
        // Inside an export: where we are, its folders, and Up.
        let browse = self.tile_browse.get(&id).cloned().unwrap_or_default();
        let mut crumbs = vec![export.clone()];
        crumbs.extend(sub.split('/').filter(|p| !p.is_empty()).map(str::to_owned));
        let up = {
            let (p, e, s) = (peer.clone(), export.clone(), sub.clone());
            move |this: &mut Self, window: &mut Window, cx: &mut Context<'_, Self>| match s
                .rsplit_once('/')
            {
                Some((parent, _)) => {
                    this.browse_tile(id, p.clone(), e.clone(), parent.to_owned(), window, cx)
                }
                None if !s.is_empty() => {
                    this.browse_tile(id, p.clone(), e.clone(), String::new(), window, cx)
                }
                None => {
                    this.tile_browse.remove(&id);
                    this.edit_draft(id, window, cx, |v| v.set(Field::Export, ""));
                }
            }
        };
        tile.child(device_line)
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new(SharedString::from(format!("browse-up-{id}")))
                            .xsmall()
                            .ghost()
                            .icon(IconName::ArrowUp)
                            .tooltip("Up one folder")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                up(this, window, cx);
                            })),
                    )
                    .child(
                        div()
                            .id(("browse-path", id))
                            .test_support()
                            .min_w_0()
                            .truncate()
                            .text_base()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(crumbs.join(" › ")),
                    ),
            )
            .child(match (&browse.error, browse.loading) {
                (Some(e), _) => div()
                    .text_xs()
                    .text_color(crate::palette::semantic(cx).failed)
                    .child(format!("Couldn't look inside: {e}"))
                    .into_any_element(),
                (None, true) => div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Looking…")
                    .into_any_element(),
                (None, false) => v_flex()
                    .id(("browse-folders", id))
                    .max_h(px(160.))
                    .overflow_y_scroll()
                    .gap_0p5()
                    .children(browse.folders.iter().enumerate().map(|(ix, f)| {
                        let (p, e) = (peer.clone(), export.clone());
                        let deeper = if sub.is_empty() {
                            f.clone()
                        } else {
                            format!("{sub}/{f}")
                        };
                        h_flex()
                            .id(SharedString::from(format!("folder-{id}-{ix}")))
                            .test_support()
                            .aria_label(f.clone())
                            .gap_2()
                            .px_2()
                            .py_0p5()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.list_hover))
                            .child(Icon::new(IconName::Folder).small())
                            .child(div().text_sm().truncate().child(f.clone()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.browse_tile(
                                    id,
                                    p.clone(),
                                    e.clone(),
                                    deeper.clone(),
                                    window,
                                    cx,
                                );
                            }))
                    }))
                    .child(
                        div()
                            .px_2()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(match (browse.folders.len(), browse.files) {
                                (0, 0) => "Empty".to_owned(),
                                (_, 0) => "This folder is copied, with all in it".to_owned(),
                                (_, n) => format!(
                                    "{n} file{} here · this folder is copied, with all in it",
                                    if n == 1 { "" } else { "s" }
                                ),
                            }),
                    )
                    .into_any_element(),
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
        let dest = values.get(Field::Dest).trim().to_owned();
        let choosing = self.favorites_open == Some(id);
        let editing = bound && self.editing_dest == Some(id);
        let rows = if choosing {
            self.favorite_rows(id, &dest, room, cx)
        } else if dest.is_empty() {
            vec![
                tile_hint(
                    "Choose a folder with Favorites or Browse…, drop one here, or paste its path",
                    cx,
                )
                .into_any_element(),
            ]
        } else {
            vec![
                self.place_row(&dest, room, SharedString::from(format!("star-{id}")), cx)
                    .id(SharedString::from(format!("dest-{id}")))
                    .test_support()
                    .into_any_element(),
            ]
        };
        let foot = (!choosing)
            .then(|| self.target_foot(id, values, cx))
            .flatten();
        frame
            // One folder dropped here is the target.
            .drag_over::<gpui_kit::ExternalPaths>(|style, paths, _, cx| {
                let one_folder = matches!(paths.paths(), [p] if p.is_dir());
                if one_folder {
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
                    match paths.paths() {
                        [p] if p.is_dir() => {
                            let p = p.to_string_lossy().into_owned();
                            this.set_target_folder(id, p, window, cx);
                        }
                        _ => {
                            this.problem =
                                Some("Target takes one folder: drop a single folder there.".into());
                            cx.notify();
                        }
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

    /// A folder with its free space and its star.
    fn place_row(
        &self,
        place: &str,
        room: usize,
        star: SharedString,
        cx: &Context<'_, Self>,
    ) -> gpui_kit::Div {
        let starred = crate::favorites::current(cx).contains(place);
        let to = place.to_owned();
        h_flex()
            .h(TILE_ROW)
            .flex_none()
            .pl_2()
            .pr_1()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(crate::model::fit_path(place, room.saturating_sub(20))),
            )
            .children(self.space_line(place, cx))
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
                            .when(starred, |i| i.text_color(cx.theme().primary)),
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

    /// The favorites, to pick the target of draft `id` from with a click.
    fn favorite_rows(
        &self,
        id: u64,
        dest: &str,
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
            self.place_row(
                place,
                room,
                SharedString::from(format!("favorite-star-{ix}")),
                cx,
            )
            .id(SharedString::from(format!("favorite-{ix}")))
            .test_support()
            .aria_label(place.clone())
            .cursor_pointer()
            .focusable()
            .tab_stop(true)
            .focus_visible(|s| s.bg(theme.list_hover))
            .hover(|s| s.bg(theme.list_hover))
            .when(crate::favorites::same_place(place, dest), |this| {
                this.bg(theme.list_active)
            })
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(whole.clone()).build(window, cx)
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.set_target_folder(id, to.clone(), window, cx);
            }))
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
            return None;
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
    fn space_line(&self, dest: &str, cx: &Context<'_, Self>) -> Option<impl IntoElement + use<>> {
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

    /// What stands in the way of copying draft `id` to its target, as far as
    /// the agent told.
    fn target_problem(&self, id: u64, values: &FormValues) -> Option<TargetProblem> {
        if values.send_to.is_some() {
            return None;
        }
        let dest = values.get(Field::Dest).trim();
        match *self.disk_space.get(dest)? {
            TargetSpace::Gone => Some(TargetProblem::Gone(place_of(dest))),
            TargetSpace::There { free, .. } => {
                let page = self.counts.get(&id)?.page.as_ref()?;
                (page.included_bytes > free).then_some(TargetProblem::Full {
                    needs: page.included_bytes,
                    free,
                })
            }
        }
    }

    /// The line at the bottom of To: what is wrong with the folder, or else
    /// where the files will be and whether they fit.
    fn target_foot(
        &self,
        id: u64,
        values: &FormValues,
        cx: &Context<'_, Self>,
    ) -> Option<AnyElement> {
        if let Some(problem) = self.target_problem(id, values) {
            let sem = crate::palette::semantic(cx);
            let (color, text) = match problem {
                TargetProblem::Gone(place) => (
                    sem.failed,
                    format!("{place} can't be reached. Connect it, or choose another folder."),
                ),
                TargetProblem::Full { needs, free } => (
                    sem.attention,
                    format!(
                        "May not fit: {} to copy, {} free.",
                        human_bytes(needs),
                        human_bytes(free)
                    ),
                ),
            };
            return Some(
                tile_foot(cx)
                    .id(SharedString::from(format!("target-problem-{id}")))
                    .test_support()
                    .aria_label(text.clone())
                    .text_color(color)
                    .child(Icon::new(IconName::TriangleAlert).xsmall().flex_none())
                    .child(div().flex_1().min_w_0().child(text))
                    .into_any_element(),
            );
        }
        let landing = crate::drafts::landing(values)?;
        let new = matches!(
            self.disk_space.get(values.get(Field::Dest).trim()),
            Some(TargetSpace::There {
                new_folder: true,
                ..
            })
        );
        Some(
            tile_foot(cx)
                .child(
                    div()
                        .id(SharedString::from(format!("target-landing-{id}")))
                        .test_support()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(if new {
                            format!("{landing} · new folder")
                        } else {
                            landing
                        }),
                )
                .children(self.fits(id, values).map(|text| {
                    div()
                        .flex_none()
                        .text_color(cx.theme().muted_foreground)
                        .child(text)
                }))
                .into_any_element(),
        )
    }

    /// Make `path` the target folder of draft `id`, unless it is inside
    /// what it copies.
    pub fn set_target_folder(
        &mut self,
        id: u64,
        path: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let inside = self.drafts.get(id).is_some_and(|d| {
            d.values.local
                && d.values
                    .local_sources
                    .iter()
                    .any(|s| std::path::Path::new(&path).starts_with(s))
        });
        if inside {
            self.problem = Some("The target can't be inside what is copied.".into());
            cx.notify();
            return;
        }
        self.favorites_open = None;
        self.tile_modes.entry(id).or_default().1 = false;
        self.edit_draft(id, window, cx, move |d| {
            d.send_to = None;
            d.set(Field::Dest, path);
        });
    }

    /// Type the target path of draft `id`: its field shows, focused.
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
                        "Delete each original once its copy is verified"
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
    /// or "1,240 → 980 files" with filters.
    fn count_line(&self, id: u64) -> Option<AnyElement> {
        let page = self.counts.get(&id)?.page.as_ref()?;
        let more = if page.complete { "" } else { "+" };
        let text = if page.included == page.files {
            format!(
                "{} \u{b7} {}",
                match more {
                    "" => crate::model::files_text(page.files),
                    _ => format!("{}+ files", crate::model::thousands(page.files)),
                },
                human_bytes(page.bytes)
            )
        } else {
            format!(
                "{}{more} \u{2192} {} \u{b7} {}",
                crate::model::thousands(page.files),
                crate::model::files_text(page.included),
                human_bytes(page.included_bytes)
            )
        };
        Some(
            div()
                .id(SharedString::from(format!("draft-count-{id}")))
                .test_support()
                .flex_none()
                .child(text)
                .into_any_element(),
        )
    }

    /// Count what each draft copying files on this PC takes, again when its
    /// sources or filters change; while the agent lists, ask again.
    pub(super) fn ask_counts(&mut self, cx: &mut Context<'_, Self>) {
        // A device's folder kept in a draft (from an earlier run): its
        // Source tile shows what is in it.
        let unbrowsed: Vec<(u64, String, String, String)> = self
            .drafts
            .list()
            .iter()
            .filter(|d| !d.values.local && !self.tile_browse.contains_key(&d.id))
            .filter_map(|d| {
                let v = &d.values;
                let (peer, export) = (v.get(Field::Peer).trim(), v.get(Field::Export).trim());
                (!peer.is_empty() && !export.is_empty()).then(|| {
                    (
                        d.id,
                        peer.to_owned(),
                        export.to_owned(),
                        v.get(Field::SubPath).trim().trim_matches('/').to_owned(),
                    )
                })
            })
            .collect();
        for (id, peer, export, sub) in unbrowsed {
            self.load_tile(id, peer, export, sub, cx);
        }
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
        let ask = Ask::sources().starting(&beside);
        let this = cx.weak_entity();
        picker::open(ask, window, cx, move |paths, window, cx| {
            let _ = this.update(cx, |this, cx| this.add_sources(id, &paths, window, cx));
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

    /// Pick a folder to copy draft `id` into.
    fn browse_draft_dest(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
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
            let _ = this.update(cx, |this, cx| {
                this.favorites_open = None;
                this.edit_draft(id, window, cx, |v| {
                    v.set(Field::Dest, dest.to_string_lossy().into_owned());
                });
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
            && matches!(self.target_problem(id, v), Some(TargetProblem::Gone(_)))
        {
            self.open_detail(id, window, cx);
            return;
        }
        if let Some(v) = values
            && let Some(target) = v.send_to.clone()
        {
            self.send_draft(id, v.local_sources, target, window, cx);
            return;
        }
        self.select(id, window, cx);
        self.starting = Some(id);
        self.new_copy.update(cx, |form, cx| form.submit(window, cx));
        // Refused before it reached the agent.
        if !self.new_copy.read(cx).is_submitting() && self.panel_draft == Some(id) {
            self.starting = None;
        }
    }
}

/// When a finished card ended, at the right of its line.
pub(super) fn ended_time(card: &Card, cx: &App) -> Option<impl IntoElement + use<>> {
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
