//! A transfer to several targets. The agent has a job for each target; here
//! they are one row, and the pane lists them, each with how far it is and
//! its own commands. The tabs below are about the one selected there.

use std::collections::HashMap;

use gpui_kit::component::notification::Notification;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window, div,
    prelude::FluentBuilder as _, px,
};

use super::cards::Card;
use super::{JobsView, pane, table};
use crate::model::{
    JobFilter, JobRow, Pace, RowStatus, Snapshot, fit_path, group_of, human_bytes, is_left_out,
    is_move, rate, status_of_all, thousands,
};

/// Row ids of transfers to several targets: made of the copy's name, so they
/// stay while its targets are resumed as new jobs.
const GROUP_BASE: u64 = 1 << 58;

/// The targets listed at a time; more are reached by scrolling.
const LISTED: f32 = 4.5;
const LINE: f32 = 24.;

/// Below this width the list leaves out the space that will be free.
const NARROW: f32 = 960.;

fn row_id(group: &str) -> u64 {
    GROUP_BASE | (super::selection::hash(group.bytes()) & (GROUP_BASE - 1))
}

/// Whether `id` is the row of a transfer to several targets.
pub(super) fn is_group(id: u64) -> bool {
    (GROUP_BASE..GROUP_BASE << 1).contains(&id)
}

/// Which target of its copy `card`'s job is.
fn place(card: &Card) -> u32 {
    let request = card.job.as_ref().and_then(|j| j.request.as_ref());
    request.map_or(0, |r| r.place)
}

/// Put the rows of one copy's targets together: the rows to show, in the
/// same order, and the cards of those that stand for several.
pub(super) fn gather(rows: Vec<JobRow>, snapshot: &Snapshot) -> (Vec<JobRow>, Vec<Card>) {
    let group = |row: &JobRow| {
        let job = snapshot.jobs.get(&row.id)?;
        group_of(job).map(str::to_owned)
    };
    let mut copies: HashMap<String, Vec<Card>> = HashMap::new();
    for row in &rows {
        if let Some(name) = group(row) {
            let card = Card::of_job(row.clone(), snapshot);
            copies.entry(name).or_default().push(card);
        }
    }
    // The others were taken out of the agent's list: this one is a row like
    // any other.
    copies.retain(|_, targets| targets.len() > 1);
    let mut kept = Vec::new();
    let mut cards = Vec::new();
    for row in rows {
        let name = group(&row);
        match name.as_ref().and_then(|name| copies.remove(name)) {
            Some(mut targets) => {
                targets.sort_by_key(place);
                let name = name.unwrap_or_default();
                let card = together(row_id(&name), targets);
                kept.push(card.row.clone());
                cards.push(card);
            }
            // Already part of the one above.
            None if name.is_some_and(|n| cards.iter().any(|c| c.row.id == row_id(&n))) => {}
            None => kept.push(row),
        }
    }
    (kept, cards)
}

/// The card of a copy to `targets`, with row `id`.
fn together(id: u64, targets: Vec<Card>) -> Card {
    // One the user gave up does not count, unless there is nothing else.
    let mut counted: Vec<&Card> = targets.iter().filter(|t| !t.is_left_out()).collect();
    if counted.is_empty() {
        counted = targets.iter().collect();
    }
    let statuses: Vec<RowStatus> = counted.iter().map(|t| t.row.status).collect();
    let status = status_of_all(&statuses);
    // How far it is: that of the targets it is about now.
    let open: Vec<&Card> = counted
        .iter()
        .copied()
        .filter(|t| t.row.status == status)
        .collect();
    let all = |is: fn(&JobRow) -> bool| !open.is_empty() && open.iter().all(|t| is(&t.row));
    let reading_back = all(|r| r.reading_back);
    let saving_list = all(|r| r.saving_list);
    let share = |t: &Card| {
        // It has everything while others still copy.
        let ahead = (t.row.reading_back && !reading_back) || (t.row.saving_list && !saving_list);
        if ahead { 100. } else { t.row.percent }
    };
    let percent = open.iter().map(|t| share(t)).sum::<f32>() / open.len().max(1) as f32;
    // What goes to all of them is read once: the fastest, not the sum.
    let fastest = open.iter().max_by_key(|t| t.bytes_per_second());
    let mut row = JobRow {
        id,
        status,
        state: status.label(),
        running: targets.iter().any(|t| t.row.running),
        resumable: !resumable(&targets).is_empty(),
        cancelling: status == RowStatus::Cancelling,
        percent,
        reading_back,
        saving_list,
        show_bar: open.iter().any(|t| t.row.show_bar),
        speed: fastest.map(|t| t.row.speed.clone()).unwrap_or_default(),
        dest_short: format!("{} targets", targets.len()),
        error: String::new(),
        ..targets[0].row.clone()
    };
    let when = targets.iter().filter_map(|t| t.when).max();
    row.progress = progress(&targets, &row);
    Card {
        when: when.filter(|_| status.rank() == 3),
        job: targets[0].job.clone(),
        row,
        pace: None,
        graph: None,
        draft: None,
        sent: None,
        outbound: None,
        ended: false,
        offer: None,
        targets: targets.into(),
    }
}

/// How many of `targets` have a verified copy.
fn verified(targets: &[Card]) -> usize {
    let done = targets.iter().filter(|t| t.row.status == RowStatus::Done);
    done.count()
}

/// "Verified" once all targets are, else how many.
pub(super) fn word(targets: &[Card], row: &JobRow) -> String {
    match verified(targets) {
        n if n == targets.len() => "Verified".to_owned(),
        _ if row.status == RowStatus::NeedsDecision => "Needs a decision".to_owned(),
        0 => row.state.to_owned(),
        n => format!("{n} of {} verified", targets.len()),
    }
}

/// "1 failed": what is wrong with some of the targets, the worst first.
pub(super) fn trouble(targets: &[Card]) -> Option<String> {
    let count = |of: &[RowStatus]| {
        let those = |t: &&Card| of.contains(&t.row.status) && !t.is_left_out();
        targets.iter().filter(those).count()
    };
    [
        (
            count(&[RowStatus::Failed, RowStatus::DoneWithErrors]),
            "failed",
        ),
        (count(&[RowStatus::NeedsDecision]), "to decide"),
        (count(&[RowStatus::Waiting]), "waiting"),
        (count(&[RowStatus::Paused]), "paused"),
    ]
    .into_iter()
    .find(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}"))
}

/// What the row says about how far it is, in full.
fn progress(targets: &[Card], row: &JobRow) -> String {
    let mut parts = match row.status {
        RowStatus::Running | RowStatus::Cancelling | RowStatus::Paused
            if targets.iter().any(|t| t.bytes() > 0) =>
        {
            vec![format!("{} {:.0}%", row.state, row.percent.floor())]
        }
        _ => vec![word(targets, row)],
    };
    parts.extend(trouble(targets));
    parts.join(" \u{b7} ")
}

/// The jobs Resume is for: all that did not get everything. Those the user
/// stopped only if nothing else is left.
pub(super) fn resumable(targets: &[Card]) -> Vec<u64> {
    let of = |stopped: bool| -> Vec<u64> {
        targets
            .iter()
            .filter(|t| t.row.resumable && !t.is_left_out())
            .filter(|t| (t.row.status == RowStatus::Cancelled) == stopped)
            .map(|t| t.row.id)
            .collect()
    };
    match of(false) {
        none if none.is_empty() => of(true),
        some => some,
    }
}

/// Whether `filter` shows a transfer to `targets`: by what any of them does
/// or needs, and as finished once all are.
pub(super) fn keeps(filter: JobFilter, targets: &[Card]) -> bool {
    let mut counted = targets.iter().filter(|t| !t.is_left_out());
    match filter {
        JobFilter::All => true,
        JobFilter::Finished => counted.all(|t| filter.keeps(t.row.status)),
        _ => counted.any(|t| filter.keeps(t.row.status)),
    }
}

impl Card {
    /// Whether the user said not to wait for it, one target of a move.
    pub fn is_left_out(&self) -> bool {
        self.job.as_ref().is_some_and(is_left_out)
    }

    fn bytes_per_second(&self) -> u64 {
        let now = self.pace.as_ref().and_then(Pace::speed);
        now.or_else(|| self.job.as_ref().map(rate)).unwrap_or(0)
    }

    /// Whether an unfinished move could go on without this target.
    fn can_leave_out(&self) -> bool {
        use RowStatus::*;
        let job = self.job.as_ref();
        job.is_some_and(|j| is_move(j) && group_of(j).is_some() && !is_left_out(j))
            && !matches!(self.row.status, Done | Running | Cancelling | Queued)
    }
}

impl JobsView {
    /// The card the pane's tabs are about: the selected target's of a
    /// transfer to several, else the row's own.
    pub(super) fn shown_target(&self) -> Option<&Card> {
        let card = self.shown.as_ref()?;
        let chosen = self.target.filter(|(row, _)| *row == card.row.id);
        let target = (card.targets.iter()).find(|t| chosen.is_some_and(|(_, at)| at == place(t)));
        Some(target.or(card.targets.first()).unwrap_or(card))
    }

    /// Card `id`: a row's, or one target's of a row's.
    pub(super) fn card(&self, id: u64) -> Option<&Card> {
        let of = |c: &'_ Card| c.row.id == id;
        self.every_card()
            .chain(&self.shown)
            .flat_map(|c| std::iter::once(c).chain(c.targets.iter()))
            .find(|c| of(c))
    }

    /// The jobs row `id` stands for: one for each target.
    pub(super) fn jobs_of(&self, id: u64) -> Vec<&Card> {
        match self.card(id) {
            Some(card) if card.targets.is_empty() => vec![card],
            Some(card) => card.targets.iter().collect(),
            None => Vec::new(),
        }
    }

    /// A job was selected that is one target of `cards`: select its row, and
    /// it in there.
    pub(super) fn select_row_of_target(&mut self, cards: &[Card]) {
        let Some(id) = self.selected_id.filter(|id| !is_group(*id)) else {
            return;
        };
        for card in cards {
            if let Some(target) = card.targets.iter().find(|t| t.row.id == id) {
                self.selected_id = Some(card.row.id);
                self.target = Some((card.row.id, place(target)));
                let old = |x: &u64| *x == id;
                self.anchor = self.anchor.filter(|x| !old(x)).or(self.selected_id);
                if self.marked.remove(&id) {
                    self.marked.insert(card.row.id);
                }
            }
        }
    }

    /// Point the tabs at the selected target. It stays the same one when it
    /// is resumed, which is a new job. A row just selected shows the first
    /// target that needs the user.
    pub(super) fn show_target(&mut self, cx: &mut Context<'_, Self>) {
        let Some(card) = self.shown.as_ref().filter(|c| !c.targets.is_empty()) else {
            return;
        };
        if self.target.is_none_or(|(row, _)| row != card.row.id) {
            let needs_you = |t: &&Card| JobFilter::NeedsYou.keeps(t.row.status) && !t.is_left_out();
            let first = card.targets.iter().find(needs_you);
            let at = first.or(card.targets.first()).map_or(0, place);
            self.target = Some((card.row.id, at));
        }
        if !self.detail_open {
            return;
        }
        let job = self.shown_target().and_then(|t| t.job.clone());
        if let Some(job) = job.filter(|j| self.detail.read(cx).id() != Some(j.id)) {
            self.detail
                .update(cx, |d, cx| d.show(job.id, Some(job), cx));
        }
    }

    /// Show target `at` of the selected row in the tabs.
    pub fn select_target(&mut self, at: u32, cx: &mut Context<'_, Self>) {
        if let Some(card) = &self.shown {
            self.target = Some((card.row.id, at));
            self.show_target(cx);
            cx.notify();
        }
    }

    /// The target `step` places from the selected one.
    pub(super) fn step_target(&mut self, step: isize, cx: &mut Context<'_, Self>) {
        let Some(card) = self.shown.as_ref().filter(|c| !c.targets.is_empty()) else {
            return;
        };
        let now = self.shown_target().map_or(0, |t| t.row.id);
        let ix = card.targets.iter().position(|t| t.row.id == now);
        let last = card.targets.len() - 1;
        let to = ix.unwrap_or(0).saturating_add_signed(step).min(last);
        let at = place(&card.targets[to]);
        self.targets_scroll.scroll_to_item(to);
        self.select_target(at, cx);
    }

    /// Pause row `id`, or one target of a row.
    pub fn pause(&mut self, id: u64) {
        for card in self.jobs_of(id) {
            if card.row.running && !card.row.cancelling {
                self.link.pause(card.row.id);
            }
        }
    }

    /// The pane's upper part for a transfer to several targets: where from,
    /// the targets, and where the selected one stands.
    pub(super) fn targets_head(
        &self,
        card: &Card,
        from: impl IntoElement,
        width: f32,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let shown = self.shown_target();
        let at = shown.map(|t| t.row.id);
        let lines = card.targets.len() as f32;
        v_flex()
            .flex_none()
            .px_2()
            .pt_1p5()
            .gap_1()
            .child(pane::place("From", from, cx))
            .child(
                h_flex()
                    .items_start()
                    .min_w_0()
                    .child(
                        div()
                            .flex_none()
                            .w(px(52.))
                            .h(px(LINE))
                            .flex()
                            .items_center()
                            .text_color(cx.theme().muted_foreground)
                            .child("To"),
                    )
                    .child(
                        v_flex()
                            .id("targets")
                            .test_support()
                            .flex_1()
                            .min_w_0()
                            .h(px(LINE * lines.min(LISTED)))
                            .overflow_y_scroll()
                            .track_scroll(&self.targets_scroll)
                            .children(
                                (card.targets.iter())
                                    .map(|t| self.target_line(t, at == Some(t.row.id), width, cx)),
                            ),
                    ),
            )
            .children(shown.map(|t| self.stats_line(t, cx)))
            .into_any_element()
    }

    /// One target: its folder, how far it is, its speed and time, the space
    /// left there, and its own Pause, Cancel or Resume.
    fn target_line(
        &self,
        card: &Card,
        selected: bool,
        width: f32,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let dim = theme.muted_foreground;
        let row = &card.row;
        let (id, at) = (row.id, place(card));
        let job = card.job.as_ref();
        let sets_pace = job.is_some_and(|j| j.sets_pace) && row.status == RowStatus::Running;
        let number = |w: f32, text: String| {
            div()
                .flex_none()
                .w(px(w))
                .text_right()
                .truncate()
                .child(text)
        };
        let (progress, numbers) = if width < NARROW {
            (150., 76.)
        } else {
            (180., 84.)
        };
        // What the paths can take: the rest of the line.
        let buttons = 92.;
        let space = if width < NARROW { 0. } else { 170. };
        let rest = width - 100. - progress - 2. * numbers - buttons - space;
        let room = (rest - if sets_pace { 90. } else { 0. }).max(60.) / table::PATH_CHAR;
        let path = SharedString::from(row.dest.clone());
        let button = |what: &str| {
            Button::new(SharedString::from(format!("target-{what}-{id}")))
                .xsmall()
                .ghost()
        };
        h_flex()
            .id(SharedString::from(format!("target-{id}")))
            .test_support()
            .aria_label(format!("{}: {}", row.dest, row.progress))
            .flex_none()
            .h(px(LINE))
            .px_1()
            .gap_1p5()
            .min_w_0()
            .cursor_pointer()
            .map(|this| {
                if selected {
                    this.bg(theme.primary.opacity(0.25))
                } else {
                    this.hover(|s| s.bg(theme.list_hover))
                }
            })
            .on_click(cx.listener(move |this, _, _, cx| this.select_target(at, cx)))
            .child(table::mark(card, cx))
            .child(
                h_flex()
                    .id(SharedString::from(format!("target-path-{id}")))
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(fit_path(&row.dest, room as usize)),
                    )
                    .tooltip(move |window, cx| Tooltip::new(path.clone()).build(window, cx))
                    .when(sets_pace, |this| {
                        this.child(
                            div()
                                .id(SharedString::from(format!("target-pace-{id}")))
                                .test_support()
                                .flex_none()
                                .text_xs()
                                .text_color(crate::palette::semantic(cx).attention)
                                .child("sets the pace")
                                .tooltip(|window, cx| {
                                    Tooltip::new(
                                        "The other targets wait for this one: it is the slowest",
                                    )
                                    .build(window, cx)
                                }),
                        )
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(progress))
                    .child(table::progress(card, None, cx)),
            )
            .child(number(numbers, row.speed.clone()).when(!row.running, |d| d.text_color(dim)))
            .child(number(numbers, table::time(card).unwrap_or_default()))
            .when(space > 0., |this| {
                let after = self.free_after(card).map(|(free, after)| match after {
                    Some(after) => format!("{} free after", human_bytes(after)),
                    None => format!("{} free", human_bytes(free)),
                });
                this.child(number(space, after.unwrap_or_default()).text_color(dim))
            })
            .child(
                h_flex()
                    .flex_none()
                    .w(px(buttons))
                    .justify_end()
                    .gap_1()
                    .when(row.running, |this| {
                        this.child(
                            button("pause")
                                .icon(IconName::Pause)
                                .tooltip("Pause this target")
                                .disabled(row.cancelling)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.pause(id);
                                })),
                        )
                    })
                    .when(row.resumable && !card.is_left_out(), |this| {
                        this.child(
                            button("resume")
                                .label(pane::resume_word(row.status))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.select_target(at, cx);
                                    this.resume(id, window, cx);
                                })),
                        )
                    })
                    .when(pane::can_cancel(card), |this| {
                        this.child(
                            button("cancel")
                                .icon(IconName::Close)
                                .tooltip("Cancel this target")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.cancel_row(id, window, cx);
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    /// The button that lets a move go on without `card`'s target.
    pub(super) fn leave_out_button(&self, card: &Card, cx: &Context<'_, Self>) -> Option<Button> {
        let id = card.row.id;
        // The last one left is not left out.
        let others = (self.shown.iter().flat_map(|c| c.targets.iter()))
            .any(|t| t.row.id != id && !t.is_left_out());
        (others && card.can_leave_out()).then(|| {
            pane::small_button(format!("leave-out-{id}"), "Leave out\u{2026}")
                .tooltip("Move without this target")
                .on_click(cx.listener(move |this, _, window, cx| this.leave_out(id, window, cx)))
        })
    }

    /// Let a move go on without target `id`, after asking: its originals are
    /// deleted then, though they were not copied there.
    pub(super) fn leave_out(&mut self, id: u64, window: &mut Window, cx: &mut Context<'_, Self>) {
        let row = self
            .every_card()
            .find(|c| c.targets.iter().any(|t| t.row.id == id));
        let Some((row, card)) = row.zip(self.card(id)).filter(|(_, c)| c.can_leave_out()) else {
            return;
        };
        let dest = card.row.dest.clone();
        let others = || {
            let others = row.targets.iter().filter(|t| t.row.id != id);
            others.filter(|t| !t.is_left_out())
        };
        let what = if others().all(|t| t.row.status == RowStatus::Done) {
            "The other targets have verified copies, so the originals are deleted now".to_owned()
        } else {
            "The originals are deleted once the other targets have verified copies".to_owned()
        };
        let (link, title) = (self.link.clone(), format!("Move without {dest}?"));
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (link, view) = (link.clone(), view.clone());
            alert
                .title(title.clone())
                .description(format!(
                    "{what}, though this target may lack some of them. That can't be undone."
                ))
                .ok_text("Move without it")
                .cancel_text("Keep the originals")
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    let answer = link.leave_out(id);
                    let link = link.clone();
                    let _ = view.update(cx, |_, cx| {
                        cx.spawn_in(window, async move |this, cx| {
                            let result = answer.await.unwrap_or_else(|_| {
                                Err("the connection to the agent has ended".into())
                            });
                            let _ = this.update_in(cx, |_, window, cx| match result {
                                Ok(left) if left.waits => {}
                                Ok(left) => {
                                    let files = if left.moved == 1 { "file" } else { "files" };
                                    let moved = format!("{} {files} moved", thousands(left.moved));
                                    let note = match left.not_moved.len() {
                                        0 => Notification::success(moved),
                                        n => Notification::warning(format!(
                                            "{moved}, {} left in place",
                                            thousands(n as u64)
                                        )),
                                    };
                                    window.push_notification(note.autohide(true), cx);
                                }
                                Err(e) => link.set_error(format!("Couldn't leave it out: {e}")),
                            });
                        })
                        .detach();
                    });
                    true
                })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gannet_api::v1::{JobState, JobStatus, MoveState, SubmitJobRequest};

    fn target(place: u32, state: JobState, done: u64) -> JobStatus {
        JobStatus {
            id: 10 + u64::from(place),
            state: state as i32,
            from: "local".into(),
            source: "/scans/reel1".into(),
            dest: format!("/t{place}/reel1"),
            files_total: 10,
            bytes_total: 1000,
            files_done: done / 100,
            bytes_done: done,
            started_unix: 100,
            elapsed_ms: 1000 * u64::from(place + 1),
            request: Some(SubmitJobRequest {
                group: "g".into(),
                place,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The one row that `jobs` make.
    fn row(jobs: Vec<JobStatus>) -> Card {
        let mut s = Snapshot::default();
        s.apply_list(jobs);
        let (rows, mut cards) = gather(s.rows(), &s);
        assert_eq!((rows.len(), cards.len()), (1, 1));
        assert_eq!(rows[0].id, cards[0].row.id);
        cards.remove(0)
    }

    fn filters(card: &Card) -> [bool; 4] {
        JobFilter::ALL.map(|f| keeps(f, &card.targets))
    }

    #[test]
    fn targets_of_one_copy_make_one_row() {
        use JobState::{Done, Failed, Running};
        let card = row(vec![
            target(2, Failed, 100),
            target(0, Running, 400),
            target(1, Running, 600),
        ]);
        assert!(is_group(card.row.id));
        let places: Vec<u32> = card.targets.iter().map(place).collect();
        assert_eq!(places, [0, 1, 2], "in the order they were given");
        assert_eq!(card.row.status, RowStatus::Running);
        assert_eq!(card.to(), "3 targets, 1 failed");
        assert_eq!(card.row.progress, "Running 50% \u{b7} 1 failed");
        assert_eq!((card.files(), card.bytes()), ((4, 10), 1000));
        assert!(card.row.running && card.row.resumable);
        assert_eq!(resumable(&card.targets), [12]);
        // It is active, and needs the user as well.
        assert_eq!(filters(&card), [true, true, true, false]);

        // Verified only once all are.
        let card = row(vec![
            target(0, Done, 1000),
            target(1, Done, 1000),
            target(2, Failed, 0),
        ]);
        assert_eq!(word(&card.targets, &card.row), "2 of 3 verified");
        assert_eq!(card.row.status, RowStatus::DoneWithErrors);
        assert_eq!(filters(&card), [true, false, true, true]);
        assert_eq!(card.when, Some(103), "when the last one ended");
        let card = row(vec![target(0, Done, 1000), target(1, Done, 1000)]);
        assert_eq!(word(&card.targets, &card.row), "Verified");
        assert_eq!(card.row.status, RowStatus::Done);
        assert_eq!(filters(&card), [true, false, false, true]);
        assert!(!card.row.resumable);
    }

    /// One target reads its files back while the other still copies.
    #[test]
    fn the_share_is_that_of_what_is_left() {
        let back = JobStatus {
            bytes_to_read_back: 1000,
            bytes_read_back: 100,
            ..target(0, JobState::Running, 1000)
        };
        let card = row(vec![back.clone(), target(1, JobState::Running, 500)]);
        assert!(!card.row.reading_back);
        assert_eq!(card.row.percent, 75.);
        let other = JobStatus {
            bytes_read_back: 300,
            ..JobStatus {
                id: 11,
                dest: "/t1/reel1".into(),
                ..back.clone()
            }
        };
        let card = row(vec![back, other]);
        assert!(card.row.reading_back);
        assert!(
            (card.row.percent - 20.).abs() < 0.01,
            "{}",
            card.row.percent
        );
    }

    #[test]
    fn stopped_targets_are_resumed_only_if_no_other_is_left() {
        use JobState::{Cancelled, Done, Paused};
        let jobs = |last| vec![target(0, Cancelled, 0), target(1, last, 500)];
        assert_eq!(resumable(&row(jobs(Paused)).targets), [11]);
        assert_eq!(resumable(&row(jobs(Done)).targets), [10]);
    }

    /// A target that a move goes on without no longer needs anything.
    #[test]
    fn a_target_left_out_counts_no_more() {
        let state = |left_out| {
            Some(MoveState {
                waits: false,
                left_out,
            })
        };
        let moved = |mut job: JobStatus, left_out| {
            job.move_state = state(left_out);
            job.request.as_mut().unwrap().r#move = true;
            job
        };
        let done = moved(target(0, JobState::Done, 1000), false);
        let failed = |left_out| moved(target(1, JobState::Failed, 0), left_out);
        let card = row(vec![done.clone(), failed(false)]);
        assert!(card.targets[1].can_leave_out() && !card.targets[0].can_leave_out());
        let card = row(vec![done, failed(true)]);
        assert!(!card.targets[1].can_leave_out());
        assert_eq!(card.row.status, RowStatus::Done);
        assert_eq!(word(&card.targets, &card.row), "1 of 2 verified");
        assert_eq!(card.to(), "2 targets");
        assert!(!card.row.resumable);
        assert_eq!(filters(&card), [true, false, false, true]);
    }

    /// The rest of the copy is no longer listed: a row like any other.
    #[test]
    fn one_target_alone_is_a_row_of_its_own() {
        let mut s = Snapshot::default();
        s.apply_list(vec![target(1, JobState::Done, 1000)]);
        let (rows, cards) = gather(s.rows(), &s);
        assert_eq!((rows[0].id, cards.len()), (11, 0));
    }
}
