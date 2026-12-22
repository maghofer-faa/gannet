//! What the New copy form holds, checked with the same parsers as
//! `gannet copy`. Pure data, no GPUI, so it is unit-tested directly.

use gannet_api::copy::{self, ConflictPolicy, CopySpec, FilterSpec};

/// The form's text fields, in the order they appear.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Field {
    /// Sender, `host:port`.
    Peer,
    /// Export name on the sender.
    Export,
    /// Optional folder inside the export.
    SubPath,
    /// Destination folder on this PC.
    Dest,
    /// Parallel streams, empty for automatic.
    Streams,
    /// Include patterns, separated by `;`.
    Include,
    /// Exclude patterns, separated by `;`.
    Exclude,
    /// Frame range.
    Frames,
    /// Smallest file.
    MinSize,
    /// Largest file.
    MaxSize,
    /// Modified at or after.
    NewerThan,
    /// Modified before.
    OlderThan,
    /// Files and folders on this PC (a local copy; not a text field: the
    /// key for its errors).
    Sources,
}

impl Field {
    /// Every field, in form order.
    pub const ALL: [Self; 13] = [
        Self::Peer,
        Self::Export,
        Self::SubPath,
        Self::Dest,
        Self::Streams,
        Self::Include,
        Self::Exclude,
        Self::Frames,
        Self::MinSize,
        Self::MaxSize,
        Self::NewerThan,
        Self::OlderThan,
        Self::Sources,
    ];

    /// The fields in the collapsible Filters section.
    pub const FILTERS: [Self; 7] = [
        Self::Include,
        Self::Exclude,
        Self::Frames,
        Self::MinSize,
        Self::MaxSize,
        Self::NewerThan,
        Self::OlderThan,
    ];

    /// Position in [`Field::ALL`].
    pub fn index(self) -> usize {
        self as usize
    }

    /// Visible label (sentence case, no colon).
    pub fn label(self) -> &'static str {
        match self {
            Self::Peer => "Sender",
            Self::Export => "Export",
            Self::SubPath => "Folder in export",
            Self::Dest => "Target",
            Self::Streams => "Streams",
            Self::Include => "Include",
            Self::Exclude => "Exclude",
            Self::Frames => "Frames",
            Self::MinSize => "Min size",
            Self::MaxSize => "Max size",
            Self::NewerThan => "Modified after",
            Self::OlderThan => "Modified before",
            Self::Sources => "Copy",
        }
    }

    /// Example shown while the field is empty.
    pub fn placeholder(self) -> &'static str {
        match self {
            Self::Peer => "host:port, e.g. scanner1:7700",
            Self::Export => "e.g. scans",
            Self::SubPath => "Optional, e.g. reel1",
            Self::Dest => "Folder on this PC",
            Self::Streams => "Auto",
            Self::Include | Self::Exclude => "e.g. *.dpx; reel1/**",
            Self::Frames => "e.g. 1000-1999, 1000- or -1999",
            Self::MinSize | Self::MaxSize => "e.g. 500, 10M, 1.5G",
            Self::NewerThan | Self::OlderThan => "e.g. 2026-12-01 or 7d",
            Self::Sources => "",
        }
    }
}

/// The conflict policies offered, in menu order, with their titles.
pub const POLICIES: [(ConflictPolicy, &str); 5] = [
    (ConflictPolicy::SkipIdentical, "Skip identical"),
    (ConflictPolicy::Overwrite, "Replace"),
    (ConflictPolicy::Skip, "Skip"),
    (ConflictPolicy::Rename, "Rename"),
    (ConflictPolicy::Ask, "Ask"),
];

/// What each checkbox of a transfer does, by the key its ID ends in: the
/// card and Settings explain it alike.
pub fn option_help(key: &str) -> &'static str {
    match key {
        "verify" => {
            "Read every copy back from the target's disk and check it again (takes longer). \
             Without it each file is still checked while it is copied."
        }
        "hash" => {
            "Tell whether a file is already there by reading both, instead of by size and time \
             (takes longer)."
        }
        "created" => "Give each copy the original's created time. Modified times are always kept.",
        "attributes" => "Copy read-only, hidden and other attributes too.",
        "resume" => {
            "If this PC restarts or the agent stops during the copy, carry on by itself \
             afterwards."
        }
        _ => "",
    }
}

/// One line on what a policy does with a file that is already there.
pub fn policy_help(p: ConflictPolicy) -> &'static str {
    match p {
        ConflictPolicy::SkipIdentical => {
            "A file with the same size and time is skipped; a different one is replaced."
        }
        ConflictPolicy::Overwrite => "Every existing file is replaced.",
        ConflictPolicy::Skip => "Existing files are never touched.",
        ConflictPolicy::Rename => {
            "A different existing file is kept as \"name (old).ext\"; identical ones are skipped."
        }
        ConflictPolicy::Ask => {
            "Different existing files are left alone and listed for you to decide."
        }
    }
}

/// A device a transfer is sent to (it lands in that PC's receive folder,
/// or its user picks one).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SendTarget {
    /// Its name, as this PC shows it.
    pub name: String,
    /// `host:port`.
    pub address: String,
    /// Its fingerprint, so only that PC gets it (empty: whoever answers).
    pub fingerprint: String,
}

/// Everything typed and chosen in the form.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormValues {
    /// Text of each field, indexed by [`Field::index`].
    pub text: [String; Field::ALL.len()],
    /// What to do with files that already exist.
    pub on_conflict: ConflictPolicy,
    /// Compare existing files by contents.
    pub compare_hash: bool,
    /// Keep creation times.
    pub keep_created: bool,
    /// Keep attributes.
    pub keep_attributes: bool,
    /// Read back before committing.
    pub verify: bool,
    /// Don't continue by itself after an agent restart.
    pub no_auto_resume: bool,
    /// A copy on this PC: `local_sources` instead of sender and export.
    pub local: bool,
    /// A copy on this PC: delete the originals once copied and verified.
    pub move_sources: bool,
    /// Files and folders on this PC to copy, in the order added.
    pub local_sources: Vec<String>,
    /// Sent to another device instead of copied to a folder here.
    pub send_to: Option<SendTarget>,
    /// The frame range applies to image-sequence files only.
    pub frames_keep_other: bool,
}

/// The options a new draft starts with: only what does not depend on the
/// job (never its sources, destination, Move or per-job filters).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Defaults {
    /// Existing-files policy, by name (`skip-identical`, `rename`…).
    pub on_conflict: String,
    pub compare_hash: bool,
    pub keep_created: bool,
    pub keep_attributes: bool,
    pub verify: bool,
    pub no_auto_resume: bool,
    /// Streams, as typed (empty: automatic).
    pub streams: String,
    /// Exclude patterns, as typed.
    pub exclude: String,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            on_conflict: ConflictPolicy::SkipIdentical.name().to_owned(),
            compare_hash: false,
            keep_created: false,
            keep_attributes: false,
            verify: false,
            no_auto_resume: false,
            streams: String::new(),
            exclude: String::new(),
        }
    }
}

impl Defaults {
    /// The job-agnostic part of `v`.
    pub fn of(v: &FormValues) -> Self {
        Self {
            on_conflict: v.on_conflict.name().to_owned(),
            compare_hash: v.compare_hash,
            keep_created: v.keep_created,
            keep_attributes: v.keep_attributes,
            verify: v.verify,
            no_auto_resume: v.no_auto_resume,
            streams: v.get(Field::Streams).to_owned(),
            exclude: v.get(Field::Exclude).to_owned(),
        }
    }

    /// Put these options into `v`, leaving the rest as it is.
    pub fn apply(&self, v: &mut FormValues) {
        if let Ok(p) = copy::parse_conflict(&self.on_conflict) {
            v.on_conflict = p;
        }
        v.compare_hash = self.compare_hash;
        v.keep_created = self.keep_created;
        v.keep_attributes = self.keep_attributes;
        v.verify = self.verify;
        v.no_auto_resume = self.no_auto_resume;
        v.set(Field::Streams, self.streams.clone());
        v.set(Field::Exclude, self.exclude.clone());
    }
}

impl FormValues {
    /// Take the options of an earlier copy's request: conflicts, checks,
    /// streams and filters (sources and destination are filled apart).
    pub fn apply_options(&mut self, r: &gannet_api::v1::SubmitJobRequest) {
        use gannet_api::v1::ConflictPolicy as Api;
        self.on_conflict = match Api::try_from(r.on_conflict) {
            Ok(Api::Overwrite) => ConflictPolicy::Overwrite,
            Ok(Api::Skip) => ConflictPolicy::Skip,
            Ok(Api::Rename) => ConflictPolicy::Rename,
            Ok(Api::Ask) => ConflictPolicy::Ask,
            _ => ConflictPolicy::SkipIdentical,
        };
        self.compare_hash = r.compare_hash;
        self.keep_created = r.keep_created;
        self.keep_attributes = r.keep_attributes;
        self.verify = r.verify_read_back;
        self.no_auto_resume = r.auto_resume == Some(false);
        self.move_sources = r.r#move;
        let streams = if r.streams == 0 {
            String::new()
        } else {
            r.streams.to_string()
        };
        self.set(Field::Streams, streams);
        let f = r.filter.clone().unwrap_or_default();
        self.set(Field::Include, f.include.join("; "));
        self.set(Field::Exclude, f.exclude.join("; "));
        let frames = match (f.frame_first, f.frame_last) {
            (Some(a), Some(b)) => format!("{a}-{b}"),
            (Some(a), None) => format!("{a}-"),
            (None, Some(b)) => format!("-{b}"),
            (None, None) => String::new(),
        };
        self.set(Field::Frames, frames);
        self.frames_keep_other = f.frames_keep_other;
        let size = |v: Option<u64>| v.map(|b| b.to_string()).unwrap_or_default();
        self.set(Field::MinSize, size(f.min_size));
        self.set(Field::MaxSize, size(f.max_size));
        let time = |v: Option<i64>| v.map(utc_minutes).unwrap_or_default();
        self.set(Field::NewerThan, time(f.newer_than));
        self.set(Field::OlderThan, time(f.older_than));
    }

    /// The text of `field`.
    pub fn get(&self, field: Field) -> &str {
        &self.text[field.index()]
    }

    /// Set the text of `field`.
    pub fn set(&mut self, field: Field, text: impl Into<String>) {
        self.text[field.index()] = text.into();
    }

    /// How many filter fields are filled in.
    pub fn filters_set(&self) -> usize {
        Field::FILTERS
            .iter()
            .filter(|f| !self.get(**f).trim().is_empty())
            .count()
    }

    /// Only the filter the form describes, or what is wrong with each of
    /// its fields.
    pub fn filter_of(&self) -> Result<FilterSpec, Vec<(Field, String)>> {
        let mut errors = Vec::new();
        let opt = |f: Field| self.get(f);
        let include = check(
            &mut errors,
            Field::Include,
            copy::parse_patterns(opt(Field::Include)),
        );
        let exclude = check(
            &mut errors,
            Field::Exclude,
            copy::parse_patterns(opt(Field::Exclude)),
        );
        let frames = check(
            &mut errors,
            Field::Frames,
            copy::optional(opt(Field::Frames), copy::parse_frames),
        );
        let min_size = check(
            &mut errors,
            Field::MinSize,
            copy::optional(opt(Field::MinSize), copy::parse_size),
        );
        let max_size = check(
            &mut errors,
            Field::MaxSize,
            copy::optional(opt(Field::MaxSize), copy::parse_size),
        );
        let newer_than = check(
            &mut errors,
            Field::NewerThan,
            copy::optional(opt(Field::NewerThan), copy::parse_time),
        );
        let older_than = check(
            &mut errors,
            Field::OlderThan,
            copy::optional(opt(Field::OlderThan), copy::parse_time),
        );
        match (
            include, exclude, frames, min_size, max_size, newer_than, older_than,
        ) {
            (
                Some(include),
                Some(exclude),
                Some(frames),
                Some(min_size),
                Some(max_size),
                Some(newer_than),
                Some(older_than),
            ) if errors.is_empty() => Ok(FilterSpec {
                include,
                exclude,
                frames,
                frames_keep_other: self.frames_keep_other,
                min_size,
                max_size,
                newer_than,
                older_than,
            }),
            _ => Err(errors),
        }
    }

    /// Whether the exclude patterns leave out the type `ext` (as `*.ext`).
    pub fn type_left_out(&self, ext: &str) -> bool {
        let pattern = type_pattern(ext);
        self.get(Field::Exclude)
            .split(';')
            .any(|p| p.trim().eq_ignore_ascii_case(&pattern))
    }

    /// Leave out the type `ext`, or copy it again.
    pub fn set_type_left_out(&mut self, ext: &str, left_out: bool) {
        let pattern = type_pattern(ext);
        let mut parts: Vec<String> = self
            .get(Field::Exclude)
            .split(';')
            .map(str::trim)
            .filter(|p| !p.is_empty() && !p.eq_ignore_ascii_case(&pattern))
            .map(str::to_owned)
            .collect();
        if left_out {
            parts.push(pattern);
        }
        self.set(Field::Exclude, parts.join("; "));
    }

    /// Clear every filter.
    pub fn clear_filters(&mut self) {
        for f in Field::FILTERS {
            self.set(f, "");
        }
        self.frames_keep_other = false;
    }

    /// The copy the form describes, or what is wrong with each field.
    pub fn spec(&self) -> Result<CopySpec, Vec<(Field, String)>> {
        let mut errors = Vec::new();
        if self.local {
            if self.local_sources.is_empty() {
                errors.push((Field::Sources, "add files or folders to copy".to_owned()));
            }
            // Sender and export do not apply; the rest is checked as usual.
            let remote = FormValues {
                local: false,
                text: {
                    let mut t = self.text.clone();
                    t[Field::Peer.index()] = "local:1".into();
                    t[Field::Export.index()] = "local".into();
                    t[Field::SubPath.index()] = String::new();
                    t
                },
                ..self.clone()
            };
            return match (remote.spec(), errors.is_empty()) {
                (Ok(spec), true) => Ok(CopySpec {
                    local_sources: self
                        .local_sources
                        .iter()
                        .map(std::path::PathBuf::from)
                        .collect(),
                    from: String::new(),
                    src: String::new(),
                    move_sources: self.move_sources,
                    ..spec
                }),
                (Ok(_), false) => Err(errors),
                (Err(more), _) => {
                    errors.extend(more);
                    Err(errors)
                }
            };
        }
        let peer = self.get(Field::Peer);
        let from = check(
            &mut errors,
            Field::Peer,
            if peer.trim().is_empty() {
                Err("enter the sender as host:port, e.g. scanner1:7700".into())
            } else {
                copy::parse_peer(peer)
            },
        );
        let export = self.get(Field::Export).trim();
        let sub = self.get(Field::SubPath).trim();
        let src = if sub.trim_matches(['/', '\\']).is_empty() {
            export.to_owned()
        } else {
            format!("{}/{sub}", export.trim_end_matches(['/', '\\']))
        };
        let src = check(
            &mut errors,
            Field::Export,
            if export.trim_matches(['/', '\\']).is_empty() {
                Err("expected an export name, e.g. scans".into())
            } else {
                copy::parse_src(&src)
            },
        );
        let dest = check(
            &mut errors,
            Field::Dest,
            copy::parse_dest(self.get(Field::Dest)),
        );
        let streams = check(
            &mut errors,
            Field::Streams,
            copy::parse_streams(self.get(Field::Streams)),
        );
        let opt = |f: Field| self.get(f);
        let include = check(
            &mut errors,
            Field::Include,
            copy::parse_patterns(opt(Field::Include)),
        );
        let exclude = check(
            &mut errors,
            Field::Exclude,
            copy::parse_patterns(opt(Field::Exclude)),
        );
        let frames = check(
            &mut errors,
            Field::Frames,
            copy::optional(opt(Field::Frames), copy::parse_frames),
        );
        let min_size = check(
            &mut errors,
            Field::MinSize,
            copy::optional(opt(Field::MinSize), copy::parse_size),
        );
        let max_size = check(
            &mut errors,
            Field::MaxSize,
            copy::optional(opt(Field::MaxSize), copy::parse_size),
        );
        let newer_than = check(
            &mut errors,
            Field::NewerThan,
            copy::optional(opt(Field::NewerThan), copy::parse_time),
        );
        let older_than = check(
            &mut errors,
            Field::OlderThan,
            copy::optional(opt(Field::OlderThan), copy::parse_time),
        );
        match (
            from, src, dest, streams, include, exclude, frames, min_size, max_size, newer_than,
            older_than,
        ) {
            (
                Some(from),
                Some(src),
                Some(dest),
                Some(streams),
                Some(include),
                Some(exclude),
                Some(frames),
                Some(min_size),
                Some(max_size),
                Some(newer_than),
                Some(older_than),
            ) => Ok(CopySpec {
                local_sources: Vec::new(),
                from,
                src,
                dest,
                streams,
                on_conflict: self.on_conflict,
                compare_hash: self.compare_hash,
                keep_created: self.keep_created,
                keep_attributes: self.keep_attributes,
                verify: self.verify,
                no_auto_resume: self.no_auto_resume,
                move_sources: false,
                filter: FilterSpec {
                    include,
                    exclude,
                    frames,
                    frames_keep_other: self.frames_keep_other,
                    min_size,
                    max_size,
                    newer_than,
                    older_than,
                },
            }),
            _ => Err(errors),
        }
    }
}

/// The exclude pattern for a file type: `*.wav`; files without an
/// extension (`""`) have none.
fn type_pattern(ext: &str) -> String {
    if ext.is_empty() {
        "*.".to_owned()
    } else {
        format!("*.{ext}")
    }
}

/// `r`'s value, or `None` with the error noted against `field`.
fn check<T>(errors: &mut Vec<(Field, String)>, field: Field, r: Result<T, String>) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(e) => {
            errors.push((field, e));
            None
        }
    }
}

/// Nanoseconds since the Unix epoch as `YYYY-MM-DDTHH:MM` (UTC), the form
/// the time fields read back; seconds below a minute are dropped.
fn utc_minutes(ns: i64) -> String {
    let secs = ns.div_euclid(1_000_000_000);
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (h, m) = (rest / 3600, rest % 3600 / 60);
    if h == 0 && m == 0 {
        format!("{year:04}-{month:02}-{day:02}")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_copy_needs_sources_and_a_destination_not_a_sender() {
        let mut v = FormValues {
            local: true,
            ..Default::default()
        };
        let fields: Vec<Field> = v.spec().unwrap_err().into_iter().map(|(f, _)| f).collect();
        assert_eq!(fields, [Field::Sources, Field::Dest]);
        v.local_sources = vec!["/a/reel1".into(), "/a/x.mov".into()];
        v.set(Field::Dest, if cfg!(windows) { r"D:\in" } else { "/in" });
        let spec = v.spec().unwrap();
        assert_eq!(spec.local_sources.len(), 2);
        assert!(spec.from.is_empty() && spec.src.is_empty());
        assert_eq!(spec.requests().len(), 2);
    }

    /// Copy again takes an earlier request's options back into the form,
    /// and the form gives the same options again.
    #[test]
    fn options_come_back_from_an_earlier_request() {
        let dest = if cfg!(windows) { r"D:\in" } else { "/in" };
        let mut first = FormValues {
            local: true,
            local_sources: vec!["/a/reel1".into()],
            on_conflict: ConflictPolicy::Rename,
            verify: true,
            keep_attributes: true,
            no_auto_resume: true,
            move_sources: true,
            ..Default::default()
        };
        first.set(Field::Dest, dest);
        first.set(Field::Streams, "4");
        first.set(Field::Include, "*.dpx; *.wav");
        first.set(Field::Frames, "1001-1200");
        first.set(Field::MinSize, "10M");
        first.set(Field::NewerThan, "2026-12-01T14:30");
        first.set(Field::OlderThan, "2026-12-20");
        let request = first.spec().unwrap().request();

        let mut again = FormValues {
            local: true,
            local_sources: vec!["/a/reel1".into()],
            ..Default::default()
        };
        again.set(Field::Dest, dest);
        again.apply_options(&request);
        assert_eq!(again.get(Field::NewerThan), "2026-12-01T14:30");
        assert_eq!(again.get(Field::OlderThan), "2026-12-20");
        assert_eq!(again.spec().unwrap().request(), request);
    }

    fn filled() -> FormValues {
        let mut v = FormValues::default();
        v.set(Field::Peer, "scanner1:7700");
        v.set(Field::Export, "scans");
        v.set(Field::Dest, if cfg!(windows) { r"D:\in" } else { "/in" });
        v
    }

    #[test]
    fn a_minimal_form_copies_everything() {
        let spec = filled().spec().unwrap();
        assert_eq!(spec.src, "scans");
        assert_eq!(spec.streams, None);
        assert_eq!(spec.filter, FilterSpec::default());
        assert_eq!(spec.on_conflict, ConflictPolicy::SkipIdentical);
    }

    #[test]
    fn the_folder_joins_the_export() {
        let mut v = filled();
        v.set(Field::SubPath, "/reel1/a/");
        assert_eq!(v.spec().unwrap().request().sub_path, "reel1/a");
        assert_eq!(v.spec().unwrap().request().root, "scans");
    }

    #[test]
    fn every_bad_field_is_named() {
        let mut v = FormValues::default();
        v.set(Field::Streams, "0");
        v.set(Field::Frames, "9-1");
        v.set(Field::MinSize, "10Q");
        v.set(Field::NewerThan, "last week");
        v.set(Field::Include, "f_[0-9.dpx");
        let fields: Vec<Field> = v.spec().unwrap_err().into_iter().map(|(f, _)| f).collect();
        assert_eq!(
            fields,
            [
                Field::Peer,
                Field::Export,
                Field::Dest,
                Field::Streams,
                Field::Include,
                Field::Frames,
                Field::MinSize,
                Field::NewerThan
            ]
        );
        v.set(Field::Frames, "");
        v.set(Field::MinSize, " ");
        assert_eq!(v.filters_set(), 2);
    }

    #[test]
    fn policies_are_all_offered_once() {
        for p in ConflictPolicy::NAMES {
            let p: ConflictPolicy = p.parse().unwrap();
            assert_eq!(POLICIES.iter().filter(|(q, _)| *q == p).count(), 1);
            assert!(policy_help(p).ends_with('.'));
        }
    }
}
