//! Drafts: copies that are set up but not started. They live in the window,
//! not the agent, and are kept on this PC so they survive closing gannet.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::copy_form::{Field, FormValues};
use crate::model::{JobRow, RowStatus, short_path};
use gannet_api::copy::ConflictPolicy;

/// Draft row IDs start here, far above any job ID the agent gives out.
pub const DRAFT_BASE: u64 = 1 << 62;

/// Whether a row ID is a draft's.
pub fn is_draft(id: u64) -> bool {
    id >= DRAFT_BASE
}

/// One draft.
#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    pub id: u64,
    pub values: FormValues,
}

impl Draft {
    /// Whether it names a source or a target yet.
    pub fn has_content(&self) -> bool {
        let v = &self.values;
        !v.local_sources.is_empty()
            || v.send_to.is_some()
            || !v.dests().is_empty()
            || [Field::Peer, Field::Export]
                .iter()
                .any(|&f| !v.get(f).trim().is_empty())
    }
}

/// The form as kept on disk.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    text: Vec<String>,
    earlier_dests: Vec<String>,
    peer_device: String,
    on_conflict: String,
    compare_hash: bool,
    keep_created: bool,
    keep_attributes: bool,
    verify: bool,
    no_auto_resume: bool,
    save_checksums: bool,
    local: bool,
    local_sources: Vec<String>,
    move_sources: bool,
    keep_name: bool,
    send_to: Option<crate::copy_form::SendTarget>,
    frames_only: bool,
    /// Older drafts kept the opposite; it said something only with a range.
    #[serde(skip_serializing)]
    frames_keep_other: Option<bool>,
    picks: std::collections::BTreeMap<String, Vec<(String, bool)>>,
}

impl Saved {
    fn of(v: &FormValues) -> Self {
        Self {
            text: v.text.to_vec(),
            earlier_dests: v.earlier_dests.clone(),
            peer_device: v.peer_device.clone(),
            on_conflict: v.on_conflict.name().to_owned(),
            compare_hash: v.compare_hash,
            keep_created: v.keep_created,
            keep_attributes: v.keep_attributes,
            verify: v.verify,
            no_auto_resume: v.no_auto_resume,
            save_checksums: v.save_checksums,
            local: v.local,
            local_sources: v.local_sources.clone(),
            move_sources: v.move_sources,
            keep_name: v.keep_name,
            send_to: v.send_to.clone(),
            frames_only: v.frames_only,
            frames_keep_other: None,
            picks: v
                .picks
                .iter()
                .map(|(source, picks)| {
                    let list = picks.iter().map(|(p, t)| (p.to_owned(), t)).collect();
                    (source.clone(), list)
                })
                .collect(),
        }
    }

    fn values(&self) -> FormValues {
        let mut v = FormValues {
            earlier_dests: self.earlier_dests.clone(),
            peer_device: self.peer_device.clone(),
            on_conflict: gannet_api::copy::parse_conflict(&self.on_conflict)
                .unwrap_or(ConflictPolicy::SkipIdentical),
            compare_hash: self.compare_hash,
            keep_created: self.keep_created,
            keep_attributes: self.keep_attributes,
            verify: self.verify,
            no_auto_resume: self.no_auto_resume,
            save_checksums: self.save_checksums,
            local: self.local,
            local_sources: self.local_sources.clone(),
            move_sources: self.move_sources,
            keep_name: self.keep_name,
            send_to: self.send_to.clone(),
            frames_only: self.frames_only
                || self.frames_keep_other == Some(false)
                    && self
                        .text
                        .get(Field::Frames.index())
                        .is_some_and(|t| !t.trim().is_empty()),
            picks: self
                .picks
                .iter()
                .map(|(source, list)| {
                    let picks = gannet_api::copy::Picks::new(list.iter().cloned());
                    (source.clone(), picks)
                })
                .collect(),
            ..FormValues::default()
        };
        for (i, t) in self.text.iter().enumerate().take(v.text.len()) {
            v.text[i] = t.clone();
        }
        v
    }
}

/// The drafts, newest first, and where they are kept.
#[derive(Debug, Clone, Default)]
pub struct Drafts {
    path: Option<PathBuf>,
    list: Vec<Draft>,
    next: u64,
}

impl Drafts {
    /// Read the drafts kept at `path` (`None`: keep nothing on disk).
    pub fn load(path: Option<PathBuf>) -> Self {
        let saved: Vec<Saved> = path
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let list: Vec<Draft> = saved
            .iter()
            .enumerate()
            .map(|(i, s)| Draft {
                id: DRAFT_BASE + i as u64,
                values: s.values(),
            })
            .collect();
        let next = list.len() as u64;
        Self { path, list, next }
    }

    /// The drafts, newest first.
    pub fn list(&self) -> &[Draft] {
        &self.list
    }

    /// The draft with `id`.
    pub fn get(&self, id: u64) -> Option<&Draft> {
        self.list.iter().find(|d| d.id == id)
    }

    /// Add a draft with `values` as the newest; returns its ID.
    pub fn add(&mut self, values: FormValues) -> u64 {
        let id = DRAFT_BASE + self.next;
        self.next += 1;
        self.list.insert(0, Draft { id, values });
        self.save();
        id
    }

    /// Change a draft's values (nothing if they are the same).
    pub fn set(&mut self, id: u64, values: &FormValues) {
        if let Some(d) = self.list.iter_mut().find(|d| d.id == id)
            && d.values != *values
        {
            d.values = values.clone();
            self.save();
        }
    }

    /// Remove a draft (started, or deleted).
    pub fn remove(&mut self, id: u64) {
        let before = self.list.len();
        self.list.retain(|d| d.id != id);
        if self.list.len() != before {
            self.save();
        }
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        let saved: Vec<Saved> = self.list.iter().map(|d| Saved::of(&d.values)).collect();
        let Ok(json) = serde_json::to_vec_pretty(&saved) else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(tmp, path);
        }
    }
}

/// What a draft still needs, in a few words, or `None` when it can start.
pub fn missing(v: &FormValues) -> Option<&'static str> {
    let no_source = if v.local {
        v.local_sources.is_empty()
    } else {
        v.get(Field::Peer).trim().is_empty() || v.get(Field::Export).trim().is_empty()
    };
    if no_source {
        Some("needs files or folders")
    } else if v.send_to.is_some() {
        // Sent: the other PC decides where it lands.
        None
    } else if v.dests().is_empty() {
        Some("needs a target")
    } else if v.spec().is_err() {
        Some("needs a look")
    } else {
        None
    }
}

/// Where what `v` copies ends up: "Arrives as …\out\reel1". `None` while the
/// source or the target is open, or another PC decides. With several
/// targets: "Arrives as reel1 in 3 folders".
pub fn landing(v: &FormValues) -> Option<String> {
    let dests = v.dests();
    let to = match dests[..] {
        [] => return None,
        [one] => Landing::In(one),
        _ => Landing::Each(dests.len()),
    };
    if v.send_to.is_some() {
        return None;
    }
    if !v.local {
        if v.get(Field::Export).trim().is_empty() {
            return None;
        }
        if let Some(name) = v.kept_name() {
            return Some(to.arrives_as(&name));
        }
        return Some(match v.remote_items() {
            Some(items) => to.items_arrive(items.len()),
            // A file, or the contents of a folder: into the target itself.
            None => format!("Arrives directly in {}", to.text()),
        });
    }
    match v.local_sources.as_slice() {
        [] => None,
        [one] => Some(to.arrives_as(&file_name(one))),
        many => Some(to.items_arrive(many.len())),
    }
}

/// The folder a copy lands in, or how many.
#[derive(Clone, Copy)]
enum Landing<'a> {
    In(&'a str),
    Each(usize),
}

impl Landing<'_> {
    fn text(self) -> String {
        match self {
            Landing::In(dest) => short_path(dest),
            Landing::Each(n) => format!("{n} folders"),
        }
    }

    fn arrives_as(self, name: &str) -> String {
        match self {
            Landing::In(dest) => {
                let path = std::path::Path::new(dest).join(name);
                format!("Arrives as {}", short_path(&path.to_string_lossy()))
            }
            Landing::Each(_) => format!("Arrives as {name} in {}", self.text()),
        }
    }

    fn items_arrive(self, count: usize) -> String {
        let count = crate::model::thousands(count as u64);
        let s = if count == "1" { " arrives" } else { "s arrive" };
        format!("{count} item{s} in {}", self.text())
    }
}

/// "reel1", or "reel1 +2 more".
fn names(all: &[String]) -> String {
    match all {
        [] => "New transfer".to_owned(),
        [one] => file_name(one),
        [first, rest @ ..] => {
            let more = crate::model::thousands(rest.len() as u64);
            format!("{} +{more} more", file_name(first))
        }
    }
}

/// A draft's row in the list.
pub fn row(d: &Draft) -> JobRow {
    let v = &d.values;
    let source = if v.local {
        names(&v.local_sources)
    } else if let Some(items) = v.remote_items() {
        names(&items)
    } else {
        let export = v.get(Field::Export).trim();
        let sub = v.get(Field::SubPath).trim();
        match (export.is_empty(), sub.is_empty()) {
            (true, _) => "New transfer".to_owned(),
            (false, true) => export.to_owned(),
            (false, false) => format!("{export}/{sub}"),
        }
    };
    let dests = v.dests();
    let dest = dests.join(", ");
    let from = if v.local {
        "This PC".to_owned()
    } else {
        v.get(Field::Peer).trim().to_owned()
    };
    let verb = if v.local && v.move_sources {
        "Draft move"
    } else {
        "Draft"
    };
    JobRow {
        reading_back: false,
        saving_list: false,
        id: d.id,
        status: RowStatus::Draft,
        state: RowStatus::Draft.label(),
        running: false,
        resumable: false,
        can_copy_again: false,
        cancelling: false,
        from,
        source,
        dest_short: match (&v.send_to, &dests[..]) {
            (Some(t), _) => t.name.clone(),
            (None, []) => "No target".to_owned(),
            (None, [one]) => short_path(one),
            (None, many) => format!("{} targets", many.len()),
        },
        dest,
        files: String::new(),
        bytes: String::new(),
        percent: 0.0,
        show_bar: false,
        progress: match missing(v) {
            Some(what) => format!("{verb} · {what}"),
            None => format!("{verb} · ready to start"),
        },
        progress_detail: String::new(),
        speed: String::new(),
        streams: String::new(),
        error: String::new(),
    }
}

fn file_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drafts_are_kept_and_say_what_they_need() {
        let tmp = std::env::temp_dir().join(format!("gannet-drafts-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let mut drafts = Drafts::load(Some(tmp.clone()));
        let mut v = FormValues {
            local: true,
            local_sources: vec!["/a/reel1".into(), "/a/x.mov".into()],
            ..FormValues::default()
        };
        let id = drafts.add(v.clone());
        assert!(is_draft(id));
        let r = row(drafts.get(id).unwrap());
        assert_eq!(r.source, "reel1 +1 more");
        assert_eq!(r.progress, "Draft · needs a target");
        assert_eq!(r.dest_short, "No target");
        v.set(Field::Dest, if cfg!(windows) { r"D:\in" } else { "/in" });
        v.move_sources = true;
        drafts.set(id, &v);
        assert_eq!(
            row(drafts.get(id).unwrap()).progress,
            "Draft move · ready to start"
        );

        v.add_dest(if cfg!(windows) { r"E:\in" } else { "/more" });
        drafts.set(id, &v);
        assert_eq!(row(drafts.get(id).unwrap()).dest_short, "2 targets");
        let again = Drafts::load(Some(tmp.clone()));
        assert_eq!(again.list().len(), 1);
        assert_eq!(again.list()[0].values, v, "kept on disk as it was");
        drafts.remove(id);
        assert!(Drafts::load(Some(tmp.clone())).list().is_empty());
        let _ = std::fs::remove_file(&tmp);
    }
}
