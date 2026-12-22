//! The pane below the table: the selected transfer. A job shows where from
//! and to, how far it is and its speed so far, then its files, options and
//! log; a draft is set up here; what another PC offers is answered here.

use gannet_api::v1::DropState;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    menu::{PopupMenu, PopupMenuItem},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, Bounds, ClipboardItem, Context, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, PathBuilder, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, WeakEntity, Window, canvas, div, fill, point, prelude::FluentBuilder as _,
    px, size,
};

use super::JobsView;
use super::cards::{Card, ended_time};
use crate::agent_link::{AgentLink, DropCommand, TargetSpace};
use crate::model::{
    Pace, RowStatus, SpeedGraph, human_bytes, is_running, source_location, thousands,
    time_left_text, time_left_with,
};

/// The height of the speed graph.
const GRAPH_HEIGHT: f32 = 56.;

impl JobsView {
    /// The pane for the selected transfer, `width` wide.
    pub(super) fn render_pane(&self, width: f32, cx: &Context<'_, Self>) -> AnyElement {
        let body = match &self.shown {
            _ if self.several_selected() => self.several_pane(cx),
            None => div()
                .p_3()
                .text_color(cx.theme().muted_foreground)
                .child(if self.selected_id.is_some() {
                    "Waiting for the agent…"
                } else {
                    "Select a transfer to see it here."
                })
                .into_any_element(),
            Some(card) if card.offer.is_some() => self.offer_pane(card, cx),
            Some(card) if card.sent.is_some() => self.sent_pane(card, cx),
            Some(card) if card.outbound.is_some() => self.outbound_pane(card, cx),
            Some(card) if card.row.status == RowStatus::Draft => self.draft_pane(card, width, cx),
            Some(card) => self.job_pane(card, cx),
        };
        div()
            .id("detail-pane")
            .test_support()
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .text_sm()
            .child(body)
            .into_any_element()
    }

    fn job_pane(&self, card: &Card, cx: &Context<'_, Self>) -> AnyElement {
        let row = &card.row;
        let source = card
            .job
            .as_ref()
            .map_or_else(|| row.source.clone(), source_location);
        let to = h_flex()
            .min_w_0()
            .gap_1()
            .child(div().min_w_0().truncate().child(row.dest.clone()))
            .child(copy_path("to-copy", &row.dest))
            .children(self.space_after(card).map(|text| {
                div()
                    .flex_none()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("· {text}"))
            }));
        let from = h_flex()
            .min_w_0()
            .gap_1()
            .child(div().min_w_0().truncate().child(source.clone()))
            .child(copy_path("from-copy", &source));
        v_flex()
            .size_full()
            .child(
                v_flex()
                    .flex_none()
                    .px_2()
                    .pt_1p5()
                    .gap_1()
                    .child(place("From", from, cx))
                    .child(place("To", to, cx))
                    .child(self.stats_line(card, cx))
                    .children(card.graph.as_ref().and_then(|g| speed_graph(g, cx))),
            )
            .child(div().flex_1().min_h_0().child(self.detail.clone()))
            .into_any_element()
    }

    /// How far it is, or how it ended, with the commands that fit.
    fn stats_line(&self, card: &Card, cx: &Context<'_, Self>) -> AnyElement {
        let row = &card.row;
        let id = row.id;
        let dim = cx.theme().muted_foreground;
        let sem = crate::palette::semantic(cx);
        let running = matches!(row.status, RowStatus::Running | RowStatus::Cancelling);
        let line = h_flex()
            .id(SharedString::from(format!("job-stats-{id}")))
            .test_support()
            .aria_label(row.progress.clone())
            .gap_1p5()
            .min_w_0()
            .min_h(px(24.));
        if let Some(job) = card.job.as_ref().filter(|j| running && j.bytes_total > 0) {
            let speed = card.pace.as_ref().and_then(Pace::speed);
            let mut facts = vec![if row.reading_back {
                format!(
                    "{} of {} read back",
                    human_bytes(job.bytes_read_back),
                    human_bytes(job.bytes_to_read_back)
                )
            } else {
                format!(
                    "{} of {}",
                    human_bytes(job.bytes_done),
                    human_bytes(job.bytes_total)
                )
            }];
            facts.extend(Some(row.speed.clone()).filter(|s| !s.is_empty()));
            facts.extend(time_left_with(job, speed).map(time_left_text));
            let mut how = Vec::new();
            if job.streams > 0 {
                how.push(format!(
                    "{} stream{}",
                    job.streams,
                    if job.streams == 1 { "" } else { "s" }
                ));
            }
            how.push(
                if job.request.as_ref().is_some_and(|r| r.verify_read_back) {
                    "every file read back"
                } else {
                    "every file checked"
                }
                .to_owned(),
            );
            return line
                .child(
                    div()
                        .text_base()
                        .text_color(gpui_kit::white())
                        .child(format!("{:.0}%", row.percent.floor())),
                )
                .child(div().min_w_0().truncate().child(facts.join(" · ")))
                .child(div().flex_1())
                .child(div().flex_none().text_color(dim).child(how.join(" · ")))
                .into_any_element();
        }
        // Why a failed copy failed, in words; the agent's own on hover.
        let help = (row.status == RowStatus::Failed && !row.error.is_empty())
            .then(|| crate::model::failure_help(&row.error, &row.dest));
        let change_target = row.can_copy_again && help.as_ref().is_some_and(|h| h.change_target);
        let color = match row.status {
            RowStatus::Failed | RowStatus::DoneWithErrors => sem.failed,
            RowStatus::NeedsDecision | RowStatus::Waiting => sem.attention,
            _ => cx.theme().foreground,
        };
        let text = match help {
            Some(help) => {
                let said = SharedString::from(row.error.clone());
                div()
                    .id(SharedString::from(format!("failure-{id}")))
                    .test_support()
                    .aria_label(help.text.clone())
                    .min_w_0()
                    .text_color(color)
                    .child(help.text)
                    .tooltip(move |window, cx| Tooltip::new(said.clone()).build(window, cx))
                    .into_any_element()
            }
            None => div()
                .min_w_0()
                .truncate()
                .text_color(color)
                .child(row.progress.clone())
                .into_any_element(),
        };
        let link = self.link.clone();
        line.child(super::table::mark(card, cx))
            .child(text)
            .children(ended_time(card, cx))
            .child(div().flex_1())
            .child(
                div().flex_none().text_color(dim).child(
                    [
                        card.job.as_ref().and_then(crate::model::took),
                        (!row.speed.is_empty()).then(|| format!("{} on average", row.speed)),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · "),
                ),
            )
            .when(row.status == RowStatus::Waiting, |this| {
                this.child(
                    small_button(format!("stop-trying-{id}"), "Stop trying")
                        .on_click(move |_, _, _| link.cancel(id)),
                )
            })
            .when(change_target, |this| {
                this.child(
                    small_button(format!("change-target-{id}"), "Change target…").on_click(
                        cx.listener(move |this, _, window, cx| this.change_target(id, window, cx)),
                    ),
                )
            })
            .when(
                row.can_copy_again && matches!(row.status, RowStatus::Done | RowStatus::Cancelled),
                |this| {
                    this.child(
                        small_button(format!("copy-again-{id}"), "Copy again…").on_click(
                            cx.listener(move |this, _, window, cx| this.copy_again(id, window, cx)),
                        ),
                    )
                },
            )
            .when(row.resumable, |this| {
                this.child(
                    small_button(format!("resume-{id}"), resume_word(row.status)).on_click(
                        cx.listener(move |this, _, window, cx| this.resume(id, window, cx)),
                    ),
                )
            })
            .into_any_element()
    }

    /// "2.1 TB free, 1.9 TB after this copy", while it runs.
    fn space_after(&self, card: &Card) -> Option<String> {
        let job = card.job.as_ref().filter(|j| is_running(j))?;
        let TargetSpace::There { free, .. } = *self.disk_space.get(job.dest.trim())? else {
            return None;
        };
        let to_come = job.bytes_total.saturating_sub(job.bytes_done);
        Some(match free.checked_sub(to_come) {
            Some(after) if job.bytes_total > 0 => format!(
                "{} free, {} after this copy",
                human_bytes(free),
                human_bytes(after)
            ),
            _ => format!("{} free", human_bytes(free)),
        })
    }

    /// Something this PC sent: to whom, where it stands, and Take back while
    /// the other PC has not taken it.
    fn sent_pane(&self, card: &Card, cx: &Context<'_, Self>) -> AnyElement {
        let Some(d) = &card.sent else {
            return div().into_any_element();
        };
        let row = &card.row;
        let state = DropState::try_from(d.state).unwrap_or(DropState::Unspecified);
        let mut facts = vec![row.state.to_owned()];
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
        let (link, token) = (self.link.clone(), d.token.clone());
        let take_back = can_take_back(card).then(|| {
            small_button(format!("take-back-{}", row.id), "Take back")
                .on_click(move |_, _, _| {
                    drop(link.drop_command(DropCommand::Cancel(token.clone())));
                })
                .into_any_element()
        });
        facts_pane(
            card,
            d.path.clone(),
            d.device_name.clone(),
            facts.join(" · "),
            take_back.into_iter().collect(),
            cx,
        )
    }

    /// Another PC copying from one of this PC's exports: who, what, how far,
    /// and Stop while it runs.
    fn outbound_pane(&self, card: &Card, cx: &Context<'_, Self>) -> AnyElement {
        let Some(o) = &card.outbound else {
            return div().into_any_element();
        };
        let row = &card.row;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let secs = now.saturating_sub(o.started_unix).max(1);
        let mut facts = vec![row.state.to_owned(), row.progress.clone()];
        if !card.ended {
            facts.push(format!("{}/s", human_bytes(o.bytes_sent / secs)));
        }
        let (link, id) = (self.link.clone(), o.id);
        let stop = (!card.ended).then(|| {
            small_button(format!("stop-out-{}", row.id), "Stop sending")
                .disabled(o.stopped)
                .on_click(move |_, _, _| link.stop_outbound(id))
                .into_any_element()
        });
        facts_pane(
            card,
            format!("your export “{}”", row.progress_detail),
            row.dest.clone(),
            facts.join(" · "),
            stop.into_iter().collect(),
            cx,
        )
    }

    /// Another PC wants to send something: Accept (into the receive folder,
    /// or one picked), Decline, and for a trusted PC "Always accept".
    fn offer_pane(&self, card: &Card, cx: &Context<'_, Self>) -> AnyElement {
        let Some(o) = &card.offer else {
            return div().into_any_element();
        };
        let busy = self.remote.read(cx).is_busy(&format!("offer-{}", o.id));
        let ask = o.dest.is_empty();
        let mut facts = vec![format!("Wants to send {}", o.what)];
        if !o.error.is_empty() {
            facts.push(format!("the last copy failed: {}", o.error));
        }
        let accept = |to: bool| {
            let o = o.clone();
            cx.listener(move |this: &mut Self, _, window, cx| {
                this.remote.update(cx, |r, cx| r.accept(&o, to, window, cx));
            })
        };
        let mut buttons = vec![
            Button::new(SharedString::from(format!("offer-accept-{}", o.id)))
                .small()
                .primary()
                .label(if ask { "Accept to…" } else { "Accept" })
                .loading(busy)
                .disabled(busy)
                .on_click(accept(false))
                .into_any_element(),
        ];
        if !ask {
            buttons.push(
                small_button(format!("offer-accept-to-{}", o.id), "Accept to…")
                    .disabled(busy)
                    .on_click(accept(true))
                    .into_any_element(),
            );
        }
        let decline = o.clone();
        buttons.push(
            small_button(format!("offer-decline-{}", o.id), "Decline")
                .disabled(busy)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let o = decline.clone();
                    this.remote
                        .update(cx, |r, cx| r.decline(o.id, &o.from, window, cx));
                }))
                .into_any_element(),
        );
        if o.trusted {
            let always = o.clone();
            buttons.push(
                small_button(format!("offer-always-{}", o.id), "Always accept from it")
                    .tooltip("Take what it sends without asking from now on")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let o = always.clone();
                        this.remote.update(cx, |r, cx| {
                            r.always_accept(o.fingerprint.clone(), &o.from, window, cx);
                            r.accept(&o, false, window, cx);
                        });
                    }))
                    .into_any_element(),
            );
        }
        facts_pane(
            card,
            format!("{} › {}", o.from, o.item),
            if ask {
                "a folder you choose".to_owned()
            } else {
                o.dest.clone()
            },
            facts.join(" · "),
            buttons,
            cx,
        )
    }
}

/// The pane of a transfer that has no files or log here: where from and to,
/// a line on where it stands, and what can be done.
fn facts_pane(
    card: &Card,
    from: String,
    to: String,
    line: String,
    buttons: Vec<AnyElement>,
    cx: &App,
) -> AnyElement {
    let text = |t: String| div().min_w_0().truncate().child(t);
    v_flex()
        .px_2()
        .pt_1p5()
        .gap_1()
        .child(place("From", text(from), cx))
        .child(place("To", text(to), cx))
        .child(
            h_flex()
                .min_h(px(24.))
                .gap_1p5()
                .min_w_0()
                .child(super::table::mark(card, cx))
                .child(text(line))
                .children(ended_time(card, cx)),
        )
        .when(card.row.running && card.row.show_bar, |this| {
            let color = crate::palette::semantic(cx).outbound.opacity(0.55);
            let percent = format!("{:.0}%", card.row.percent.floor());
            this.child(crate::ui::bar(card.row.percent / 100., percent, color, cx))
        })
        .when(!buttons.is_empty(), |this| {
            this.child(h_flex().pt_1().gap_1p5().children(buttons))
        })
        .into_any_element()
}

/// "From  …" and "To  …", one under the other.
fn place(label: &'static str, what: impl IntoElement, cx: &App) -> impl IntoElement {
    h_flex()
        .min_w_0()
        .h(px(22.))
        .child(
            div()
                .flex_none()
                .w(px(48.))
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(what))
}

fn copy_path(id: &'static str, path: &str) -> impl IntoElement {
    let path = path.to_owned();
    Button::new(id)
        .xsmall()
        .ghost()
        .icon(IconName::Copy)
        .tooltip("Copy path")
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
        })
}

fn small_button(id: String, label: &'static str) -> Button {
    Button::new(SharedString::from(id)).small().label(label)
}

/// What running a job again is called, by how it ended.
pub fn resume_word(status: RowStatus) -> &'static str {
    match status {
        RowStatus::DoneWithErrors => "Retry failed",
        RowStatus::Failed => "Retry",
        RowStatus::Waiting => "Try now",
        _ => "Resume",
    }
}

/// Whether a sent transfer can still be taken back.
pub fn can_take_back(card: &Card) -> bool {
    card.sent.as_ref().is_some_and(|d| {
        matches!(
            DropState::try_from(d.state),
            Ok(DropState::DropPreparing | DropState::DropOffered)
        )
    })
}

/// The speed of the whole copy: how much is done to the right, the speed up.
fn speed_graph(graph: &SpeedGraph, cx: &App) -> Option<AnyElement> {
    let points = graph.points().to_vec();
    if points.len() < 2 {
        return None;
    }
    let theme = cx.theme();
    let track = crate::palette::semantic(cx).track;
    let (line, area, rule): (Hsla, Hsla, Hsla) = (
        theme.link,
        theme.progress_bar.opacity(0.75),
        theme.chart_grid,
    );
    let top = graph.top();
    Some(
        div()
            .relative()
            .w_full()
            .h(px(GRAPH_HEIGHT))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| {
                        let (left, bottom) = (bounds.left(), bounds.bottom());
                        window.paint_quad(fill(bounds, track));
                        for i in 1..4 {
                            let y = bounds.top() + bounds.size.height * (i as f32 / 4.);
                            window.paint_quad(fill(
                                Bounds::new(point(left, y), size(bounds.size.width, px(1.))),
                                rule,
                            ));
                        }
                        let at = |&(share, speed): &(f32, u64)| {
                            point(
                                left + bounds.size.width * share,
                                bottom - bounds.size.height * (speed as f32 / top as f32),
                            )
                        };
                        let (first, last) = (at(&points[0]), at(&points[points.len() - 1]));
                        let mut below = PathBuilder::fill();
                        let mut edge = PathBuilder::stroke(px(1.5));
                        below.move_to(point(first.x, bottom));
                        edge.move_to(first);
                        for p in &points {
                            below.line_to(at(p));
                            edge.line_to(at(p));
                        }
                        below.line_to(point(last.x, bottom));
                        below.close();
                        if let (Ok(below), Ok(edge)) = (below.build(), edge.build()) {
                            window.paint_path(below, area);
                            window.paint_path(edge, line);
                        }
                        window.paint_quad(fill(
                            Bounds::new(
                                point(last.x, bounds.top()),
                                size(px(1.), bounds.size.height),
                            ),
                            line,
                        ));
                    },
                )
                .size_full(),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .border_1()
                    .border_color(theme.border),
            )
            .child(
                div()
                    .absolute()
                    .right(px(6.))
                    .top(px(2.))
                    .text_size(px(10.5))
                    .text_color(theme.muted_foreground)
                    .child(top_label(top)),
            )
            .into_any_element(),
    )
}

/// "500 MB/s": the top of the graph is a round number.
fn top_label(top: u64) -> String {
    let (n, unit) = if top >= 1_000_000_000 {
        (top / 1_000_000_000, "GB/s")
    } else {
        (top / 1_000_000, "MB/s")
    };
    format!("{} {unit}", thousands(n))
}

/// The commands on right-click while `n` rows are selected.
pub fn several_menu(menu: PopupMenu, n: usize, view: WeakEntity<JobsView>) -> PopupMenu {
    menu.item(
        PopupMenuItem::new(format!("Delete {n} transfers from the list"))
            .danger()
            .on_click(move |_, window, cx| {
                let _ = view.update(cx, |v, cx| v.delete_selected(window, cx));
            }),
    )
}

/// A row's commands on right-click: the same as the toolbar and the pane
/// offer, so none of them depends on the menu.
pub fn row_menu(
    menu: PopupMenu,
    card: &Card,
    view: WeakEntity<JobsView>,
    link: AgentLink,
) -> PopupMenu {
    let row = &card.row;
    let id = row.id;
    let on_view = |f: fn(&mut JobsView, u64, &mut Window, &mut Context<'_, JobsView>)| {
        let view = view.clone();
        move |_: &gpui_kit::ClickEvent, window: &mut Window, cx: &mut App| {
            let _ = view.update(cx, |v, cx| f(v, id, window, cx));
        }
    };
    if row.status == RowStatus::Draft {
        return menu
            .item(PopupMenuItem::new("Start").on_click(on_view(JobsView::start_draft)))
            .separator()
            .item(
                PopupMenuItem::new("Delete draft")
                    .danger()
                    .on_click(on_view(JobsView::delete_draft)),
            );
    }
    let menu =
        menu.item(PopupMenuItem::new("Open details").on_click(on_view(JobsView::open_detail)));
    let delete = super::selection::can_delete(card).then(|| {
        PopupMenuItem::new("Delete from the list")
            .danger()
            .on_click(on_view(|v, id, window, cx| {
                v.delete_rows(vec![id], window, cx);
            }))
    });
    if card.job.is_none() {
        // Sent, offered or copied by another PC.
        let menu = menu.when(can_cancel(card), |menu| {
            menu.separator().item(
                PopupMenuItem::new(if card.sent.is_some() {
                    "Take back"
                } else {
                    "Stop sending"
                })
                .danger()
                .on_click(on_view(JobsView::cancel_row)),
            )
        });
        return match delete {
            Some(delete) => menu.separator().item(delete),
            None => menu,
        };
    }
    let dest = row.dest.clone();
    menu.item(
        PopupMenuItem::new("Open target folder")
            .on_click(move |_, _, cx| cx.open_with_system(std::path::Path::new(&dest))),
    )
    .item(
        PopupMenuItem::new("Copy again…")
            .disabled(!row.can_copy_again)
            .on_click(on_view(JobsView::copy_again)),
    )
    .when(row.resumable, |menu| {
        menu.item(PopupMenuItem::new(resume_word(row.status)).on_click(on_view(JobsView::resume)))
    })
    .when(row.running, |menu| {
        menu.separator()
            .item(
                PopupMenuItem::new("Pause")
                    .disabled(row.cancelling)
                    .on_click(move |_, _, _| link.pause(id)),
            )
            .item(
                PopupMenuItem::new("Cancel")
                    .danger()
                    .disabled(row.cancelling)
                    .on_click(on_view(JobsView::cancel_row)),
            )
    })
    .when_some(delete, |menu, delete| menu.separator().item(delete))
}

/// Whether Cancel does something for `card`: a job that runs or waits,
/// something sent that nobody took yet, another PC's copy from this one.
pub fn can_cancel(card: &Card) -> bool {
    if card.sent.is_some() {
        can_take_back(card)
    } else if let Some(o) = &card.outbound {
        !card.ended && !o.stopped
    } else {
        card.job.is_some()
            && !card.row.cancelling
            && (card.row.running || card.row.status == RowStatus::Waiting)
    }
}

/// Ask before cancelling job `id` (`name`): what was copied stays, and
/// running it again continues where it stopped.
pub fn confirm_cancel(link: AgentLink, id: u64, name: String, window: &mut Window, cx: &mut App) {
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
