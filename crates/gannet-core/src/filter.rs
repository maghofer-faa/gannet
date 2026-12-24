//! Which files of a manifest a job copies: name patterns, frame ranges,
//! size and modification time.
//!
//! The receiver applies the filter to each manifest batch before planning,
//! so the sender and the wire protocol stay unchanged. Files left out are
//! counted ([`ReceiveReport::filtered`](crate::receiver::ReceiveReport)) but
//! never touched: not fetched, not deleted, not journalled.

use std::collections::BTreeMap;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::manifest::{ManifestEntry, UnixNanos};

/// A file passes when it matches any `include` pattern (or there are none),
/// no `exclude` pattern, and every bound that is set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// Keep only files matching one of these.
    pub include: Vec<Glob>,
    /// Drop files matching any of these (wins over `include`).
    pub exclude: Vec<Glob>,
    /// Keep only frames in this inclusive range. Files without a frame
    /// number are dropped while a range is set.
    pub frames: Option<FrameRange>,
    /// The frame range applies only to image-sequence files
    /// ([`is_sequence_file`]); others (sound, ALE, CDL…) are kept.
    pub frames_keep_other: bool,
    /// Smallest size kept, in bytes.
    pub min_size: Option<u64>,
    /// Largest size kept, in bytes.
    pub max_size: Option<u64>,
    /// Keep only files modified at or after this time.
    pub newer_than: Option<UnixNanos>,
    /// Keep only files modified before this time.
    pub older_than: Option<UnixNanos>,
    /// Files and folders ticked or unticked by hand. Every other rule
    /// still applies to what is ticked.
    pub picks: Picks,
    /// The job has several sources, each a folder or file at the top: the
    /// patterns are about the paths inside each folder, as when it is
    /// copied alone. (Picks name the source.)
    pub several: bool,
}

/// Files and folders of a job ticked or unticked one by one, by their path
/// inside the job (`reel1`, `reel1/f_0001.dpx`; `""` is the whole job).
///
/// The nearest entry at or above a file decides; without one the file is
/// copied. So a folder can be unticked with one file in it ticked again,
/// and files that appear later in an unticked folder stay out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Picks(BTreeMap<String, bool>);

impl Picks {
    /// The picks `entries` name: a path, and whether it is ticked.
    pub fn new(entries: impl IntoIterator<Item = (String, bool)>) -> Self {
        let mut entries: Vec<_> = entries
            .into_iter()
            .map(|(p, ticked)| (p.trim_matches('/').to_owned(), ticked))
            .collect();
        // Folders before what is in them: setting a folder clears it.
        entries.sort();
        let mut picks = Self::default();
        for (path, ticked) in entries {
            picks.set(&path, ticked);
        }
        picks
    }

    /// Whether everything is ticked.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether the file or folder at `path` is ticked.
    pub fn ticked(&self, path: &str) -> bool {
        let mut p = path;
        loop {
            if let Some(&ticked) = self.0.get(p) {
                return ticked;
            }
            match p.rfind('/') {
                Some(i) => p = &p[..i],
                None if p.is_empty() => return true,
                None => p = "",
            }
        }
    }

    /// Tick or untick `path` and everything in it.
    pub fn set(&mut self, path: &str, ticked: bool) {
        let below: Vec<String> = self.below(path).map(|(p, _)| p.to_owned()).collect();
        for p in below {
            self.0.remove(&p);
        }
        self.0.remove(path);
        if self.ticked(path) != ticked {
            self.0.insert(path.to_owned(), ticked);
        }
    }

    /// Whether something inside the folder `path` is ticked differently
    /// from the folder itself.
    pub fn mixed(&self, path: &str) -> bool {
        self.below(path).next().is_some()
    }

    /// Whether nothing at all is ticked.
    pub fn none_ticked(&self) -> bool {
        !self.ticked("") && !self.0.values().any(|t| *t)
    }

    /// The entries, by path.
    pub fn iter(&self) -> impl Iterator<Item = (&str, bool)> {
        self.0.iter().map(|(p, t)| (p.as_str(), *t))
    }

    /// The entries strictly inside `path`.
    fn below(&self, path: &str) -> impl Iterator<Item = (&str, bool)> {
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{path}/")
        };
        self.0
            .range(prefix.clone()..)
            .take_while(move |(p, _)| p.starts_with(&prefix))
            .filter(|(p, _)| !p.is_empty())
            .map(|(p, t)| (p.as_str(), *t))
    }
}

impl fmt::Display for Picks {
    /// `without reel1, notes.txt and 3 more`; empty when all is ticked.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const NAMED: usize = 3;
        let list = |ticked: bool| {
            let names: Vec<&str> = self
                .iter()
                .filter(|(p, t)| *t == ticked && !p.is_empty())
                .map(|(p, _)| p)
                .collect();
            let mut text = names[..names.len().min(NAMED)].join(", ");
            if names.len() > NAMED {
                text.push_str(&format!(" and {} more", names.len() - NAMED));
            }
            text
        };
        let (with, without) = (list(true), list(false));
        match (self.ticked(""), with.is_empty(), without.is_empty()) {
            (true, _, true) => Ok(()),
            (true, true, false) => write!(f, "without {without}"),
            (true, false, false) => write!(f, "without {without}, but with {with}"),
            (false, true, _) => f.write_str("nothing ticked"),
            (false, false, true) => write!(f, "only {with}"),
            (false, false, false) => write!(f, "only {with}, without {without}"),
        }
    }
}

impl Filter {
    /// Whether this filter keeps every file.
    pub fn is_empty(&self) -> bool {
        self.include.is_empty()
            && self.exclude.is_empty()
            && self.frames.is_none()
            && self.min_size.is_none()
            && self.max_size.is_none()
            && self.newer_than.is_none()
            && self.older_than.is_none()
            && self.picks.is_empty()
    }

    /// Whether `e` is copied.
    pub fn keeps(&self, e: &ManifestEntry) -> bool {
        self.left_out(&e.rel_path, e.size, e.mtime).is_none()
    }

    /// Whether the empty folder at `path` is copied: not if it is unticked,
    /// or if the patterns would leave out whatever was in it. So `proxy/**`
    /// covers an empty `proxy` too, while one that names files (`*.txt`)
    /// excludes no folder and includes none. Frames, sizes and times are
    /// about files only.
    pub fn keeps_empty_dir(&self, path: &str) -> bool {
        if !self.picks.ticked(path) {
            return false;
        }
        // The place of a file without a name in it.
        let within = match path {
            "" => String::new(),
            _ => format!("{path}/"),
        };
        let inside = match within.split_once('/') {
            Some((_, inside)) if self.several => inside,
            _ => within.as_str(),
        };
        (self.include.is_empty() || self.include.iter().any(|g| g.matches(inside)))
            && !self.exclude.iter().any(|g| g.matches(inside))
    }

    /// Whether something at `path` that can't be copied (a folder ends with
    /// `/`) would be wanted: nothing says so for what is unticked, or left
    /// out by the patterns anyway.
    pub fn wants(&self, path: &str) -> bool {
        if !self.picks.ticked(path.trim_end_matches('/')) {
            return false;
        }
        let inside = match path.split_once('/') {
            Some((_, inside)) if self.several => inside,
            _ => path,
        };
        // A folder may have had files that a pattern includes.
        let folder = path.ends_with('/');
        (folder || self.include.is_empty() || self.include.iter().any(|g| g.matches(inside)))
            && !self.exclude.iter().any(|g| g.matches(inside))
    }

    /// Why the file at `path` (with `size` and `mtime`) is left out, or
    /// `None` when it is copied.
    pub fn left_out(&self, path: &str, size: u64, mtime: UnixNanos) -> Option<LeftOut> {
        if !self.picks.ticked(path) {
            return Some(LeftOut::NotTicked);
        }
        let inside = match path.split_once('/') {
            Some((_, inside)) if self.several => inside,
            _ => path,
        };
        if !self.include.is_empty() && !self.include.iter().any(|g| g.matches(inside)) {
            return Some(LeftOut::NotIncluded);
        }
        if let Some(g) = self.exclude.iter().find(|g| g.matches(inside)) {
            return Some(LeftOut::Excluded(g.to_string()));
        }
        if let Some(r) = self.frames
            && !(self.frames_keep_other && !is_sequence_file(path))
        {
            match frame_number(path) {
                Some(n) if r.contains(n) => {}
                Some(n) => return Some(LeftOut::FrameOutside(n)),
                None => return Some(LeftOut::NoFrame),
            }
        }
        if self.min_size.is_some_and(|m| size < m) {
            return Some(LeftOut::TooSmall);
        }
        if self.max_size.is_some_and(|m| size > m) {
            return Some(LeftOut::TooLarge);
        }
        if self.newer_than.is_some_and(|t| mtime < t) {
            return Some(LeftOut::TooOld);
        }
        if self.older_than.is_some_and(|t| mtime >= t) {
            return Some(LeftOut::TooNew);
        }
        None
    }
}

/// Why a filter leaves a file out: the first rule it fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeftOut {
    /// It, or a folder it is in, was unticked.
    NotTicked,
    /// It matches none of the include patterns.
    NotIncluded,
    /// It matches this exclude pattern.
    Excluded(String),
    /// Its frame number is outside the range.
    FrameOutside(u64),
    /// It has no frame number while a range is set.
    NoFrame,
    TooSmall,
    TooLarge,
    /// Modified before the "newer than" bound.
    TooOld,
    /// Modified at or after the "older than" bound.
    TooNew,
}

impl fmt::Display for LeftOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotTicked => f.write_str("not ticked"),
            Self::NotIncluded => f.write_str("matches no include pattern"),
            Self::Excluded(p) => write!(f, "excluded by {p}"),
            Self::FrameOutside(n) => write!(f, "frame {n} is outside the range"),
            Self::NoFrame => f.write_str("no frame number"),
            Self::TooSmall => f.write_str("smaller than the smallest size"),
            Self::TooLarge => f.write_str("larger than the largest size"),
            Self::TooOld => f.write_str("modified before the time range"),
            Self::TooNew => f.write_str("modified after the time range"),
        }
    }
}

/// Image-sequence file types, one frame per file.
pub const SEQUENCE_EXTENSIONS: [&str; 15] = [
    "dpx", "exr", "tif", "tiff", "cin", "dng", "jpg", "jpeg", "png", "j2c", "j2k", "jp2", "ari",
    "tga", "bmp",
];

/// Whether the file at `path` is an image-sequence frame by its type.
pub fn is_sequence_file(path: &str) -> bool {
    extension(path).is_some_and(|e| SEQUENCE_EXTENSIONS.contains(&e.as_str()))
}

/// The lowercased extension of the file at `path`, if it has one.
pub fn extension(path: &str) -> Option<String> {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => Some(ext.to_ascii_lowercase()),
        _ => None,
    }
}

impl fmt::Display for Filter {
    /// One line, e.g. `include *.dpx; frames 100-200; min size 1000 B`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if !self.picks.is_empty() {
            parts.push(self.picks.to_string());
        }
        let list = |v: &[Glob]| v.iter().map(Glob::to_string).collect::<Vec<_>>().join(", ");
        if !self.include.is_empty() {
            parts.push(format!("include {}", list(&self.include)));
        }
        if !self.exclude.is_empty() {
            parts.push(format!("exclude {}", list(&self.exclude)));
        }
        if let Some(r) = self.frames {
            parts.push(match r.last {
                u64::MAX => format!("frames {}-", r.first),
                last => format!("frames {}-{last}", r.first),
            });
            if self.frames_keep_other {
                parts.push("other files kept".to_owned());
            }
        }
        if let Some(n) = self.min_size {
            parts.push(format!("min size {n} B"));
        }
        if let Some(n) = self.max_size {
            parts.push(format!("max size {n} B"));
        }
        if let Some(t) = self.newer_than {
            parts.push(format!("modified at or after {} UTC", format_time(t)));
        }
        if let Some(t) = self.older_than {
            parts.push(format!("modified before {} UTC", format_time(t)));
        }
        f.write_str(&parts.join("; "))
    }
}

/// `2026-12-01 14:30:15` for nanoseconds since the Unix epoch.
fn format_time(ns: UnixNanos) -> String {
    let secs = ns.div_euclid(1_000_000_000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Why a filter setting was not understood.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{what} {input:?}: {why}")]
pub struct FilterError {
    what: &'static str,
    input: String,
    why: &'static str,
}

fn bad(what: &'static str, input: &str, why: &'static str) -> FilterError {
    FilterError {
        what,
        input: input.to_owned(),
        why,
    }
}

// ---------------------------------------------------------------- patterns

/// A file name pattern, matched case-insensitively.
///
/// - `*` matches any run of characters except `/`, `?` one character except
///   `/`, `**` any run including `/`, `[a-c]` / `[!a-c]` one character in
///   (or not in) the set.
/// - A pattern without `/` is matched against the file name alone
///   (`*.dpx`); one with `/` against the whole path inside the job
///   (`reel1/**`, `**/proxy/*`). A leading `/` is ignored.
#[derive(Clone, PartialEq, Eq)]
pub struct Glob {
    text: String,
    toks: Vec<Tok>,
    name_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Char(char),
    Any,
    Star,
    DoubleStar,
    /// `**/`: zero or more whole folders.
    Dirs,
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

impl fmt::Debug for Glob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Glob({:?})", self.text)
    }
}

impl fmt::Display for Glob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Glob {
    /// Compile a pattern. Backslashes are taken as path separators.
    pub fn new(pattern: &str) -> Result<Self, FilterError> {
        let norm = pattern.replace('\\', "/");
        let body = norm.trim_start_matches('/');
        if body.is_empty() {
            return Err(bad("pattern", pattern, "is empty"));
        }
        let mut toks = Vec::new();
        let mut it = body.chars().flat_map(char::to_lowercase).peekable();
        while let Some(c) = it.next() {
            match c {
                '*' if it.peek() == Some(&'*') => {
                    it.next();
                    while it.peek() == Some(&'*') {
                        it.next();
                    }
                    // `**/` also matches no folder at all: "a/**/b" matches "a/b".
                    if it.peek() == Some(&'/') {
                        it.next();
                        toks.push(Tok::Dirs);
                    } else {
                        toks.push(Tok::DoubleStar);
                    }
                }
                '*' => toks.push(Tok::Star),
                '?' => toks.push(Tok::Any),
                '[' => {
                    let mut negated = false;
                    if matches!(it.peek(), Some('!') | Some('^')) {
                        negated = true;
                        it.next();
                    }
                    let mut ranges = Vec::new();
                    let mut closed = false;
                    let mut first = true;
                    while let Some(c) = it.next() {
                        if c == ']' && !first {
                            closed = true;
                            break;
                        }
                        first = false;
                        if it.peek() == Some(&'-') {
                            it.next();
                            match it.next() {
                                Some(']') => {
                                    ranges.push((c, c));
                                    ranges.push(('-', '-'));
                                    closed = true;
                                    break;
                                }
                                Some(end) if end >= c => ranges.push((c, end)),
                                Some(_) => {
                                    return Err(bad("pattern", pattern, "has a backwards range"));
                                }
                                None => break,
                            }
                        } else {
                            ranges.push((c, c));
                        }
                    }
                    if !closed {
                        return Err(bad("pattern", pattern, "has an unclosed ["));
                    }
                    toks.push(Tok::Class { negated, ranges });
                }
                c => toks.push(Tok::Char(c)),
            }
        }
        Ok(Self {
            text: pattern.to_owned(),
            name_only: !body.contains('/'),
            toks,
        })
    }

    /// Whether `rel_path` (`/`-separated, relative to the job) matches.
    pub fn matches(&self, rel_path: &str) -> bool {
        let subject = if self.name_only {
            rel_path.rsplit('/').next().unwrap_or(rel_path)
        } else {
            rel_path
        };
        let s: Vec<char> = subject.chars().flat_map(char::to_lowercase).collect();
        match_at(&self.toks, &s)
    }
}

fn match_at(p: &[Tok], s: &[char]) -> bool {
    let Some((tok, rest)) = p.split_first() else {
        return s.is_empty();
    };
    match tok {
        Tok::Char(c) => s.first() == Some(c) && match_at(rest, &s[1..]),
        Tok::Any => matches!(s.first(), Some(&c) if c != '/') && match_at(rest, &s[1..]),
        Tok::Class { negated, ranges } => match s.first() {
            Some(&c) if c != '/' && ranges.iter().any(|&(a, b)| a <= c && c <= b) != *negated => {
                match_at(rest, &s[1..])
            }
            _ => false,
        },
        Tok::Star => {
            for i in 0..=s.len() {
                if match_at(rest, &s[i..]) {
                    return true;
                }
                if i < s.len() && s[i] == '/' {
                    break;
                }
            }
            false
        }
        Tok::DoubleStar => (0..=s.len()).any(|i| match_at(rest, &s[i..])),
        Tok::Dirs => {
            match_at(rest, s) || (0..s.len()).any(|i| s[i] == '/' && match_at(rest, &s[i + 1..]))
        }
    }
}

// ------------------------------------------------------------------ frames

/// Inclusive range of frame numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRange {
    /// First frame kept.
    pub first: u64,
    /// Last frame kept.
    pub last: u64,
}

impl FrameRange {
    /// Parse `100-200`, `100-` (from 100 on), `-200` (up to 200) or `150`.
    pub fn parse(s: &str) -> Result<Self, FilterError> {
        let t = s.trim();
        let num = |v: &str, dflt: u64| -> Result<u64, FilterError> {
            let v = v.trim();
            if v.is_empty() {
                return Ok(dflt);
            }
            v.parse()
                .map_err(|_| bad("frame range", s, "expected first-last, e.g. 100-200"))
        };
        let (first, last) = match t.split_once('-') {
            Some((a, b)) => (num(a, 0)?, num(b, u64::MAX)?),
            None if !t.is_empty() => {
                let n = num(t, 0)?;
                (n, n)
            }
            None => return Err(bad("frame range", s, "is empty")),
        };
        if first > last {
            return Err(bad("frame range", s, "first frame is after the last"));
        }
        Ok(Self { first, last })
    }

    /// Whether frame `n` is in the range.
    pub fn contains(&self, n: u64) -> bool {
        self.first <= n && n <= self.last
    }
}

/// Frame number of a file: the last run of digits in its name, extension
/// left out (`A001_0086400.dpx` → 86400). `None` if the name has no digits.
pub fn frame_number(rel_path: &str) -> Option<u64> {
    let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let stem = match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => name,
    };
    let end = stem.rfind(|c: char| c.is_ascii_digit())? + 1;
    let start = stem[..end]
        .rfind(|c: char| !c.is_ascii_digit())
        .map_or(0, |i| i + 1);
    // Leading zeros are common (0086400); very long runs are not frames.
    let digits = stem[start..end].trim_start_matches('0');
    if digits.is_empty() {
        return Some(0);
    }
    digits.parse().ok()
}

// -------------------------------------------------------------- size, time

/// Parse a size: `500` (bytes), `10K`/`10M`/`1.5G`/`2T` (powers of 1000, a
/// trailing `B` is allowed), `512KiB`/`4MiB`/`1GiB`/`1TiB` (powers of 1024).
pub fn parse_size(s: &str) -> Result<u64, FilterError> {
    let t = s.trim();
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let num: f64 = num.parse().map_err(|_| {
        bad(
            "size",
            s,
            "expected a number with an optional unit, e.g. 10M",
        )
    })?;
    let mult: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" => 1e3,
        "m" | "mb" => 1e6,
        "g" | "gb" => 1e9,
        "t" | "tb" => 1e12,
        "kib" => 1024.0,
        "mib" => 1024f64.powi(2),
        "gib" => 1024f64.powi(3),
        "tib" => 1024f64.powi(4),
        _ => {
            return Err(bad(
                "size",
                s,
                "unknown unit (use K, M, G, T or KiB, MiB, GiB, TiB)",
            ));
        }
    };
    let v = (num * mult).round();
    if !(0.0..1.8e19).contains(&v) {
        return Err(bad("size", s, "is out of range"));
    }
    Ok(v as u64)
}

/// Parse a point in time: a UTC date `2026-12-01`, a UTC date and time
/// `2026-12-01T14:30` / `2026-12-01 14:30:15` (a trailing `Z` is allowed),
/// or an age counted back from `now`: `30m`, `12h`, `7d`, `2w`.
pub fn parse_time(s: &str, now: SystemTime) -> Result<UnixNanos, FilterError> {
    let t = s.trim();
    if let Some(unit) = t.chars().last().filter(|c| c.is_ascii_alphabetic())
        && t.len() > 1
        && t[..t.len() - 1].bytes().all(|b| b.is_ascii_digit())
    {
        let n: u64 = t[..t.len() - 1]
            .parse()
            .map_err(|_| bad("time", s, "age is out of range"))?;
        let secs = match unit.to_ascii_lowercase() {
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            'w' => 7 * 86_400,
            _ => return Err(bad("time", s, "unknown age unit (use m, h, d or w)")),
        };
        let back = Duration::from_secs(n.saturating_mul(secs));
        let at = now.checked_sub(back).unwrap_or(UNIX_EPOCH);
        return Ok(crate::scan::to_unix_nanos(at));
    }
    let shape = "expected 2026-12-01, 2026-12-01T14:30[:15] (UTC) or an age like 7d";
    let t = t.strip_suffix(['Z', 'z']).unwrap_or(t);
    let (date, time) = match t.split_once(['T', 't', ' ']) {
        Some((d, tm)) => (d, Some(tm)),
        None => (t, None),
    };
    let field = |v: &str, lo: i64, hi: i64| -> Result<i64, FilterError> {
        match v.parse::<i64>() {
            Ok(n)
                if (lo..=hi).contains(&n)
                    && !v.is_empty()
                    && v.bytes().all(|b| b.is_ascii_digit()) =>
            {
                Ok(n)
            }
            _ => Err(bad("time", s, shape)),
        }
    };
    let d: Vec<&str> = date.split('-').collect();
    let [y, mo, da] = d[..] else {
        return Err(bad("time", s, shape));
    };
    let (y, mo, da) = (field(y, 1970, 9999)?, field(mo, 1, 12)?, field(da, 1, 31)?);
    let mut secs = days_from_civil(y, mo, da) * 86_400;
    if let Some(tm) = time {
        let p: Vec<&str> = tm.split(':').collect();
        let (h, mi, se) = match p[..] {
            [h, m] => (h, m, "0"),
            [h, m, sec] => (h, m, sec),
            _ => return Err(bad("time", s, shape)),
        };
        secs += field(h, 0, 23)? * 3600 + field(mi, 0, 59)? * 60 + field(se, 0, 59)?;
    }
    Ok(secs * 1_000_000_000)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of [`days_from_civil`].
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(p: &str) -> Glob {
        Glob::new(p).unwrap()
    }

    fn entry(path: &str, size: u64, mtime: UnixNanos) -> ManifestEntry {
        ManifestEntry {
            id: 0,
            rel_path: path.into(),
            size,
            mtime,
            meta: Default::default(),
        }
    }

    #[test]
    fn the_nearest_tick_decides() {
        let mut p = Picks::default();
        assert!(p.is_empty() && p.ticked("reel1/a.dpx"));
        p.set("reel1", false);
        assert!(!p.ticked("reel1") && !p.ticked("reel1/sub/a.dpx"));
        // Only that folder, not one that starts like it.
        assert!(p.ticked("reel10/a.dpx") && p.ticked("reel1-b.dpx"));
        // One file in it is ticked again; the rest stays out.
        p.set("reel1/sub/a.dpx", true);
        assert!(p.ticked("reel1/sub/a.dpx") && !p.ticked("reel1/sub/b.dpx"));
        assert!(p.mixed("reel1") && p.mixed("reel1/sub") && p.mixed(""));
        assert!(!p.mixed("reel10") && !p.mixed("reel1/sub/a.dpx"));
        assert_eq!(p.to_string(), "without reel1, but with reel1/sub/a.dpx");
        assert_eq!(
            Picks::new(p.iter().map(|(p, t)| (p.to_owned(), t))),
            p,
            "the same picks come back"
        );
        // Ticking the folder ticks all of it, and leaves no trace.
        p.set("reel1", true);
        assert!(p.is_empty());
        // Nothing, then only two.
        p.set("", false);
        assert!(p.none_ticked() && !p.is_empty() && !p.ticked("x.mov"));
        p.set("a.mov", true);
        p.set("b", true);
        p.set("b/c", false);
        assert!(!p.none_ticked() && p.ticked("b/x") && !p.ticked("b/c/x"));
        assert_eq!(p.to_string(), "only a.mov, b, without b/c");
    }

    #[test]
    fn an_empty_folder_goes_by_ticks_and_the_patterns_that_cover_it() {
        let keeps = |include: &[&str], exclude: &[&str], several, path: &str| {
            Filter {
                include: include.iter().map(|p| g(p)).collect(),
                exclude: exclude.iter().map(|p| g(p)).collect(),
                several,
                ..Default::default()
            }
            .keeps_empty_dir(path)
        };
        assert!(keeps(&[], &[], false, "sound"));
        // Patterns for files say nothing about it, unless only those are wanted.
        assert!(keeps(&[], &["*.txt"], false, "old.txt"));
        assert!(!keeps(&["*.dpx"], &[], false, "sound"));
        assert!(!keeps(&[], &["*"], false, "sound"));
        // Patterns for folders cover it.
        for path in ["proxy", "proxy/a/b"] {
            assert!(!keeps(&[], &["proxy/**"], false, path), "{path}");
            assert!(keeps(&["proxy/**"], &[], false, path), "{path}");
        }
        assert!(keeps(&[], &["proxy/**"], false, "proxy2"));
        // Of several sources, inside each.
        assert!(!keeps(&[], &["proxy/**"], true, "reel1/proxy"));
        assert!(keeps(&[], &["reel1/**"], true, "reel1"));
        // Rules about files leave it alone; ticks do not.
        let f = Filter {
            min_size: Some(1),
            newer_than: Some(1),
            frames: Some(FrameRange { first: 1, last: 2 }),
            picks: Picks::new([("a".to_owned(), false), ("a/b".to_owned(), true)]),
            ..Default::default()
        };
        assert!(f.keeps_empty_dir("sound") && f.keeps_empty_dir("a/b"));
        assert!(!f.keeps_empty_dir("a") && !f.keeps_empty_dir("a/c"));
    }

    #[test]
    fn a_filter_leaves_out_what_is_not_ticked_and_still_filters_the_rest() {
        let f = Filter {
            exclude: vec![Glob::new("*.txt").unwrap()],
            picks: Picks::new([("proxies [old]".to_owned(), false)]),
            ..Default::default()
        };
        assert!(!f.is_empty());
        assert_eq!(
            f.left_out("proxies [old]/a.mov", 1, 0),
            Some(LeftOut::NotTicked)
        );
        assert_eq!(f.left_out("a.mov", 1, 0), None);
        assert!(f.left_out("a.txt", 1, 0).is_some());
        assert_eq!(f.to_string(), "without proxies [old]; exclude *.txt");
    }

    #[test]
    fn name_patterns_match_the_file_name_anywhere() {
        assert!(g("*.dpx").matches("reel1/f_0001.dpx"));
        assert!(g("*.DPX").matches("f_0001.dpx"));
        assert!(g("*.dpx").matches("F_0001.DPX"));
        assert!(!g("*.dpx").matches("reel1/f_0001.dpx.partial"));
        assert!(g("f_00??.dpx").matches("a/b/f_0012.dpx"));
        assert!(!g("f_00??.dpx").matches("f_012.dpx"));
        assert!(g("f_[0-4]*.dpx").matches("f_3999.dpx"));
        assert!(!g("f_[!0-4]*.dpx").matches("f_3999.dpx"));
        assert!(g("[]x]").matches("]"));
    }

    #[test]
    fn path_patterns_match_the_whole_path() {
        assert!(g("reel1/*").matches("reel1/a.dpx"));
        assert!(!g("reel1/*").matches("reel1/sub/a.dpx"));
        assert!(g("reel1/**").matches("reel1/sub/a.dpx"));
        assert!(g("/reel1/**").matches("reel1/a.dpx"));
        assert!(g("reel1\\**").matches("reel1/a.dpx"));
        assert!(!g("reel1/**").matches("reel10/a.dpx"));
        assert!(g("**/proxy/*").matches("proxy/a.mov"));
        assert!(g("**/proxy/*").matches("r1/x/proxy/a.mov"));
        assert!(!g("**/proxy/*").matches("r1/noproxy/a.mov"));
        assert!(g("a/**/b.txt").matches("a/b.txt"));
        assert!(g("a/**/b.txt").matches("a/x/y/b.txt"));
        assert!(g("**.wav").matches("x/y/z.wav"));
    }

    #[test]
    fn bad_patterns_are_refused() {
        assert!(Glob::new("").is_err());
        assert!(Glob::new("/").is_err());
        assert!(Glob::new("f_[0-4.dpx").is_err());
        assert!(Glob::new("f_[9-0].dpx").is_err());
    }

    #[test]
    fn frame_numbers() {
        assert_eq!(frame_number("reel1/f_0001.dpx"), Some(1));
        assert_eq!(frame_number("A001C003_0086400.dpx"), Some(86400));
        assert_eq!(frame_number("reel2/frame.0000.dpx"), Some(0));
        assert_eq!(frame_number("reel2/noframe.dpx"), None);
        assert_eq!(frame_number("12345"), Some(12345));
        assert_eq!(frame_number(".1"), Some(1));
        assert_eq!(frame_number("x_99999999999999999999999.dpx"), None);
    }

    #[test]
    fn frame_ranges() {
        assert_eq!(
            FrameRange::parse("100-200").unwrap(),
            FrameRange {
                first: 100,
                last: 200
            }
        );
        assert_eq!(FrameRange::parse(" 100- ").unwrap().last, u64::MAX);
        assert_eq!(
            FrameRange::parse("-5").unwrap(),
            FrameRange { first: 0, last: 5 }
        );
        assert_eq!(
            FrameRange::parse("7").unwrap(),
            FrameRange { first: 7, last: 7 }
        );
        assert!(FrameRange::parse("200-100").is_err());
        assert!(FrameRange::parse("a-b").is_err());
        assert!(FrameRange::parse("").is_err());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("500").unwrap(), 500);
        assert_eq!(parse_size("10M").unwrap(), 10_000_000);
        assert_eq!(parse_size("10mb").unwrap(), 10_000_000);
        assert_eq!(parse_size("1.5G").unwrap(), 1_500_000_000);
        assert_eq!(parse_size("4MiB").unwrap(), 4 << 20);
        assert_eq!(parse_size("1 GiB").unwrap(), 1 << 30);
        assert!(parse_size("10X").is_err());
        assert!(parse_size("M").is_err());
        assert!(parse_size("-1").is_err());
    }

    #[test]
    fn times() {
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let ns = |s: i64| s * 1_000_000_000;
        assert_eq!(parse_time("1970-01-01", now).unwrap(), 0);
        assert_eq!(parse_time("2026-12-01", now).unwrap(), ns(1_796_083_200));
        assert_eq!(
            parse_time("2026-12-01T14:30", now).unwrap(),
            ns(1_796_083_200 + 52_200)
        );
        assert_eq!(
            parse_time("2026-12-01 14:30:15Z", now).unwrap(),
            ns(1_796_083_200 + 52_215)
        );
        assert_eq!(parse_time("2000-02-29", now).unwrap(), ns(951_782_400));
        assert_eq!(
            parse_time("7d", now).unwrap(),
            ns(1_800_000_000 - 7 * 86_400)
        );
        assert_eq!(parse_time("30m", now).unwrap(), ns(1_800_000_000 - 1800));
        assert!(parse_time("2026-13-01", now).is_err());
        assert!(parse_time("2026-12-01T25:00", now).is_err());
        assert!(parse_time("7y", now).is_err());
        assert!(parse_time("yesterday", now).is_err());
    }

    #[test]
    fn a_frame_range_can_keep_files_that_are_not_frames() {
        let mut f = Filter {
            frames: Some(FrameRange::parse("10-20").unwrap()),
            ..Default::default()
        };
        assert_eq!(f.left_out("r/sound.wav", 1, 0), Some(LeftOut::NoFrame));
        assert_eq!(
            f.left_out("r/f_0030.dpx", 1, 0),
            Some(LeftOut::FrameOutside(30))
        );
        f.frames_keep_other = true;
        assert_eq!(f.left_out("r/sound.wav", 1, 0), None);
        assert_eq!(
            f.left_out("r/take_0030.WAV", 1, 0),
            None,
            "numbered, but not a frame"
        );
        assert_eq!(
            f.left_out("r/f_0030.DPX", 1, 0),
            Some(LeftOut::FrameOutside(30))
        );
    }

    #[test]
    fn keeps_combines_all_rules() {
        let f = Filter {
            include: vec![g("*.dpx")],
            exclude: vec![g("**/bad/*")],
            frames: Some(FrameRange::parse("10-20").unwrap()),
            min_size: Some(100),
            max_size: Some(1000),
            newer_than: Some(50),
            older_than: Some(500),
            ..Default::default()
        };
        assert!(f.keeps(&entry("r/f_0010.dpx", 100, 50)));
        assert!(f.keeps(&entry("r/f_0020.dpx", 1000, 499)));
        assert!(!f.keeps(&entry("r/f_0010.tif", 100, 50)), "include");
        assert!(!f.keeps(&entry("r/bad/f_0010.dpx", 100, 50)), "exclude");
        assert!(!f.keeps(&entry("r/f_0021.dpx", 100, 50)), "frames");
        assert!(!f.keeps(&entry("r/nofr.dpx", 100, 50)), "no frame number");
        assert!(!f.keeps(&entry("r/f_0010.dpx", 99, 50)), "min size");
        assert!(!f.keeps(&entry("r/f_0010.dpx", 1001, 50)), "max size");
        assert!(!f.keeps(&entry("r/f_0010.dpx", 100, 49)), "newer than");
        assert!(!f.keeps(&entry("r/f_0010.dpx", 100, 500)), "older than");
        assert!(Filter::default().is_empty());
        assert!(Filter::default().keeps(&entry("anything", 0, 0)));
        assert!(!f.is_empty());
        assert_eq!(
            f.to_string(),
            "include *.dpx; exclude **/bad/*; frames 10-20; min size 100 B; max size 1000 B; \
             modified at or after 1970-01-01 00:00:00 UTC; modified before 1970-01-01 00:00:00 UTC"
        );
        assert_eq!(Filter::default().to_string(), "");
    }

    #[test]
    fn time_text_round_trips() {
        let now = UNIX_EPOCH;
        for s in [
            "2026-12-01 14:30:15",
            "2000-02-29 00:00:00",
            "1999-12-31 23:59:59",
        ] {
            assert_eq!(format_time(parse_time(s, now).unwrap()), s);
        }
    }

    #[test]
    fn what_cannot_be_copied_is_told_only_if_it_would_be_wanted() {
        let f = Filter {
            include: vec![Glob::new("*.dpx").unwrap()],
            exclude: vec![Glob::new("proxy/**").unwrap()],
            picks: Picks::new([("old".to_owned(), false)]),
            ..Default::default()
        };
        for (path, wanted) in [
            ("reel/a.dpx", true),
            ("reel/a.txt", false),
            ("old/a.dpx", false),
            ("proxy/a.dpx", false),
            // A folder that can't be read may hold any file.
            ("reel/", true),
            ("old/", false),
            ("proxy/", false),
        ] {
            assert_eq!(f.wants(path), wanted, "{path}");
        }
        let several = Filter { several: true, ..f };
        assert!(!several.wants("A001/proxy/x.dpx"));
        assert!(several.wants("A001/x.dpx") && several.wants("A001/"));
        assert!(Filter::default().wants("./"));
    }
}
