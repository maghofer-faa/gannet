//! Senders this GUI copied from lately, kept in a small text file of the
//! GUI's own (one `host:port` per line, newest first). Losing the file only
//! loses the suggestions.

use std::path::{Path, PathBuf};

/// How many senders are remembered.
pub const KEEP: usize = 8;

/// The remembered senders and where they are kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecentPeers {
    path: Option<PathBuf>,
    peers: Vec<String>,
}

impl RecentPeers {
    /// Read the list kept at `path` (`None`: keep nothing on disk). A
    /// missing or unreadable file is an empty list.
    pub fn load(path: Option<PathBuf>) -> Self {
        let peers = path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|text| {
                let mut peers: Vec<String> = Vec::new();
                for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    if !peers.iter().any(|p| p == line) && peers.len() < KEEP {
                        peers.push(line.to_owned());
                    }
                }
                peers
            })
            .unwrap_or_default();
        Self { path, peers }
    }

    /// Another such list kept next to this one, in file `name` (none on
    /// disk when this one is not either).
    pub fn sibling(&self, name: &str) -> Self {
        Self::load(self.path.as_ref().map(|p| p.with_file_name(name)))
    }

    /// The file the list is kept in, if any.
    pub fn path(&self) -> Option<&std::path::Path> {
        self.path.as_deref()
    }

    /// The remembered senders, newest first.
    pub fn peers(&self) -> &[String] {
        &self.peers
    }

    /// Remember `peer` as the newest and save the list. Saving is best
    /// effort: a failure leaves the list in memory.
    pub fn remember(&mut self, peer: &str) {
        self.peers.retain(|p| p != peer);
        self.peers.insert(0, peer.to_owned());
        self.peers.truncate(KEEP);
        if let Some(path) = &self.path {
            let _ = save(path, &self.peers);
        }
    }
}

fn save(path: &Path, peers: &[String]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, peers.join("\n") + "\n")?;
    std::fs::rename(tmp, path)
}

/// Where the GUI keeps its list: `%LOCALAPPDATA%\gannet\gui\recent-peers.txt`
/// on Windows, `$XDG_STATE_HOME/gannet/gui/recent-peers.txt` (default
/// `~/.local/state`) elsewhere.
pub fn default_path() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/state")))
    }?;
    Some(base.join("gannet").join("gui").join("recent-peers.txt"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_first_without_repeats_and_kept_on_disk() {
        let dir = std::env::temp_dir().join(format!("gannet-recent-{}", std::process::id()));
        let path = dir.join("sub").join("recent-peers.txt");
        let mut r = RecentPeers::load(Some(path.clone()));
        assert!(r.peers().is_empty());
        for i in 0..10 {
            r.remember(&format!("h{i}:7700"));
        }
        r.remember("h5:7700");
        assert_eq!(r.peers().len(), KEEP);
        assert_eq!(r.peers()[0], "h5:7700");
        assert_eq!(r.peers()[1], "h9:7700");
        assert_eq!(r.peers().iter().filter(|p| *p == "h5:7700").count(), 1);
        assert_eq!(RecentPeers::load(Some(path)), r);
        let _ = std::fs::remove_dir_all(dir);
        assert!(RecentPeers::load(None).peers().is_empty());
    }
}
