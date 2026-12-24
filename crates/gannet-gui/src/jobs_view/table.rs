//! The transfers as a table: one row each, whatever state it is in. The
//! table only shows; the window holds the rows and the selection, and the
//! pane below shows the selected one.

use std::collections::BTreeSet;
use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, h_flex,
    menu::PopupMenu,
    table::{Column, TableDelegate, TableState},
};
use gpui_kit::{
    AnyElement, App, Context, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _,
    WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};

use super::JobsView;
use super::cards::{self, Card};
use crate::model::{RowStatus, human_bytes, thousands, time_left_brief, time_left_with};

/// The height of a row.
pub const ROW_HEIGHT: f32 = 26.;

/// The columns, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Col {
    Mark,
    Name,
    From,
    To,
    Progress,
    Speed,
    /// What is left while it runs, then what it took.
    Time,
    Files,
    Size,
}

impl Col {
    const ALL: [Self; 9] = [
        Self::Mark,
        Self::Name,
        Self::From,
        Self::To,
        Self::Progress,
        Self::Speed,
        Self::Time,
        Self::Files,
        Self::Size,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Mark => "",
            Self::Name => "Name",
            Self::From => "From",
            Self::To => "To",
            Self::Progress => "Progress",
            Self::Speed => "Speed",
            Self::Time => "Time",
            Self::Files => "Files",
            Self::Size => "Size",
        }
    }

    /// Numbers stand at the right of their column.
    fn is_number(self) -> bool {
        matches!(self, Self::Speed | Self::Time | Self::Files | Self::Size)
    }
}

/// The usual width of a character in a path.
pub(super) const PATH_CHAR: f32 = 6.4;

/// Room kept beside the columns, for the scrollbar.
const EDGE: f32 = 14.;

/// The widths of the columns in a table `width` wide: names and paths share
/// what the others leave.
fn widths(width: f32) -> [f32; 9] {
    let narrow = width < 960.;
    let progress = if narrow { 150. } else { 180. };
    let files = if narrow { 100. } else { 128. };
    let fixed = 30. + progress + 84. + 82. + files + 80.;
    let rest = (width - EDGE - fixed).max(240.);
    [
        30.,
        rest * 0.30,
        rest * 0.33,
        rest * 0.37,
        progress,
        84.,
        82.,
        files,
        80.,
    ]
}

/// The rows, and what their commands need.
pub struct Transfers {
    rows: Rc<[Card]>,
    /// The row shown in the pane, if it is listed.
    selected: Option<u64>,
    /// The selected rows, while there are several.
    marked: BTreeSet<u64>,
    widths: [f32; 9],
    view: WeakEntity<JobsView>,
}

impl Transfers {
    pub fn new(view: WeakEntity<JobsView>) -> Self {
        Self {
            rows: Rc::new([]),
            selected: None,
            marked: BTreeSet::new(),
            widths: widths(crate::prefs::DEFAULT_SIZE.0),
            view,
        }
    }

    pub fn set_rows(&mut self, rows: Rc<[Card]>, selected: Option<u64>, marked: BTreeSet<u64>) {
        self.rows = rows;
        self.selected = selected;
        self.marked = marked;
    }

    /// The columns are now this wide.
    pub fn set_widths(&mut self, widths: &[gpui_kit::Pixels]) {
        for (mine, width) in self.widths.iter_mut().zip(widths) {
            *mine = f32::from(*width);
        }
    }

    /// Fit the columns to a table `width` wide.
    pub fn fit(&mut self, width: f32) {
        self.widths = widths(width);
    }
}

impl TableDelegate for Transfers {
    fn columns_count(&self, _: &App) -> usize {
        Col::ALL.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, ix: usize, _: &App) -> Column {
        let col = Col::ALL[ix];
        let column = Column::new(format!("transfer-{ix}"), col.title())
            .width(px(self.widths[ix]))
            .resizable(col != Col::Mark);
        if col.is_number() {
            column.text_right()
        } else {
            column
        }
    }

    fn render_tr(
        &mut self,
        row: usize,
        _: &mut Window,
        cx: &mut Context<'_, TableState<Self>>,
    ) -> Stateful<gpui_kit::Div> {
        let Some(id) = self.rows.get(row).map(|card| card.row.id) else {
            return div().id(SharedString::from(format!("no-row-{row}")));
        };
        let view = self.view.clone();
        div()
            .id(SharedString::from(format!("job-row-{id}")))
            // The table itself marks only one row.
            .when(self.marked.contains(&id), |this| {
                this.bg(cx.theme().tokens.table_active)
            })
            .on_click(move |event, window, cx| {
                let modifiers = event.modifiers();
                let view = view.clone();
                // After the table, which selects this place: the rows may
                // have moved by the time the view looks.
                window.defer(cx, move |window, cx| {
                    let _ = view.update(cx, |v, cx| v.row_clicked(id, modifiers, window, cx));
                });
            })
    }

    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<'_, TableState<Self>>,
    ) -> impl IntoElement {
        let width = self.widths[col];
        let col = Col::ALL[col];
        let content = self.rows.get(row).map(|card| {
            let id = card.row.id;
            let selected = self.selected == Some(id) || self.marked.contains(&id);
            cell(card, col, width, selected, cx)
        });
        // The table puts a cell's content at its top.
        h_flex()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .when(col.is_number(), |this| this.justify_end())
            .children(content)
    }

    fn cell_label(&self, row: usize, col: usize, _: &App) -> Option<SharedString> {
        let card = self.rows.get(row)?;
        let text = match Col::ALL[col] {
            Col::Mark => return None,
            Col::Name => card.title(),
            Col::From => card.from(),
            Col::To => card.to(),
            Col::Progress if card.row.progress.is_empty() => card.row.state.to_owned(),
            Col::Progress => card.row.progress.clone(),
            Col::Speed => card.row.speed.clone(),
            Col::Time => time(card).unwrap_or_default(),
            Col::Files => files(card),
            Col::Size => size(card),
        };
        Some(text.into())
    }

    fn context_menu(
        &mut self,
        row: usize,
        menu: PopupMenu,
        _: &mut Window,
        _: &mut Context<'_, TableState<Self>>,
    ) -> PopupMenu {
        match self.rows.get(row) {
            Some(card) if self.marked.contains(&card.row.id) => {
                super::pane::several_menu(menu, self.marked.len(), self.view.clone())
            }
            Some(card) => super::pane::row_menu(menu, card, self.view.clone()),
            None => menu,
        }
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<'_, TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .p_3()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child("No transfers here.")
    }
}

/// In a selected row all text and marks are white: other colors don't read
/// on the accent.
fn cell(card: &Card, col: Col, width: f32, selected: bool, cx: &App) -> AnyElement {
    let dim = cx.theme().muted_foreground;
    let on_accent = selected.then_some(cx.theme().primary_foreground);
    let text = |text: String, color: Option<Hsla>| {
        div()
            .min_w_0()
            .truncate()
            .when_some(on_accent.or(color), |this, c| this.text_color(c))
            .child(text)
            .into_any_element()
    };
    let path = |path: &str| {
        let room = ((width - 16.) / PATH_CHAR) as usize;
        text(crate::model::fit_path(path, room), Some(dim))
    };
    match col {
        Col::Mark => mark(card, cx)
            .when_some(on_accent, |this, c| this.text_color(c))
            .into_any_element(),
        Col::Name => text(card.title(), None),
        Col::From => path(&card.from()),
        Col::To => path(&card.to()),
        Col::Progress => progress(card, on_accent, cx),
        // Of an ended copy it is the average.
        Col::Speed => text(card.row.speed.clone(), (!card.row.running).then_some(dim)),
        Col::Time => text(time(card).unwrap_or_default(), None),
        Col::Files => text(files(card), None),
        Col::Size => text(size(card), None),
    }
}

/// "5 min left" while it runs, then how long the whole run took.
pub(super) fn time(card: &Card) -> Option<String> {
    if !card.targets.is_empty() {
        // The target that takes longest.
        let mut now = card.targets.iter().filter(|t| t.row.running).peekable();
        if now.peek().is_none() {
            let jobs = card.targets.iter().filter_map(|t| t.job.as_ref());
            return jobs
                .max_by_key(|j| j.elapsed_ms)
                .and_then(crate::model::took);
        }
        let left = now.map(|t| {
            let speed = t.pace.as_ref().and_then(crate::model::Pace::speed);
            t.job.as_ref().and_then(|j| time_left_with(j, speed))
        });
        let most = left.collect::<Option<Vec<_>>>()?.into_iter().max()?;
        return Some(format!("{} left", time_left_brief(most)));
    }
    let job = card.job.as_ref()?;
    let speed = card.pace.as_ref().and_then(crate::model::Pace::speed);
    time_left_with(job, speed)
        .map(|secs| format!("{} left", time_left_brief(secs)))
        .or_else(|| crate::model::took(job))
}

/// "11,474 / 18,240", or only the total once all are there.
fn files(card: &Card) -> String {
    let (done, total) = card.files();
    if total == 0 {
        String::new()
    } else if done >= total || card.row.status == RowStatus::Queued {
        thousands(total)
    } else {
        format!("{} / {}", thousands(done), thousands(total))
    }
}

fn size(card: &Card) -> String {
    match card.bytes() {
        0 => String::new(),
        n => human_bytes(n),
    }
}

/// The state as a mark; the word is in the Progress column.
pub fn mark(card: &Card, cx: &App) -> Icon {
    use gpui_kit::assets::IconName as Asset;
    let dim = cx.theme().muted_foreground;
    let sem = crate::palette::semantic(cx);
    let (icon, color): (Icon, Hsla) = match card.row.status {
        _ if card.is_left_out() => (IconName::Ban.into(), dim),
        RowStatus::Running if card.outbound.is_some() => (Asset::ArrowUp.into(), sem.outbound),
        RowStatus::Running if card.sent.is_some() => (Asset::ArrowUp.into(), sem.outbound),
        RowStatus::Running if card.row.reading_back || card.row.saving_list => {
            (IconName::Play.into(), sem.done)
        }
        RowStatus::Running => (IconName::Play.into(), cx.theme().primary),
        RowStatus::Cancelling => (IconName::Play.into(), dim),
        RowStatus::Done => (IconName::Check.into(), sem.done),
        RowStatus::NeedsDecision => (IconName::TriangleAlert.into(), sem.attention),
        RowStatus::DoneWithErrors => (IconName::CircleAlert.into(), sem.failed),
        RowStatus::Failed => (IconName::Close.into(), sem.failed),
        RowStatus::Cancelled => (IconName::Ban.into(), dim),
        RowStatus::Interrupted => (IconName::CircleAlert.into(), dim),
        RowStatus::Draft => (Asset::CircleDashed.into(), dim),
        RowStatus::Queued => (Asset::Clock.into(), dim),
        RowStatus::Paused => (IconName::Pause.into(), dim),
        RowStatus::Waiting => (Asset::Clock.into(), sem.attention),
    };
    icon.with_size(px(13.)).flex_none().text_color(color)
}

/// How far it is: a bar with the share on it where the share says something,
/// else the state in a word. `on_accent` is the color for text in a selected
/// row; a bar there gets an outline, as its filled part has the row's color.
pub(super) fn progress(card: &Card, on_accent: Option<Hsla>, cx: &App) -> AnyElement {
    let row = &card.row;
    let sem = crate::palette::semantic(cx);
    let dim = cx.theme().muted_foreground;
    let id = SharedString::from(format!("row-state-{}", row.id));
    let share = row.percent / 100.;
    let percent = format!("{:.0}%", row.percent.floor());
    let known = card.bytes() > 0 || card.files().1 > 0;
    let bar = |text: String, color: Hsla| {
        crate::ui::bar(share, text, color, cx)
            .when_some(on_accent, |this, c| this.border_color(c.opacity(0.6)))
            .into_any_element()
    };
    let shown = match row.status {
        RowStatus::Running if row.saving_list => {
            bar(format!("Checksum list {percent}"), sem.reading_back)
        }
        RowStatus::Running if row.reading_back => {
            bar(format!("Reading back {percent}"), sem.reading_back)
        }
        RowStatus::Running if known && row.show_bar => {
            let color = if card.outbound.is_some() {
                sem.outbound.opacity(0.55)
            } else {
                cx.theme().progress_bar
            };
            bar(percent, color)
        }
        RowStatus::Cancelling | RowStatus::Paused | RowStatus::Interrupted
            if known && row.show_bar =>
        {
            bar(format!("{} {percent}", row.state), sem.idle)
        }
        status => {
            let word = match status {
                _ if !card.targets.is_empty() => &super::targets::word(&card.targets, row),
                _ if card.is_left_out() => "Left out",
                RowStatus::Running if card.is_check() => "Reading the list…",
                RowStatus::Running if card.job.is_some() => "Listing files…",
                RowStatus::NeedsDecision if card.offer.is_none() => "Needs a decision",
                RowStatus::Done if card.job.is_some() && !card.is_check() => "Verified",
                _ => row.state,
            };
            let color = match status {
                _ if card.is_left_out() => dim,
                RowStatus::NeedsDecision | RowStatus::Waiting => sem.attention,
                RowStatus::Failed | RowStatus::DoneWithErrors => sem.failed,
                _ => dim,
            };
            let color = on_accent.unwrap_or(color);
            h_flex()
                .min_w_0()
                .gap_1p5()
                .child(div().truncate().text_color(color).child(word.to_owned()))
                .children(
                    // The pane has it for each target.
                    cards::ended_time(card, cx)
                        .filter(|_| card.targets.is_empty() || status == RowStatus::Done)
                        .map(|time| time.when_some(on_accent, |this, c| this.text_color(c))),
                )
                .into_any_element()
        }
    };
    div()
        .id(id)
        .aria_label(row.state)
        .test_support()
        .w_full()
        .min_w_0()
        .child(shown)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_columns_fill_the_window() {
        for width in [820., 1100., 1920.] {
            let sum: f32 = widths(width).iter().sum();
            assert!((sum - (width - EDGE)).abs() < 1., "{width}: {sum}");
        }
    }
}
