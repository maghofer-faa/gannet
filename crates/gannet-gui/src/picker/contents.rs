//! What is in the folder shown, as rows: sorted, narrowed by what was
//! typed, sequences folded, and which are selected. Pure data, no GPUI.

use std::cmp::Ordering;
use std::collections::HashSet;

use super::frames::{Frames, sequences};

/// A file or folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    /// Bytes (0 for folders).
    pub size: u64,
    /// When it was changed, in nanoseconds since the Unix epoch.
    pub changed: Option<i64>,
    /// Hidden by the system or, on Unix, by its name.
    pub hidden: bool,
}

/// The column the rows are sorted by.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SortBy {
    #[default]
    Name,
    Size,
    Changed,
}

/// One row: a file or folder (its place among the entries), or a sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    One(usize),
    Frames(Frames),
}

impl Row {
    /// The entries it stands for.
    pub fn members(&self) -> &[usize] {
        match self {
            Self::One(ix) => std::slice::from_ref(ix),
            Self::Frames(f) => &f.members,
        }
    }

    /// The entry that tells it apart, also after sorting anew.
    fn key(&self) -> usize {
        self.members()[0]
    }
}

/// How a click or an arrow key selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// This one alone.
    Alone,
    /// This one too, or no longer (Ctrl).
    Toggle,
    /// All from the last one to this one (Shift).
    Through,
}

/// The folder's contents and the rows made of them.
#[derive(Debug, Clone, Default)]
pub struct Contents {
    /// As they came; more may follow, none moves.
    entries: Vec<Entry>,
    /// Only one folder can be selected, no file.
    folder_only: bool,
    sort: SortBy,
    descending: bool,
    show_hidden: bool,
    filter: String,
    /// Sequences shown file by file, by their first entry.
    unfolded: HashSet<String>,
    /// The first file of each of those.
    openers: HashSet<usize>,
    rows: Vec<Row>,
    selected: HashSet<usize>,
    /// Where the keyboard is, and where a Shift selection starts.
    cursor: Option<usize>,
    anchor: Option<usize>,
}

impl Contents {
    pub fn new(folder_only: bool) -> Self {
        Self {
            folder_only,
            ..Self::default()
        }
    }

    /// Forget the entries for those of another folder. How they are sorted
    /// stays.
    pub fn clear(&mut self) {
        *self = Self {
            folder_only: self.folder_only,
            sort: self.sort,
            descending: self.descending,
            show_hidden: self.show_hidden,
            ..Self::default()
        };
    }

    /// Add what was read.
    pub fn add(&mut self, more: Vec<Entry>) {
        // A selected sequence stays so when more of its frames turn up.
        let whole: HashSet<usize> = (self.rows.iter())
            .filter(|r| matches!(r, Row::Frames(_)) && self.is_selected(r))
            .map(Row::key)
            .collect();
        self.entries.extend(more);
        self.build();
        for row in &self.rows {
            if matches!(row, Row::Frames(_)) && row.members().iter().any(|m| whole.contains(m)) {
                self.selected.extend(row.members());
            }
        }
    }

    /// Whether files are selected that stand for a sequence.
    pub fn frames_selected(&self) -> bool {
        (self.rows.iter()).any(|r| matches!(r, Row::Frames(_)) && self.is_selected(r))
    }

    /// Whether what is selected is meant to be whole, a sequence or all that
    /// is shown, and so lacks files that were not listed.
    pub fn maybe_partial(&self) -> bool {
        let shown: usize = self.rows.iter().map(|r| r.members().len()).sum();
        self.frames_selected() || self.selected.len() > 1 && self.selected.len() == shown
    }

    /// Whether row `ix` is the first of a sequence shown file by file.
    pub fn is_opener(&self, ix: usize) -> bool {
        matches!(self.rows.get(ix), Some(Row::One(entry)) if self.openers.contains(entry))
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn entry(&self, ix: usize) -> &Entry {
        &self.entries[ix]
    }

    /// How many entries there are, hidden and filtered ones too.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many entries are left out because they are hidden.
    pub fn hidden(&self) -> usize {
        if self.show_hidden {
            0
        } else {
            self.entries.iter().filter(|e| e.hidden).count()
        }
    }

    pub fn shows_hidden(&self) -> bool {
        self.show_hidden
    }

    pub fn show_hidden(&mut self, show: bool) {
        self.show_hidden = show;
        self.build();
    }

    pub fn sorted_by(&self) -> (SortBy, bool) {
        (self.sort, self.descending)
    }

    /// Sort by `column`, or the other way round if it is already.
    pub fn sort_by(&mut self, column: SortBy) {
        self.descending = if self.sort == column {
            !self.descending
        } else {
            // Largest and newest first.
            column != SortBy::Name
        };
        self.sort = column;
        self.build();
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Show only names with all the words of `text` in them (`*` stands for
    /// anything). The first that fits is selected, so Enter takes it.
    pub fn set_filter(&mut self, text: &str) {
        if self.filter == text {
            return;
        }
        text.clone_into(&mut self.filter);
        self.build();
        if !text.trim().is_empty()
            && let Some(first) = (0..self.rows.len()).find(|ix| self.selectable(*ix))
        {
            self.select(first, How::Alone);
        }
    }

    /// Whether row `ix` can be picked here.
    pub fn selectable(&self, ix: usize) -> bool {
        self.rows
            .get(ix)
            .is_some_and(|r| !self.folder_only || self.is_dir(r))
    }

    /// Whether `row` is a folder.
    pub fn is_dir(&self, row: &Row) -> bool {
        matches!(row, Row::One(ix) if self.entries[*ix].dir)
    }

    /// Whether row `row` is selected, all of it.
    pub fn is_selected(&self, row: &Row) -> bool {
        row.members().iter().all(|m| self.selected.contains(m))
    }

    /// The row the keyboard is on.
    pub fn cursor(&self) -> Option<usize> {
        self.row_of(self.cursor?)
    }

    fn row_of(&self, entry: usize) -> Option<usize> {
        self.rows.iter().position(|r| r.members().contains(&entry))
    }

    /// Select row `ix`.
    pub fn select(&mut self, ix: usize, how: How) {
        if !self.selectable(ix) {
            return;
        }
        let key = self.rows[ix].key();
        self.cursor = Some(key);
        let how = if self.folder_only { How::Alone } else { how };
        match how {
            How::Alone => {
                self.selected = self.rows[ix].members().iter().copied().collect();
                self.anchor = Some(key);
            }
            How::Toggle => {
                let members = self.rows[ix].members().to_vec();
                if self.is_selected(&self.rows[ix]) {
                    for m in members {
                        self.selected.remove(&m);
                    }
                } else {
                    self.selected.extend(members);
                }
                self.anchor = Some(key);
            }
            How::Through => {
                let from = self.anchor.and_then(|a| self.row_of(a)).unwrap_or(ix);
                self.anchor.get_or_insert(key);
                self.selected = self.rows[from.min(ix)..=from.max(ix)]
                    .iter()
                    .flat_map(|r| r.members().iter().copied())
                    .collect();
            }
        }
    }

    /// Select every row (nothing where one folder is wanted).
    pub fn select_all(&mut self) {
        if !self.folder_only {
            self.selected = (self.rows.iter())
                .flat_map(|r| r.members().iter().copied())
                .collect();
        }
    }

    /// Move the keyboard by `by` rows and select there; rows that cannot be
    /// picked are passed over.
    pub fn step(&mut self, by: isize, through: bool) {
        let can: Vec<usize> = (0..self.rows.len())
            .filter(|ix| self.selectable(*ix))
            .collect();
        let Some(last) = can.len().checked_sub(1) else {
            return;
        };
        let to = match self.cursor() {
            // The first key press lands on the first row, or the last.
            None if by < 0 => last,
            None => 0,
            // Coming back up to a folder marks it without selecting it.
            Some(ix) if self.selected.is_empty() && by.abs() == 1 => {
                can.iter().position(|c| *c >= ix).unwrap_or(last)
            }
            Some(ix) => {
                let at = can.partition_point(|c| *c < ix);
                at.saturating_add_signed(by).min(last)
            }
        };
        self.select(can[to], if through { How::Through } else { How::Alone });
    }

    /// Select the first row that can be picked, or the last.
    pub fn go_to_end(&mut self, last: bool) {
        let mut can = (0..self.rows.len()).filter(|ix| self.selectable(*ix));
        let to = if last { can.next_back() } else { can.next() };
        if let Some(ix) = to {
            self.select(ix, How::Alone);
        }
    }

    /// Put the keyboard on `name` without selecting it (the folder one came
    /// up from); whether it is there.
    pub fn mark(&mut self, name: &str) -> bool {
        self.cursor = self.named(name);
        self.cursor.is_some()
    }

    /// Select `name` alone; whether it is there.
    pub fn select_name(&mut self, name: &str) -> bool {
        let row = self.named(name).and_then(|e| self.row_of(e));
        if let Some(ix) = row {
            self.select(ix, How::Alone);
        }
        row.is_some()
    }

    fn named(&self, name: &str) -> Option<usize> {
        self.entries.iter().position(|e| {
            if cfg!(windows) {
                e.name.to_lowercase() == name.to_lowercase()
            } else {
                e.name == name
            }
        })
    }

    /// Show the sequence of row `ix` file by file.
    pub fn unfold(&mut self, ix: usize) {
        if let Some(Row::Frames(f)) = self.rows.get(ix) {
            self.unfolded.insert(f.label.clone());
            self.build();
        }
    }

    /// Show the sequence row `ix` belongs to as one row again; whether it
    /// was unfolded.
    pub fn fold(&mut self, ix: usize) -> bool {
        let Some(Row::One(entry)) = self.rows.get(ix) else {
            return false;
        };
        let label = (self.all_frames().into_iter())
            .find(|f| f.members.contains(entry))
            .map(|f| f.label);
        let was = label.is_some_and(|l| self.unfolded.remove(&l));
        if was {
            self.build();
        }
        was
    }

    /// The entries selected, in the order of the rows.
    pub fn selection(&self) -> Vec<&Entry> {
        (self.rows.iter())
            .flat_map(|r| r.members())
            .filter(|m| self.selected.contains(m))
            .map(|m| &self.entries[*m])
            .collect()
    }

    /// The one folder selected, if that is all that is.
    pub fn one_folder(&self) -> Option<&Entry> {
        match self.selected.iter().collect::<Vec<_>>()[..] {
            [one] => Some(&self.entries[*one]).filter(|e| e.dir),
            _ => None,
        }
    }

    /// Bytes and the latest change of `row`.
    pub fn totals(&self, row: &Row) -> (u64, Option<i64>) {
        let all = || row.members().iter().map(|m| &self.entries[*m]);
        (
            all().map(|e| e.size).sum(),
            all().filter_map(|e| e.changed).max(),
        )
    }

    /// The name shown for `row`.
    pub fn name<'a>(&'a self, row: &'a Row) -> &'a str {
        match row {
            Row::One(ix) => &self.entries[*ix].name,
            Row::Frames(f) => &f.label,
        }
    }

    fn visible(&self) -> impl Iterator<Item = (usize, &Entry)> {
        let words: Vec<String> = (self.filter.split_whitespace())
            .map(str::to_lowercase)
            .collect();
        self.entries.iter().enumerate().filter(move |(_, e)| {
            (self.show_hidden || !e.hidden)
                && (words.is_empty() || {
                    let name = e.name.to_lowercase();
                    words.iter().all(|w| fits(&name, w))
                })
        })
    }

    fn all_frames(&self) -> Vec<Frames> {
        sequences(
            self.visible()
                .filter(|(_, e)| !e.dir)
                .map(|(ix, e)| (ix, e.name.as_str())),
        )
    }

    /// Make the rows anew. What is no longer shown is no longer selected.
    fn build(&mut self) {
        let (open, frames): (Vec<_>, Vec<_>) =
            (self.all_frames().into_iter()).partition(|f| self.unfolded.contains(&f.label));
        self.openers = open.iter().map(|f| f.members[0]).collect();
        let folded: HashSet<usize> = frames
            .iter()
            .flat_map(|f| f.members.iter().copied())
            .collect();
        let mut rows: Vec<Row> = self
            .visible()
            .filter(|(ix, _)| !folded.contains(ix))
            .map(|(ix, _)| Row::One(ix))
            .chain(frames.into_iter().map(Row::Frames))
            .collect();
        let (sort, descending) = (self.sort, self.descending);
        // Worked out once per row, not at every comparison.
        rows.sort_by_cached_key(|row| {
            let (size, changed) = self.totals(row);
            let number = match sort {
                SortBy::Name => 0,
                SortBy::Size => i128::from(size),
                SortBy::Changed => changed.map_or(i128::MIN + 1, i128::from),
            };
            Key {
                file: !self.is_dir(row),
                number: if descending { -number } else { number },
                name: self.name(row).to_lowercase(),
                backwards: descending && sort == SortBy::Name,
            }
        });
        let shown: HashSet<usize> = (rows.iter())
            .flat_map(|r| r.members().iter().copied())
            .collect();
        self.selected.retain(|s| shown.contains(s));
        self.rows = rows;
    }
}

/// What rows are sorted by: folders first.
#[derive(PartialEq, Eq)]
struct Key {
    file: bool,
    number: i128,
    name: String,
    backwards: bool,
}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        let names = natural(&self.name, &other.name);
        (self.file.cmp(&other.file))
            .then(self.number.cmp(&other.number))
            .then(if self.backwards {
                names.reverse()
            } else {
                names
            })
    }
}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// `reel2` before `reel10`: numbers in names compare as numbers.
fn natural(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a, b);
    loop {
        let (Some(c), Some(d)) = (x.chars().next(), y.chars().next()) else {
            return x.len().cmp(&y.len()).then_with(|| a.cmp(b));
        };
        if c.is_ascii_digit() && d.is_ascii_digit() {
            let digits = |s: &str| s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
            let ((m, x1), (n, y1)) = (x.split_at(digits(x)), y.split_at(digits(y)));
            let (m, n) = (m.trim_start_matches('0'), n.trim_start_matches('0'));
            match m.len().cmp(&n.len()).then_with(|| m.cmp(n)) {
                Ordering::Equal => (x, y) = (x1, y1),
                other => return other,
            }
        } else if c == d {
            (x, y) = (&x[c.len_utf8()..], &y[d.len_utf8()..]);
        } else {
            return c.cmp(&d);
        }
    }
}

/// Whether `word` is in `name`; with a `*` it has to fit all of it.
fn fits(name: &str, word: &str) -> bool {
    if !word.contains('*') {
        return name.contains(word);
    }
    let mut parts = word.split('*');
    let first = parts.next().unwrap_or_default();
    let last = parts.next_back().unwrap_or_default();
    let Some(mut rest) = name.strip_prefix(first).and_then(|n| n.strip_suffix(last)) else {
        return false;
    };
    for part in parts {
        match rest.find(part) {
            Some(i) => rest = &rest[i + part.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> Entry {
        Entry {
            name: name.into(),
            dir: true,
            ..Entry::default()
        }
    }

    fn file(name: &str, size: u64) -> Entry {
        Entry {
            name: name.into(),
            size,
            changed: Some(size as i64),
            ..Entry::default()
        }
    }

    fn names(c: &Contents) -> Vec<&str> {
        c.rows().iter().map(|r| c.name(r)).collect()
    }

    fn picked(c: &Contents) -> Vec<&str> {
        c.selection().iter().map(|e| e.name.as_str()).collect()
    }

    fn reel(folder_only: bool) -> Contents {
        let mut c = Contents::new(folder_only);
        c.add(
            (1..=40)
                .map(|n| file(&format!("f_{n:04}.dpx"), 10))
                .collect(),
        );
        c.add(vec![
            file("notes.txt", 1),
            folder("reel10"),
            folder("Reel2"),
            file("mix.wav", 900),
            Entry {
                hidden: true,
                ..file("thumbs.db", 5)
            },
        ]);
        c
    }

    #[test]
    fn folders_come_first_and_numbers_count() {
        let mut c = reel(false);
        let by_name = [
            "Reel2",
            "reel10",
            "f_[0001-0040].dpx",
            "mix.wav",
            "notes.txt",
        ];
        assert_eq!(names(&c), by_name);
        assert_eq!((c.len(), c.hidden()), (45, 1));
        c.sort_by(SortBy::Name);
        assert_eq!(names(&c)[..3], ["reel10", "Reel2", "notes.txt"]);
        // Largest first; folders stay on top.
        c.sort_by(SortBy::Size);
        assert_eq!(
            names(&c)[2..],
            ["mix.wav", "f_[0001-0040].dpx", "notes.txt"]
        );
        c.show_hidden(true);
        assert!(names(&c).contains(&"thumbs.db"));
        // Another folder is sorted the same way.
        c.clear();
        assert_eq!(c.sorted_by(), (SortBy::Size, true));
        assert!(c.is_empty() && c.shows_hidden());
    }

    #[test]
    fn natural_order_is_an_order() {
        let mut all = vec![
            "a10b", "a2b", "a02b", "a", "b1", "a2", "é", "a2b3", "10", "9",
        ];
        all.sort_by(|a, b| natural(a, b));
        assert_eq!(
            all,
            [
                "9", "10", "a", "a2", "a02b", "a2b", "a2b3", "a10b", "b1", "é"
            ]
        );
    }

    #[test]
    fn a_sequence_is_picked_as_one_and_unfolds() {
        let mut c = reel(false);
        c.select(2, How::Alone);
        assert_eq!(c.selection().len(), 40);
        assert_eq!(c.totals(&c.rows()[2]), (400, Some(10)));
        c.unfold(2);
        assert_eq!(c.rows().len(), 44);
        assert_eq!(c.selection().len(), 40, "still selected");
        c.select(4, How::Alone);
        assert_eq!(picked(&c), ["f_0003.dpx"]);
        assert!(c.fold(4));
        assert_eq!(c.rows().len(), 5);
        assert!(!c.is_selected(&c.rows()[2]), "only one of its frames is");
        assert!(!c.fold(0));
    }

    #[test]
    fn typing_narrows_and_takes_the_first_that_fits() {
        let mut c = reel(false);
        c.select(4, How::Alone);
        c.set_filter("reel");
        assert_eq!(names(&c), ["Reel2", "reel10"]);
        // What no longer shows is not picked behind the user's back.
        assert_eq!(picked(&c), ["Reel2"]);
        c.set_filter("*.dpx");
        assert_eq!(names(&c), ["f_[0001-0040].dpx"]);
        c.set_filter("f_ 12");
        assert_eq!(names(&c), ["f_0012.dpx"]);
        c.set_filter("nothing like it");
        assert!(c.rows().is_empty() && c.selection().is_empty());
        for (word, fit) in [("m*v", true), ("m*x", false), ("*", true), ("*i*w*", true)] {
            assert_eq!(fits("mix.wav", word), fit, "{word}");
        }
        // The two ends must not overlap.
        assert!(!fits("aba", "ab*ba"));
    }

    #[test]
    fn ctrl_and_shift_select_several() {
        let mut c = reel(false);
        c.select(0, How::Alone);
        c.select(4, How::Toggle);
        assert_eq!(picked(&c), ["Reel2", "notes.txt"]);
        c.select(0, How::Toggle);
        assert_eq!(picked(&c), ["notes.txt"]);
        c.select(4, How::Alone);
        c.select(3, How::Through);
        assert_eq!(picked(&c), ["mix.wav", "notes.txt"]);
        c.select(4, How::Through);
        assert_eq!(picked(&c), ["notes.txt"]);
        c.select_all();
        assert_eq!(c.selection().len(), 44);
        assert!(c.one_folder().is_none() && c.maybe_partial());
        c.select(4, How::Alone);
        assert!(!c.maybe_partial());
        c.select(2, How::Toggle);
        assert!(c.maybe_partial(), "a sequence");
    }

    #[test]
    fn where_a_folder_is_wanted_files_are_passed_over() {
        let mut c = reel(true);
        c.step(1, false);
        c.step(1, false);
        assert_eq!(c.one_folder().unwrap().name, "reel10");
        // Files follow: it stays on the last folder.
        c.step(1, true);
        assert_eq!(picked(&c), ["reel10"]);
        c.select(3, How::Alone);
        assert_eq!(picked(&c), ["reel10"], "a file is not picked");
        c.select_all();
        assert_eq!(picked(&c), ["reel10"]);
        c.set_filter("notes");
        assert_eq!(names(&c), ["notes.txt"]);
        assert!(c.selection().is_empty());
    }

    #[test]
    fn coming_back_up_marks_the_folder_without_picking_it() {
        let mut c = reel(true);
        assert!(c.mark("reel10"));
        assert_eq!(c.cursor(), Some(1));
        assert!(c.selection().is_empty());
        c.step(-1, false);
        assert_eq!(picked(&c), ["reel10"]);
        c.step(-1, false);
        assert_eq!(picked(&c), ["Reel2"]);
        assert!(!c.mark("gone"));
    }

    #[test]
    fn what_comes_later_keeps_the_selection() {
        let mut c = Contents::new(false);
        c.add(vec![file("m.txt", 1)]);
        c.select(0, How::Alone);
        c.add(vec![file("a.txt", 1), folder("z")]);
        assert_eq!(names(&c), ["z", "a.txt", "m.txt"]);
        assert_eq!(picked(&c), ["m.txt"]);
        assert_eq!(c.cursor(), Some(2));
    }
}
