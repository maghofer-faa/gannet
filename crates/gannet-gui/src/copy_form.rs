//! What the New copy form holds, checked with the same parsers as
//! `gannet copy`. Pure data, no GPUI, so it is unit-tested directly.

use std::collections::{BTreeMap, HashSet};

use gannet_api::copy::{self, ConflictPolicy, CopySpec, FilterSpec, Picks};

use crate::picker::{Taken, There};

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
        "checksums" => {
            "Save a text file with the checksum of every file beside the files once they are all \
             in place. A list that is there already is never replaced. Files that were already \
             there are read for it, which can take long."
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
    /// Targets besides the one in [`Field::Dest`], which was added last, in
    /// the order they were added.
    pub earlier_dests: Vec<String>,
    /// The fingerprint of the PC in [`Field::Peer`], when it was picked
    /// from a list: any of its addresses will do then, the fastest best.
    pub peer_device: String,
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
    /// Save a checksum list beside the files once they are all in place.
    pub save_checksums: bool,
    /// A copy on this PC: `local_sources` instead of sender and export.
    pub local: bool,
    /// A copy on this PC: delete the originals once copied and verified.
    pub move_sources: bool,
    /// The other PC's folder arrives under its own name, as one of this PC
    /// does, not just what is in it.
    pub keep_name: bool,
    /// Files and folders on this PC to copy, in the order added.
    pub local_sources: Vec<String>,
    /// Sent to another device instead of copied to a folder here.
    pub send_to: Option<SendTarget>,
    /// The frame range also leaves out files that are not frames (sound,
    /// ALE, CDL…).
    pub frames_only: bool,
    /// Files and folders ticked or unticked by hand, per source (as
    /// [`FormValues::source_keys`] names them): what was picked in one
    /// source never applies to another.
    pub picks: BTreeMap<String, Picks>,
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
    pub save_checksums: bool,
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
            save_checksums: false,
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
            save_checksums: v.save_checksums,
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
        v.save_checksums = self.save_checksums;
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
        self.save_checksums = r.save_checksums;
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
        let frames_open = frames.is_empty();
        self.set(Field::Frames, frames);
        self.frames_only = !frames_open && !f.frames_keep_other;
        self.picks.clear();
        let picks = copy::picks_of(f.picks);
        if r.local_sources.is_empty() {
            let key = if r.local_source.is_empty() {
                export_key(&r.root, &r.sub_path)
            } else {
                r.local_source.clone()
            };
            self.set_picks(key, picks);
        } else {
            // Each source has its own again.
            for path in &r.local_sources {
                if let Some(name) = copy::source_name(std::path::Path::new(path)) {
                    self.set_picks(path.clone(), copy::picks_in(&picks, name));
                }
            }
        }
        let size = |v: Option<u64>| v.map(|b| b.to_string()).unwrap_or_default();
        self.set(Field::MinSize, size(f.min_size));
        self.set(Field::MaxSize, size(f.max_size));
        let time = |v: Option<i64>| v.map(local_minutes).unwrap_or_default();
        self.set(Field::NewerThan, time(f.newer_than));
        self.set(Field::OlderThan, time(f.older_than));
    }

    /// The text of `field`.
    pub fn get(&self, field: Field) -> &str {
        &self.text[field.index()]
    }

    /// Set the text of `field`.
    pub fn set(&mut self, field: Field, text: impl Into<String>) {
        let text = text.into();
        if field == Field::Peer && text != self.text[field.index()] {
            self.peer_device.clear();
        }
        self.text[field.index()] = text;
    }

    /// The folders to copy to, in the order they were added.
    pub fn dests(&self) -> Vec<&str> {
        let last = self.get(Field::Dest).trim();
        let earlier = self.earlier_dests.iter().map(String::as_str);
        earlier.chain((!last.is_empty()).then_some(last)).collect()
    }

    /// Whether `folder` is one of [`Self::dests`], however it is written.
    pub fn has_dest(&self, folder: &str) -> bool {
        let same = |d: &&str| crate::favorites::same_place(d, folder);
        self.dests().iter().any(same)
    }

    /// Copy to `folder` as well, unless it is a target already.
    pub fn add_dest(&mut self, folder: &str) {
        if self.has_dest(folder) {
            return;
        }
        let last = self.get(Field::Dest).trim().to_owned();
        if !last.is_empty() {
            self.earlier_dests.push(last);
        }
        self.set(Field::Dest, folder);
    }

    /// Copy to `folder` only.
    pub fn set_dest(&mut self, folder: &str) {
        self.earlier_dests.clear();
        self.set(Field::Dest, folder);
    }

    /// No longer copy to `folder`.
    pub fn remove_dest(&mut self, folder: &str) {
        let same = |d: &str| crate::favorites::same_place(d, folder);
        self.earlier_dests.retain(|d| !same(d));
        if same(self.get(Field::Dest)) {
            let last = self.earlier_dests.pop().unwrap_or_default();
            self.set(Field::Dest, last);
        }
    }

    /// The targets as full paths.
    fn dest_paths(&self) -> Result<Vec<std::path::PathBuf>, String> {
        let dests = self.dests();
        if dests.is_empty() {
            return copy::parse_dest("").map(|p| vec![p]);
        }
        for (ix, d) in dests.iter().enumerate() {
            if (dests[..ix].iter()).any(|e| crate::favorites::same_place(e, d)) {
                return Err(format!("{d:?} is there twice"));
            }
        }
        dests.into_iter().map(copy::parse_dest).collect()
    }

    /// Copy from the PC at `address`; `fingerprint` when it was picked from
    /// a list.
    pub fn set_peer(&mut self, address: impl Into<String>, fingerprint: impl Into<String>) {
        self.set(Field::Peer, address);
        self.peer_device = fingerprint.into();
    }

    /// How many filter fields are filled in.
    pub fn filters_set(&self) -> usize {
        Field::FILTERS
            .iter()
            .filter(|f| !self.get(**f).trim().is_empty())
            .count()
            + usize::from((self.source_picks().iter()).any(|p| !p.is_empty() && !self.is_choice(p)))
    }

    /// Whether `picks` only name what was picked in a device's folder,
    /// which From shows: no filter.
    fn is_choice(&self, picks: &Picks) -> bool {
        !self.local && !picks.ticked("") && picks.iter().all(|(p, _)| !p.contains('/'))
    }

    /// The files and folders picked in another PC's folder, by their path
    /// in it. `None`: all of it, or files of this PC.
    pub fn remote_items(&self) -> Option<Vec<String>> {
        let picks = self.remote_picks();
        (!picks.ticked("")).then(|| {
            (picks.iter())
                .filter(|(_, ticked)| *ticked)
                .map(|(p, _)| p.to_owned())
                .collect()
        })
    }

    /// The name the other PC's folder gets in the target; `None`: what is
    /// copied goes into the target itself.
    pub fn kept_name(&self) -> Option<String> {
        if self.local || !self.keep_name {
            return None;
        }
        let sub = (self.get(Field::SubPath).trim()).trim_matches(['/', '\\']);
        let name = match sub.rsplit(['/', '\\']).next() {
            Some(name) if !name.is_empty() => name,
            _ => self.get(Field::Export).trim(),
        };
        // An export may be called what no folder can be.
        crate::picker::folder::bad_name(name)
            .is_none()
            .then(|| name.to_owned())
    }

    /// Set the target of an earlier copy from the other PC, which has the
    /// folder's name in it if that was kept.
    pub fn set_landed(&mut self, dest: &str) {
        self.keep_name = true;
        let path = std::path::Path::new(dest);
        let folder = match (self.kept_name(), path.file_name(), path.parent()) {
            (Some(name), Some(last), Some(up)) if *last == *name => up.to_string_lossy(),
            _ => {
                self.keep_name = false;
                dest.into()
            }
        };
        self.set(Field::Dest, folder);
    }

    /// Copy what was `taken` of the place `there`.
    pub fn take_from(&mut self, there: &There, taken: Taken) {
        self.keep_name = taken == Taken::Folder;
        self.local = false;
        self.send_to = None;
        self.move_sources = false;
        self.set_peer(there.address.clone(), there.fingerprint.clone());
        self.set(Field::Export, there.root.clone());
        self.set(Field::SubPath, there.path.clone());
        self.choose(match taken {
            Taken::These(items) => items,
            Taken::Folder | Taken::File => Vec::new(),
        });
    }

    /// Leave `gone` out of what was picked in another PC's folder; with
    /// nothing left, no folder is chosen.
    pub fn drop_items(&mut self, gone: &HashSet<String>) {
        let mut left = self.remote_items().unwrap_or_default();
        left.retain(|item| !gone.contains(item));
        if left.is_empty() {
            self.choose(left);
            self.set(Field::Export, "");
            self.set(Field::SubPath, "");
        } else {
            let mut picks = self.remote_picks();
            for item in gone {
                picks.set(item, false);
            }
            self.set_remote_picks(picks);
        }
    }

    fn choose(&mut self, items: Vec<String>) {
        self.set_remote_picks(if items.is_empty() {
            Picks::default()
        } else {
            let all = (String::new(), false);
            Picks::new(std::iter::once(all).chain(items.into_iter().map(|i| (i, true))))
        });
    }

    fn set_remote_picks(&mut self, picks: Picks) {
        let key = export_key(
            self.get(Field::Export).trim(),
            self.get(Field::SubPath).trim(),
        );
        self.set_picks(key, picks);
    }

    /// What names each source in `picks`: its path on this PC, or the
    /// other PC's export and folder.
    pub fn source_keys(&self) -> Vec<String> {
        if self.local {
            self.local_sources.clone()
        } else {
            vec![export_key(
                self.get(Field::Export).trim(),
                self.get(Field::SubPath).trim(),
            )]
        }
    }

    /// What is ticked in each source, in their order.
    pub fn source_picks(&self) -> Vec<Picks> {
        self.source_keys()
            .iter()
            .map(|k| self.picks.get(k).cloned().unwrap_or_default())
            .collect()
    }

    /// Set what is ticked in the source `key`.
    pub fn set_picks(&mut self, key: String, picks: Picks) {
        if picks.is_empty() {
            self.picks.remove(&key);
        } else {
            self.picks.insert(key, picks);
        }
    }

    /// Take the filters and ticks of `other`.
    pub fn take_filters(&mut self, other: &Self) {
        for f in Field::FILTERS {
            self.set(f, other.get(f).to_owned());
        }
        self.frames_only = other.frames_only;
        self.picks = other.picks.clone();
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
            copy::optional(opt(Field::NewerThan), parse_local_time),
        );
        let older_than = check(
            &mut errors,
            Field::OlderThan,
            copy::optional(opt(Field::OlderThan), parse_local_time),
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
                frames_keep_other: frames.is_some() && !self.frames_only,
                frames,
                min_size,
                max_size,
                newer_than,
                older_than,
                picks: self.remote_picks(),
            }),
            _ => Err(errors),
        }
    }

    /// What is ticked in the other PC's folder; the ticks of files on this
    /// PC go with each source instead.
    fn remote_picks(&self) -> Picks {
        if self.local {
            Picks::default()
        } else {
            self.source_picks().pop().unwrap_or_default()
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

    /// Clear every filter. What was picked in another PC's folder stays.
    pub fn clear_filters(&mut self) {
        let mut chosen = self.remote_items().unwrap_or_default();
        chosen.retain(|item| !item.contains('/'));
        for f in Field::FILTERS {
            self.set(f, "");
        }
        self.frames_only = false;
        self.picks.clear();
        if !chosen.is_empty() {
            self.choose(chosen);
        }
    }

    /// The copy the form describes, or what is wrong with each field.
    pub fn spec(&self) -> Result<CopySpec, Vec<(Field, String)>> {
        let mut errors = Vec::new();
        if self.local {
            if self.local_sources.is_empty() {
                errors.push((Field::Sources, "add files or folders to copy".to_owned()));
            } else if self.source_picks().iter().all(Picks::none_ticked) {
                errors.push((Field::Sources, NOTHING_TICKED.to_owned()));
            }
            // Sender and export do not apply; the rest is checked as usual.
            let remote = FormValues {
                local: false,
                keep_name: false,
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
                    device: String::new(),
                    src: String::new(),
                    move_sources: self.move_sources,
                    source_picks: self.source_picks(),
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
        let dests = check(&mut errors, Field::Dest, self.dest_paths()).and_then(|dests| {
            let name = self.kept_name();
            let mut dests = dests.into_iter().map(|dest| match &name {
                Some(name) => dest.join(name),
                None => dest,
            });
            Some((dests.next()?, dests.collect()))
        });
        let streams = check(
            &mut errors,
            Field::Streams,
            copy::parse_streams(self.get(Field::Streams)),
        );
        let filter = check_all(&mut errors, self.filter_of());
        if filter.as_ref().is_some_and(|f| f.picks.none_ticked()) {
            errors.push((Field::Sources, NOTHING_TICKED.to_owned()));
            return Err(errors);
        }
        match (from, src, dests, streams, filter) {
            (Some(from), Some(src), Some((dest, more_dests)), Some(streams), Some(filter)) => {
                Ok(CopySpec {
                    local_sources: Vec::new(),
                    from,
                    device: self.peer_device.clone(),
                    src,
                    dest,
                    more_dests,
                    wait_for_free: Vec::new(),
                    streams,
                    on_conflict: self.on_conflict,
                    compare_hash: self.compare_hash,
                    keep_created: self.keep_created,
                    keep_attributes: self.keep_attributes,
                    verify: self.verify,
                    no_auto_resume: self.no_auto_resume,
                    save_checksums: self.save_checksums,
                    move_sources: false,
                    filter,
                    source_picks: Vec::new(),
                })
            }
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

/// Why a transfer with nothing ticked can't start.
const NOTHING_TICKED: &str = "nothing is ticked in Files & Filters";

/// What names a folder of another PC's export in [`FormValues::picks`].
fn export_key(root: &str, sub: &str) -> String {
    let sub = sub.trim_matches(['/', '\\']).replace('\\', "/");
    format!("export:{root}/{sub}")
}

/// `r`'s value, or `None` with its errors noted.
fn check_all<T>(
    errors: &mut Vec<(Field, String)>,
    r: Result<T, Vec<(Field, String)>>,
) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(e) => {
            errors.extend(e);
            None
        }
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

/// A point in time as the form holds it: a date or date and time on this
/// PC's clock (`2026-12-01`, `2026-12-01T14:30`), or an age (`7d`).
pub fn parse_local_time(s: &str) -> Result<i64, String> {
    let t = s.trim();
    // Ages, and times that say they are UTC.
    if t.ends_with(|c: char| c.is_ascii_alphabetic()) {
        return copy::parse_time(t);
    }
    let wrong = || format!("{t:?}: expected 2026-12-01, 2026-12-01T14:30 or an age like 7d");
    let at: jiff::civil::DateTime = t.parse().map_err(|_| wrong())?;
    let at = at
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .map_err(|_| wrong())?;
    i64::try_from(at.timestamp().as_nanosecond()).map_err(|_| wrong())
}

/// The day `text` (a time the form holds) starts, if it is a whole day.
pub fn whole_day(text: &str) -> Option<jiff::civil::Date> {
    text.trim()
        .parse()
        .ok()
        .filter(|_| !text.contains(['T', ' ']))
}

/// Nanoseconds since the Unix epoch on this PC's clock, as
/// [`parse_local_time`] reads it back: the date alone at midnight, else to
/// the minute.
fn local_minutes(ns: i64) -> String {
    let Ok(at) = jiff::Timestamp::from_nanosecond(i128::from(ns)) else {
        return String::new();
    };
    let at = at.to_zoned_datetime(jiff::tz::TimeZone::system());
    let text = at.strftime("%Y-%m-%dT%H:%M").to_string();
    match text.strip_suffix("T00:00") {
        Some(date) => date.to_owned(),
        None => text,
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
        assert_eq!(spec.requests().len(), 1, "one job for all");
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
            save_checksums: true,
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

    /// Ticks stay with their source: another one has its own, a source
    /// with nothing ticked is not copied, and Copy again brings them back.
    #[test]
    fn each_source_goes_with_its_own_ticks() {
        let mut v = FormValues {
            local: true,
            local_sources: vec!["/a/reel1".into(), "/a/reel2".into(), "/a/x.mov".into()],
            ..Default::default()
        };
        v.set(Field::Dest, if cfg!(windows) { r"D:\in" } else { "/in" });
        let ticks = |p: &[(&str, bool)]| Picks::new(p.iter().map(|(p, t)| ((*p).into(), *t)));
        v.set_picks("/a/reel1".into(), ticks(&[("old", false)]));
        v.set_picks("/a/x.mov".into(), ticks(&[("", false)]));
        v.set_picks("/gone".into(), ticks(&[("b", false)]));
        assert_eq!(v.filters_set(), 1);
        let requests = v.spec().unwrap().requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].local_sources, ["/a/reel1", "/a/reel2"]);
        let picks = &requests[0].filter.as_ref().unwrap().picks;
        assert_eq!(picks.len(), 1);
        assert_eq!(
            (picks[0].path.as_str(), picks[0].ticked),
            ("reel1/old", false)
        );

        let mut again = FormValues {
            local: true,
            local_sources: requests[0].local_sources.clone(),
            ..Default::default()
        };
        again.apply_options(&requests[0]);
        assert_eq!(
            again.source_picks(),
            [ticks(&[("old", false)]), Picks::default()]
        );

        // Two called the same cannot be in one job.
        v.local_sources = vec!["/a/reel1".into(), "/b/Reel1".into(), "/a/reel2".into()];
        let requests = v.spec().unwrap().requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].local_sources, ["/a/reel1", "/a/reel2"]);
        assert_eq!(requests[1].local_source, "/b/Reel1");

        // Nothing ticked anywhere: nothing starts.
        v.local_sources = vec!["/a/x.mov".into()];
        assert_eq!(
            v.spec().unwrap_err(),
            [(Field::Sources, NOTHING_TICKED.to_owned())]
        );
    }

    #[test]
    fn ticks_in_a_devices_folder_belong_to_that_folder() {
        let mut v = filled();
        v.set(Field::SubPath, "/reel1/a/");
        let key = v.source_keys().remove(0);
        v.set_picks(key, Picks::new([("old".to_owned(), false)]));
        let request = v.spec().unwrap().request();
        assert_eq!(request.filter.as_ref().unwrap().picks.len(), 1);
        let mut again = filled();
        again.set(Field::SubPath, "reel1/a");
        again.apply_options(&request);
        assert_eq!(again.spec().unwrap().request(), request);
        // Another folder starts with everything ticked.
        v.set(Field::SubPath, "reel2");
        assert_eq!(v.spec().unwrap().request().filter, None);
    }

    #[test]
    fn dates_are_on_this_pcs_clock() {
        let day = parse_local_time("2026-12-01").unwrap();
        let local = jiff::civil::date(2026, 12, 1)
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .unwrap();
        assert_eq!(i128::from(day), local.timestamp().as_nanosecond());
        assert_eq!(local_minutes(day), "2026-12-01");
        let at = parse_local_time("2026-12-01T14:30").unwrap();
        assert_eq!(at - day, 870 * 60 * 1_000_000_000);
        assert_eq!(local_minutes(at), "2026-12-01T14:30");
        assert_eq!(
            parse_local_time("1970-01-02T00:00Z"),
            Ok(86_400_000_000_000)
        );
        assert!(parse_local_time("7d").is_ok());
        assert!(parse_local_time("soon").is_err() && parse_local_time("2026-13-01").is_err());
        assert_eq!(
            whole_day("2026-12-01"),
            Some(jiff::civil::date(2026, 12, 1))
        );
        assert_eq!(
            (whole_day("7d"), whole_day("2026-12-01T14:30")),
            (None, None)
        );
    }

    fn filled() -> FormValues {
        let mut v = FormValues::default();
        v.set(Field::Peer, "scanner1:7700");
        v.set(Field::Export, "scans");
        v.set(Field::Dest, if cfg!(windows) { r"D:\in" } else { "/in" });
        v
    }

    #[test]
    fn targets_are_added_and_taken_out_in_their_order() {
        let [a, b, c] = ["a", "b", "c"].map(|d| match cfg!(windows) {
            true => format!(r"D:\{d}"),
            false => format!("/{d}"),
        });
        let mut v = filled();
        v.set_dest(&a);
        v.add_dest(&b);
        v.add_dest(&c);
        v.add_dest(&format!("{b}/"));
        assert_eq!(v.dests(), [&a, &b, &c], "each once");
        let spec = v.spec().unwrap();
        assert_eq!(spec.dest, std::path::Path::new(&a));
        assert_eq!(spec.more_dests, [&b, &c].map(std::path::PathBuf::from));
        v.remove_dest(&c);
        assert_eq!((v.dests(), v.get(Field::Dest)), (vec![&*a, &*b], &*b));
        v.remove_dest(&a);
        assert_eq!(v.dests(), [&b]);

        // The same one typed again.
        v.add_dest(&a);
        v.set(Field::Dest, &*b);
        assert_eq!(v.spec().unwrap_err()[0].0, Field::Dest);
        v.set_dest(&a);
        assert_eq!(v.dests(), [&a]);
        v.remove_dest(&a);
        assert!(v.dests().is_empty() && v.spec().is_err());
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

    #[test]
    fn what_is_picked_on_a_device_is_copied_and_no_filter() {
        let there = There {
            address: "10.0.0.5:7700".into(),
            fingerprint: "ab".repeat(32),
            device: "Scanner room".into(),
            root: "scans".into(),
            path: "2026".into(),
        };
        let mut v = FormValues::default();
        v.set(Field::Dest, if cfg!(windows) { r"D:\in" } else { "/in" });
        // A folder keeps its name, an export too; a file needs none.
        let dest = |v: &FormValues| {
            let dest = v.spec().unwrap().dest;
            dest.file_name().unwrap().to_string_lossy().into_owned()
        };
        v.take_from(&there, Taken::Folder);
        assert_eq!((v.remote_items(), v.filters_set()), (None, 0));
        assert_eq!(v.spec().unwrap().request().sub_path, "2026");
        assert_eq!(dest(&v), "2026");
        // The PC itself was picked, not just an address; another address
        // is another PC.
        assert_eq!(v.spec().unwrap().request().device, there.fingerprint);
        let mut typed = v.clone();
        typed.set(Field::Peer, "10.0.0.6:7700");
        assert_eq!(typed.spec().unwrap().request().device, "");
        // Copied again, the name isn't added once more.
        let to = v.spec().unwrap().dest;
        v.keep_name = false;
        v.set_landed(&to.to_string_lossy());
        assert!(v.keep_name && v.spec().unwrap().dest == to);
        let other = to.with_file_name("other");
        v.set_landed(&other.to_string_lossy());
        assert!(!v.keep_name && v.spec().unwrap().dest == other);
        v.set(Field::Dest, to.parent().unwrap().to_string_lossy());
        v.take_from(&there.above().unwrap(), Taken::Folder);
        assert_eq!(dest(&v), "scans");
        v.take_from(&there.join("a.dpx"), Taken::File);
        assert_eq!(dest(&v), "in");

        let items = ["r1", "r2", "notes.txt"].map(str::to_owned);
        v.take_from(&there, Taken::These(items.to_vec()));
        assert_eq!(dest(&v), "in");
        assert_eq!(v.remote_items().unwrap(), ["notes.txt", "r1", "r2"]);
        assert_eq!(v.filters_set(), 0);
        let picks = v.spec().unwrap().filter.picks;
        assert!(picks.ticked("r1/a.dpx") && !picks.ticked("r3") && !picks.ticked("mix.wav"));

        // Unticking something in one of them is a filter; clearing it keeps
        // the choice.
        v.drop_items(&HashSet::from(["r2".to_owned()]));
        let mut picks = v.remote_picks();
        picks.set("r1/a.dpx", false);
        v.set_remote_picks(picks);
        assert_eq!(v.filters_set(), 1);
        v.clear_filters();
        assert_eq!(v.remote_items().unwrap(), ["notes.txt", "r1"]);

        v.drop_items(&HashSet::from(["r1".to_owned(), "notes.txt".to_owned()]));
        assert_eq!((v.get(Field::Export), v.remote_items()), ("", None));
        assert!(v.picks.is_empty());
    }
}
