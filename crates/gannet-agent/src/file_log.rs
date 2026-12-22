//! The lines a job's log gets about its files: when each arrived and how
//! long it took.
//!
//! A log goes to every client with the job's status, so it has to stay
//! short, and nobody reads 12,000 lines about the frames of a reel. Frames
//! are told together, a thousand at a time, and so are other files after
//! the first few. A slow (so: large) one always gets a line of its own.

use std::time::{Duration, Instant};

use gannet_api::text::{duration, human_bytes, thousands};
use gannet_core::filter::is_sequence_file;
use gannet_core::receiver::FinishedFile;

/// Files with a line of their own, if they are no frames.
const FIRST: usize = 30;
/// Any file that takes this long has one too...
const SLOW: Duration = Duration::from_secs(5);
/// ...until there are this many lines about single files.
const SINGLE_MAX: usize = 120;
/// Files told together in one line, and after how many such lines it takes
/// ten times as many.
const TOGETHER: u64 = 1000;
const TOGETHER_LINES: u32 = 20;

/// What was logged about files so far.
#[derive(Debug, Default)]
pub struct FileLog {
    single: usize,
    lines: u32,
    group: Option<Group>,
    /// Until when the last line about several files goes.
    told: Option<Instant>,
}

/// Files not told yet.
#[derive(Debug)]
struct Group {
    files: u64,
    size: u64,
    bytes: u64,
    first: String,
    last: String,
    since: Instant,
    until: Instant,
}

impl FileLog {
    /// `f` is in place since `now`; returns the line to log, if it is time
    /// for one.
    pub fn finished(&mut self, f: &FinishedFile<'_>, now: Instant) -> Option<String> {
        let slow = f.took >= SLOW && self.single < SINGLE_MAX;
        if slow || (self.single < FIRST && !is_sequence_file(f.path)) {
            self.single += 1;
            return Some(line(f.path, f.size, f.bytes, f.took));
        }
        // Many files are on their way at once, so the first of this group
        // began before the last one ended: count that time only once.
        let began = now.checked_sub(f.took).unwrap_or(now);
        let since = self.told.map_or(began, |t| t.max(began));
        let group = self.group.get_or_insert_with(|| Group {
            files: 0,
            size: 0,
            bytes: 0,
            first: f.path.to_owned(),
            last: f.path.to_owned(),
            since,
            until: now,
        });
        group.files += 1;
        group.size += f.size;
        group.bytes += f.bytes;
        // They end in about their order, not exactly.
        if f.path < group.first.as_str() {
            f.path.clone_into(&mut group.first);
        } else if f.path > group.last.as_str() {
            f.path.clone_into(&mut group.last);
        }
        group.until = now;
        let enough = TOGETHER * 10u64.saturating_pow(self.lines / TOGETHER_LINES);
        if group.files < enough {
            return None;
        }
        self.rest()
    }

    /// The line about the files not told yet; at the end of the job.
    pub fn rest(&mut self) -> Option<String> {
        let g = self.group.take()?;
        self.lines += 1;
        self.told = Some(g.until);
        let what = match g.files {
            1 => g.first,
            n => format!("{} files, {} to {}", thousands(n), g.first, g.last),
        };
        Some(line(
            &what,
            g.size,
            g.bytes,
            g.until.saturating_duration_since(g.since),
        ))
    }
}

/// `take2.mov: 54.9 GB in 3 min 10 s (288.9 MB/s)`; `bytes` of `size` were
/// copied now, the others by an earlier run.
fn line(what: &str, size: u64, bytes: u64, took: Duration) -> String {
    let ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
    let mut text = format!("{what}: ");
    if bytes < size {
        text += &format!("the last {} of ", human_bytes(bytes));
    }
    text += &format!("{} in {}", human_bytes(size), duration(ms));
    // Over less, it says nothing.
    if ms >= 1000 {
        text += &format!(" ({}/s)", human_bytes(rate(bytes, ms)));
    }
    text
}

/// Bytes a second.
pub fn rate(bytes: u64, ms: u64) -> u64 {
    (bytes as f64 * 1000.0 / ms.max(1) as f64) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, size: u64, secs: u64) -> FinishedFile<'_> {
        FinishedFile {
            path,
            size,
            bytes: size,
            took: Duration::from_secs(secs),
        }
    }

    #[test]
    fn a_file_is_told_with_its_time() {
        let mut log = FileLog::default();
        let now = Instant::now();
        assert_eq!(
            log.finished(&file("take2.mov", 54_900_000_000, 190), now)
                .unwrap(),
            "take2.mov: 54.9 GB in 3 min 10 s (288.9 MB/s)"
        );
        let resumed = FinishedFile {
            bytes: 10_000_000_000,
            ..file("take3.mov", 54_900_000_000, 40)
        };
        assert_eq!(
            log.finished(&resumed, now).unwrap(),
            "take3.mov: the last 10.0 GB of 54.9 GB in 40.0 s (250.0 MB/s)"
        );
        assert_eq!(log.rest(), None);
    }

    /// A reel stays readable, and a large file among its frames is told.
    #[test]
    fn frames_are_told_together() {
        let mut log = FileLog::default();
        let start = Instant::now();
        let mut lines = Vec::new();
        for i in 1..=12_000u64 {
            let path = format!("reel1/f_{i:05}.dpx");
            let now = start + Duration::from_millis(i * 40);
            let frame = FinishedFile {
                took: Duration::from_millis(40),
                ..file(&path, 12_000_000, 0)
            };
            lines.extend(log.finished(&frame, now));
            if i == 5000 {
                lines.extend(log.finished(&file("sound.wav", 2_000_000_000, 9), now));
            }
        }
        lines.extend(log.rest());
        assert_eq!(lines.len(), 12 + 1);
        assert_eq!(
            lines[0],
            "1,000 files, reel1/f_00001.dpx to reel1/f_01000.dpx: 12.0 GB in 40.0 s (300.0 MB/s)"
        );
        assert!(lines.iter().any(|l| l.starts_with("sound.wav: 2.0 GB in")));
        assert!(lines[12].starts_with("1,000 files, reel1/f_11001.dpx to reel1/f_12000.dpx: "));

        // Files that overlap do not make the groups longer than the run.
        let mut log = FileLog::default();
        let mut lines = Vec::new();
        for i in 1..=2000u64 {
            let path = format!("reel1/f_{i:05}.dpx");
            let now = start + Duration::from_secs(2) + Duration::from_millis(i);
            lines.extend(log.finished(&file(&path, 1_000_000, 2), now));
        }
        assert!(
            lines[0].ends_with("1.0 GB in 3.0 s (333.4 MB/s)"),
            "{lines:?}"
        );
        assert!(
            lines[1].ends_with("1.0 GB in 1.0 s (1.0 GB/s)"),
            "{lines:?}"
        );

        // Millions of them do not make thousands of lines.
        let mut log = FileLog::default();
        let n = (0..2_000_000)
            .filter(|_| log.finished(&file("a", 1, 0), start).is_some())
            .count();
        assert!(n < 100, "{n} lines");
    }
}
