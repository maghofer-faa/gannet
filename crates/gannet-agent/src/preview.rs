//! Files & Filters: what a copy of files and folders on this PC would take.
//!
//! The sources are listed once, in the background, and kept; each preview
//! call applies its filter to what is listed so far, so the window can
//! change filters and see counts at once, before the listing ends.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use gannet_api::v1::{ExtensionCount, PreviewFile, PreviewPage};
use gannet_core::filter::{Filter, extension};

/// Lists kept for later calls.
const KEPT: usize = 4;
/// Files listed at most per preview.
const MAX_FILES: usize = 2_000_000;
/// Files per page at most.
const MAX_PAGE: u32 = 500;

/// The kept lists, newest last.
#[derive(Debug, Default)]
pub struct Previews {
    lists: Mutex<Vec<Arc<Listing>>>,
}

/// One set of sources, listed or being listed.
#[derive(Debug)]
pub struct Listing {
    sources: Vec<String>,
    files: Mutex<Vec<Item>>,
    /// Per source: shown before its files' paths ("" for none).
    prefixes: Mutex<Vec<String>>,
    done: AtomicBool,
    stop: AtomicBool,
    error: Mutex<Option<String>>,
}

#[derive(Debug)]
struct Item {
    source: usize,
    /// Inside its source, as the job sees it.
    rel: String,
    size: u64,
    mtime: i64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Previews {
    /// The listing of `sources`, started now if it is not kept.
    pub fn listing(&self, sources: Vec<String>) -> Arc<Listing> {
        let mut lists = lock(&self.lists);
        if let Some(i) = lists.iter().position(|l| l.sources == sources) {
            let l = lists.remove(i);
            lists.push(l.clone());
            return l;
        }
        let listing = Arc::new(Listing {
            sources,
            files: Mutex::new(Vec::new()),
            prefixes: Mutex::new(Vec::new()),
            done: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            error: Mutex::new(None),
        });
        let worker = listing.clone();
        let started = std::thread::Builder::new()
            .name("gannet-preview".into())
            .spawn(move || worker.run());
        if let Err(e) = started {
            *lock(&listing.error) = Some(e.to_string());
            listing.done.store(true, Ordering::Relaxed);
        }
        lists.push(listing.clone());
        while lists.len() > KEPT {
            let old = lists.remove(0);
            old.stop.store(true, Ordering::Relaxed);
        }
        listing
    }

    /// Stop listing `sources` and forget it.
    pub fn cancel(&self, sources: &[String]) {
        lock(&self.lists).retain(|l| {
            let gone = l.sources == sources;
            if gone {
                l.stop.store(true, Ordering::Relaxed);
            }
            !gone
        });
    }
}

impl Listing {
    fn run(&self) {
        let several = self.sources.len() > 1;
        for (ix, source) in self.sources.iter().enumerate() {
            let path = Path::new(source);
            let dir = path.is_dir();
            lock(&self.prefixes).push(match path.file_name() {
                Some(n) if dir && several => format!("{}/", n.to_string_lossy()),
                _ => String::new(),
            });
            let result = gannet_core::scan::scan_stream_stoppable(path, &self.stop, |e| {
                let mut files = lock(&self.files);
                if files.len() >= MAX_FILES {
                    self.stop.store(true, Ordering::Relaxed);
                    return;
                }
                files.push(Item {
                    source: ix,
                    rel: e.rel_path,
                    size: e.size,
                    mtime: e.mtime,
                });
            });
            if let Err(e) = result {
                *lock(&self.error) = Some(format!("{source}: {e}"));
            }
            if self.stop.load(Ordering::Relaxed) {
                if lock(&self.files).len() >= MAX_FILES {
                    *lock(&self.error) =
                        Some(format!("more than {MAX_FILES} files; counted the first"));
                }
                break;
            }
        }
        self.done.store(true, Ordering::Relaxed);
    }

    /// `filter` applied to what is listed so far, with a page of the files
    /// `show` picks (0 all, 1 copied, 2 left out).
    pub fn page(&self, filter: &Filter, show: u32, offset: u64, limit: u32) -> PreviewPage {
        let complete = self.done.load(Ordering::Relaxed);
        let files = lock(&self.files);
        let prefixes = lock(&self.prefixes).clone();
        let limit = u64::from(limit.clamp(1, MAX_PAGE));
        let mut page = PreviewPage {
            complete,
            error: lock(&self.error).clone().unwrap_or_default(),
            ..Default::default()
        };
        let mut by_ext: HashMap<String, (u64, u64)> = HashMap::new();
        for f in files.iter() {
            let why = filter.left_out(&f.rel, f.size, f.mtime);
            let included = why.is_none();
            page.files += 1;
            page.bytes += f.size;
            let ext = by_ext
                .entry(extension(&f.rel).unwrap_or_default())
                .or_default();
            ext.0 += 1;
            if included {
                page.included += 1;
                page.included_bytes += f.size;
                ext.1 += 1;
            }
            let wanted = match show {
                1 => included,
                2 => !included,
                _ => true,
            };
            if !wanted {
                continue;
            }
            if page.shown >= offset && page.shown < offset + limit {
                page.entries.push(PreviewFile {
                    path: format!(
                        "{}{}",
                        prefixes.get(f.source).map_or("", String::as_str),
                        f.rel
                    ),
                    size: f.size,
                    included,
                    why: why.map(|w| w.to_string()).unwrap_or_default(),
                });
            }
            page.shown += 1;
        }
        let mut exts: Vec<ExtensionCount> = by_ext
            .into_iter()
            .map(|(extension, (files, included))| ExtensionCount {
                extension,
                files,
                included,
            })
            .collect();
        exts.sort_by(|a, b| {
            b.files
                .cmp(&a.files)
                .then_with(|| a.extension.cmp(&b.extension))
        });
        page.extensions = exts;
        page
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gannet_core::filter::{FrameRange, Glob};

    fn listed(dir: &Path) -> Arc<Listing> {
        let previews = Previews::default();
        let l = previews.listing(vec![dir.to_string_lossy().into_owned()]);
        for _ in 0..500 {
            if l.done.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        l
    }

    #[test]
    fn a_filter_is_counted_by_type_with_why_files_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        for f in [
            "a_0001.dpx",
            "a_0002.dpx",
            "a_0003.dpx",
            "sound.wav",
            "notes.txt",
        ] {
            std::fs::write(dir.path().join(f), b"x").unwrap();
        }
        let l = listed(dir.path());
        let mut filter = Filter {
            exclude: vec![Glob::new("*.txt").unwrap()],
            frames: Some(FrameRange { first: 1, last: 2 }),
            ..Default::default()
        };
        let p = l.page(&filter, 2, 0, 100);
        assert!(p.complete);
        assert_eq!((p.files, p.included, p.shown), (5, 2, 3));
        let why: Vec<_> = p
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e.why.as_str()))
            .collect();
        assert_eq!(
            why,
            [
                ("a_0003.dpx", "frame 3 is outside the range"),
                ("notes.txt", "excluded by *.txt"),
                ("sound.wav", "no frame number"),
            ]
        );
        assert_eq!(p.extensions[0].extension, "dpx");
        assert_eq!((p.extensions[0].files, p.extensions[0].included), (3, 2));
        // Keeping other files keeps the sound.
        filter.frames_keep_other = true;
        assert_eq!(l.page(&filter, 0, 0, 1).included, 3);
    }
}
