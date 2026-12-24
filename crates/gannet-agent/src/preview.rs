//! Files & Filters: what a copy of files and folders on this PC would take.
//!
//! The sources are listed once, in the background, and kept; each preview
//! call applies its filter to what is listed so far, so the window can
//! change filters and see counts at once, before the listing ends.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use gannet_api::v1::{
    ExtensionCount, FailedFile, PreviewFile, PreviewPage, TreeEntry, TreeFolder, TreeFolderPage,
};
use gannet_core::filter::{Filter, extension};
use gannet_core::frames::GapFinder;
use gannet_core::issues::{Issue, Issues};
use gannet_core::receiver::browse::BrowseConfig;
use gannet_core::scan::{Found, ScanIssue};

use crate::report;

/// What a preview lists.
#[derive(Debug, Clone)]
pub enum Source {
    /// Files and folders on this PC, each its own job.
    Local(Vec<String>),
    /// A folder of another PC's export.
    Remote {
        /// The PC as it was asked for, to tell it apart.
        peer: String,
        /// Where to connect to; may ask the PC, so not on the caller's time.
        reach: Reach,
        cfg: BrowseConfig,
        root: String,
        path: Option<String>,
    },
}

/// Finds the address to list another PC's files at.
#[derive(Clone)]
pub struct Reach(pub Arc<ReachFn>);

type ReachFn = dyn Fn() -> Result<std::net::SocketAddr, String> + Send + Sync;

impl std::fmt::Debug for Reach {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Reach")
    }
}

impl Source {
    /// What tells two previews' sources apart.
    pub fn key(&self) -> Vec<String> {
        match self {
            Self::Local(paths) => paths.clone(),
            Self::Remote {
                peer, root, path, ..
            } => vec![
                format!("peer:{peer}"),
                root.clone(),
                path.clone().unwrap_or_default(),
            ],
        }
    }
}

/// Lists kept for later calls.
const KEPT: usize = 4;
/// Files listed at most per preview.
const MAX_FILES: usize = 2_000_000;
/// Files per page at most.
const MAX_PAGE: u32 = 500;
/// Tree entries per page at most, over all its folders.
const MAX_TREE: usize = 10_000;

/// What a page shows besides the counts.
#[derive(Debug, Clone, Default)]
pub struct Ask {
    /// Files listed: 0 all, 1 copied, 2 left out.
    pub show: u32,
    pub offset: u64,
    pub limit: u32,
    /// The sources and `folders` of them as a tree.
    pub tree: bool,
    pub folders: Vec<TreeFolder>,
}

/// The kept lists, newest last.
#[derive(Debug, Default)]
pub struct Previews {
    lists: Mutex<Vec<Arc<Listing>>>,
}

/// One set of sources, listed or being listed.
#[derive(Debug)]
pub struct Listing {
    sources: Vec<String>,
    source: Source,
    files: Mutex<Vec<Item>>,
    /// Folders with nothing in them: the source, and the path inside it
    /// ("" for the source itself).
    empty_dirs: Mutex<Vec<(usize, String)>>,
    /// What the scan of each source could not list, or warns about.
    issues: Mutex<Vec<(usize, Unlisted)>>,
    /// The sources, once looked at.
    roots: Mutex<Vec<Root>>,
    done: AtomicBool,
    stop: AtomicBool,
    error: Mutex<Option<String>>,
}

#[derive(Debug)]
enum Unlisted {
    /// By a scan on this PC.
    Here(Vec<ScanIssue>),
    /// By the other PC, which names only the first ones.
    There(Issues),
}

impl Unlisted {
    /// Of those, what `filter` would have copied.
    fn wanted(&self, filter: &Filter) -> Issues {
        match self {
            Self::Here(found) => Issues::of(found, |path| filter.wants(path)),
            Self::There(told) => {
                let mut told = told.clone();
                told.retain(|path| filter.wants(path));
                told
            }
        }
    }
}

/// One source.
#[derive(Debug, Clone)]
struct Root {
    /// Shown before its files' paths ("" for none).
    prefix: String,
    name: String,
    dir: bool,
}

/// What a folder of the tree has directly in it, as found so far.
#[derive(Default)]
struct Children<'a> {
    dirs: HashMap<&'a str, TreeEntry>,
    files: Vec<(&'a str, &'a Item)>,
}

/// Count a file of `size` in `entry`.
fn count(entry: &mut TreeEntry, size: u64, included: bool) {
    entry.files += 1;
    entry.bytes += size;
    if included {
        entry.included += 1;
        entry.included_bytes += size;
    }
}

/// Add the first of `named` to `to`, each inside the source shown as `prefix`.
fn add_named(to: &mut Vec<FailedFile>, prefix: &str, named: &[Issue]) {
    let mut named = report::named(named);
    named.truncate(report::NAMED.saturating_sub(to.len()));
    for f in &mut named {
        f.path.insert_str(0, prefix);
    }
    to.append(&mut named);
}

/// Add the frames that `gaps` found missing in one source.
fn add_missing(page: &mut PreviewPage, prefix: &str, gaps: GapFinder) {
    let found = gaps.finish();
    add_named(&mut page.missing_frames, prefix, &found.named);
    page.incomplete_sequences += found.sequences;
    page.missing_frames_total += found.frames;
}

/// Count an empty folder in `entry`.
fn count_empty_dir(entry: &mut TreeEntry, included: bool) {
    entry.empty_folders += 1;
    entry.included_empty_folders += u64::from(included);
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
    /// The listing of `source`, started now if it is not kept.
    pub fn listing(&self, source: Source) -> Arc<Listing> {
        let sources = source.key();
        let mut lists = lock(&self.lists);
        if let Some(i) = lists.iter().position(|l| l.sources == sources) {
            let l = lists.remove(i);
            lists.push(l.clone());
            return l;
        }
        let listing = Arc::new(Listing {
            sources,
            source,
            files: Mutex::new(Vec::new()),
            empty_dirs: Mutex::new(Vec::new()),
            issues: Mutex::new(Vec::new()),
            roots: Mutex::new(Vec::new()),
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
        let paths = match &self.source {
            Source::Local(paths) => paths.clone(),
            Source::Remote {
                reach,
                cfg,
                root,
                path,
                ..
            } => {
                let folder = path.as_deref().unwrap_or_default().trim_end_matches('/');
                lock(&self.roots).push(Root {
                    prefix: String::new(),
                    name: match folder.rsplit('/').next() {
                        Some(n) if !n.is_empty() => n.to_owned(),
                        _ => root.clone(),
                    },
                    dir: true,
                });
                let addr = match (reach.0)() {
                    Ok(addr) => addr,
                    Err(why) => {
                        *lock(&self.error) = Some(why);
                        self.done.store(true, Ordering::Relaxed);
                        return;
                    }
                };
                let result = gannet_core::receiver::browse::list_files(
                    addr,
                    cfg,
                    root,
                    path.as_deref(),
                    &self.stop,
                    |batch, dirs| {
                        lock(&self.empty_dirs).extend(dirs.into_iter().map(|d| (0, d)));
                        let mut files = lock(&self.files);
                        if files.len() + batch.len() > MAX_FILES {
                            self.stop.store(true, Ordering::Relaxed);
                            *lock(&self.error) =
                                Some(format!("more than {MAX_FILES} files; counted the first"));
                            return;
                        }
                        files.extend(batch.into_iter().map(|w| Item {
                            source: 0,
                            rel: w.path,
                            size: w.size,
                            mtime: w.mtime,
                        }));
                    },
                );
                match result {
                    Ok(told) => lock(&self.issues).push((0, Unlisted::There(told))),
                    Err(e) => *lock(&self.error) = Some(e.to_string()),
                }
                self.done.store(true, Ordering::Relaxed);
                return;
            }
        };
        let several = paths.len() > 1;
        let roots: Vec<Root> = paths
            .iter()
            .map(|source| {
                let path = Path::new(source);
                let dir = path.is_dir();
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                Root {
                    prefix: match &name {
                        Some(n) if dir && several => format!("{n}/"),
                        _ => String::new(),
                    },
                    name: name.unwrap_or_else(|| source.clone()),
                    dir,
                }
            })
            .collect();
        *lock(&self.roots) = roots;
        for (ix, source) in paths.iter().enumerate() {
            let path = Path::new(source);
            let mut found_any = false;
            let result = gannet_core::scan::scan_stream_stoppable(path, &self.stop, |found| {
                found_any = true;
                let e = match found {
                    Found::File(e) => e,
                    Found::EmptyDir(d) => return lock(&self.empty_dirs).push((ix, d)),
                };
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
            match result {
                Ok(issues) => {
                    // The source itself is empty, which the scan doesn't tell.
                    if !found_any
                        && issues.is_empty()
                        && !self.stop.load(Ordering::Relaxed)
                        && path.is_dir()
                    {
                        lock(&self.empty_dirs).push((ix, String::new()));
                    }
                    if !issues.is_empty() {
                        lock(&self.issues).push((ix, Unlisted::Here(issues)));
                    }
                }
                Err(e) => *lock(&self.error) = Some(format!("{source}: {e}")),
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

    /// `filters` (one per source; the first for a source without its own)
    /// applied to what is listed so far, with the files or folders `ask`
    /// wants.
    pub fn page(&self, filters: &[Filter], ask: &Ask) -> PreviewPage {
        let everything = Filter::default();
        let filter_of = |source: usize| {
            filters
                .get(source)
                .or(filters.first())
                .unwrap_or(&everything)
        };
        let (show, offset) = (ask.show, ask.offset);
        let complete = self.done.load(Ordering::Relaxed);
        let files = lock(&self.files);
        let roots = lock(&self.roots).clone();
        let limit = u64::from(ask.limit.clamp(1, MAX_PAGE));
        let mut page = PreviewPage {
            complete,
            error: lock(&self.error).clone().unwrap_or_default(),
            ..Default::default()
        };
        if ask.tree {
            page.sources = roots
                .iter()
                .map(|r| TreeEntry {
                    name: r.name.clone(),
                    dir: r.dir,
                    ..Default::default()
                })
                .collect();
        }
        let wanted: HashMap<(usize, &str), usize> = ask
            .folders
            .iter()
            .enumerate()
            .map(|(ix, f)| ((f.source as usize, f.path.as_str()), ix))
            .collect();
        let mut children: Vec<Children<'_>> = Vec::new();
        children.resize_with(ask.folders.len(), Children::default);
        let mut by_ext: HashMap<String, (u64, u64)> = HashMap::new();
        // Told once all is listed; before, frames only seem to be missing.
        let whole = complete && page.error.is_empty();
        let mut gaps: Option<(usize, GapFinder)> = None;
        for f in files.iter() {
            let why = filter_of(f.source).left_out(&f.rel, f.size, f.mtime);
            let included = why.is_none();
            // A file added by itself says nothing about those beside it.
            if whole && roots.get(f.source).is_some_and(|r| r.dir) {
                if gaps.as_ref().is_some_and(|(source, _)| *source != f.source)
                    && let Some((source, gaps)) = gaps.take()
                {
                    add_missing(&mut page, &roots[source].prefix, gaps);
                }
                gaps.get_or_insert_with(|| {
                    let range = filter_of(f.source).frames;
                    (f.source, GapFinder::new(range, false))
                })
                .1
                .add(&f.rel, included);
            }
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
            if let Some(root) = page.sources.get_mut(f.source) {
                count(root, f.size, included);
                if !root.dir {
                    root.why = why.as_ref().map(|w| w.to_string()).unwrap_or_default();
                }
            }
            if !wanted.is_empty() {
                // Each folder the file is in, from its source down.
                let (mut folder, mut rest) = ("", f.rel.as_str());
                loop {
                    let (name, below) = match rest.split_once('/') {
                        Some((name, below)) => (name, Some(below)),
                        None => (rest, None),
                    };
                    if let Some(&ix) = wanted.get(&(f.source, folder)) {
                        match below {
                            Some(_) => {
                                count(children[ix].dirs.entry(name).or_default(), f.size, included)
                            }
                            None => children[ix].files.push((name, f)),
                        }
                    }
                    let Some(below) = below else { break };
                    folder = &f.rel[..f.rel.len() - below.len() - 1];
                    rest = below;
                }
            }
            let shown = match show {
                1 => included,
                2 => !included,
                _ => true,
            };
            if !shown {
                continue;
            }
            if page.shown >= offset && page.shown < offset + limit {
                page.entries.push(PreviewFile {
                    path: format!(
                        "{}{}",
                        roots.get(f.source).map_or("", |r| r.prefix.as_str()),
                        f.rel
                    ),
                    size: f.size,
                    included,
                    why: why.map(|w| w.to_string()).unwrap_or_default(),
                });
            }
            page.shown += 1;
        }
        if let Some((source, gaps)) = gaps {
            add_missing(&mut page, &roots[source].prefix, gaps);
        }
        let empty_dirs = lock(&self.empty_dirs);
        for (source, rel) in empty_dirs.iter() {
            let included = filter_of(*source).keeps_empty_dir(rel);
            page.empty_folders += 1;
            page.included_empty_folders += u64::from(included);
            if let Some(root) = page.sources.get_mut(*source) {
                count_empty_dir(root, included);
            }
            // The folders it is in, from its source down, and itself.
            let ends = rel.match_indices('/').map(|(i, _)| i).chain([rel.len()]);
            let mut folder = "";
            for end in ends.filter(|_| !rel.is_empty() && !wanted.is_empty()) {
                if let Some(&ix) = wanted.get(&(*source, folder)) {
                    let name = rel[folder.len()..end].trim_start_matches('/');
                    count_empty_dir(children[ix].dirs.entry(name).or_default(), included);
                }
                folder = &rel[..end];
            }
        }
        for (source, unlisted) in lock(&self.issues).iter() {
            let prefix = roots.get(*source).map_or("", |r| r.prefix.as_str());
            let found = unlisted.wanted(filter_of(*source));
            add_named(&mut page.left_out, prefix, &found.left_out);
            page.left_out_total += found.left_out_total;
            add_named(&mut page.name_warnings, prefix, &found.warnings);
            page.name_warnings_total += found.warnings_total;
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
        let mut room = MAX_TREE;
        for (folder, found) in ask.folders.iter().zip(children) {
            let limit = (folder.limit as usize).min(room);
            let by_name = |a: &str, b: &str| {
                a.to_lowercase()
                    .cmp(&b.to_lowercase())
                    .then_with(|| a.cmp(b))
            };
            let total = (found.dirs.len() + found.files.len()) as u64;
            let mut dirs: Vec<_> = found.dirs.into_iter().collect();
            dirs.sort_by(|a, b| by_name(a.0, b.0));
            let mut files = found.files;
            files.sort_by(|a, b| by_name(a.0, b.0));
            let dirs = dirs.into_iter().map(|(name, e)| TreeEntry {
                name: name.to_owned(),
                dir: true,
                ..e
            });
            let files = files.into_iter().map(|(name, f)| {
                let why = filter_of(f.source).left_out(&f.rel, f.size, f.mtime);
                let mut e = TreeEntry {
                    name: name.to_owned(),
                    why: why.as_ref().map(|w| w.to_string()).unwrap_or_default(),
                    ..Default::default()
                };
                count(&mut e, f.size, why.is_none());
                e
            });
            let entries: Vec<TreeEntry> = dirs.chain(files).take(limit).collect();
            room -= entries.len();
            page.folders.push(TreeFolderPage {
                source: folder.source,
                path: folder.path.clone(),
                entries,
                total,
            });
        }
        page
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gannet_core::filter::{FrameRange, Glob};

    fn listed(dir: &Path) -> Arc<Listing> {
        wait(Source::Local(vec![dir.to_string_lossy().into_owned()]))
    }

    fn wait(source: Source) -> Arc<Listing> {
        let previews = Previews::default();
        let l = previews.listing(source);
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
        let show = |show, limit| Ask {
            show,
            limit,
            ..Default::default()
        };
        let p = l.page(std::slice::from_ref(&filter), &show(2, 100));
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
        assert_eq!(l.page(&[filter], &show(0, 1)).included, 3);
    }

    #[test]
    fn empty_folders_are_counted_and_in_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        for d in ["a/later/one", "a/later/two", "bare"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        std::fs::write(dir.path().join("a/x.mov"), b"xy").unwrap();
        let source = |n: &str| dir.path().join(n).to_string_lossy().into_owned();
        let l = wait(Source::Local(vec![source("a"), source("bare")]));
        let filters = [
            Filter {
                picks: gannet_core::filter::Picks::new([("later/two".to_owned(), false)]),
                ..Default::default()
            },
            Filter::default(),
        ];
        let folder = |path: &str| TreeFolder {
            source: 0,
            path: path.into(),
            limit: 9,
        };
        let p = l.page(
            &filters,
            &Ask {
                tree: true,
                folders: vec![folder(""), folder("later")],
                ..Default::default()
            },
        );
        assert_eq!((p.files, p.included), (1, 1));
        assert_eq!((p.empty_folders, p.included_empty_folders), (3, 2));
        let short = |v: &[TreeEntry]| -> Vec<(String, bool, u64, u64, u64)> {
            v.iter()
                .map(|e| {
                    let (all, some) = (e.empty_folders, e.included_empty_folders);
                    (e.name.clone(), e.dir, e.files, all, some)
                })
                .collect()
        };
        let row = |n: &str, dir, files, all, some| (n.to_owned(), dir, files, all, some);
        assert_eq!(
            short(&p.sources),
            [row("a", true, 1, 2, 1), row("bare", true, 0, 1, 1)]
        );
        assert_eq!(
            short(&p.folders[0].entries),
            [row("later", true, 0, 2, 1), row("x.mov", false, 1, 0, 0)]
        );
        assert_eq!(
            short(&p.folders[1].entries),
            [row("one", true, 0, 1, 1), row("two", true, 0, 1, 0)]
        );
    }

    #[test]
    fn what_a_copy_would_leave_out_is_named_as_far_as_it_is_ticked() {
        let dir = tempfile::tempdir().unwrap();
        for f in [
            "a/x.mov",
            "a/x.mov.partial",
            "a/old/y.mov.partial",
            "b/z.partial",
        ] {
            let path = dir.path().join(f);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"xy").unwrap();
        }
        let source = |n: &str| dir.path().join(n).to_string_lossy().into_owned();
        let l = wait(Source::Local(vec![source("a"), source("b")]));
        let named = |filters: &[Filter]| {
            let p = l.page(filters, &Ask::default());
            assert_eq!(p.left_out_total, p.left_out.len() as u64);
            assert_eq!(p.name_warnings_total, 0);
            let paths = p.left_out.into_iter().map(|f| f.path);
            paths.collect::<Vec<_>>()
        };
        assert_eq!(
            named(&[]),
            ["a/old/y.mov.partial", "a/x.mov.partial", "b/z.partial"]
        );
        let without = |path: &str| Filter {
            picks: gannet_core::filter::Picks::new([(path.to_owned(), false)]),
            ..Default::default()
        };
        assert_eq!(named(&[without("old"), without("")]), ["a/x.mov.partial"]);
    }

    #[test]
    fn missing_frames_are_told_for_what_is_ticked() {
        let dir = tempfile::tempdir().unwrap();
        for reel in ["a/r1", "b/r2"] {
            let folder = dir.path().join(reel);
            std::fs::create_dir_all(&folder).unwrap();
            for n in (1..=20).filter(|n| *n != 5) {
                std::fs::write(folder.join(format!("f_{n:04}.dpx")), b"x").unwrap();
            }
        }
        let source = |n: &str| dir.path().join(n).to_string_lossy().into_owned();
        let all = Ask::default();
        let named = |p: &PreviewPage| -> Vec<String> {
            let paths = p.missing_frames.iter().map(|f| f.path.clone());
            paths.collect()
        };
        let l = wait(Source::Local(vec![source("a"), source("b")]));
        let p = l.page(&[], &all);
        assert_eq!(named(&p), ["a/r1/f", "b/r2/f"]);
        assert_eq!((p.incomplete_sequences, p.missing_frames_total), (2, 2));
        assert_eq!(p.missing_frames[0].reason, "1 frame missing: 5");
        let without = |path: &str| Filter {
            picks: gannet_core::filter::Picks::new([(path.to_owned(), false)]),
            ..Default::default()
        };
        let p = l.page(&[without("r1"), without("r2/f_0009.dpx")], &all);
        assert_eq!(named(&p), ["b/r2/f"]);
        assert_eq!(p.missing_frames_total, 1);

        // Frames added one by one: the others were left out on purpose.
        let some = (1..=20)
            .filter(|n| ![5, 9].contains(n))
            .map(|n| source(&format!("a/r1/f_{n:04}.dpx")));
        let p = wait(Source::Local(some.collect())).page(&[], &all);
        assert_eq!((p.files, p.incomplete_sequences), (18, 0));
    }

    #[test]
    fn the_tree_counts_each_folder_with_each_sources_own_ticks() {
        let dir = tempfile::tempdir().unwrap();
        for f in [
            "a/reel2/x_0001.dpx",
            "a/reel10/x_0001.dpx",
            "a/reel10/old/x_0002.dpx",
            "a/Notes.txt",
            "b/reel10/x_0001.dpx",
            "c.mov",
        ] {
            let path = dir.path().join(f);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"xy").unwrap();
        }
        let source = |n: &str| dir.path().join(n).to_string_lossy().into_owned();
        let l = wait(Source::Local(vec![
            source("a"),
            source("b"),
            source("c.mov"),
        ]));
        let ticks = |p: &[(&str, bool)]| Filter {
            picks: gannet_core::filter::Picks::new(p.iter().map(|(p, t)| ((*p).into(), *t))),
            ..Default::default()
        };
        let filters = [
            ticks(&[
                ("reel10", false),
                ("reel10/old", true),
                ("Notes.txt", false),
            ]),
            ticks(&[]),
            ticks(&[("", false)]),
        ];
        let folder = |source, path: &str, limit| TreeFolder {
            source,
            path: path.into(),
            limit,
        };
        let p = l.page(
            &filters,
            &Ask {
                tree: true,
                folders: vec![folder(0, "", 100), folder(0, "reel10", 1), folder(1, "", 9)],
                ..Default::default()
            },
        );
        let short = |v: &[TreeEntry]| -> Vec<(String, bool, u64, u64, String)> {
            v.iter()
                .map(|e| (e.name.clone(), e.dir, e.files, e.included, e.why.clone()))
                .collect()
        };
        let row = |n: &str, dir, files, included, why: &str| {
            (n.to_owned(), dir, files, included, why.to_owned())
        };
        // The same folder name in b is not touched by a's ticks.
        assert_eq!(
            short(&p.sources),
            [
                row("a", true, 4, 2, ""),
                row("b", true, 1, 1, ""),
                row("c.mov", false, 1, 0, "not ticked"),
            ]
        );
        assert_eq!(
            short(&p.folders[0].entries),
            [
                row("reel10", true, 2, 1, ""),
                row("reel2", true, 1, 1, ""),
                row("Notes.txt", false, 1, 0, "not ticked"),
            ]
        );
        assert_eq!(p.folders[0].entries[0].included_bytes, 2);
        // At most what was asked for, and how many there are.
        assert_eq!(short(&p.folders[1].entries), [row("old", true, 1, 1, "")]);
        assert_eq!(p.folders[1].total, 2);
        assert_eq!(
            short(&p.folders[2].entries),
            [row("reel10", true, 1, 1, "")]
        );
        assert_eq!((p.files, p.included), (6, 3));
        // Not asked for, not sent.
        assert!(l.page(&filters, &Ask::default()).sources.is_empty());
    }
}
