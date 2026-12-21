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
use crate::agent_link::AgentLink;
use crate::copy_form::{Field, FormValues};
use crate::model::{JobRow, Pace, RowStatus, detail_title, human_bytes, source_location};

/// What one card shows: the row's words, and what only a card uses (the
/// job itself, its recent speed, a draft's values).
#[derive(Debug, Clone)]
pub struct Card {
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
            Some(job) => detail_title(job).0,
            None => self.row.source.clone(),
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
            RowStatus::Draft => self.draft_body(card, cx),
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
                this.child(self.render_expanded(draft, cx))
            })
            .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                this.card_clicked(id, e.click_count() >= 2, window, cx);
            }))
            .context_menu(move |menu, _, _| {
                card_menu(menu, &menu_row, view.clone(), menu_link.clone())
            })
            .into_any_element()
    }

    /// The card shown open, with its tabs (or a draft's whole setup).
    pub fn expanded(&self, cx: &App) -> Option<u64> {
        if !self.detail_open {
            return None;
        }
        self.panel_draft.or_else(|| self.detail.read(cx).id())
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

    /// What an open card adds: a job's tabs (Details, Files, Log, Setup,
    /// Options), or a draft's whole setup.
    fn render_expanded(&self, draft: bool, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        if draft {
            return div()
                .id("card-setup")
                .test_support()
                .border_t_1()
                .border_color(theme.border)
                .px_4()
                .py_3()
                .child(self.new_copy.clone())
                .into_any_element();
        }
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
        let answers: Vec<_> = sources
            .iter()
            .map(|path| {
                self.link.drop_command(crate::agent_link::DropCommand::Send(
                    gannet_api::v1::SendDropRequest {
                        path: path.clone(),
                        address: target.address.clone(),
                        fingerprint: target.fingerprint.clone(),
                    },
                ))
            })
            .collect();
        self.error = None;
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
                    this.delete_draft(id, window, cx);
                } else {
                    this.error = Some(format!("Couldn't send to {to}: {}", failed.join("; ")));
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
        if open && self.expanded(cx) != Some(id) {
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
            .child(decide("Overwrite", ConflictPolicy::Overwrite, true))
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
            _ => Badge::Muted,
        };
        let mut facts = vec![format!("→ {}", row.dest_short)];
        match row.status {
            RowStatus::Queued => facts.push("waits for the copy to the same disk".into()),
            _ if !row.error.is_empty() => facts.push(row.error.clone()),
            _ => facts.push(row.progress.clone()),
        }
        if !row.running && !row.speed.is_empty() {
            facts.push(row.speed.clone());
        }
        let dest = row.dest.clone();
        let link = self.link.clone();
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
            .when(row.resumable, |this| {
                this.child(
                    Button::new(SharedString::from(format!("resume-{id}")))
                        .small()
                        .outline()
                        .label(if row.status == RowStatus::DoneWithErrors {
                            "Retry failed"
                        } else {
                            "Resume"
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
            .child(self.expand_button(id, cx))
            .into_any_element()
    }

    /// A draft, set up in its card: From → To tiles, then the options as
    /// chips; the rest (filters, streams, another device's exports) opens
    /// with the card.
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
        let missing = crate::drafts::missing(&values);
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
            )
            .child(self.expand_button(id, cx));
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
            .into_any_element()
    }

    /// The From tile: files and folders on this PC (add, take out), or an
    /// export of another device.
    fn source_tile(
        &self,
        id: u64,
        values: &FormValues,
        bound: bool,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let devices: Vec<(String, String)> = self
            .remote
            .read(cx)
            .rows()
            .into_iter()
            .filter_map(|r| r.send_to.clone().map(|a| (r.name.clone(), a)))
            .collect();
        let view = self.view();
        let pick_device = Button::new(("from-device", id))
            .xsmall()
            .ghost()
            .label(if values.local {
                "From a device…"
            } else {
                "Another device…"
            })
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu;
                for (name, address) in &devices {
                    let (view, address) = (view.clone(), address.clone());
                    menu = menu.item(PopupMenuItem::new(format!("{name} ({address})")).on_click(
                        move |_, window, cx| {
                            let address = address.clone();
                            let _ = view.update(cx, |v, cx| {
                                v.draft_from_device(id, &address, window, cx);
                            });
                        },
                    ));
                }
                if devices.is_empty() {
                    menu = menu.item(PopupMenuItem::new("No devices found").disabled(true));
                }
                let view = view.clone();
                menu.separator()
                    .item(
                        PopupMenuItem::new("This PC").on_click(move |_, window, cx| {
                            let _ = view.update(cx, |v, cx| {
                                v.edit_draft(id, window, cx, |d| d.local = true);
                            });
                        }),
                    )
            });
        let tile = tile_frame(("from-tile", id), cx);
        if values.local {
            let label = "From · This PC";
            let sources = values.local_sources.clone();
            let total = sources.len();
            return tile
                .child(tile_label(label, cx))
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
                                    .child("Files or folders, or drop them onto the window"),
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
                        )
                        .child(div().flex_1())
                        .child(pick_device),
                )
                .into_any_element();
        }
        // An export of another device: chosen and browsed in the open card.
        let peer = values.get(Field::Peer).trim().to_owned();
        let export = values.get(Field::Export).trim().to_owned();
        let sub = values.get(Field::SubPath).trim().to_owned();
        let what = match (export.is_empty(), sub.is_empty()) {
            (true, _) => "Choose an export…".to_owned(),
            (false, true) => export,
            (false, false) => format!("{export}/{sub}"),
        };
        let open = self.expanded(cx) == Some(id);
        tile.child(tile_label(
            &format!(
                "From · {}",
                if peer.is_empty() {
                    "a device"
                } else {
                    peer.as_str()
                }
            ),
            cx,
        ))
        .child(
            div()
                .text_base()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .truncate()
                .child(what),
        )
        .child(
            h_flex()
                .gap_1()
                .when(!open || !bound, |this| {
                    this.child(
                        Button::new(("from-browse", id))
                            .xsmall()
                            .ghost()
                            .label("Browse its exports…")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.open_draft(id, window, cx);
                            })),
                    )
                })
                .child(div().flex_1())
                .child(pick_device),
        )
        .into_any_element()
    }

    /// The To tile: a folder on this PC, typed, browsed or recent.
    fn dest_tile(
        &self,
        id: u64,
        values: &FormValues,
        bound: bool,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let dest = values.get(Field::Dest).trim().to_owned();
        let recent = self.new_copy.read(cx).recent_destinations();
        let view = self.view();
        // Another device as the destination: only from this PC, and only
        // while this PC is visible (the other PC copies from it).
        let remote = self.remote.read(cx);
        let visible = remote.is_visible();
        let devices: Vec<crate::copy_form::SendTarget> = remote
            .rows()
            .into_iter()
            .filter(|r| r.cannot_send.is_none())
            .filter_map(|r| {
                r.send_to
                    .clone()
                    .map(|address| crate::copy_form::SendTarget {
                        name: r.name.clone(),
                        address,
                        fingerprint: r.fingerprint.clone(),
                    })
            })
            .collect();
        let why_not = if !values.local {
            Some("Sending works from this PC; a device's export goes to a folder here")
        } else if !visible {
            Some("Make this PC visible in Devices & Exports to send: the other PC copies from it")
        } else {
            None
        };
        let device_menu = {
            let view = view.clone();
            Button::new(("dest-device", id))
                .xsmall()
                .ghost()
                .label(if values.send_to.is_some() {
                    "Another device…"
                } else {
                    "To a device…"
                })
                .dropdown_caret(true)
                .disabled(why_not.is_some())
                .when_some(why_not, |b, why| b.tooltip(why))
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = menu;
                    for target in &devices {
                        let (view, target) = (view.clone(), target.clone());
                        menu = menu.item(
                            PopupMenuItem::new(format!("{} ({})", target.name, target.address))
                                .on_click(move |_, window, cx| {
                                    let target = target.clone();
                                    let _ = view.update(cx, |v, cx| {
                                        v.edit_draft(id, window, cx, move |d| {
                                            d.send_to = Some(target);
                                        });
                                    });
                                }),
                        );
                    }
                    if devices.is_empty() {
                        menu = menu.item(PopupMenuItem::new("No devices found").disabled(true));
                    }
                    let view = view.clone();
                    menu.separator()
                        .item(PopupMenuItem::new("A folder on this PC").on_click(
                            move |_, window, cx| {
                                let _ = view.update(cx, |v, cx| {
                                    v.edit_draft(id, window, cx, |d| d.send_to = None);
                                });
                            },
                        ))
                })
        };
        if let Some(target) = &values.send_to {
            return tile_frame(("to-tile", id), cx)
                .child(tile_label(&format!("To · {}", target.name), cx))
                .child(
                    div()
                        .text_base()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .truncate()
                        .child(target.name.clone()),
                )
                .child(
                    div().text_xs().text_color(theme.muted_foreground).child(
                        "Lands in its receive folder, or its user picks one when accepting.",
                    ),
                )
                .child(h_flex().child(div().flex_1()).child(device_menu))
                .into_any_element();
        }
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
        let field = if bound {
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
            div()
                .id(("dest-text", id))
                .text_base()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .truncate()
                .when(dest.is_empty(), |this| this.text_color(theme.primary))
                .child(if dest.is_empty() {
                    "Choose a folder…".to_owned()
                } else {
                    dest.clone()
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.bind_draft(id, window, cx);
                }))
                .into_any_element()
        };
        tile_frame(("to-tile", id), cx)
            .child(tile_label("To · This PC", cx))
            .child(field)
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new(("dest-browse", id))
                            .xsmall()
                            .ghost()
                            .label("Browse…")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.browse_draft_dest(id, window, cx);
                            })),
                    )
                    .child(recent_menu)
                    .child(div().flex_1())
                    .child(device_menu),
            )
            .into_any_element()
    }

    /// The options as chips: existing files, Copy or Move, read back,
    /// what to keep, and the rest in the open card.
    fn option_chips(&self, id: u64, values: &FormValues, cx: &Context<'_, Self>) -> AnyElement {
        if values.send_to.is_some() {
            return div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(
                    "The other PC copies it with its own settings: it reads every file from \
                     this one and checks each against this PC's hash.",
                )
                .into_any_element();
        }
        let view = self.view();
        let policy = values.on_conflict;
        let title = crate::copy_form::POLICIES
            .iter()
            .find(|(p, _)| *p == policy)
            .map_or("Skip identical", |(_, t)| t);
        let policy_chip = {
            let view = view.clone();
            Button::new(SharedString::from(format!("policy-{id}")))
                .xsmall()
                .outline()
                .label(format!("Existing files: {title}"))
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = menu.min_w(px(340.));
                    for (p, t) in crate::copy_form::POLICIES {
                        let view = view.clone();
                        let help = crate::copy_form::policy_help(p);
                        menu = menu.item(
                            PopupMenuItem::element(move |_, cx| {
                                v_flex().py_0p5().child(div().text_sm().child(t)).child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(help),
                                )
                            })
                            .accessibility_label(t)
                            .checked(p == policy)
                            .on_click(move |_, window, cx| {
                                let _ = view.update(cx, |v, cx| {
                                    v.edit_draft(id, window, cx, move |d| d.on_conflict = p);
                                });
                            }),
                        );
                    }
                    menu
                })
        };
        let toggle =
            |key: &'static str, label: String, on: bool, set: fn(&mut FormValues, bool)| {
                Button::new(SharedString::from(format!("{key}-{id}")))
                    .xsmall()
                    .outline()
                    .label(label)
                    .selected(on)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.edit_draft(id, window, cx, move |d| set(d, !on));
                    }))
            };
        let keep = match (values.keep_created, values.keep_attributes) {
            (false, false) => "times",
            (true, false) => "times, created",
            (false, true) => "times, attributes",
            (true, true) => "times, created, attributes",
        };
        let filters = values.filters_set();
        h_flex()
            .gap_1p5()
            .flex_wrap()
            .child(policy_chip)
            .when(values.local, |this| {
                this.child(toggle(
                    "chip-move",
                    if values.move_sources {
                        "Move".into()
                    } else {
                        "Copy".into()
                    },
                    values.move_sources,
                    |d, on| d.move_sources = on,
                ))
            })
            .child(toggle(
                "chip-verify",
                format!("Read back: {}", if values.verify { "on" } else { "off" }),
                values.verify,
                |d, on| d.verify = on,
            ))
            .child({
                let (view, created, attributes) =
                    (view.clone(), values.keep_created, values.keep_attributes);
                Button::new(SharedString::from(format!("chip-keep-{id}")))
                    .xsmall()
                    .outline()
                    .label(format!("Keep: {keep}"))
                    .dropdown_caret(true)
                    .dropdown_menu(move |menu, _, _| {
                        let (v1, v2) = (view.clone(), view.clone());
                        menu.item(
                            PopupMenuItem::new("Modification times (always)")
                                .checked(true)
                                .disabled(true),
                        )
                        .item(
                            PopupMenuItem::new("Creation times")
                                .checked(created)
                                .on_click(move |_, window, cx| {
                                    let _ = v1.update(cx, |v, cx| {
                                        v.edit_draft(id, window, cx, move |d| {
                                            d.keep_created = !created
                                        });
                                    });
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Attributes")
                                .checked(attributes)
                                .on_click(move |_, window, cx| {
                                    let _ = v2.update(cx, |v, cx| {
                                        v.edit_draft(id, window, cx, move |d| {
                                            d.keep_attributes = !attributes
                                        });
                                    });
                                }),
                        )
                    })
            })
            .child(
                Button::new(SharedString::from(format!("chip-more-{id}")))
                    .xsmall()
                    .ghost()
                    .label(if filters == 0 {
                        "Filters and more…".to_owned()
                    } else {
                        format!("Filters ({filters}) and more…")
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.open_draft(id, window, cx);
                    })),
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
        self.selected_id = Some(id);
        self.seen_revision = None;
        self.refresh(cx);
    }

    /// Copy draft `id` from the device at `address`: the card opens on
    /// its exports.
    fn draft_from_device(
        &mut self,
        id: u64,
        address: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let peer = address.to_owned();
        self.edit_draft(id, window, cx, move |d| {
            d.local = false;
            d.set(Field::Peer, peer);
        });
        self.open_draft(id, window, cx);
        let address = address.to_owned();
        self.new_copy
            .update(cx, |form, cx| form.browse_peer(&address, window, cx));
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
    /// if the form finds something to fix, the panel opens on the draft.
    pub fn start_draft(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        let values = if self.panel_draft == Some(id) {
            Some(self.new_copy.read(cx).values().clone())
        } else {
            self.drafts.get(id).map(|d| d.values.clone())
        };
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
        }
        let was_open = self.detail_open;
        self.quiet_start = !was_open;
        self.new_copy.update(cx, |form, cx| form.submit(window, cx));
        let refused = !self.new_copy.read(cx).is_submitting() && self.panel_draft == Some(id);
        if refused && !was_open {
            // Refused before it reached the agent: open the card on its
            // setup, which says what to fix.
            self.quiet_start = false;
            self.panel_draft = None;
            self.open_draft(id, window, cx);
            self.new_copy.update(cx, |form, cx| form.submit(window, cx));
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
                    this.error = Some(format!("Couldn't run job {id} again: {e}"));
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
        let (open, start, delete) = (view.clone(), view.clone(), view);
        return menu
            .item(
                PopupMenuItem::new("Set up…").on_click(move |_, window, cx| {
                    let _ = open.update(cx, |v, cx| v.open_draft(id, window, cx));
                }),
            )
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
        PopupMenuItem::new("Open destination folder")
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
        menu.item(PopupMenuItem::new("Resume").on_click(move |_, window, cx| {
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
fn tile_frame(id: (&'static str, u64), cx: &App) -> gpui_kit::Stateful<gpui_kit::Div> {
    let theme = cx.theme();
    v_flex()
        .id(id)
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
