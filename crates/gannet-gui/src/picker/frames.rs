//! Image sequences: files that differ only in their frame number are shown
//! as one row, so a folder of 12,000 frames reads like one of a few files.

use std::collections::BTreeMap;

/// Fewer files than this stay on their own.
const MIN_FRAMES: usize = 10;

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

impl Frames {
    /// "12,000 frames", "238 frames, 2 missing".
    pub fn text(&self) -> String {
        let mut text = format!(
            "{} frames",
            crate::model::thousands(self.members.len() as u64)
        );
        if self.missing > 0 {
            text += &format!(", {} missing", crate::model::thousands(self.missing));
        }
        text
    }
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
        // `9, 10, 11` counts on past a power of ten; `0009, 010` are two
        // ways of numbering.
        let padded = |d: &str| d.len() > 1 && d.starts_with('0');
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
            // More gaps than frames: numbered files, not a sequence.
            if run.len() < MIN_FRAMES || missing > run.len() as u64 {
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
        assert_eq!(all[0].text(), "1,003 frames");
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
}
