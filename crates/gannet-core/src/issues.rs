//! What a copy leaves out at the source, by name and with why, as it is
//! told to people: in the job's log and report, and to the receiving PC.
//!
//! The names come from a disk or from another PC and are only ever shown.
//! They are never used as paths, and cleaned so that they can't break the
//! line they are shown in or make it read differently.

use serde::{Deserialize, Serialize};

use crate::proto::WireIssue;
use crate::scan::{PathProblem, ScanIssue};

/// Most entries that are named of each kind; more are only counted.
pub const MAX_NAMED: usize = 1000;
/// Most bytes the named entries of each kind take together.
const MAX_BYTES: usize = 256 << 10;
/// Longest path and reason, in characters.
const MAX_PATH: usize = 1000;
const MAX_REASON: usize = 300;

/// One entry of the source, and what about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    /// Inside the job, `/`-separated; a folder ends with `/`. For showing
    /// only.
    pub path: String,
    /// In a few words.
    pub reason: String,
}

/// What a scan could not list, and what it lists but warns about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Issues {
    /// Not copied: the first ones by name, and how many in all.
    pub left_out: Vec<Issue>,
    pub left_out_total: u64,
    /// Copied, but worth a look (names that differ only in case).
    pub warnings: Vec<Issue>,
    pub warnings_total: u64,
}

impl Issues {
    /// What `found` says about the entries that `about` is true for.
    pub fn of(found: &[ScanIssue], about: impl Fn(&str) -> bool) -> Self {
        let mut all = Self::default();
        let wanted = |issue: &&ScanIssue| match issue {
            // One alone collides with nothing.
            ScanIssue::CaseCollision { first, second } => about(first) && about(second),
            _ => about(issue.path()),
        };
        for issue in found.iter().filter(wanted) {
            let (issue, left_out) = describe(issue);
            all.push(issue, left_out);
        }
        all
    }

    /// What another PC says: `named`, and how many there are in all. Those
    /// that `about` is false for are left away and not counted.
    pub fn told(
        named: Vec<WireIssue>,
        mut left_out: u64,
        mut warnings: u64,
        about: impl Fn(&str) -> bool,
    ) -> Self {
        let mut all = Self::default();
        for WireIssue {
            issue,
            left_out: out,
        } in named
        {
            if about(&issue.path) {
                all.push(issue, out);
            } else {
                let total = if out { &mut left_out } else { &mut warnings };
                *total = total.saturating_sub(1);
            }
        }
        all.left_out_total = all.left_out_total.max(left_out);
        all.warnings_total = all.warnings_total.max(warnings);
        all
    }

    fn push(&mut self, issue: Issue, left_out: bool) {
        if left_out {
            add(&mut self.left_out, &mut self.left_out_total, issue);
        } else {
            add(&mut self.warnings, &mut self.warnings_total, issue);
        }
    }

    /// Forget the named ones that `about` is false for.
    pub fn retain(&mut self, about: impl Fn(&str) -> bool) {
        for (named, total) in [
            (&mut self.left_out, &mut self.left_out_total),
            (&mut self.warnings, &mut self.warnings_total),
        ] {
            let before = named.len();
            named.retain(|i| about(&i.path));
            *total -= (before - named.len()) as u64;
        }
    }

    /// Nothing was left out, and there is nothing to warn about.
    pub fn is_empty(&self) -> bool {
        self.left_out_total == 0 && self.warnings_total == 0
    }
}

/// Count `issue` in `total`, and name it, cleaned, if there is room.
pub(crate) fn add(named: &mut Vec<Issue>, total: &mut u64, issue: Issue) {
    *total += 1;
    let issue = Issue {
        path: shown(&issue.path, MAX_PATH, true),
        reason: shown(&issue.reason, MAX_REASON, false),
    };
    let bytes = |i: &Issue| i.path.len() + i.reason.len();
    // Once one did not fit, none after it: the first ones are named.
    if *total == named.len() as u64 + 1
        && named.len() < MAX_NAMED
        && named.iter().map(bytes).sum::<usize>() + bytes(&issue) <= MAX_BYTES
    {
        named.push(issue);
    }
}

/// `issue` in words, and whether the entry is left out.
fn describe(issue: &ScanIssue) -> (Issue, bool) {
    let (path, reason, left_out) = match issue {
        ScanIssue::BadPath { path, problem } => {
            let mut why = match problem {
                PathProblem::BadChar(_)
                | PathProblem::ReservedName
                | PathProblem::TrailingSpaceOrDot => {
                    format!("the name can't be used on Windows: {problem}")
                }
                _ => problem.to_string(),
            };
            if path.ends_with('/') {
                why += "; the folder is left out with all that is in it";
            }
            (path, why, true)
        }
        ScanIssue::Skipped { path } => (path, "a link, or not a regular file".to_owned(), true),
        ScanIssue::Io { path, msg } => (path, format!("can't be read: {msg}"), true),
        ScanIssue::CaseCollision { first, second } => (
            second,
            format!(
                "differs only in upper and lower case from {first}; Windows and macOS can't \
                 keep both"
            ),
            false,
        ),
    };
    // Something in the source itself could not be read.
    let path = if path.is_empty() { "./" } else { path };
    (
        Issue {
            path: path.to_owned(),
            reason,
        },
        left_out,
    )
}

/// `text` without characters that would break or turn around the line it is
/// shown in, cut to `most` characters at its start or end.
fn shown(text: &str, most: usize, cut_start: bool) -> String {
    let turns = |c: char| {
        matches!(c, '\u{200e}' | '\u{200f}' | '\u{61c}' | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}')
    };
    // Not looked at further than can be shown.
    let mut chars: Vec<char> = if cut_start {
        let mut last: Vec<char> = text.chars().rev().take(most + 1).collect();
        last.reverse();
        last
    } else {
        text.chars().take(most + 1).collect()
    };
    if chars.len() > most {
        if cut_start {
            chars.remove(0);
            chars[0] = '\u{2026}';
        } else {
            chars.truncate(most - 1);
            chars.push('\u{2026}');
        }
    }
    let mut out = String::with_capacity(chars.len());
    for c in chars {
        if c.is_control() || turns(c) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(path: impl Into<String>) -> ScanIssue {
        ScanIssue::Skipped { path: path.into() }
    }

    #[test]
    fn what_is_left_out_and_what_is_only_a_warning_are_apart() {
        let found = [
            link("latest"),
            ScanIssue::BadPath {
                path: "a:b.dpx".into(),
                problem: PathProblem::BadChar(':'),
            },
            ScanIssue::BadPath {
                path: "aux/".into(),
                problem: PathProblem::ReservedName,
            },
            ScanIssue::Io {
                path: String::new(),
                msg: "denied".into(),
            },
            ScanIssue::CaseCollision {
                first: "A.txt".into(),
                second: "a.txt".into(),
            },
        ];
        let all = Issues::of(&found, |_| true);
        assert_eq!((all.left_out_total, all.warnings_total), (4, 1));
        let named: Vec<(&str, &str)> = (all.left_out.iter())
            .map(|i| (i.path.as_str(), i.reason.as_str()))
            .collect();
        assert_eq!(
            named,
            [
                ("latest", "a link, or not a regular file"),
                (
                    "a:b.dpx",
                    "the name can't be used on Windows: character ':' is not allowed"
                ),
                (
                    "aux/",
                    "the name can't be used on Windows: reserved Windows device name; \
                     the folder is left out with all that is in it"
                ),
                ("./", "can't be read: denied"),
            ]
        );
        assert_eq!(all.warnings[0].path, "a.txt");
        assert!(all.warnings[0].reason.contains("from A.txt"));

        let mut some = Issues::of(&found, |p| p != "latest");
        assert_eq!(some.left_out_total, 3);
        some.retain(|p| p == "aux/");
        assert_eq!((some.left_out_total, some.warnings_total), (1, 0));
        some.retain(|_| false);
        assert!(some.is_empty());
    }

    #[test]
    fn many_are_counted_and_the_first_named() {
        let many: Vec<ScanIssue> = (0..5000).map(|n| link(format!("l{n:04}"))).collect();
        let all = Issues::of(&many, |_| true);
        assert_eq!((all.left_out.len(), all.left_out_total), (MAX_NAMED, 5000));
        assert_eq!(all.left_out[MAX_NAMED - 1].path, "l0999");

        // Long ones are cut, and fewer are named.
        let long: Vec<ScanIssue> = (0..5000)
            .map(|n| link(format!("{}{n:04}", "x".repeat(5000))))
            .collect();
        let all = Issues::of(&long, |_| true);
        assert_eq!(all.left_out_total, 5000);
        assert!(all.left_out.len() > 100 && all.left_out.len() < 300);
        let first = &all.left_out[0].path;
        assert!(first.starts_with('\u{2026}') && first.ends_with("x0000"));
        assert_eq!(first.chars().count(), MAX_PATH);
    }

    #[test]
    fn what_another_pc_says_is_cleaned_and_limited() {
        let entry = |path: &str, left_out| WireIssue {
            issue: Issue {
                path: path.into(),
                reason: "no\nFAILED x".into(),
            },
            left_out,
        };
        let named = vec![entry("a\u{1b}[2J\u{202e}gpj.exe", true), entry("no", true)];
        let told = Issues::told(named, 8, 0, |p| p != "no");
        assert_eq!(told.left_out.len(), 1);
        assert_eq!(told.left_out[0].path, r"a\u{1b}[2J\u{202e}gpj.exe");
        assert_eq!(told.left_out[0].reason, r"no\u{a}FAILED x");
        assert_eq!((told.left_out_total, told.warnings_total), (7, 0));
        // A total that is less than what is named is not believed.
        let many = (0..3000).map(|_| entry("x", false)).collect();
        let told = Issues::told(many, 0, 1, |_| true);
        assert_eq!(
            (told.warnings.len(), told.warnings_total),
            (MAX_NAMED, 3000)
        );
    }
}
