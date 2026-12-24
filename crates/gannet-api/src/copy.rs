//! A copy as the user describes it, turned into a [`SubmitJobRequest`].
//!
//! The `gannet copy` options and the GUI's New copy form both fill in a
//! [`CopySpec`] with the parsers below, so the same choices always make the
//! same request. The option syntax (patterns, frame ranges, sizes, times,
//! conflict policies) is `gannet-core`'s; clients reach it through here.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub use gannet_core::conflict::ConflictPolicy;
use gannet_core::filter::{self, Glob};
pub use gannet_core::filter::{FrameRange, Picks};
pub use gannet_core::frames::{Frames, sequences};

use crate::v1::{ConflictPolicy as ApiConflict, Filter, MoreTarget, Pick, SubmitJobRequest};

/// Everything a copy is started with.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CopySpec {
    /// Files or folders on the agent's own machine (absolute paths): a
    /// local copy, one job for all of them. Empty for a copy from a sender.
    pub local_sources: Vec<PathBuf>,
    /// Sender agent, `host:port`.
    pub from: String,
    /// The sender's fingerprint when it was picked from the device list:
    /// the agent then uses the fastest of its addresses. Empty: `from` as
    /// it is.
    pub device: String,
    /// Export name on the sender, optionally followed by a path inside it:
    /// `scans` or `scans/reel1`.
    pub src: String,
    /// Destination folder; must be absolute.
    pub dest: PathBuf,
    /// Further ones: the files are read once and copied to all.
    pub more_dests: Vec<PathBuf>,
    /// Bytes that must be free at `dest` and at each of `more_dests` for the
    /// copy to start there (missing: 0). Where they are not, it starts once
    /// there is room.
    pub wait_for_free: Vec<u64>,
    /// Parallel TCP streams; `None` lets the agent pick while copying.
    pub streams: Option<u32>,
    /// What to do with files that already exist at the destination.
    pub on_conflict: ConflictPolicy,
    /// Decide that an existing file is identical by its contents.
    pub compare_hash: bool,
    /// Also copy creation times.
    pub keep_created: bool,
    /// Also copy attributes.
    pub keep_attributes: bool,
    /// Read every file back from the destination disk before committing it.
    pub verify: bool,
    /// Do not start the copy again by itself when the agent restarts
    /// during it (it can still be resumed by running it again).
    pub no_auto_resume: bool,
    /// A local copy only: delete each original once its copy is verified.
    pub move_sources: bool,
    /// Save a checksum list beside the files once they are all in place.
    pub save_checksums: bool,
    /// Which files to copy.
    pub filter: FilterSpec,
    /// What is ticked in each of `local_sources`, in their order (none:
    /// all of it). A source with nothing ticked is not copied at all.
    pub source_picks: Vec<Picks>,
}

/// Which files to copy; the default copies all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterSpec {
    /// Copy only files matching one of these patterns (none: all).
    pub include: Vec<String>,
    /// Leave out files matching one of these patterns.
    pub exclude: Vec<String>,
    /// Copy only these frames.
    pub frames: Option<FrameRange>,
    /// The frame range applies to image-sequence files only.
    pub frames_keep_other: bool,
    /// Smallest file to copy, in bytes.
    pub min_size: Option<u64>,
    /// Largest file to copy, in bytes.
    pub max_size: Option<u64>,
    /// Copy only files modified at or after this (ns since the Unix epoch).
    pub newer_than: Option<i64>,
    /// Copy only files modified before this (ns since the Unix epoch).
    pub older_than: Option<i64>,
    /// Files and folders ticked or unticked by hand.
    pub picks: Picks,
}

impl CopySpec {
    /// The requests that start this copy: one, except that a source with
    /// the same name as an earlier one gets its own (they could not be told
    /// apart in one job), and so does a whole drive, which has no name. A
    /// source with nothing ticked is left out.
    pub fn requests(&self) -> Vec<SubmitJobRequest> {
        if self.local_sources.is_empty() {
            return vec![self.request()];
        }
        let mut names = std::collections::HashSet::new();
        let (mut together, mut alone) = (Vec::new(), Vec::new());
        for (ix, path) in self.local_sources.iter().enumerate() {
            let picks = self.source_picks.get(ix).unwrap_or(&self.filter.picks);
            if picks.none_ticked() {
                continue;
            }
            let name = source_name(path);
            match name.filter(|n| names.insert(n.to_lowercase())) {
                Some(name) => together.push((name, path, picks)),
                None => alone.push((path, picks)),
            }
        }
        if let [(_, path, picks)] = together[..] {
            alone.insert(0, (path, picks));
            together.clear();
        }
        let local = |picks: &Picks| SubmitJobRequest {
            filter: self.filter.with_picks(picks).to_api(),
            from: String::new(),
            device: String::new(),
            root: String::new(),
            sub_path: String::new(),
            r#move: self.move_sources && self.more_dests.is_empty(),
            move_from_all: self.move_sources && !self.more_dests.is_empty(),
            ..self.request()
        };
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let mut requests = Vec::new();
        if !together.is_empty() {
            let picks = Picks::new(together.iter().flat_map(|(name, _, picks)| {
                picks.iter().map(move |(path, ticked)| match path {
                    "" => ((*name).to_owned(), ticked),
                    _ => (format!("{name}/{path}"), ticked),
                })
            }));
            requests.push(SubmitJobRequest {
                local_sources: together.iter().map(|(_, path, _)| text(path)).collect(),
                ..local(&picks)
            });
        }
        requests.extend(alone.into_iter().map(|(path, picks)| SubmitJobRequest {
            local_source: text(path),
            ..local(picks)
        }));
        requests
    }

    /// The request that starts this copy (from a sender).
    pub fn request(&self) -> SubmitJobRequest {
        let (root, sub_path) = split_src(&self.src);
        SubmitJobRequest {
            from: self.from.clone(),
            root,
            sub_path,
            dest: self.dest.to_string_lossy().into_owned(),
            streams: self.streams.unwrap_or(0),
            filter: self.filter.to_api(),
            on_conflict: api_policy(self.on_conflict) as i32,
            compare_hash: self.compare_hash,
            keep_created: self.keep_created,
            keep_attributes: self.keep_attributes,
            verify_read_back: self.verify,
            // Unset means yes, which older agents ignore harmlessly.
            auto_resume: self.no_auto_resume.then_some(false),
            expect_fingerprint: String::new(),
            local_source: String::new(),
            local_sources: Vec::new(),
            r#move: false,
            move_from_all: false,
            sent_item: String::new(),
            sent_by: String::new(),
            save_checksums: self.save_checksums,
            device: self.device.clone(),
            more_targets: self
                .more_dests
                .iter()
                .enumerate()
                .map(|(i, dest)| MoreTarget {
                    dest: dest.to_string_lossy().into_owned(),
                    wait_for_free: self.wait_for_free.get(i + 1).copied().unwrap_or(0),
                })
                .collect(),
            group: String::new(),
            place: 0,
            wait_for_free: self.wait_for_free.first().copied().unwrap_or(0),
        }
    }
}

/// The name `path` has in a job with several sources, if it can be in one.
pub fn source_name(path: &Path) -> Option<&str> {
    path.file_name()?
        .to_str()
        .filter(|n| gannet_core::scan::validate_rel_path(n).is_ok())
}

/// The part of a job's picks that is about its source `name`, as when that
/// is copied alone.
pub fn picks_in(picks: &Picks, name: &str) -> Picks {
    let inside = picks.iter().filter_map(|(path, ticked)| {
        let rest = path.strip_prefix(name)?;
        let rest = match rest.strip_prefix('/') {
            Some(inside) => inside,
            None if rest.is_empty() => "",
            None => return None,
        };
        Some((rest.to_owned(), ticked))
    });
    Picks::new(inside)
}

/// Picks as the API carries them.
pub fn api_picks(picks: &Picks) -> Vec<Pick> {
    picks
        .iter()
        .map(|(path, ticked)| Pick {
            path: path.to_owned(),
            ticked,
        })
        .collect()
}

/// The picks of an API message.
pub fn picks_of(api: impl IntoIterator<Item = Pick>) -> Picks {
    Picks::new(api.into_iter().map(|p| (p.path, p.ticked)))
}

impl FilterSpec {
    /// This filter for a source with `picks`.
    pub fn with_picks(&self, picks: &Picks) -> Self {
        Self {
            picks: picks.clone(),
            ..self.clone()
        }
    }

    /// The API filter, or `None` when it keeps every file.
    pub fn to_api(&self) -> Option<Filter> {
        let f = Filter {
            include: self.include.clone(),
            exclude: self.exclude.clone(),
            frame_first: self.frames.map(|r| r.first),
            frame_last: self.frames.map(|r| r.last),
            frames_keep_other: self.frames.is_some() && self.frames_keep_other,
            min_size: self.min_size,
            max_size: self.max_size,
            newer_than: self.newer_than,
            older_than: self.older_than,
            picks: api_picks(&self.picks),
        };
        (f != Filter::default()).then_some(f)
    }
}

/// The API's name for a conflict policy.
pub fn api_policy(p: ConflictPolicy) -> ApiConflict {
    match p {
        ConflictPolicy::SkipIdentical => ApiConflict::SkipIdentical,
        ConflictPolicy::Overwrite => ApiConflict::Overwrite,
        ConflictPolicy::Skip => ApiConflict::Skip,
        ConflictPolicy::Rename => ApiConflict::Rename,
        ConflictPolicy::Ask => ApiConflict::Ask,
    }
}

/// Split `scans/reel1/a` into (`scans`, `reel1/a`).
pub fn split_src(src: &str) -> (String, String) {
    let s = src.replace('\\', "/");
    let s = s.trim_matches('/');
    match s.split_once('/') {
        Some((root, sub)) => (root.to_string(), sub.trim_matches('/').to_string()),
        None => (s.to_string(), String::new()),
    }
}

// ------------------------------------------------------------------ parsers
//
// Each takes the text of one option or form field and says what is wrong in
// a sentence fragment that fits after the field's name.

/// A sender address: `host:port` (`[v6]:port` for IPv6).
pub fn parse_peer(s: &str) -> Result<String, String> {
    let t = s.trim();
    let bad = || format!("{t:?}: expected host:port, e.g. scanner1:7700");
    let (host, port) = t.rsplit_once(':').ok_or_else(bad)?;
    let bracketed = host.starts_with('[') && host.ends_with(']');
    if host.is_empty() || (host.contains(':') && !bracketed) {
        return Err(bad());
    }
    match port.parse::<u16>() {
        Ok(p) if p > 0 => Ok(t.to_owned()),
        _ => Err(format!("{t:?}: the port must be a number from 1 to 65535")),
    }
}

/// An export name, optionally followed by a path inside it.
pub fn parse_src(s: &str) -> Result<String, String> {
    let t = s.trim();
    if split_src(t).0.is_empty() {
        return Err("expected an export name, e.g. scans or scans/reel1".into());
    }
    Ok(t.to_owned())
}

/// A destination folder given as an absolute path.
pub fn parse_dest(s: &str) -> Result<PathBuf, String> {
    let t = s.trim();
    if t.is_empty() {
        return Err("choose a destination folder".into());
    }
    let p = Path::new(t);
    if !p.is_absolute() {
        return Err(format!("{t:?} is not a full path"));
    }
    Ok(p.to_path_buf())
}

/// Parallel streams: a number from 1, or empty / `auto` to let the agent
/// pick while copying.
pub fn parse_streams(s: &str) -> Result<Option<u32>, String> {
    let t = s.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    match t.parse::<u32>() {
        Ok(n) if n >= 1 => Ok(Some(n)),
        _ => Err(format!("{t:?}: expected auto or a number from 1")),
    }
}

/// One file pattern: `*.dpx`, `reel1/**`.
pub fn parse_pattern(s: &str) -> Result<String, String> {
    Glob::new(s)
        .map(|_| s.to_owned())
        .map_err(|e| e.to_string())
}

/// Several patterns separated by `;` (empty parts are ignored).
pub fn parse_patterns(s: &str) -> Result<Vec<String>, String> {
    s.split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(parse_pattern)
        .collect()
}

/// A frame range: `1000-1999`, `1000-`, `-1999` or `1500`.
pub fn parse_frames(s: &str) -> Result<FrameRange, String> {
    FrameRange::parse(s).map_err(|e| e.to_string())
}

/// A size: `500`, `10M`, `1.5G`, `4MiB`.
pub fn parse_size(s: &str) -> Result<u64, String> {
    filter::parse_size(s).map_err(|e| e.to_string())
}

/// A point in time: `2026-12-01`, `2026-12-01T14:30` (UTC) or an age such
/// as `7d`, `12h`, counted back from now.
pub fn parse_time(s: &str) -> Result<i64, String> {
    filter::parse_time(s, SystemTime::now()).map_err(|e| e.to_string())
}

/// A conflict policy by name: `skip-identical`, `overwrite`, `skip`,
/// `rename`, `ask`.
pub fn parse_conflict(s: &str) -> Result<ConflictPolicy, String> {
    s.parse()
}

/// `None` for an empty field, else the field parsed by `parse`.
pub fn optional<T>(
    s: &str,
    parse: impl Fn(&str) -> Result<T, String>,
) -> Result<Option<T>, String> {
    if s.trim().is_empty() {
        Ok(None)
    } else {
        parse(s).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An agent that knows one target only must not take it for a move.
    #[test]
    fn a_move_to_several_targets_is_asked_for_by_another_field() {
        let mut spec = CopySpec {
            local_sources: vec!["/a/reel".into()],
            dest: "/x".into(),
            move_sources: true,
            ..CopySpec::default()
        };
        let asked = |s: &CopySpec| {
            let r = s.requests().remove(0);
            (r.r#move, r.move_from_all)
        };
        assert_eq!(asked(&spec), (true, false));
        spec.more_dests.push("/y".into());
        assert_eq!(asked(&spec), (false, true));
        spec.move_sources = false;
        assert_eq!(asked(&spec), (false, false));
    }

    #[test]
    fn src_splitting() {
        assert_eq!(split_src("scans"), ("scans".into(), String::new()));
        assert_eq!(split_src("scans/reel1"), ("scans".into(), "reel1".into()));
        assert_eq!(split_src("/scans/a/b/"), ("scans".into(), "a/b".into()));
        assert_eq!(split_src(r"scans\a\b"), ("scans".into(), "a/b".into()));
    }

    #[test]
    fn peers() {
        assert_eq!(parse_peer(" scanner1:7700 ").unwrap(), "scanner1:7700");
        assert!(parse_peer("192.0.2.93:7700").is_ok());
        assert!(parse_peer("[fe80::1]:7700").is_ok());
        assert!(parse_peer("scanner1").unwrap_err().contains("host:port"));
        assert!(parse_peer(":7700").unwrap_err().contains("host:port"));
        assert!(
            parse_peer("fe80::1:7700")
                .unwrap_err()
                .contains("host:port")
        );
        assert!(parse_peer("scanner1:0").unwrap_err().contains("port"));
        assert!(parse_peer("scanner1:http").unwrap_err().contains("port"));
    }

    #[test]
    fn fields() {
        assert_eq!(parse_streams("").unwrap(), None);
        assert_eq!(parse_streams("Auto").unwrap(), None);
        assert_eq!(parse_streams("4").unwrap(), Some(4));
        assert!(parse_streams("0").is_err());
        assert!(parse_src(" / ").is_err());
        assert_eq!(parse_src("scans/reel1").unwrap(), "scans/reel1");
        assert!(parse_dest("").is_err());
        assert!(parse_dest("relative/dir").is_err());
        assert_eq!(
            parse_patterns("*.dpx; reel1/** ;").unwrap(),
            ["*.dpx", "reel1/**"]
        );
        assert!(parse_patterns("[a-").is_err());
        assert_eq!(optional(" ", parse_size).unwrap(), None);
        assert_eq!(optional("1K", parse_size).unwrap(), Some(1000));
        assert_eq!(parse_conflict("rename").unwrap(), ConflictPolicy::Rename);
    }

    #[test]
    fn an_empty_filter_is_none() {
        assert_eq!(FilterSpec::default().to_api(), None);
        let f = FilterSpec {
            frames: Some(FrameRange { first: 1, last: 9 }),
            ..Default::default()
        };
        let api = f.to_api().unwrap();
        assert_eq!((api.frame_first, api.frame_last), (Some(1), Some(9)));
    }
}
