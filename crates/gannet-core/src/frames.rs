//! Image sequences: files that differ only in their frame number.
//!
//! [`sequences`] puts the files of one folder together, so that a folder of
//! 12,000 frames reads like one of a few files. [`GapFinder`] goes through a
//! whole transfer as it is listed and says which frames a sequence lacks.

use std::collections::{BTreeMap, HashMap};

use crate::filter::FrameRange;
use crate::issues::{self, Issue};
use crate::text::thousands;

/// Fewer files than this stay on their own.
const MIN_FRAMES: u64 = 10;

/// The file types that come as sequences.
const TYPES: [&str; 20] = [
    "ari", "arx", "bmp", "cin", "cri", "dng", "dpx", "exr", "gif", "j2c", "j2k", "jp2", "jpeg",
    "jpg", "png", "rgb", "sgi", "tga", "tif", "tiff",
];

/// Files that are the frames of one sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frames {
    /// `reel_042.[0001001-0013000].dpx`
    pub label: String,
    /// Which files, by the numbers they were given with, in frame order.
    pub members: Vec<usize>,
    /// Frame numbers between the first and the last that have no file.
    pub missing: u64,
}

/// A name around its frame number: the last digits before the file type.
fn around_number(name: &str) -> Option<(&str, &str, &str)> {
    let dot = name.rfind('.')?;
    let ext = &name[dot + 1..];
    if !TYPES.iter().any(|t| t.eq_ignore_ascii_case(ext)) {
        return None;
    }
    let stem = &name[..dot];
    let end = stem.rfind(|c: char| c.is_ascii_digit())? + 1;
    let start = stem[..end]
        .rfind(|c: char| !c.is_ascii_digit())
        .map_or(0, |i| {
            i + stem[i..].chars().next().map_or(1, char::len_utf8)
        });
    // Longer runs are dates and the like; they would not fit a number.
    (end - start <= 12).then(|| (&stem[..start], &stem[start..end], &name[end..]))
}

/// Whether `frames` files with `missing` numbers between them are a sequence,
/// and not just numbered files: those have more gaps than frames.
fn is_sequence(frames: u64, missing: u64) -> bool {
    frames >= MIN_FRAMES && missing <= frames
}

/// Whether `digits` are filled up with zeros: `0009, 010` are two ways of
/// numbering, while `9, 10, 11` counts on past a power of ten.
fn padded(digits: &str) -> bool {
    digits.len() > 1 && digits.starts_with('0')
}

/// The sequences among `files`, each a number of the caller's and a name.
/// What is in none of them stays a file on its own.
pub fn sequences<'a>(files: impl IntoIterator<Item = (usize, &'a str)>) -> Vec<Frames> {
    type Numbered<'a> = Vec<(u64, &'a str, usize)>;
    let mut alike: BTreeMap<(&str, &str), Numbered<'a>> = BTreeMap::new();
    for (id, name) in files {
        if let Some((before, digits, after)) = around_number(name)
            && let Ok(n) = digits.parse()
        {
            alike
                .entry((before, after))
                .or_default()
                .push((n, digits, id));
        }
    }
    let mut found = Vec::new();
    for ((before, after), files) in alike {
        let runs: Vec<Numbered<'a>> = if files.iter().any(|(_, d, _)| padded(d)) {
            let mut by_width: BTreeMap<usize, Numbered<'a>> = BTreeMap::new();
            for f in files {
                by_width.entry(f.1.len()).or_default().push(f);
            }
            by_width.into_values().collect()
        } else {
            vec![files]
        };
        for mut run in runs {
            run.sort_unstable();
            let (Some(first), Some(last)) = (run.first(), run.last()) else {
                continue;
            };
            let missing = (last.0 - first.0 + 1).saturating_sub(run.len() as u64);
            if !is_sequence(run.len() as u64, missing) {
                continue;
            }
            found.push(Frames {
                label: format!("{before}[{}-{}]{after}", first.1, last.1),
                missing,
                members: run.iter().map(|(.., id)| *id).collect(),
            });
        }
    }
    found
}

/// Frames that sequences lack: those a transfer takes files of.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MissingFrames {
    /// The first sequences by name, each with how many frames are missing and
    /// which. For showing only.
    pub named: Vec<Issue>,
    /// How many sequences lack frames.
    pub sequences: u64,
    /// How many frames they lack together.
    pub frames: u64,
}

impl MissingFrames {
    /// What another PC says, cleaned and limited like [`issues::Issues`].
    pub fn told(named: Vec<Issue>, sequences: u64, frames: u64) -> Self {
        let mut all = Self::default();
        for issue in named {
            issues::add(&mut all.named, &mut all.sequences, issue);
        }
        all.sequences = all.sequences.max(sequences);
        all.frames = frames.max(all.sequences);
        all
    }
}

/// Finds the frames missing from the sequences of a transfer while its files
/// are listed: folder by folder, as a scan goes, with what is in a folder
/// beside its subfolders in any order.
///
/// Frames that follow each other are kept as one range and a folder is
/// forgotten once the listing has left it, so hundreds of thousands of frames
/// take next to no memory.
#[derive(Debug, Default)]
pub struct GapFinder {
    /// The folders the listing is in now, each inside the one before.
    open: Vec<Folder>,
    found: MissingFrames,
    /// Only these frames are wanted.
    range: Option<FrameRange>,
    /// The files at the top were chosen one by one.
    chosen: bool,
    /// Kept to look groups up without a new string for each file.
    key: String,
}

#[derive(Debug, Default)]
struct Folder {
    /// Ends with `/`; empty for the top.
    path: String,
    groups: Vec<Group>,
    /// Where in `groups` the files around a number are.
    by_name: HashMap<String, usize>,
    /// The group of the last file, most likely that of the next one too.
    last: usize,
}

/// Files that differ only in their number.
#[derive(Debug)]
struct Group {
    before: String,
    after: String,
    /// By how many digits the number has.
    widths: BTreeMap<usize, Run>,
    padded: bool,
}

/// Frame numbers, as ranges.
#[derive(Debug, Default)]
struct Run {
    ranges: Vec<(u64, u64)>,
    /// Join the ranges when there are this many.
    tidy_at: usize,
    /// At least one of the files is copied.
    wanted: bool,
}

impl Run {
    fn add(&mut self, n: u64) {
        match self.ranges.last_mut() {
            Some((_, last)) if *last + 1 == n => *last = n,
            _ => self.ranges.push((n, n)),
        }
        if self.ranges.len() >= self.tidy_at.max(64) {
            self.tidy();
            self.tidy_at = self.ranges.len() * 2;
        }
    }

    /// Sort the ranges and join those that touch.
    fn tidy(&mut self) {
        self.ranges.sort_unstable();
        self.ranges.dedup_by(|next, kept| {
            let joins = next.0 <= kept.1.saturating_add(1);
            if joins {
                kept.1 = kept.1.max(next.1);
            }
            joins
        });
    }

    /// The gaps between the ranges, if this is a sequence.
    fn gaps(mut self) -> Vec<(u64, u64)> {
        self.tidy();
        let size = |r: &[(u64, u64)]| r.iter().map(|(a, b)| b - a + 1).sum::<u64>();
        let gaps: Vec<(u64, u64)> = (self.ranges.windows(2))
            .map(|w| (w[0].1 + 1, w[1].0 - 1))
            .collect();
        if is_sequence(size(&self.ranges), size(&gaps)) {
            gaps
        } else {
            Vec::new()
        }
    }
}

impl GapFinder {
    /// For a transfer of which only the frames in `range` are wanted. With
    /// `chosen`, the files that are in no folder were chosen one by one, so
    /// what is not among them was left out on purpose.
    pub fn new(range: Option<FrameRange>, chosen: bool) -> Self {
        Self {
            range,
            chosen,
            ..Self::default()
        }
    }

    /// The source has a file at `path`; `copied` if the transfer takes it.
    pub fn add(&mut self, path: &str, copied: bool) {
        let (folder, name) = path.split_at(path.rfind('/').map_or(0, |i| i + 1));
        let Some((before, digits, after)) = around_number(name) else {
            return;
        };
        let Ok(n) = digits.parse() else { return };
        if self.chosen && folder.is_empty() {
            return;
        }
        while let Some(left) = self.open.pop_if(|f| !folder.starts_with(&f.path)) {
            self.close(left);
        }
        if self.open.last().is_none_or(|f| f.path != folder) {
            self.open.push(Folder {
                path: folder.to_owned(),
                ..Folder::default()
            });
        }
        let Some(f) = self.open.last_mut() else {
            return;
        };
        let same = |g: &Group| g.before == before && g.after == after;
        if !f.groups.get(f.last).is_some_and(same) {
            self.key.clear();
            // No name has a slash in it.
            self.key.extend([before, "/", after]);
            f.last = match f.by_name.get(&self.key) {
                Some(&ix) => ix,
                None => {
                    f.by_name.insert(self.key.clone(), f.groups.len());
                    f.groups.push(Group {
                        before: before.to_owned(),
                        after: after.to_owned(),
                        widths: BTreeMap::new(),
                        padded: false,
                    });
                    f.groups.len() - 1
                }
            };
        }
        let group = &mut f.groups[f.last];
        group.padded |= padded(digits);
        let run = group.widths.entry(digits.len()).or_default();
        run.wanted |= copied;
        run.add(n);
    }

    /// What is missing, once every file was added.
    pub fn finish(mut self) -> MissingFrames {
        while let Some(f) = self.open.pop() {
            self.close(f);
        }
        self.found
    }

    fn close(&mut self, folder: Folder) {
        let mut lacking = Vec::new();
        for g in folder.groups {
            let runs: Vec<Run> = if g.padded {
                g.widths.into_values().collect()
            } else {
                let mut all = Run::default();
                for run in g.widths.into_values() {
                    all.ranges.extend(run.ranges);
                    all.wanted |= run.wanted;
                }
                vec![all]
            };
            for run in runs {
                if !run.wanted {
                    continue;
                }
                let mut gaps = run.gaps();
                if let Some(r) = self.range {
                    gaps.retain_mut(|(a, b)| {
                        (*a, *b) = ((*a).max(r.first), (*b).min(r.last));
                        a <= b
                    });
                }
                if !gaps.is_empty() {
                    lacking.push((sequence_name(&g.before), g.after.clone(), gaps));
                }
            }
        }
        lacking.sort();
        for (i, (name, after, gaps)) in lacking.iter().enumerate() {
            // `reel_042`, or with the rest where that does not tell it from
            // the one beside it.
            let alike = |other: Option<&(String, String, _)>| other.is_some_and(|o| o.0 == *name);
            let whole = name.is_empty()
                || alike(lacking.get(i + 1))
                || i.checked_sub(1).is_some_and(|i| alike(lacking.get(i)));
            let rest = if whole { after.as_str() } else { "" };
            let missing = gaps.iter().map(|(a, b)| b - a + 1).sum();
            self.found.frames += missing;
            issues::add(
                &mut self.found.named,
                &mut self.found.sequences,
                Issue {
                    path: format!(
                        "{}{name}{}{rest}",
                        folder.path,
                        if whole { "#" } else { "" }
                    ),
                    reason: which(missing, gaps),
                },
            );
        }
    }
}

/// The part before the number without what joins them: `reel_042.` is
/// `reel_042`.
fn sequence_name(before: &str) -> String {
    before.trim_end_matches(['.', '_', '-', ' ']).to_owned()
}

/// `2 frames missing: 1100, 1200`, the first few if there are many.
fn which(missing: u64, gaps: &[(u64, u64)]) -> String {
    const NAMED: usize = 8;
    let mut text = match missing {
        1 => "1 frame missing: ".to_owned(),
        n => format!("{} frames missing: ", thousands(n)),
    };
    let named: Vec<String> = (gaps.iter().take(NAMED))
        .map(|(a, b)| match b - a {
            0 => a.to_string(),
            _ => format!("{a}-{b}"),
        })
        .collect();
    text += &named.join(", ");
    match gaps.len().saturating_sub(NAMED) {
        0 => {}
        1 => text += " and 1 more gap",
        n => text += &format!(" and {} more gaps", thousands(n as u64)),
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(names: &[String]) -> Vec<(String, usize, u64)> {
        sequences(names.iter().map(String::as_str).enumerate())
            .into_iter()
            .map(|f| (f.label, f.members.len(), f.missing))
            .collect()
    }

    #[test]
    fn frames_become_one_and_gaps_are_counted() {
        let mut names: Vec<String> = (1001..=1240).map(|n| format!("reel_{n:07}.dpx")).collect();
        names.retain(|n| n != "reel_0001100.dpx" && n != "reel_0001200.dpx");
        names.push("notes.txt".into());
        assert_eq!(
            of(&names),
            [("reel_[0001001-0001240].dpx".to_owned(), 238, 2)]
        );
    }

    #[test]
    fn numbers_without_zeros_count_on() {
        let names: Vec<String> = (8..=1010).rev().map(|n| format!("a.{n}.EXR")).collect();
        let all = sequences(names.iter().map(String::as_str).enumerate());
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].label, "a.[8-1010].EXR");
        assert_eq!((all[0].members.len(), all[0].missing), (1003, 0));
        // In frame order, whatever order they came in.
        assert_eq!(names[all[0].members[0]], "a.8.EXR");
    }

    #[test]
    fn other_files_stay_on_their_own() {
        // Too few, too far apart, not images, no number, one per year.
        let mut names: Vec<String> = (1..=9).map(|n| format!("still_{n:03}.tif")).collect();
        names.extend((1..=20).map(|n| format!("scan_{:06}.tif", n * 50)));
        names.extend((2000..=2025).map(|n| format!("invoice {n}.pdf")));
        names.push("poster.png".into());
        names.push("ü1.png".into());
        assert_eq!(of(&names), []);
    }

    #[test]
    fn two_widths_and_two_names_are_two_sequences() {
        let mut names: Vec<String> = (1..=12).map(|n| format!("a{n:04}.dpx")).collect();
        names.extend((1..=12).map(|n| format!("a{n:06}.dpx")));
        names.extend((1..=12).map(|n| format!("b{n:04}.dpx")));
        let labels: Vec<_> = of(&names).into_iter().map(|(l, ..)| l).collect();
        assert_eq!(
            labels,
            [
                "a[0001-0012].dpx",
                "a[000001-000012].dpx",
                "b[0001-0012].dpx"
            ]
        );
    }

    fn gaps_of<'a>(
        files: impl IntoIterator<Item = (&'a str, bool)>,
        range: Option<FrameRange>,
        chosen: bool,
    ) -> Vec<(String, String)> {
        let mut finder = GapFinder::new(range, chosen);
        for (path, copied) in files {
            finder.add(path, copied);
        }
        let found = finder.finish();
        assert_eq!(found.sequences, found.named.len() as u64);
        (found.named.into_iter())
            .map(|i| (i.path, i.reason))
            .collect()
    }

    fn row(name: &str, which: &str) -> (String, String) {
        (name.to_owned(), which.to_owned())
    }

    /// `prefix` with each number of `range`, but `without`.
    fn frames(
        prefix: &str,
        range: std::ops::RangeInclusive<u64>,
        without: &[u64],
        suffix: &str,
    ) -> Vec<String> {
        (range.filter(|n| !without.contains(n)))
            .map(|n| format!("{prefix}{n:07}{suffix}"))
            .collect()
    }

    fn all(names: &[String]) -> impl Iterator<Item = (&str, bool)> {
        names.iter().map(|n| (n.as_str(), true))
    }

    #[test]
    fn missing_frames_are_named_for_each_folder() {
        let mut names = frames("scan/reel_042.", 1000..=1240, &[1100, 1200], ".dpx");
        // A folder in it, listed in between, with a sequence of that name.
        let between = frames("scan/a/reel_042.", 1..=40, &[7, 8, 9, 30], ".dpx");
        names.splice(100..100, between);
        names.extend(frames("scan/whole.", 1..=20, &[], ".dpx"));
        names.push("scan/notes.txt".into());
        assert_eq!(
            gaps_of(all(&names), None, false),
            [
                row("scan/a/reel_042", "4 frames missing: 7-9, 30"),
                row("scan/reel_042", "2 frames missing: 1100, 1200"),
            ]
        );
    }

    #[test]
    fn the_order_in_a_folder_does_not_matter() {
        // As a scan sorts them: 1, 10, 100, 1000, 1001...
        let mut names: Vec<String> = (1..=2000)
            .filter(|n| *n != 1500)
            .map(|n| format!("a.{n}.exr"))
            .collect();
        names.sort();
        let found = [row("a", "1 frame missing: 1500")];
        assert_eq!(gaps_of(all(&names), None, false), found);
        names.reverse();
        assert_eq!(gaps_of(all(&names), None, false), found);
    }

    #[test]
    fn many_gaps_are_shortened_and_like_names_told_apart() {
        let odd: Vec<u64> = (1..=40).filter(|n| n % 2 == 0).collect();
        let mut names = frames("r_", 1..=40, &odd, ".dpx");
        names.extend(frames("r_", 1..=20, &[5], ".jpg"));
        names.extend(frames("", 1..=20, &[5], ".tif"));
        assert_eq!(
            gaps_of(all(&names), None, false),
            [
                row("#.tif", "1 frame missing: 5"),
                row(
                    "r#.dpx",
                    "19 frames missing: 2, 4, 6, 8, 10, 12, 14, 16 and 11 more gaps"
                ),
                row("r#.jpg", "1 frame missing: 5"),
            ]
        );
    }

    #[test]
    fn only_what_the_source_lacks_and_the_transfer_wants_is_missing() {
        let names = frames("r_", 1..=100, &[50, 90], ".dpx");
        let number = |name: &str| -> u64 { name[2..9].parse().unwrap() };
        // Frames left out by the user are there.
        let some = names.iter().map(|n| (n.as_str(), number(n) % 10 == 0));
        let both = [row("r", "2 frames missing: 50, 90")];
        assert_eq!(gaps_of(some, None, false), both);
        // Of a range, the ones in it.
        let first = Some(FrameRange { first: 1, last: 60 });
        let some = names.iter().map(|n| (n.as_str(), number(n) <= 60));
        assert_eq!(
            gaps_of(some, first, false),
            [row("r", "1 frame missing: 50")]
        );
        // Nothing of it is copied.
        let none = names.iter().map(|n| (n.as_str(), false));
        assert_eq!(gaps_of(none, None, false), []);
        // Chosen one by one, but a folder beside them was not.
        assert_eq!(gaps_of(all(&names), None, true), []);
        let inside: Vec<String> = names.iter().map(|n| format!("A001/{n}")).collect();
        assert_eq!(
            gaps_of(all(&inside), None, true),
            [row("A001/r", "2 frames missing: 50, 90")]
        );
    }

    /// The finder and the picker agree on what a sequence is and lacks.
    #[test]
    fn gaps_are_those_the_picker_counts() {
        let mut names: Vec<String> = (1..=9).map(|n| format!("still_{n:03}.tif")).collect();
        names.extend((1..=20).map(|n| format!("scan_{:06}.tif", n * 50)));
        names.extend((1..=30).map(|n| format!("a{:04}.dpx", n + n / 7)));
        names.extend((1..=30).map(|n| format!("a{:06}.dpx", n + n / 9)));
        names.extend(
            (95..=120)
                .filter(|n| n % 11 != 0)
                .map(|n| format!("b{n}.png")),
        );
        let mut finder = GapFinder::default();
        names.iter().for_each(|n| finder.add(n, true));
        let found = finder.finish();
        let counted: Vec<u64> = (of(&names).into_iter().map(|(.., missing)| missing))
            .filter(|m| *m > 0)
            .collect();
        assert_eq!(found.sequences, counted.len() as u64);
        assert_eq!(found.frames, counted.iter().sum::<u64>());
        assert_eq!(counted.len(), 3);
    }
}
