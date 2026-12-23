//! Target folders the user marked with a star, kept in a small text file of
//! the GUI's own (one path per line, in the order they were added).

use std::io::ErrorKind;
use std::path::PathBuf;

use gpui_kit::{App, Global};

/// The favorite folders and where they are kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Favorites {
    path: Option<PathBuf>,
    places: Vec<String>,
}

impl Global for Favorites {}

/// The favorites (none when none were set up).
pub fn current(cx: &App) -> &Favorites {
    static NONE: Favorites = Favorites {
        path: None,
        places: Vec::new(),
    };
    cx.try_global().unwrap_or(&NONE)
}

/// Give `place` a star, or take it away, wherever the favorites show.
pub fn toggle(cx: &mut App, place: &str) -> Result<(), String> {
    (cx.default_global::<Favorites>().toggle(place))
        .map_err(|e| format!("Couldn't save the favorites: {e}"))
}

impl Favorites {
    /// Read the list kept at `path` (`None`: keep nothing on disk). A list
    /// that is there but can't be read is left alone: changes then last as
    /// long as the window.
    pub fn load(path: Option<PathBuf>) -> Self {
        let Some(file) = &path else {
            return Self::default();
        };
        let text = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
            Err(_) => return Self::default(),
        };
        let mut all = Self {
            path,
            places: Vec::new(),
        };
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if !all.contains(line) {
                all.places.push(line.to_owned());
            }
        }
        all
    }

    /// The folders, in the order they were added.
    pub fn places(&self) -> &[String] {
        &self.places
    }

    /// Whether `place` is one, however it is written.
    pub fn contains(&self, place: &str) -> bool {
        self.places.iter().any(|p| same_place(p, place))
    }

    /// Add `place`, or remove it if it is one, and save the list. On an
    /// error the change holds only until the window closes.
    pub fn toggle(&mut self, place: &str) -> std::io::Result<()> {
        if self.contains(place) {
            self.places.retain(|p| !same_place(p, place));
        } else {
            self.places.push(place.trim().to_owned());
        }
        self.save()
    }

    fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut text = self.places.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(tmp, path)
    }
}

/// Whether two paths name the same folder: a separator at the end does not
/// matter, nor, on Windows, upper case and the kind of separator.
pub fn same_place(a: &str, b: &str) -> bool {
    let key = |p: &str| {
        let p = p.trim();
        if cfg!(windows) {
            let p = p.replace('/', "\\").to_lowercase();
            p.trim_end_matches('\\').to_owned()
        } else {
            p.trim_end_matches('/').to_owned()
        }
    };
    key(a) == key(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stars_are_kept_on_disk_in_their_order() {
        let dir = std::env::temp_dir().join(format!("gannet-favorites-{}", std::process::id()));
        let path = dir.join("sub").join("favorites.txt");
        let mut f = Favorites::load(Some(path.clone()));
        assert!(f.places().is_empty());
        for place in ["/mnt/b", "/mnt/a", "/mnt/c"] {
            f.toggle(place).unwrap();
        }
        assert!(f.contains("/mnt/a/"));
        assert_eq!(Favorites::load(Some(path.clone())), f);
        f.toggle("/mnt/a/").unwrap();
        assert_eq!(f.places(), ["/mnt/b", "/mnt/c"]);
        assert_eq!(Favorites::load(Some(path.clone())), f);

        // A list that can't be read is not written over.
        std::fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
        let mut f = Favorites::load(Some(path.clone()));
        f.toggle("/mnt/d").unwrap();
        assert_eq!(f.places(), ["/mnt/d"]);
        assert_eq!(std::fs::read(&path).unwrap(), [0xff, 0xfe, 0x00]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_folder_is_the_same_however_it_is_written() {
        assert!(same_place("/mnt/a", "/mnt/a/"));
        assert!(!same_place("/mnt/a", "/mnt/ab"));
        assert_eq!(same_place(r"Y:\Exchange", "y:/exchange/"), cfg!(windows));
        assert_eq!(same_place("/mnt/A", "/mnt/a"), cfg!(windows));
    }
}
