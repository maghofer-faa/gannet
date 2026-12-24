//! The `gannet copy` options, kept apart from the binary so the GUI's tests
//! can check that its New copy form builds the same request as the command
//! line does.
#![forbid(unsafe_code)]

use std::path::PathBuf;

use gannet_api::copy::{self, ConflictPolicy, CopySpec, FilterSpec, FrameRange};

/// What to copy and how (`gannet copy`, without `--detach`).
#[derive(Debug, Clone, clap::Args)]
pub struct CopyArgs {
    /// Files or folders on this PC to copy (a local copy; each folder
    /// lands in --dest under its own name). Several are one job. Leave
    /// out with --from.
    #[arg(value_name = "SOURCE", conflicts_with_all = ["from", "src"])]
    pub sources: Vec<PathBuf>,
    /// Sender agent, host:port (a copy from another PC, with --src).
    #[arg(long, value_parser = copy::parse_peer, requires = "src")]
    pub from: Option<String>,
    /// Export name on the sender, optionally followed by a path inside
    /// it: `scans` or `scans/reel1`.
    #[arg(long, value_parser = copy::parse_src, requires = "from")]
    pub src: Option<String>,
    /// Destination folder (created if missing). Repeat it to copy to
    /// several at once: the files are read once, and each target is a job
    /// of its own that goes on if another one fails.
    #[arg(long, required = true)]
    pub dest: Vec<PathBuf>,
    /// Parallel TCP streams (default: picked automatically while copying).
    #[arg(long, value_parser = stream_count)]
    pub streams: Option<u32>,
    /// Files that already exist at the destination: skip-identical
    /// (same size and time: skip, else replace), overwrite, skip (never
    /// touch them), rename (copy, keep the old one as "name (old).ext") or
    /// ask (leave differing files alone and list them for `gannet resolve`).
    #[arg(long, value_name = "POLICY", default_value = "skip-identical", value_parser = copy::parse_conflict)]
    pub on_conflict: ConflictPolicy,
    /// Decide whether an existing file is identical by its contents
    /// (both PCs read it in full) instead of its size and time.
    #[arg(long)]
    pub compare_hash: bool,
    /// Also copy creation times (set on Windows destinations).
    /// Modification times are always copied.
    #[arg(long)]
    pub keep_created: bool,
    /// Also copy attributes: read-only, hidden, system, archive between
    /// Windows PCs, permissions between Linux/macOS ones, read-only
    /// across.
    #[arg(long)]
    pub keep_attributes: bool,
    /// Before committing each file, read it back from the destination
    /// disk and check its hash again (slower: every file is read once
    /// more).
    #[arg(long)]
    pub verify: bool,
    /// Do not start this copy again by itself if the agent stops or
    /// restarts during it (by default it continues when the agent is back).
    #[arg(long)]
    pub no_auto_resume: bool,
    /// Move instead of copy (files on this PC only): once the copy is
    /// done, delete each original whose copy was verified, then the folders
    /// left empty. Files not copied (skipped, kept, filtered) stay. With
    /// several targets, all originals stay until every target has its copies.
    #[arg(long = "move")]
    pub r#move: bool,
    /// Once every file is in place, save a checksum list of them in the folder
    /// they landed in, as `gannet checksums` does. A list that is there already
    /// is never replaced.
    #[arg(long)]
    pub save_checksums: bool,
    #[command(flatten)]
    pub filter: FilterArgs,
}

/// Which files to copy. Files left out are not touched at the destination.
#[derive(Debug, Clone, Default, clap::Args)]
#[command(next_help_heading = "Filters")]
pub struct FilterArgs {
    /// Copy only files matching this pattern (repeatable): `*.dpx`,
    /// `reel1/**`. Without `/` it matches the file name; `*`, `?`, `**`,
    /// `[a-z]`; not case-sensitive.
    #[arg(long, value_name = "PATTERN", value_parser = copy::parse_pattern)]
    pub include: Vec<String>,
    /// Leave out files matching this pattern (repeatable; wins over --include).
    #[arg(long, value_name = "PATTERN", value_parser = copy::parse_pattern)]
    pub exclude: Vec<String>,
    /// Copy only these frames: `1000-1999`, `1000-`, `-1999` or `1500`. The
    /// frame number is the last number in the file name; files without one
    /// are left out.
    #[arg(long, value_name = "RANGE", value_parser = copy::parse_frames)]
    pub frames: Option<FrameRange>,
    /// With --frames: apply the range to image-sequence files only (.dpx,
    /// .exr, .tif…) and keep the others (sound, ALE, CDL…).
    #[arg(long, requires = "frames")]
    pub keep_other_files: bool,
    /// Smallest file to copy: `500`, `10M`, `1.5G`, `4MiB`.
    #[arg(long, value_name = "SIZE", value_parser = copy::parse_size)]
    pub min_size: Option<u64>,
    /// Largest file to copy.
    #[arg(long, value_name = "SIZE", value_parser = copy::parse_size)]
    pub max_size: Option<u64>,
    /// Copy only files modified at or after this: `2026-12-01`,
    /// `2026-12-01T14:30` (UTC) or an age such as `7d`, `12h`.
    #[arg(long, value_name = "TIME", value_parser = copy::parse_time)]
    pub newer_than: Option<i64>,
    /// Copy only files modified before this (same forms as --newer-than).
    #[arg(long, value_name = "TIME", value_parser = copy::parse_time)]
    pub older_than: Option<i64>,
}

/// `--streams`: a number from 1 (leaving the option out means automatic).
fn stream_count(s: &str) -> Result<u32, String> {
    copy::parse_streams(s)?
        .ok_or_else(|| "give a number from 1, or leave --streams out to pick automatically".into())
}

impl CopyArgs {
    /// The copy these options describe. A relative destination is taken
    /// from the current folder (path arithmetic only; the agent creates
    /// and writes the folder).
    pub fn spec(&self) -> std::io::Result<CopySpec> {
        if self.r#move && self.sources.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "--move works for files and folders on this PC, not with --from",
            ));
        }
        if self.sources.is_empty() && self.from.is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "give files or folders to copy, or --from and --src for a copy from another PC",
            ));
        }
        let mut dests = self.dest.iter().map(std::path::absolute);
        Ok(CopySpec {
            local_sources: self
                .sources
                .iter()
                .map(std::path::absolute)
                .collect::<std::io::Result<_>>()?,
            from: self.from.clone().unwrap_or_default(),
            // A typed address is used as it is.
            device: String::new(),
            src: self.src.clone().unwrap_or_default(),
            dest: dests.next().transpose()?.unwrap_or_default(),
            more_dests: dests.collect::<std::io::Result<_>>()?,
            wait_for_free: Vec::new(),
            streams: self.streams,
            on_conflict: self.on_conflict,
            compare_hash: self.compare_hash,
            keep_created: self.keep_created,
            keep_attributes: self.keep_attributes,
            verify: self.verify,
            no_auto_resume: self.no_auto_resume,
            move_sources: self.r#move,
            save_checksums: self.save_checksums,
            filter: self.filter.spec(),
            source_picks: Vec::new(),
        })
    }
}

impl FilterArgs {
    /// The filter these options describe.
    pub fn spec(&self) -> FilterSpec {
        FilterSpec {
            include: self.include.clone(),
            exclude: self.exclude.clone(),
            frames: self.frames,
            frames_keep_other: self.keep_other_files,
            min_size: self.min_size,
            max_size: self.max_size,
            newer_than: self.newer_than,
            older_than: self.older_than,
            ..FilterSpec::default()
        }
    }
}

/// Parse `gannet copy …` arguments (the program name and `copy` first) into
/// the copy they describe, as the `gannet` binary does.
pub fn parse_copy<I, T>(args: I) -> Result<CopySpec, String>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    #[derive(clap::Parser)]
    #[command(name = "gannet")]
    enum Only {
        Copy(CopyArgs),
    }
    let Only::Copy(args) =
        <Only as clap::Parser>::try_parse_from(args).map_err(|e| e.to_string())?;
    args.spec().map_err(|e| e.to_string())
}
