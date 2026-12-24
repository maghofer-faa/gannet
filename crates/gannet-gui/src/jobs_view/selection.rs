//! Several rows at once: Ctrl and Shift clicks, and taking rows out of the
//! list (Delete, Clear all).
//!
//! The list forgets a transfer, the agent does not: what was copied, its
//! journal and its report stay. A transfer that still runs is stopped
//! first, after asking once for all of them.

use std::collections::BTreeSet;

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, button::Button, h_flex, v_flex};
use gpui_kit::{
    AnyElement, Context, IntoElement as _, Modifiers, ParentElement as _, Styled as _, Window, div,
};

use super::cards::Card;
use super::{JobsView, pane};
use crate::agent_link::DropCommand;
use crate::copy_form::FormValues;
use crate::model::{RowStatus, human_bytes};
use crate::prefs;
use gannet_api::v1::JobStatus;

/// The notice that offers to undo taking rows out of the list.
struct RowsDeleted;

/// FNV-1a.
pub(super) fn hash(bytes: impl Iterator<Item = u8>) -> u64 {
    bytes.fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// What tells job `job` apart from every other one, also after the agent
/// restarted and counts its jobs anew.
pub(super) fn job_key(job: &JobStatus) -> String {
    let hash = hash((job.source.bytes().chain(*b"\n")).chain(job.dest.bytes()));
    format!("j{}-{hash:016x}", job.started_unix)
}

/// The same for any row the agent lists, one for each target; none for
/// drafts, which are the window's, and for offers, which wait for an answer.
pub(super) fn keys_of(card: &Card) -> Vec<String> {
    if !card.targets.is_empty() {
        return card.targets.iter().flat_map(keys_of).collect();
    }
    let key = if let Some(sent) = &card.sent {
        Some(format!("s{}", sent.token))
    } else if let Some(o) = &card.outbound {
        Some(format!("o{}-{}", o.started_unix, o.id))
    } else {
        card.job.as_ref().map(job_key)
    };
    key.into_iter().collect()
}

/// Whether something goes on for a row with this status: it stays listed
/// until that has ended.
pub(super) fn is_active(status: RowStatus) -> bool {
    use RowStatus::*;
    matches!(status, Running | Cancelling | Queued | Waiting)
}

/// Whether deleting the row gives something up: it is stopped, or can no
/// longer be resumed from the list.
fn is_unfinished(card: &Card) -> bool {
    use RowStatus::*;
    let status = card.row.status;
    if !card.targets.is_empty() {
        return card.targets.iter().any(is_unfinished);
    }
    !card.ended && (is_active(status) || matches!(status, Paused | Interrupted))
}

/// Whether the row can be taken out of the list.
pub(super) fn can_delete(card: &Card) -> bool {
    card.row.status == RowStatus::Draft || !keys_of(card).is_empty()
}

impl JobsView {
    /// The selected rows, in the list's order.
    pub fn selection(&self) -> Vec<u64> {
        self.cards
            .iter()
            .map(|c| c.row.id)
            .filter(|id| self.marked.contains(id) || self.selected_id == Some(*id))
            .collect()
    }

    /// Whether more than one row is selected.
    pub(super) fn several_selected(&self) -> bool {
        self.marked.len() > 1
    }

    /// Row `id` was clicked: alone it becomes the selection, with Ctrl (Cmd
    /// on macOS) it joins or leaves it, with Shift the rows from the last
    /// one clicked become the selection, with both they join it.
    pub(super) fn row_clicked(
        &mut self,
        id: u64,
        modifiers: Modifiers,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let join = modifiers.secondary(cx);
        let mut marked: BTreeSet<u64> = if join {
            self.selection().into_iter().collect()
        } else {
            BTreeSet::new()
        };
        if modifiers.shift {
            marked.extend(self.rows_to(id));
            let anchor = self.anchor;
            self.mark(marked, id, window, cx);
            self.anchor = anchor.or(Some(id));
        } else if join {
            // The last one stays: the pane shows a row.
            let left = marked.len() > 1 && marked.remove(&id);
            marked.extend((!left).then_some(id));
            let current = match self.selected_id {
                Some(now) if left && now != id => now,
                _ if left => marked.first().copied().unwrap_or(id),
                _ => id,
            };
            self.mark(marked, current, window, cx);
            self.anchor = Some(id);
        } else {
            self.select(id, window, cx);
        }
    }

    /// Select every row shown.
    pub fn select_all(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let rows: BTreeSet<u64> = self.cards.iter().map(|c| c.row.id).collect();
        let listed = self.selected_id.filter(|id| rows.contains(id));
        if let Some(current) = listed.or_else(|| self.cards.first().map(|c| c.row.id)) {
            self.mark(rows, current, window, cx);
        }
    }

    /// The rows from the last one clicked to `id`, both included.
    fn rows_to(&self, id: u64) -> Vec<u64> {
        let place = |id: u64| self.cards.iter().position(|c| c.row.id == id);
        let Some(to) = place(id) else {
            return vec![id];
        };
        let from = self
            .anchor
            .and_then(place)
            .or_else(|| self.selected_id.and_then(place))
            .unwrap_or(to);
        self.cards[from.min(to)..=from.max(to)]
            .iter()
            .map(|c| c.row.id)
            .collect()
    }

    /// Select `marked`, with `current` as the row the keyboard goes on from.
    fn mark(
        &mut self,
        marked: BTreeSet<u64>,
        current: u64,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.marked = if marked.len() > 1 {
            marked
        } else {
            BTreeSet::new()
        };
        self.select_current(current, window, cx);
    }

    /// Take the selected rows out of the list (Delete).
    pub fn delete_selected(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.delete_rows(self.selection(), window, cx);
    }

    /// Take every row out of the list, whatever the filter shows.
    pub fn clear_all(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let ids = self.every_card().map(|c| c.row.id).collect();
        self.delete_rows(ids, window, cx);
    }

    /// Take rows `ids` out of the list. If some are unfinished, ask first.
    /// What another PC offers stays: it waits for an answer.
    pub fn delete_rows(&mut self, ids: Vec<u64>, window: &mut Window, cx: &mut Context<'_, Self>) {
        let cards: Vec<&Card> = self
            .every_card()
            .filter(|c| ids.contains(&c.row.id) && can_delete(c))
            .collect();
        let unfinished = cards.iter().filter(|c| is_unfinished(c)).count();
        if unfinished == 0 {
            self.delete_now(&ids, window, cx);
            return;
        }
        let title = match cards.as_slice() {
            [one] => format!("Delete {} from the list?", one.name()),
            many => format!("Delete {} transfers from the list?", many.len()),
        };
        let which = match (unfinished, cards.len()) {
            (1, 1) => "It isn't finished: it is stopped".to_owned(),
            (1, _) => "One of them isn't finished: it is stopped".to_owned(),
            (n, all) if n == all => "They aren't finished: they are stopped".to_owned(),
            (n, _) => format!("{n} of them aren't finished: they are stopped"),
        };
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (view, ids) = (view.clone(), ids.clone());
            alert
                .title(title.clone())
                .description(format!(
                    "{which}. Files already copied stay where they are."
                ))
                .ok_text("Stop and delete")
                .cancel_text("Keep")
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    let _ = view.update(cx, |this, cx| this.delete_now(&ids, window, cx));
                    true
                })
        });
    }

    fn delete_now(&mut self, ids: &[u64], window: &mut Window, cx: &mut Context<'_, Self>) {
        // As they are now: while a question was open, one may have ended.
        let gone: Vec<Card> = self
            .every_card()
            .filter(|c| ids.contains(&c.row.id) && can_delete(c))
            .cloned()
            .collect();
        let (mut keys, mut drafts) = (Vec::new(), Vec::new());
        let (mut told, mut rows) = (None, 0);
        for card in &gone {
            let mine = keys_of(card);
            match mine.is_empty() {
                false => {
                    if pane::can_cancel(card) {
                        self.stop(card);
                    }
                    keys.extend(mine);
                    rows += 1;
                }
                true => match self.take_draft(card.row.id, cx) {
                    // Nothing was set in it: nothing to bring back.
                    Some(draft) if draft.has_content() => drafts.push(draft.values),
                    _ => continue,
                },
            }
            told = Some(card.name());
        }
        prefs::update(cx, |p| p.remove_rows(&keys));
        self.marked.clear();
        self.seen_revision = None;
        self.refresh(cx);
        self.keep_selection(window, cx);
        let text = match (rows + drafts.len(), told) {
            (1, Some(name)) => format!("Deleted {name}"),
            (0, _) | (_, None) => return,
            (n, _) => format!("Deleted {n} transfers from the list"),
        };
        self.offer_undo(text, keys, drafts, window, cx);
    }

    /// "Deleted reel_301 · Undo".
    fn offer_undo(
        &mut self,
        text: String,
        keys: Vec<String>,
        drafts: Vec<FormValues>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let view = cx.entity().downgrade();
        window.push_notification(
            Notification::info(text)
                .id::<RowsDeleted>()
                .action(move |_, _, _| {
                    let (view, keys, drafts) = (view.clone(), keys.clone(), drafts.clone());
                    Button::new("undo-delete")
                        .small()
                        .outline()
                        .label("Undo")
                        .on_click(move |_, window, cx| {
                            let (keys, drafts) = (keys.clone(), drafts.clone());
                            let _ = view.update(cx, |this, cx| {
                                this.restore(&keys, drafts, window, cx);
                            });
                            window.remove_notification::<RowsDeleted>(cx);
                        })
                })
                // Goes by itself: it lies over the table.
                .autohide(true),
            cx,
        );
    }

    /// Bring deleted rows back. What was stopped stays stopped, and can be
    /// resumed.
    fn restore(
        &mut self,
        keys: &[String],
        drafts: Vec<FormValues>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        prefs::update(cx, |p| p.removed.retain(|k| !keys.contains(k)));
        self.seen_revision = None;
        // The newest is added last, to be on top again.
        let newest = drafts.into_iter().rev().map(|v| self.drafts.add(v)).last();
        match newest {
            Some(id) => self.select(id, window, cx),
            None => self.refresh(cx),
        }
    }

    /// Stop what `card` is about, without asking.
    pub(super) fn stop(&self, card: &Card) {
        if let Some(d) = &card.sent {
            drop(self.link.drop_command(DropCommand::Cancel(d.token.clone())));
        } else if let Some(o) = &card.outbound {
            self.link.stop_outbound(o.id);
        } else if card.targets.is_empty() {
            self.link.cancel(card.row.id);
        } else {
            let on = card.targets.iter().filter(|t| pane::can_cancel(t));
            on.for_each(|t| self.stop(t));
        }
    }

    /// The pane while several rows are selected.
    pub(super) fn several_pane(&self, cx: &Context<'_, Self>) -> AnyElement {
        let cards: Vec<&Card> = self
            .cards
            .iter()
            .filter(|c| self.marked.contains(&c.row.id))
            .collect();
        let bytes: u64 = cards.iter().map(|c| c.bytes()).sum();
        let mut text = format!("{} transfers selected", cards.len());
        if bytes > 0 {
            text += &format!(" · {}", human_bytes(bytes));
        }
        v_flex()
            .p_3()
            .gap_2()
            .child(div().child(text))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("delete-selected")
                            .small()
                            .label("Delete from the list")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.delete_selected(window, cx);
                            })),
                    )
                    .child(
                        div()
                            .text_color(cx.theme().muted_foreground)
                            .child("The files stay where they are."),
                    ),
            )
            .into_any_element()
    }
}
