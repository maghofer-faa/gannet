//! The job list as cards: one card per job (or draft), laid out for its
//! state. A running copy shows its speed over the last minute and the
//! files in flight; a draft is set up in its card; a job that needs a
//! decision offers the decisions; ended jobs keep to one line.

use gannet_api::v1::{ConflictPolicy, DropState, JobStatus, Outbound, SentDrop};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem},
    progress::Progress,
    spinner::Spinner,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, PathPromptOptions, SharedString, StatefulInteractiveElement as _,
    Styled as _, TestSupportExt as _, WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};

use super::JobsView;
use crate::agent_link::{AgentLink, TargetSpace};
use crate::copy_form::{Field, FormValues};
use crate::model::{JobRow, Pace, RowStatus, detail_title, human_bytes, source_location};

/// What one card shows: the row's words, and what only a card uses (the
/// job itself, its recent speed, a draft's values).
#[derive(Debug, Clone)]
pub struct Card {
    /// When it ended (or was sent), in Unix seconds, once it has.
    pub when: Option<u64>,
    pub row: JobRow,
    pub job: Option<JobStatus>,
    pub pace: Option<Pace>,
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
        draft: None,
        sent: Some(d.clone()),
        outbound: None,
        ended: false,
        offer: None,
    }
}

impl Card {
    /// The card's name: the item copied.
    fn name(&self) -> String {
        match &self.job {
            // Something sent here: the row knows its name.
            Some(job) if !job.source.starts_with("drop/") => detail_title(job).0,
            _ => self.row.source.clone(),
        }
    }
}

/// Files in flight named on a running card; the rest are counted.
const CURRENT_SHOWN: usize = 2;

impl JobsView {
    /// The cards, in a scrolling column.
    pub(super) fn render_cards(&self, cx: &Context<'_, Self>) -> impl IntoElement {
        v_flex()
            .id("job-list")
            .test_support()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.list_scroll)
            .px_4()
            .pt_1()
            .pb_4()
            .gap_2()
            .children(self.cards.iter().map(|card| self.render_card(card, cx)))
    }

    fn render_card(&self, card: &Card, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let row = &card.row;
        let id = row.id;
        let selected = self.selected_id == Some(id);
        let accent = match row.status {
            RowStatus::NeedsDecision => Some(crate::palette::semantic(cx).attention),
            RowStatus::Failed | RowStatus::DoneWithErrors => {
                Some(crate::palette::semantic(cx).failed)
            }
            _ => None,
        };
        let draft = row.status == RowStatus::Draft;
        let body = match row.status {
            _ if card.offer.is_some() => self.offer_body(card, cx),
            _ if card.sent.is_some() => self.sent_body(card, cx),
            _ if card.outbound.is_some() => self.outbound_body(card, cx),
            RowStatus::Draft if self.open_draft_id() == Some(id) => self.draft_body(card, cx),
            RowStatus::Draft => self.draft_line(card, cx),
            RowStatus::Running | RowStatus::Cancelling => self.running_body(card, cx),
            RowStatus::NeedsDecision => self.decision_body(card, cx),
            _ => self.line_body(card, cx),
        };
        let view = self.view();
        let menu_row = row.clone();
        let menu_link = self.link.clone();
        div()
            .id(SharedString::from(format!("job-card-{id}")))
            .test_support()
            .relative()
            .flex_none()
            .w_full()
            .rounded_lg()
            .border_1()
            .overflow_hidden()
            .map(|this| {
                if draft {
                    this.border_dashed()
                } else {
                    this.bg(theme.popover)
                }
            })
            .border_color(if selected {
                theme.primary.opacity(0.7)
            } else {
                theme.border
            })
            .when(selected && !draft, |this| {
                this.bg(theme.list_active.opacity(0.6))
            })
            .when_some(accent, |this, color| {
                this.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(3.))
                        .bg(color),
                )
            })
            .child(body)
            .when(self.expanded(cx) == Some(id), |this| {
                this.child(self.render_expanded(cx))
            })
            .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                this.card_clicked(id, e.click_count() >= 2, window, cx);
            }))
            .context_menu(move |menu, _, _| {
                card_menu(menu, &menu_row, view.clone(), menu_link.clone())
            })
            .into_any_element()
    }

    /// The card shown open, with its tabs. A draft has none: its card is
    /// its whole setup.
    pub fn expanded(&self, cx: &App) -> Option<u64> {
        if !self.detail_open {
            return None;
        }
        self.detail.read(cx).id()
    }

    /// The chevron that opens or closes card `id`.
    fn expand_button(&self, id: u64, cx: &Context<'_, Self>) -> impl IntoElement {
        let open = self.expanded(cx) == Some(id);
        Button::new(SharedString::from(format!("expand-{id}")))
            .small()
            .ghost()
            .icon(if open {
                IconName::ChevronUp
            } else {
                IconName::ChevronDown
            })
            .tooltip(if open { "Close" } else { "Open details" })
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.selected_id = Some(id);
                if open {
                    this.close_detail(window, cx);
                } else {
                    this.open_detail(id, window, cx);
                }
            }))
    }

    /// What an open card adds: the job's tabs (Details, Files, Log, Setup,
    /// Options).
    fn render_expanded(&self, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        div()
            .id("detail-pane")
            .test_support()
            .h(px(380.))
            .border_t_1()
            .border_color(theme.border)
            .pt_2()
            .child(self.detail.clone())
            // Clicks inside the open card are for what is in it.
            .on_click(|_, _, cx| cx.stop_propagation())
            .into_any_element()
    }

    /// Something this PC sent: to whom, where it stands, and Take back
    /// while the other PC has not taken it.
    fn sent_body(&self, card: &Card, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let row = &card.row;
        let Some(d) = card.sent.clone() else {
            return div().into_any_element();
        };
        let state = DropState::try_from(d.state).unwrap_or(DropState::Unspecified);
        let badge = match state {
            DropState::DropDone => Badge::Muted,
            DropState::DropFailed => Badge::Danger,
            DropState::DropCopying | DropState::DropOffered | DropState::DropPreparing => {
                Badge::Primary
            }
            _ => Badge::Muted,
        };
        let mut facts = vec![format!("to {}", d.device_name)];
        match card
            .outbound
            .as_ref()
            .filter(|_| state == DropState::DropCopying)
        {
            Some(o) => facts.push(format!(
                "{} of {}",
                human_bytes(o.bytes_sent),
                human_bytes(o.bytes_total.max(d.bytes))
            )),
            None if !row.progress.is_empty() => facts.push(row.progress.clone()),
            None => {}
        }
        if !d.detail.is_empty() {
            facts.push(d.detail.clone());
        }
        let can_take_back = matches!(state, DropState::DropPreparing | DropState::DropOffered);
        let (link, token, id) = (self.link.clone(), d.token.clone(), row.id);
        h_flex()
            .px_4()
            .py_2()
            .gap_3()
            .child(
                div()
                    .flex_none()
                    .size_8()
                    .rounded_md()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(crate::palette::semantic(cx).outbound.opacity(0.13))
                    .text_color(crate::palette::semantic(cx).outbound)
                    .child("↑"),
            )
            .child(
                div()
                    .flex_none()
                    .max_w(px(280.))
                    .truncate()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(d.item.clone()),
            )
            .child(dir_badge(id, "↑ Outbound", "Outbound", Badge::Outbound, cx))
            .child(
                div()
                    .id(SharedString::from(format!("sent-state-{id}")))
                    .test_support()
                    .child(badge_el(id, row.state.to_owned(), row.state, badge, cx)),
            )
            .child(device_dot(
                if d.fingerprint.is_empty() {
                    &d.device_name
                } else {
                    &d.fingerprint
                },
                cx,
            ))
            .child(
                div()
                    .id(("sent-facts", id))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(facts.join(" · "))
                    .tooltip({
                        let full = SharedString::from(d.path.clone());
                        move |window, cx| Tooltip::new(full.clone()).build(window, cx)
                    }),
            )
            .children(ended_time(card, cx))
            .when(can_take_back, |this| {
                this.child(
                    Button::new(SharedString::from(format!("take-back-{id}")))
                        .small()
                        .ghost()
                        .label("Take back")
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            drop(link.drop_command(crate::agent_link::DropCommand::Cancel(
                                token.clone(),
                            )));
                        }),
                )
            })
            .into_any_element()
    }

    /// Another PC copying from one of this PC's exports: who, what, how
    /// far, and Stop while it runs.
    fn outbound_body(&self, card: &Card, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let row = &card.row;
        let Some(o) = card.outbound.clone() else {
            return div().into_any_element();
        };
        let id = row.id;
        let running = !card.ended;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let secs = now.saturating_sub(o.started_unix).max(1);
        let speed = format!("{}/s", human_bytes(o.bytes_sent / secs));
        let badge = match row.status {
            RowStatus::Running => Badge::Outbound,
            _ => Badge::Muted,
        };
        let link = self.link.clone();
        let outbound_id = o.id;
        v_flex()
            .px_4()
            .py_3()
            .gap_2()
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        div()
                            .flex_none()
                            .size_8()
                            .rounded_md()
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(crate::palette::semantic(cx).outbound.opacity(0.13))
                            .text_color(crate::palette::semantic(cx).outbound)
                            .child("↑"),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_base()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child(row.source.clone()),
                                    )
                                    .child(dir_badge(
                                        id,
                                        "↑ Outbound",
                                        "Outbound",
                                        Badge::Outbound,
                                        cx,
                                    ))
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("out-state-{id}")))
                                            .test_support()
                                            .child(badge_el(
                                                id,
                                                row.state.to_owned(),
                                                row.state,
                                                badge,
                                                cx,
                                            )),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .min_w_0()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(device_dot(
                                        if o.fingerprint.is_empty() {
                                            &o.address
                                        } else {
                                            &o.fingerprint
                                        },
                                        cx,
                                    ))
                                    .child(muted_line(
                                        format!(
                                            "{} copies it from your export “{}” · {}",
                                            row.dest,
                                            if o.path.is_empty() {
                                                o.export.clone()
                                            } else {
                                                format!("{}/{}", o.export, o.path)
                                            },
                                            row.progress
                                        ),
                                        cx,
                                    )),
                            ),
                    )
                    .children(ended_time(card, cx))
                    .when(running, |this| {
                        this.child(
                            div()
                                .flex_none()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(format!("{:.0}% · {speed}", row.percent)),
                        )
                        .child(
                            Button::new(SharedString::from(format!("stop-out-{id}")))
                                .small()
                                .ghost()
                                .icon(IconName::Close)
                                .tooltip("Stop sending")
                                .disabled(o.stopped)
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    link.stop_outbound(outbound_id);
                                }),
                        )
                    }),
            )
            .when(running, |this| {
                this.child(
                    Progress::new(("out-progress", id))
                        .xsmall()
                        .value(row.percent)
                        .color(crate::palette::semantic(cx).outbound)
                        .w_full(),
                )
            })
            .into_any_element()
    }

    /// Another PC wants to send something: Accept (into the receive
    /// folder, or one picked), Decline, and for a trusted PC "Always
    /// accept".
    fn offer_body(&self, card: &Card, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let row = &card.row;
        let Some(o) = card.offer.clone() else {
            return div().into_any_element();
        };
        let id = row.id;
        let busy = self.remote.read(cx).is_busy(&format!("offer-{}", o.id));
        let ask = o.dest.is_empty();
        let (accept, pick, decline, always) = (o.clone(), o.clone(), o.clone(), o.clone());
        h_flex()
            .px_4()
            .py_3()
            .gap_3()
            .child(
                div()
                    .flex_none()
                    .size_8()
                    .rounded_md()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(crate::palette::semantic(cx).attention.opacity(0.13))
                    .text_color(crate::palette::semantic(cx).attention)
                    .child("↓"),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .min_w_0()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_base()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(o.item.clone()),
                            )
                            .child(dir_badge(id, "↓ Inbound", "Inbound", Badge::Inbound, cx))
                            .child(
                                div()
                                    .id(SharedString::from(format!("offer-state-{id}")))
                                    .test_support()
                                    .child(badge_el(
                                        id,
                                        row.state.to_owned(),
                                        row.state,
                                        Badge::Warning,
                                        cx,
                                    )),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .min_w_0()
                            .child(device_dot(&o.fingerprint, cx))
                            .child(muted_line(
                                format!(
                                    "From {} · {}{}",
                                    o.from,
                                    o.what,
                                    if ask {
                                        String::new()
                                    } else {
                                        format!(" · to {}", o.dest)
                                    }
                                ),
                                cx,
                            )),
                    )
                    .when(!o.error.is_empty(), |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(theme.danger)
                                .child(format!("The last copy failed: {}", o.error)),
                        )
                    }),
            )
            .when(o.trusted, |this| {
                this.child(
                    Button::new(SharedString::from(format!("offer-always-{}", o.id)))
                        .small()
                        .ghost()
                        .label("Always accept from it")
                        .tooltip("Take what it sends without asking from now on")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            let o = always.clone();
                            this.remote.update(cx, |r, cx| {
                                r.always_accept(o.fingerprint.clone(), &o.from, window, cx);
                                r.accept(&o, false, window, cx);
                            });
                        })),
                )
            })
            .child(
                Button::new(SharedString::from(format!("offer-decline-{}", o.id)))
                    .small()
                    .ghost()
                    .label("Decline")
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        let o = decline.clone();
                        this.remote
                            .update(cx, |r, cx| r.decline(o.id, &o.from, window, cx));
                    })),
            )
            .when(!ask, |this| {
                this.child(
                    Button::new(SharedString::from(format!("offer-accept-to-{}", o.id)))
                        .small()
                        .outline()
                        .label("Accept to…")
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            let o = pick.clone();
                            this.remote
                                .update(cx, |r, cx| r.accept(&o, true, window, cx));
                        })),
                )
            })
            .child(
                Button::new(SharedString::from(format!("offer-accept-{}", o.id)))
                    .small()
                    .primary()
                    .label(if ask { "Accept to…" } else { "Accept" })
                    .loading(busy)
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        let o = accept.clone();
                        this.remote
                            .update(cx, |r, cx| r.accept(&o, false, window, cx));
                    })),
            )
            .into_any_element()
    }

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

    /// The window as a weak handle, for menus and buttons that outlive a
    /// frame.
    fn view(&self) -> WeakEntity<Self> {
        self.weak.clone()
    }

    /// A click selects the card; a double click opens it.
    pub(super) fn card_clicked(
        &mut self,
        id: u64,
        open: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.selected_id = Some(id);
        if crate::drafts::is_draft(id) && self.open_draft_id() != Some(id) {
            self.bind_draft(id, window, cx);
        } else if open && self.expanded(cx) != Some(id) {
            self.open_detail(id, window, cx);
        }
        cx.notify();
    }

    /// A running (or cancelling) copy: name, paths and the files in
    /// flight; the last minute's speed; percent, speed, time left and
    /// counts; Pause and Cancel; a bar along the bottom.
    fn running_body(&self, card: &Card, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let row = &card.row;
        let id = row.id;
        let speed = card.pace.as_ref().and_then(Pace::speed);
        let left = card
            .job
            .as_ref()
            .and_then(|j| crate::model::time_left_with(j, speed))
            .map(crate::model::time_left_text);
        let current = card
            .job
            .as_ref()
            .map(|j| j.current_files.clone())
            .unwrap_or_default();
        let streams = card.job.as_ref().map_or(0, |j| j.streams);
        let state = if row.status == RowStatus::Cancelling {
            "Cancelling…".to_owned()
        } else if streams > 1 {
            format!("Copying · {streams} streams")
        } else {
            "Copying".to_owned()
        };
        let (pause, cancel) = (self.link.clone(), self.link.clone());
        v_flex()
            .px_4()
            .pt_3()
            .pb_3()
            .gap_2()
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(status_mark(row.status, cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .min_w_0()
                                    .child(title_line(row, card.name(), state, Badge::Primary, cx))
                                    .child(direction_badge(card, cx)),
                            )
                            .child(self.path_line(card, cx))
                            .when(!current.is_empty(), |this| {
                                this.child(current_line(&current, cx))
                            }),
                    )
                    .children(speed_graph(card, cx))
                    .child(
                        v_flex()
                            .id(("card-stats", id))
                            .test_support()
                            .aria_label(row.progress.clone())
                            .flex_none()
                            .w(px(190.))
                            .items_end()
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(format!("{:.0}%", row.percent)),
                            )
                            .child(
                                div().text_xs().text_color(theme.muted_foreground).child(
                                    [speed.map(|s| format!("{}/s", human_bytes(s))), left]
                                        .into_iter()
                                        .flatten()
                                        .collect::<Vec<_>>()
                                        .join(" · "),
                                ),
                            )
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                card.job.as_ref().map_or_else(
                                    || row.files.clone(),
                                    |j| {
                                        format!(
                                            "{} of {} files · {} of {}",
                                            crate::model::thousands(j.files_done),
                                            crate::model::thousands(j.files_total),
                                            human_bytes(j.bytes_done),
                                            human_bytes(j.bytes_total)
                                        )
                                    },
                                ),
                            ))
                            .tooltip({
                                let detail = SharedString::from(row.progress_detail.clone());
                                move |window, cx| Tooltip::new(detail.clone()).build(window, cx)
                            }),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .child(
                                Button::new(SharedString::from(format!("pause-{id}")))
                                    .small()
                                    .ghost()
                                    .icon(IconName::Pause)
                                    .tooltip("Pause")
                                    .disabled(row.cancelling)
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        pause.pause(id);
                                    }),
                            )
                            .child(
                                Button::new(("cancel", id))
                                    .small()
                                    .ghost()
                                    .icon(IconName::Close)
                                    .tooltip("Cancel")
                                    .loading(row.cancelling)
                                    .disabled(row.cancelling)
                                    .on_click({
                                        let name = card.name();
                                        move |_, window, cx| {
                                            cx.stop_propagation();
                                            confirm_cancel(
                                                cancel.clone(),
                                                id,
                                                name.clone(),
                                                window,
                                                cx,
                                            );
                                        }
                                    }),
                            )
                            .child(self.expand_button(id, cx)),
                    ),
            )
            .child(
                Progress::new(("progress", id))
                    .xsmall()
                    .value(row.percent)
                    .w_full(),
            )
            .into_any_element()
    }

    /// A job that waits for a decision on files that differ: Rename, Skip
    /// or Overwrite all of them here, or look at them in the panel.
    fn decision_body(&self, card: &Card, cx: &Context<'_, Self>) -> AnyElement {
        let row = &card.row;
        let id = row.id;
        let n = card.job.as_ref().map_or(0, |j| j.conflicts.len());
        let what = format!(
            "{} at {} {} · {}",
            if n == 1 { "A file" } else { "Files" },
            row.dest_short,
            if n == 1 { "differs" } else { "differ" },
            row.progress
        );
        let decide = |label: &'static str, policy: ConflictPolicy, danger: bool| {
            let button = Button::new((label, id)).small().label(label);
            let button = if danger {
                button.danger().outline()
            } else {
                button.outline()
            };
            button.on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.resolve_all(id, policy, window, cx);
            }))
        };
        h_flex()
            .px_4()
            .py_3()
            .gap_3()
            .child(status_mark(row.status, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .min_w_0()
                            .child(title_line(
                                row,
                                card.name(),
                                "Needs a decision".into(),
                                Badge::Warning,
                                cx,
                            ))
                            .child(direction_badge(card, cx)),
                    )
                    .child(
                        div()
                            .id(("card-what", id))
                            .test_support()
                            .aria_label(row.progress.clone())
                            .child(muted_line(what, cx)),
                    ),
            )
            .child(decide("Rename", ConflictPolicy::Rename, false))
            .child(decide("Skip", ConflictPolicy::Skip, false))
            .child(decide("Replace", ConflictPolicy::Overwrite, true))
            .child(self.expand_button(id, cx))
            .into_any_element()
    }

    /// Queued, paused and ended jobs: one line with what matters and the
    /// command that fits.
    fn line_body(&self, card: &Card, cx: &Context<'_, Self>) -> AnyElement {
        let row = &card.row;
        let id = row.id;
        let badge = match row.status {
            RowStatus::Failed | RowStatus::DoneWithErrors => Badge::Danger,
            RowStatus::Waiting => Badge::Warning,
            _ => Badge::Muted,
        };
        let mut facts = vec![format!("→ {}", row.dest_short)];
        match row.status {
            RowStatus::Queued => facts.push("waits for the copy to the same disk".into()),
            RowStatus::Waiting => facts.push(row.progress.clone()),
            // Why, on a line of its own.
            RowStatus::Failed if !row.error.is_empty() => {}
            _ if !row.error.is_empty() => facts.push(row.error.clone()),
            _ => facts.push(row.progress.clone()),
        }
        if !row.running && !row.speed.is_empty() {
            facts.push(row.speed.clone());
        }
        let help = (row.status == RowStatus::Failed && !row.error.is_empty())
            .then(|| crate::model::failure_help(&row.error, &row.dest));
        let change_target =
            row.can_copy_again && help.as_ref().is_some_and(|help| help.change_target);
        let dest = row.dest.clone();
        let link = self.link.clone();
        let line = h_flex()
            .gap_3()
            .child(status_mark(row.status, cx))
            .child(
                div()
                    .flex_none()
                    .max_w(px(280.))
                    .truncate()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(card.name()),
            )
            .child(badge_el(id, row.state.to_owned(), row.state, badge, cx))
            .child(direction_badge(card, cx))
            .child(
                div()
                    .id(("card-facts", id))
                    .test_support()
                    .aria_label(row.progress.clone())
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(facts.join(" · "))
                    .tooltip({
                        let full =
                            SharedString::from(format!("{}\n{}", row.dest, row.progress_detail));
                        move |window, cx| Tooltip::new(full.clone()).build(window, cx)
                    }),
            )
            .children(ended_time(card, cx))
            .when(
                row.can_copy_again && matches!(row.status, RowStatus::Done | RowStatus::Cancelled),
                |this| {
                    this.child(
                        Button::new(SharedString::from(format!("copy-again-{id}")))
                            .small()
                            .ghost()
                            .label("Copy again…")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.copy_again(id, window, cx);
                            })),
                    )
                },
            )
            .when(change_target, |this| {
                this.child(
                    Button::new(SharedString::from(format!("change-target-{id}")))
                        .small()
                        .outline()
                        .label("Change target…")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.change_target(id, window, cx);
                        })),
                )
            })
            .when(row.status == RowStatus::Done, |this| {
                this.child(
                    Button::new(("open-folder", id))
                        .small()
                        .ghost()
                        .label("Open folder")
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            cx.open_with_system(std::path::Path::new(&dest));
                        }),
                )
            })
            .when(row.status == RowStatus::Waiting, |this| {
                let link = self.link.clone();
                this.child(
                    Button::new(SharedString::from(format!("stop-trying-{id}")))
                        .small()
                        .ghost()
                        .label("Stop trying")
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            link.cancel(id);
                        }),
                )
            })
            .when(row.resumable, |this| {
                this.child(
                    Button::new(SharedString::from(format!("resume-{id}")))
                        .small()
                        .outline()
                        .label(match row.status {
                            RowStatus::DoneWithErrors => "Retry failed",
                            RowStatus::Failed => "Retry",
                            RowStatus::Waiting => "Try now",
                            _ => "Resume",
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.resume(id, window, cx);
                        })),
                )
            })
            .when(row.running, |this| {
                this.child(
                    Button::new(("cancel", id))
                        .small()
                        .ghost()
                        .icon(IconName::Close)
                        .tooltip("Cancel")
                        .disabled(row.cancelling)
                        .on_click({
                            let name = card.name();
                            move |_, window, cx| {
                                cx.stop_propagation();
                                confirm_cancel(link.clone(), id, name.clone(), window, cx);
                            }
                        }),
                )
            })
            .child(self.expand_button(id, cx));
        v_flex()
            .px_4()
            .py_2()
            .gap_1()
            .child(line)
            .when_some(help, |this, help| {
                let said = SharedString::from(row.error.clone());
                this.child(
                    div()
                        .id(SharedString::from(format!("failure-{id}")))
                        .test_support()
                        .aria_label(help.text.clone())
                        // Under the name, past the mark.
                        .pl(gpui_kit::rems(2.75))
                        .pb_1()
                        .text_sm()
                        .child(help.text)
                        .tooltip(move |window, cx| Tooltip::new(said.clone()).build(window, cx)),
                )
            })
            .into_any_element()
    }

    /// The draft shown in full: the one worked on last, else the newest.
    fn open_draft_id(&self) -> Option<u64> {
        self.draft_open
            .filter(|id| self.drafts.get(*id).is_some())
            .or_else(|| self.drafts.list().first().map(|d| d.id))
    }

    /// Another draft than the one being set up: one line, which opens with
    /// a click.
    fn draft_line(&self, card: &Card, cx: &Context<'_, Self>) -> AnyElement {
        let row = &card.row;
        let id = row.id;
        let values = card.draft.clone().unwrap_or_default();
        let missing = crate::drafts::missing(&values);
        let facts = match missing {
            Some(why) => format!("→ {} · {why}", row.dest_short),
            None => format!("→ {}", row.dest_short),
        };
        h_flex()
            .px_4()
            .py_2()
            .gap_3()
            .child(status_mark(row.status, cx))
            .child(
                div()
                    .flex_none()
                    .max_w(px(280.))
                    .truncate()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(card.name()),
            )
            .child(badge_el(id, "Draft".into(), row.state, Badge::Muted, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(facts),
            )
            .child(
                Button::new(("draft-delete", id))
                    .small()
                    .ghost()
                    .label("Delete")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.delete_draft(id, window, cx);
                    })),
            )
            .child(
                Button::new(SharedString::from(format!("draft-start-{id}")))
                    .small()
                    .outline()
                    .label(if values.local && values.move_sources {
                        "Start move"
                    } else {
                        "Start"
                    })
                    .disabled(missing.is_some())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.start_draft(id, window, cx);
                    })),
            )
            .child(
                Button::new(SharedString::from(format!("draft-open-{id}")))
                    .small()
                    .ghost()
                    .icon(IconName::ChevronDown)
                    .tooltip("Set up")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.bind_draft(id, window, cx);
                    })),
            )
            .into_any_element()
    }

    /// Copy again what job `id` copied, to a folder picked now.
    pub fn change_target(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.copy_again(id, window, cx);
        if let Some(draft) = self.panel_draft {
            self.browse_draft_dest(draft, window, cx);
        }
    }

    /// A draft, set up in its card: Source and Target tiles, then the
    /// options. What the agent or the last Start found wrong shows below.
    fn draft_body(&self, card: &Card, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let row = &card.row;
        let id = row.id;
        // The draft the form holds: its fields are the form's.
        let bound = self.panel_draft == Some(id);
        let values = if bound {
            self.new_copy.read(cx).values().clone()
        } else {
            card.draft.clone().unwrap_or_default()
        };
        let missing = crate::drafts::missing(&values).or_else(|| {
            matches!(
                self.target_problem(id, &values),
                Some(TargetProblem::Gone(_))
            )
            .then_some("target can't be reached")
        });
        let moving = values.local && values.move_sources;
        let header = h_flex()
            .gap_3()
            .child(status_mark(row.status, cx))
            .child(div().flex_1().min_w_0().child(title_line(
                row,
                card.name(),
                "Draft".into(),
                Badge::Muted,
                cx,
            )))
            .when_some(missing, |this, why| {
                this.child(
                    div()
                        .id(if bound {
                            SharedString::from("draft-missing")
                        } else {
                            SharedString::from(format!("draft-missing-{id}"))
                        })
                        .test_support()
                        .aria_label(row.progress.clone())
                        .flex_none()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(capitalized(why)),
                )
            })
            .child(
                Button::new(("draft-delete", id))
                    .small()
                    .ghost()
                    .label("Delete")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.delete_draft(id, window, cx);
                    })),
            )
            .child(
                // Bound to the form, Start shows what to fix when pressed
                // too early.
                Button::new(if bound {
                    SharedString::from("new-copy-start")
                } else {
                    SharedString::from(format!("draft-start-{id}"))
                })
                .small()
                .primary()
                .label(if moving { "Start move" } else { "Start" })
                .loading(bound && self.new_copy.read(cx).is_submitting())
                .disabled(missing.is_some())
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.start_draft(id, window, cx);
                })),
            );
        let wrong = bound.then(|| self.new_copy.read(cx).problem()).flatten();
        v_flex()
            .px_4()
            .py_3()
            .gap_3()
            .child(header)
            .child(
                h_flex()
                    .gap_2()
                    .items_stretch()
                    .child(self.source_tile(id, &values, bound, cx))
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .text_color(theme.muted_foreground)
                            .child("→"),
                    )
                    .child(self.dest_tile(id, &values, bound, cx)),
            )
            .child(self.option_chips(id, &values, cx))
            .when_some(wrong, |this, why| {
                this.child(gpui_kit::component::alert::Alert::error("submit-error", why).small())
            })
            .into_any_element()
    }

    /// The This PC | Device switch at the top of a tile.
    fn mode_switch(
        &self,
        key: &'static str,
        id: u64,
        device: bool,
        device_blocked: Option<&'static str>,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement {
        let target = key == "target";
        h_flex()
            .flex_none()
            .gap_0p5()
            .p_0p5()
            .rounded_md()
            .bg(cx.theme().muted)
            .child(
                Button::new(SharedString::from(format!("{key}-here-{id}")))
                    .xsmall()
                    .ghost()
                    .label("This PC")
                    .selected(!device)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.set_tile_mode(id, target, false, window, cx);
                    })),
            )
            .child(
                Button::new(SharedString::from(format!("{key}-device-{id}")))
                    .xsmall()
                    .ghost()
                    .label("Device")
                    .selected(device)
                    .disabled(device_blocked.is_some() && !device)
                    .when_some(device_blocked.filter(|_| !device), |b, why| b.tooltip(why))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.set_tile_mode(id, target, true, window, cx);
                    })),
            )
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
                .py_2()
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
                let key_color = if d.fingerprint.is_empty() {
                    d.address.clone()
                } else {
                    d.fingerprint.clone()
                };
                let choice = d.clone();
                h_flex()
                    .id(SharedString::from(format!("{key}-pick-{id}-{ix}")))
                    .test_support()
                    .aria_label(d.name.clone())
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .when(why.is_none(), |this| {
                        this.cursor_pointer()
                            .hover(|s| s.bg(theme.list_hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                pick(this, id, choice.clone(), window, cx);
                            }))
                    })
                    .when(why.is_some(), |this| this.opacity(0.5))
                    .child(device_dot(&key_color, cx))
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(div().text_sm().truncate().child(d.name.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .truncate()
                                    .child(why.map_or(d.detail.clone(), str::to_owned)),
                            ),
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

    /// The SOURCE tile: files and folders on this PC (added, dropped, taken
    /// out), or an export of a device.
    fn source_tile(
        &self,
        id: u64,
        values: &FormValues,
        bound: bool,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (src_device, dst_device) = self.tile_devices(id, values);
        let blocked = (dst_device && values.send_to.is_some())
            .then_some("Clear the device on Target first: transfers always involve this PC");
        let head = h_flex()
            .gap_2()
            .child(div().flex_1().child(tile_label("Source", cx)))
            .child(self.mode_switch("source", id, src_device, blocked, cx));
        let tile = tile_frame(("from-tile", id), cx)
            .when(src_device, |t| {
                t.border_color(crate::palette::semantic(cx).inbound.opacity(0.5))
                    .bg(crate::palette::semantic(cx).inbound.opacity(0.04))
            })
            .child(head);
        if !src_device {
            let sources = values.local_sources.clone();
            let total = sources.len();
            return tile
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
                        let paths: Vec<String> = paths
                            .paths()
                            .iter()
                            .map(|p| p.to_string_lossy().into_owned())
                            .collect();
                        this.tile_modes.entry(id).or_default().0 = false;
                        this.edit_draft(id, window, cx, move |v| {
                            v.local = true;
                            for p in paths {
                                if !v.local_sources.contains(&p) {
                                    v.local_sources.push(p);
                                }
                            }
                        });
                    }),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .flex_wrap()
                        .children(sources.into_iter().enumerate().map(|(ix, path)| {
                            let name = std::path::Path::new(&path)
                                .file_name()
                                .map_or(path.clone(), |n| n.to_string_lossy().into_owned());
                            let gone = path.clone();
                            Button::new(SharedString::from(format!("draft-{id}-source-{ix}")))
                                .xsmall()
                                .outline()
                                .label(name)
                                .icon(IconName::Close)
                                .tooltip(format!("{path} · click to take it out"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    let gone = gone.clone();
                                    this.edit_draft(id, window, cx, move |v| {
                                        v.local_sources.retain(|p| *p != gone);
                                    });
                                }))
                        }))
                        .when(total == 0, |this| {
                            this.child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child("Drop files or folders here"),
                            )
                        }),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            Button::new(("draft-add", id))
                                .xsmall()
                                .ghost()
                                .icon(IconName::Plus)
                                .label("Files")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.add_to_draft(id, false, window, cx);
                                })),
                        )
                        .child(
                            Button::new(("draft-add-folder", id))
                                .xsmall()
                                .ghost()
                                .icon(IconName::Plus)
                                .label("Folder")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.add_to_draft(id, true, window, cx);
                                })),
                        ),
                )
                .into_any_element();
        }
        // A device's export: picked and browsed right here.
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
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(note)
                }))
                .into_any_element();
        }
        let _ = bound;
        let choice = self
            .device_choices(false, cx)
            .into_iter()
            .map(|(d, _)| d)
            .find(|d| d.address == peer);
        let name = choice.as_ref().map_or(peer.clone(), |d| d.name.clone());
        // The colour it had in the list.
        let dot = choice
            .as_ref()
            .map(|d| d.fingerprint.clone())
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| peer.clone());
        let exports = choice.map(|d| d.exports).unwrap_or_default();
        let export = values.get(Field::Export).trim().to_owned();
        let sub = values
            .get(Field::SubPath)
            .trim()
            .trim_matches('/')
            .to_owned();
        let device_line = h_flex()
            .gap_1p5()
            .child(device_dot(&dot, cx))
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
                                .rounded_md()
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
                            .rounded_md()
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

    /// The TARGET tile: a folder on this PC (browsed, recent, pasted with
    /// Ctrl+V, dropped, or typed after a click), or a device to send to.
    fn dest_tile(
        &self,
        id: u64,
        values: &FormValues,
        bound: bool,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (src_device, dst_device) = self.tile_devices(id, values);
        let peer_picked = src_device && !values.get(Field::Peer).trim().is_empty();
        let blocked = peer_picked
            .then_some("Clear the device on Source first: transfers always involve this PC");
        let head = h_flex()
            .gap_2()
            .child(div().flex_1().child(tile_label("Target", cx)))
            .child(self.mode_switch("target", id, dst_device, blocked, cx));
        let tile = tile_frame(("to-tile", id), cx)
            .when(dst_device, |t| {
                t.border_color(crate::palette::semantic(cx).outbound.opacity(0.5))
                    .bg(crate::palette::semantic(cx).outbound.opacity(0.04))
            })
            .child(head);
        if dst_device {
            return match &values.send_to {
                Some(target) => tile
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(device_dot(
                                if target.fingerprint.is_empty() {
                                    &target.address
                                } else {
                                    &target.fingerprint
                                },
                                cx,
                            ))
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
                    )
                    .into_any_element(),
                None => tile
                    .children(self.reachability_banner(cx))
                    .child(self.device_list(
                        "target",
                        id,
                        self.device_choices(true, cx),
                        Self::pick_target_device,
                        cx,
                    ))
                    .into_any_element(),
            };
        }
        let dest = values.get(Field::Dest).trim().to_owned();
        let recent = self.new_copy.read(cx).recent_destinations();
        let view = self.view();
        let recent_menu = Button::new(("dest-recent", id))
            .xsmall()
            .ghost()
            .label("Recent")
            .dropdown_caret(true)
            .disabled(recent.is_empty())
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu;
                for place in &recent {
                    let (view, place) = (view.clone(), place.clone());
                    menu = menu.item(PopupMenuItem::new(place.clone()).on_click(
                        move |_, window, cx| {
                            let place = place.clone();
                            let _ = view.update(cx, |v, cx| {
                                v.edit_draft(id, window, cx, move |d| d.set(Field::Dest, place));
                            });
                        },
                    ));
                }
                menu
            });
        let editing = bound && self.editing_dest == Some(id);
        let field = if editing {
            div()
                .child(
                    gpui_kit::component::input::Input::new(
                        self.new_copy.read(cx).input(Field::Dest),
                    )
                    .id(crate::new_copy::field_id(Field::Dest))
                    .small(),
                )
                .into_any_element()
        } else {
            // The folder itself opens the picker; the pencil is for typing.
            h_flex()
                .w_full()
                .min_w_0()
                .gap_1()
                .child(
                    Button::new(("dest-browse", id))
                        .small()
                        .outline()
                        .icon(IconName::Folder)
                        .min_w_0()
                        .flex_shrink(1.)
                        .overflow_hidden()
                        .child(if dest.is_empty() {
                            div().child("Choose a folder…").into_any_element()
                        } else {
                            path_line(&dest).into_any_element()
                        })
                        .tooltip(if dest.is_empty() {
                            "Pick the folder to copy into, or drop one here".to_owned()
                        } else {
                            format!("{dest} · click to pick another folder")
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.browse_draft_dest(id, window, cx);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("dest-edit-{id}")))
                        .small()
                        .ghost()
                        .flex_none()
                        .icon(gpui_kit::assets::IconName::Pencil)
                        .tooltip(crate::jobs_view::shortcut_hint(
                            "Type the path, or paste one",
                            "V",
                        ))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.edit_dest(id, window, cx);
                        })),
                )
                .into_any_element()
        };
        let space = self.space_line(&dest, cx);
        let check = self.target_line(id, values, cx);
        tile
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
            .child(field)
            .child(
                h_flex()
                    .gap_1()
                    .child(recent_menu)
                    .child(div().flex_1())
                    .children(space),
            )
            .children(check)
            .into_any_element()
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
                .rounded_md()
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
        let TargetSpace::There { free, total, .. } = *self.disk_space.get(dest)? else {
            return None;
        };
        let low = total > 0 && free < total / 20;
        Some(
            div()
                .flex_none()
                .text_xs()
                .text_color(if low {
                    crate::palette::semantic(cx).attention
                } else {
                    cx.theme().muted_foreground
                })
                .child(format!("{} free", human_bytes(free))),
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

    /// Below the target folder: what is wrong with it, or else where the
    /// files will be.
    fn target_line(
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
                h_flex()
                    .id(SharedString::from(format!("target-problem-{id}")))
                    .test_support()
                    .aria_label(text.clone())
                    .gap_1p5()
                    .items_start()
                    .text_xs()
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
            div()
                .id(SharedString::from(format!("target-landing-{id}")))
                .test_support()
                .truncate()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(if new {
                    format!("{landing} · new folder")
                } else {
                    landing
                })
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
        self.tile_modes.entry(id).or_default().1 = false;
        self.edit_draft(id, window, cx, move |d| {
            d.send_to = None;
            d.set(Field::Dest, path);
        });
    }

    /// Type the target path of draft `id`: its field shows, focused.
    fn edit_dest(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.bind_draft(id, window, cx);
        self.editing_dest = Some(id);
        let input = self.new_copy.read(cx).input(Field::Dest).clone();
        input.update(cx, |i, cx| i.focus(window, cx));
        cx.notify();
    }

    /// The options laid out on the card: Copy or Move, what to do with
    /// files already there, the checks and what to keep; folded to one
    /// line on request.
    fn option_chips(&self, id: u64, values: &FormValues, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let policy = values.on_conflict;
        let filters = values.filters_set();
        // One file has nothing to filter; no source, nothing to show.
        let listable = crate::files_dialog::PreviewSource::of(values).is_some();
        let single_file = !listable
            || values.local
                && matches!(values.local_sources.as_slice(),
                    [one] if std::path::Path::new(one).is_file());
        let files_button = Button::new(SharedString::from(format!("chip-more-{id}")))
            .xsmall()
            .outline()
            .label(if filters == 0 {
                "Files & Filters".to_owned()
            } else {
                format!("Files & Filters · {filters}")
            })
            .disabled(single_file)
            .tooltip(match (single_file, values.local) {
                (true, true) => "Add a folder or several files to choose among them",
                (true, false) => "Choose a device's folder first",
                _ => "See the files and choose which to copy",
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.open_files(id, window, cx);
            }));
        let files_button = h_flex()
            .gap_2()
            .children(self.count_line(id, cx))
            .child(files_button);
        if values.send_to.is_some() {
            return h_flex()
                .gap_4()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(
                            "The other PC copies it with its own settings and checks every \
                             file against this PC's hash.",
                        ),
                )
                .child(files_button.flex_none())
                .into_any_element();
        }
        if self.options_folded.contains(&id) {
            let title = crate::copy_form::POLICIES
                .iter()
                .find(|(p, _)| *p == policy)
                .map_or("Skip identical", |(_, t)| t);
            let mut parts = vec![
                if values.move_sources { "Move" } else { "Copy" }.to_owned(),
                title.to_owned(),
            ];
            if values.verify {
                parts.push("read back".into());
            }
            if values.compare_hash {
                parts.push("compare by contents".into());
            }
            return h_flex()
                .gap_2()
                .child(
                    Button::new(SharedString::from(format!("options-unfold-{id}")))
                        .xsmall()
                        .ghost()
                        .icon(IconName::ChevronRight)
                        .label(parts.join(" · "))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.options_folded.remove(&id);
                            cx.notify();
                        })),
                )
                .child(div().flex_1())
                .child(files_button)
                .into_any_element();
        }
        let label = |text: &'static str| {
            div()
                .flex_none()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let segment = |key: String, text: &'static str, on: bool, danger: bool| {
            Button::new(SharedString::from(key))
                .xsmall()
                .ghost()
                .label(text)
                .selected(on)
                .when(danger, |b| {
                    b.text_color(crate::palette::semantic(cx).failed)
                })
        };
        let local = values.local;
        let moving = values.move_sources;
        let kind = h_flex()
            .gap_0p5()
            .p_0p5()
            .rounded_md()
            .bg(theme.muted)
            .child(
                segment(format!("opt-copy-{id}"), "Copy", !moving, false).on_click(cx.listener(
                    move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.edit_draft(id, window, cx, |d| d.move_sources = false);
                    },
                )),
            )
            .child(
                segment(format!("opt-move-{id}"), "Move", moving, false)
                    .disabled(!local)
                    .tooltip(if local {
                        "Delete each original once its copy is verified"
                    } else {
                        "Move works for files on this PC"
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        // Moving deletes originals: read every copy back first.
                        this.edit_draft(id, window, cx, |d| {
                            d.move_sources = true;
                            d.verify = true;
                        });
                    })),
            );
        let policies = h_flex()
            .gap_0p5()
            .p_0p5()
            .rounded_md()
            .bg(theme.muted)
            .children(crate::copy_form::POLICIES.into_iter().map(|(p, t)| {
                segment(
                    format!("opt-policy-{}-{id}", p.name()),
                    t,
                    p == policy,
                    p == gannet_api::copy::ConflictPolicy::Overwrite,
                )
                .tooltip(crate::copy_form::policy_help(p))
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.edit_draft(id, window, cx, move |d| d.on_conflict = p);
                }))
            }));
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
        v_flex()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_lg()
            .bg(theme.muted.opacity(0.5))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(label("Mode"))
                    .child(kind)
                    .child(label("If files exist"))
                    .child(policies)
                    .child(div().flex_1())
                    .child(files_button),
            )
            .child(
                h_flex()
                    .gap_4()
                    .flex_wrap()
                    .text_sm()
                    .child(check(
                        "verify",
                        "Read back",
                        values.verify,
                        true,
                        |d, on| d.verify = on,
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
                    .child(div().flex_1())
                    .child(
                        Button::new(SharedString::from(format!("opt-default-{id}")))
                            .xsmall()
                            .ghost()
                            .label("Save as default")
                            .tooltip(
                                "New transfers start with these options and the exclude \
                                 patterns; never sources or target",
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if let Some(v) = this.drafts.get(id).map(|d| d.values.clone()) {
                                    crate::prefs::update(cx, |p| {
                                        p.defaults = Some(crate::copy_form::Defaults::of(&v));
                                    });
                                }
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("options-fold-{id}")))
                            .xsmall()
                            .ghost()
                            .icon(IconName::ChevronUp)
                            .tooltip("Fold the options to one line")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.options_folded.insert(id);
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }

    /// Where a job copies from and to; the destination opens in the file
    /// manager.
    fn path_line(&self, card: &Card, cx: &Context<'_, Self>) -> impl IntoElement {
        let source = card
            .job
            .as_ref()
            .map(source_location)
            .unwrap_or_else(|| card.row.source.clone());
        let open = card.row.dest.clone();
        let full = SharedString::from(source.clone());
        h_flex()
            .gap_1()
            .min_w_0()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(
                div()
                    .id(("card-source", card.row.id))
                    .min_w_0()
                    .truncate()
                    .child(format!("{} →", crate::model::short_path(&source)))
                    .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx)),
            )
            .child(
                Button::new(("card-dest", card.row.id))
                    .xsmall()
                    .ghost()
                    .label(card.row.dest_short.clone())
                    .tooltip(format!("{} · click to open the folder", card.row.dest))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        cx.open_with_system(std::path::Path::new(&open));
                    }),
            )
    }

    /// Change draft `id` with `f`; the panel, if it shows the draft,
    /// follows.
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
    fn count_line(&self, id: u64, cx: &Context<'_, Self>) -> Option<AnyElement> {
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
                .text_xs()
                .text_color(cx.theme().muted_foreground)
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

    /// Ask for files to add to draft `id`.
    fn add_to_draft(
        &mut self,
        id: u64,
        folders: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: !folders,
            directories: folders,
            multiple: true,
            prompt: Some("Copy".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = answer.await {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.edit_draft(id, window, cx, |v| {
                        for p in paths {
                            let p = p.to_string_lossy().into_owned();
                            if !v.local_sources.contains(&p) {
                                v.local_sources.push(p);
                            }
                        }
                    });
                });
            }
        })
        .detach();
    }

    /// Hold draft `id` in the form (its fields can be typed in) without
    /// opening the card.
    pub fn bind_draft(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.panel_draft == Some(id) {
            return;
        }
        let Some(values) = self.drafts.get(id).map(|d| d.values.clone()) else {
            return;
        };
        self.leave_draft(cx);
        if self.detail_open {
            self.close_detail(window, cx);
        }
        self.new_copy
            .update(cx, |form, cx| form.load(values, window, cx));
        self.panel_draft = Some(id);
        self.draft_open = Some(id);
        self.selected_id = Some(id);
        self.seen_revision = None;
        self.refresh(cx);
    }

    /// Ask for a folder to copy draft `id` into.
    fn browse_draft_dest(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Copy here".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = answer.await
                && let Some(dest) = paths.into_iter().next()
            {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.edit_draft(id, window, cx, |v| {
                        v.set(Field::Dest, dest.to_string_lossy().into_owned());
                    });
                });
            }
        })
        .detach();
    }

    /// Start draft `id` from its card. The card gives way to the job;
    /// if the form finds something to fix, the card says what.
    pub fn start_draft(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        let values = if self.panel_draft == Some(id) {
            Some(self.new_copy.read(cx).values().clone())
        } else {
            self.drafts.get(id).map(|d| d.values.clone())
        };
        // It would fail at once: the card says what is wrong.
        if let Some(v) = &values
            && matches!(self.target_problem(id, v), Some(TargetProblem::Gone(_)))
        {
            self.bind_draft(id, window, cx);
            return;
        }
        if let Some(v) = values
            && let Some(target) = v.send_to.clone()
        {
            self.send_draft(id, v.local_sources, target, window, cx);
            return;
        }
        if self.panel_draft != Some(id) {
            let Some(values) = self.drafts.get(id).map(|d| d.values.clone()) else {
                return;
            };
            self.leave_draft(cx);
            self.new_copy
                .update(cx, |form, cx| form.load(values, window, cx));
            self.panel_draft = Some(id);
            self.draft_open = Some(id);
        }
        let was_open = self.detail_open;
        self.quiet_start = !was_open;
        self.new_copy.update(cx, |form, cx| form.submit(window, cx));
        // Refused before it reached the agent: the card says what to fix.
        if !self.new_copy.read(cx).is_submitting() && self.panel_draft == Some(id) {
            self.quiet_start = false;
        }
    }

    /// Decide all conflicts of job `id` with `decision`: the job runs
    /// again, and a panel showing it moves to the new job.
    pub fn resolve_all(
        &mut self,
        id: u64,
        decision: ConflictPolicy,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let answer = self.link.resolve(id, decision, Vec::new());
        cx.spawn_in(window, async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(new) => {
                    if this.selected_id == Some(id) {
                        this.selected_id = Some(new);
                    }
                    if this.detail_open && this.detail.read(cx).id() == Some(id) {
                        this.open_detail(new, window, cx);
                    }
                }
                Err(e) => {
                    this.problem = Some(format!("Couldn't run job {id} again: {e}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

/// How a badge is colored.
#[derive(Debug, Clone, Copy)]
enum Badge {
    Primary,
    Warning,
    Danger,
    Muted,
    /// Which way it goes: to this PC, from it, or on it.
    Inbound,
    Outbound,
    Local,
}

/// A state badge; `state` is its accessible name (the state's word, when
/// the badge says more).
fn badge_el(
    id: u64,
    text: String,
    state: &'static str,
    badge: Badge,
    cx: &App,
) -> impl IntoElement {
    badge_with_id(format!("card-state-{id}"), text, state, badge, cx)
}

/// Which way it goes, as a badge (its own id, beside the state's).
fn dir_badge(id: u64, text: &str, name: &'static str, badge: Badge, cx: &App) -> impl IntoElement {
    badge_with_id(format!("card-dir-{id}"), text.to_owned(), name, badge, cx)
}

fn badge_with_id(
    element_id: String,
    text: String,
    state: &'static str,
    badge: Badge,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let sem = crate::palette::semantic(cx);
    let tinted = |c: Hsla| (c, c.opacity(0.13));
    let (fg, bg): (Hsla, Hsla) = match badge {
        Badge::Primary => tinted(theme.primary),
        Badge::Warning => tinted(sem.attention),
        Badge::Danger => tinted(sem.failed),
        Badge::Muted => (theme.muted_foreground, theme.muted),
        Badge::Inbound => tinted(sem.inbound),
        Badge::Outbound => tinted(sem.outbound),
        Badge::Local => (theme.muted_foreground, theme.muted),
    };
    div()
        .id(SharedString::from(element_id))
        .test_support()
        .aria_label(state)
        .flex_none()
        .px_2()
        .rounded_full()
        .text_xs()
        .text_color(fg)
        .bg(bg)
        .child(text)
}

/// Which way a job goes: from another PC to this one, or on this PC.
fn direction_badge(card: &Card, cx: &App) -> impl IntoElement {
    let local = card.job.as_ref().is_none_or(|j| j.from == "local");
    let (text, name, badge) = if local {
        ("⇄ This PC", "This PC", Badge::Local)
    } else {
        ("↓ Inbound", "Inbound", Badge::Inbound)
    };
    dir_badge(card.row.id, text, name, badge, cx)
}

/// A small dot in the color of the device with `key`.
fn device_dot(key: &str, cx: &App) -> impl IntoElement {
    div()
        .flex_none()
        .size_2()
        .rounded_full()
        .bg(crate::palette::device(key, cx))
}

/// The card's name and its state.
fn title_line(
    row: &JobRow,
    name: String,
    state: String,
    badge: Badge,
    cx: &App,
) -> impl IntoElement {
    h_flex()
        .gap_2()
        .min_w_0()
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_base()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .child(name),
        )
        .child(badge_el(row.id, state, row.state, badge, cx))
}

/// A path on one line that keeps its last folder, the part that tells two
/// apart: what does not fit is left out before it.
fn path_line(path: &str) -> impl IntoElement + use<> {
    let end = path.trim_end_matches(['/', '\\']);
    let cut = end.rfind(['/', '\\']).unwrap_or(0);
    let (head, tail) = path.split_at(cut);
    h_flex()
        .min_w_0()
        .overflow_hidden()
        .child(div().min_w_0().truncate().child(head.to_owned()))
        .child(
            div()
                .flex_none()
                .max_w_full()
                .truncate()
                .child(tail.to_owned()),
        )
}

/// When a finished card ended, at the right of its line.
fn ended_time(card: &Card, cx: &App) -> Option<impl IntoElement + use<>> {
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

fn muted_line(text: String, cx: &App) -> impl IntoElement {
    div()
        .min_w_0()
        .truncate()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text)
}

/// The files in flight: the first few by name, the rest counted.
fn current_line(current: &[String], cx: &App) -> impl IntoElement {
    let mut text = current
        .iter()
        .take(CURRENT_SHOWN)
        .map(|p| p.rsplit('/').next().unwrap_or(p).to_owned())
        .collect::<Vec<_>>()
        .join("  ·  ");
    if current.len() > CURRENT_SHOWN {
        text.push_str(&format!("  ·  +{} more", current.len() - CURRENT_SHOWN));
    }
    let all = SharedString::from(current.join("\n"));
    div()
        .id("card-current")
        .min_w_0()
        .truncate()
        .text_xs()
        .font_family("monospace")
        .text_color(cx.theme().muted_foreground)
        .child(format!("▸ {text}"))
        .tooltip(move |window, cx| Tooltip::new(all.clone()).build(window, cx))
}

/// The last minute's speed, while there is enough of it to draw.
fn speed_graph(card: &Card, cx: &App) -> Option<AnyElement> {
    use gpui_kit::component::chart::AreaChart;
    let trail = card.pace.as_ref()?.trail();
    if trail.len() < 2 {
        return None;
    }
    let theme = cx.theme();
    let points: Vec<(String, f64)> = trail
        .iter()
        .map(|&(t, b)| (format!("{} s", t / 1000), b as f64))
        .collect();
    Some(
        div()
            .flex_none()
            .w(px(240.))
            .h(px(52.))
            .child(
                AreaChart::new(points)
                    .id(("card-speed", card.row.id))
                    .x(|p: &(String, f64)| SharedString::from(p.0.clone()))
                    .y(|p: &(String, f64)| p.1)
                    .stroke(theme.primary)
                    .fill(theme.primary.opacity(0.18))
                    .linear()
                    .x_axis(false)
                    .grid(false)
                    .interactive(false)
                    .appear(false),
            )
            .into_any_element(),
    )
}

/// A job's state as a mark in a tinted square: the state never rests on
/// color alone (the badge says it too).
fn status_mark(status: RowStatus, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let sem = crate::palette::semantic(cx);
    let icon =
        |name: Icon, color: Hsla| Icon::new(name).small().text_color(color).into_any_element();
    let (mark, tint) = match status {
        RowStatus::Running | RowStatus::Cancelling => (
            Spinner::new()
                .small()
                .color(theme.primary)
                .into_any_element(),
            theme.primary,
        ),
        RowStatus::Done => (icon(IconName::Check.into(), sem.done), sem.done),
        RowStatus::NeedsDecision => (
            icon(IconName::TriangleAlert.into(), sem.attention),
            sem.attention,
        ),
        RowStatus::DoneWithErrors => (icon(IconName::CircleAlert.into(), sem.failed), sem.failed),
        RowStatus::Failed => (icon(IconName::Close.into(), sem.failed), sem.failed),
        RowStatus::Cancelled => (
            icon(IconName::Ban.into(), theme.muted_foreground),
            theme.muted_foreground,
        ),
        RowStatus::Interrupted => (
            icon(IconName::CircleAlert.into(), theme.muted_foreground),
            theme.muted_foreground,
        ),
        RowStatus::Draft => (
            icon(
                gpui_kit::assets::IconName::CircleDashed.into(),
                theme.muted_foreground,
            ),
            theme.muted_foreground,
        ),
        RowStatus::Queued => (
            icon(
                gpui_kit::assets::IconName::Clock.into(),
                theme.muted_foreground,
            ),
            theme.muted_foreground,
        ),
        RowStatus::Paused => (
            icon(IconName::Pause.into(), theme.muted_foreground),
            theme.muted_foreground,
        ),
        RowStatus::Waiting => (
            icon(gpui_kit::assets::IconName::Clock.into(), sem.attention),
            sem.attention,
        ),
    };
    div()
        .flex_none()
        .size_8()
        .rounded_md()
        .flex()
        .items_center()
        .justify_center()
        .bg(tint.opacity(0.12))
        .child(mark)
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// A card's commands on right-click: the same as its buttons and the
/// panel offer, so none of them depends on the menu.
fn card_menu(
    menu: PopupMenu,
    row: &JobRow,
    view: WeakEntity<JobsView>,
    link: AgentLink,
) -> PopupMenu {
    let id = row.id;
    if row.status == RowStatus::Draft {
        let (start, delete) = (view.clone(), view);
        return menu
            .item(PopupMenuItem::new("Start").on_click(move |_, window, cx| {
                let _ = start.update(cx, |v, cx| v.start_draft(id, window, cx));
            }))
            .separator()
            .item(
                PopupMenuItem::new("Delete draft")
                    .danger()
                    .on_click(move |_, window, cx| {
                        let _ = delete.update(cx, |v, cx| v.delete_draft(id, window, cx));
                    }),
            );
    }
    let dest = row.dest.clone();
    let (open, again, resume) = (view.clone(), view.clone(), view);
    let pause_link = link.clone();
    menu.item(
        PopupMenuItem::new("Open details").on_click(move |_, window, cx| {
            let _ = open.update(cx, |v, cx| v.open_detail(id, window, cx));
        }),
    )
    .item(
        PopupMenuItem::new("Open target folder")
            .on_click(move |_, _, cx| cx.open_with_system(std::path::Path::new(&dest))),
    )
    .item(
        PopupMenuItem::new("Copy again…")
            .disabled(!row.can_copy_again)
            .on_click(move |_, window, cx| {
                let _ = again.update(cx, |v, cx| v.copy_again(id, window, cx));
            }),
    )
    .when(row.resumable, |menu| {
        let label = if row.status == RowStatus::Failed {
            "Retry"
        } else {
            "Resume"
        };
        menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
            let _ = resume.update(cx, |v, cx| v.resume(id, window, cx));
        }))
    })
    .when(row.running, |menu| {
        menu.separator()
            .item(
                PopupMenuItem::new("Pause")
                    .disabled(row.cancelling)
                    .on_click(move |_, _, _| pause_link.pause(id)),
            )
            .item(
                PopupMenuItem::new("Cancel")
                    .danger()
                    .disabled(row.cancelling)
                    .on_click({
                        let name = row.source.clone();
                        move |_, window, cx| {
                            confirm_cancel(link.clone(), id, name.clone(), window, cx)
                        }
                    }),
            )
    })
}

/// Ask before cancelling job `id` (`name`): what was copied stays, and
/// running it again continues where it stopped.
fn confirm_cancel(link: AgentLink, id: u64, name: String, window: &mut Window, cx: &mut App) {
    use gpui_kit::component::WindowExt as _;
    window.open_alert_dialog(cx, move |alert, _, _| {
        let link = link.clone();
        alert
            .title(format!("Cancel {name}?"))
            .description(
                "What was copied so far stays. Resume runs it again and copies only \
                 what is missing.",
            )
            .ok_text("Cancel transfer")
            .cancel_text("Keep copying")
            .show_cancel(true)
            .on_ok(move |_, _, _| {
                link.cancel(id);
                true
            })
    });
}

/// The frame of a From or To tile.
fn tile_frame(
    id: (&'static str, u64),
    cx: &App,
) -> impl IntoElement
+ gpui_kit::StatefulInteractiveElement
+ gpui_kit::ParentElement
+ gpui_kit::Styled
+ use<> {
    let theme = cx.theme();
    v_flex()
        .id(id)
        .test_support()
        .flex_1()
        .min_w_0()
        .gap_1p5()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
}

/// A tile's small heading: FROM · THIS PC.
fn tile_label(text: &str, cx: &App) -> impl IntoElement {
    div()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(text.to_uppercase())
}
