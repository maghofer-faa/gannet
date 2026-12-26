//! The window's own preferences, kept on this PC next to the recent
//! senders: where the window was, and the like. A missing or broken file
//! only means the defaults.
//!
//! The file is a few `key = value` lines:
//!
//! ```text
//! window = 120 80 1100 700
//! maximized = false
//! ```

use std::path::{Path, PathBuf};

use gannet_update::Version;
use gpui_kit::{App, Bounds, Global, Pixels, point, px, size};

use crate::shortcut::Shortcut;

/// The window's size when nothing is remembered.
pub const DEFAULT_SIZE: (f32, f32) = (1100., 700.);
/// The smallest window at which every sheet still shows its main action.
pub const MIN_SIZE: (f32, f32) = (820., 480.);

/// Deleted transfers remembered: more than the agent lists.
const REMOVED_KEPT: usize = 500;

/// Where the window was, in screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowPlace {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width.
    pub width: f32,
    /// Height.
    pub height: f32,
}

/// The preferences and where they are kept.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Prefs {
    path: Option<PathBuf>,
    /// Where the window was when it last moved (its restored size when it
    /// was maximized).
    pub window: Option<WindowPlace>,
    /// The window was maximized.
    pub maximized: bool,
    /// How this PC's agent ran when the window last saw it: its Windows
    /// service name, `""` for a console agent, `None` before it answered.
    /// Says how to start it again when it does not answer.
    pub agent_service: Option<String>,
    /// Clear finished was pressed at this time (Unix seconds): finished
    /// copies that ended before it are left out of the list.
    pub cleared_before: Option<u64>,
    /// Transfers that were deleted from the list one by one or with Clear
    /// all, by what tells them apart (no spaces), the latest last. The
    /// agent still has them.
    pub removed: Vec<String>,
    /// The accent color chosen in Settings.
    pub accent: crate::palette::Accent,
    /// The speed graph moves in steps, which takes less of a slow PC.
    pub no_smooth_graph: bool,
    /// The options new drafts start with (Save as default).
    pub defaults: Option<crate::copy_form::Defaults>,
    /// Not to look for new versions by itself.
    pub no_update_check: bool,
    /// When it last found out which version is the newest (Unix seconds),
    /// and which one that was.
    pub update_checked: Option<(u64, Version)>,
    /// The newer version whose notice was closed.
    pub update_dismissed: Option<Version>,
    /// The version whose installation began, until a window has said how it
    /// went.
    pub update_begun: Option<Version>,
    /// The folder files were last added from.
    pub browse_from: Option<String>,
    /// The folder a target was last picked in.
    pub browse_to: Option<String>,
    /// The folder a checksum list was last picked in.
    pub browse_lists: Option<String>,
    /// The keys that paste with gannet, if they were changed.
    pub paste_keys: Option<Shortcut>,
    /// Firewalls not to mention again ([`gannet_sys::firewall::Closed::key`]):
    /// opened, as far as can be known, or left to the user.
    pub firewall_done: Vec<String>,
}

impl Global for Prefs {}

impl Prefs {
    /// Read the preferences kept at `path` (`None`: keep nothing on disk).
    pub fn load(path: Option<PathBuf>) -> Self {
        let text = path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default();
        Self {
            path,
            ..Self::parse(&text)
        }
    }

    fn parse(text: &str) -> Self {
        let mut prefs = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "window" => {
                    let n: Vec<f32> = value
                        .split_whitespace()
                        .filter_map(|v| v.parse().ok())
                        .filter(|v: &f32| v.is_finite())
                        .collect();
                    if let [x, y, width, height] = n[..] {
                        prefs.window = Some(WindowPlace {
                            x,
                            y,
                            width,
                            height,
                        });
                    }
                }
                "maximized" => prefs.maximized = value == "true",
                "agent_service" => prefs.agent_service = Some(value.to_owned()),
                "cleared_before" => prefs.cleared_before = value.parse().ok(),
                "removed" => {
                    prefs.removed = value.split_whitespace().map(str::to_owned).collect();
                }
                "accent" => {
                    prefs.accent = crate::palette::Accent::named(value).unwrap_or_default();
                }
                "smooth_graph" => prefs.no_smooth_graph = value == "false",
                "defaults" => prefs.defaults = serde_json::from_str(value).ok(),
                "check_updates" => prefs.no_update_check = value == "false",
                "update_checked" => {
                    prefs.update_checked = value
                        .split_once(' ')
                        .and_then(|(at, v)| Some((at.parse().ok()?, Version::parse(v)?)));
                }
                "update_dismissed" => prefs.update_dismissed = Version::parse(value),
                "update_begun" => prefs.update_begun = Version::parse(value),
                "browse_from" => prefs.browse_from = Some(value.to_owned()),
                "browse_to" => prefs.browse_to = Some(value.to_owned()),
                "browse_lists" => prefs.browse_lists = Some(value.to_owned()),
                "paste_keys" => prefs.paste_keys = Shortcut::parse(value),
                "firewall_done" => {
                    prefs.firewall_done = value.split_whitespace().map(str::to_owned).collect();
                }
                _ => {}
            }
        }
        prefs
    }

    fn text(&self) -> String {
        let mut text = String::new();
        if let Some(w) = self.window {
            text += &format!(
                "window = {} {} {} {}\nmaximized = {}\n",
                w.x.round(),
                w.y.round(),
                w.width.round(),
                w.height.round(),
                self.maximized
            );
        }
        if let Some(service) = &self.agent_service {
            text += &format!("agent_service = {service}\n");
        }
        if let Some(at) = self.cleared_before {
            text += &format!("cleared_before = {at}\n");
        }
        if !self.removed.is_empty() {
            text += &format!("removed = {}\n", self.removed.join(" "));
        }
        if self.accent != Default::default() {
            text += &format!("accent = {}\n", self.accent.name());
        }
        if self.no_smooth_graph {
            text += "smooth_graph = false\n";
        }
        if let Some(d) = self
            .defaults
            .as_ref()
            .and_then(|d| serde_json::to_string(d).ok())
        {
            text += &format!("defaults = {d}\n");
        }
        if self.no_update_check {
            text += "check_updates = false\n";
        }
        if let Some((at, version)) = self.update_checked {
            text += &format!("update_checked = {at} {version}\n");
        }
        if let Some(version) = self.update_dismissed {
            text += &format!("update_dismissed = {version}\n");
        }
        if let Some(version) = self.update_begun {
            text += &format!("update_begun = {version}\n");
        }
        if let Some(keys) = &self.paste_keys {
            text += &format!("paste_keys = {keys}\n");
        }
        if !self.firewall_done.is_empty() {
            text += &format!("firewall_done = {}\n", self.firewall_done.join(" "));
        }
        for (key, folder) in [
            ("browse_from", &self.browse_from),
            ("browse_to", &self.browse_to),
            ("browse_lists", &self.browse_lists),
        ] {
            // One with a line break in its name can't be kept.
            if let Some(folder) = folder.as_ref().filter(|f| !f.contains('\n')) {
                text += &format!("{key} = {folder}\n");
            }
        }
        text
    }

    /// Leave these transfers out of the list from now on.
    pub fn remove_rows(&mut self, keys: &[String]) {
        self.removed.retain(|k| !keys.contains(k));
        self.removed.extend_from_slice(keys);
        let old = self.removed.len().saturating_sub(REMOVED_KEPT);
        self.removed.drain(..old);
    }

    /// Keep the preferences on disk; best effort.
    pub fn save(&self) {
        if let Some(path) = &self.path {
            let _ = write(path, &self.text());
        }
    }

    /// Where to open the window: where it was, at least the smallest size,
    /// if that is still on one of `screens`; else `None` (centered at the
    /// default size).
    pub fn restored_bounds(&self, screens: &[Bounds<Pixels>]) -> Option<Bounds<Pixels>> {
        let w = self.window?;
        let bounds = Bounds::new(
            point(px(w.x), px(w.y)),
            size(px(w.width.max(MIN_SIZE.0)), px(w.height.max(MIN_SIZE.1))),
        );
        // A window whose title bar is on no screen (a screen gone, a
        // resolution change) could not be moved back.
        let title = Bounds::new(bounds.origin, size(bounds.size.width, px(32.)));
        screens
            .iter()
            .any(|s| s.intersects(&title))
            .then_some(bounds)
    }
}

fn write(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(tmp, path)
}

/// Where the GUI keeps them: `prefs.txt` next to the recent senders.
pub fn default_path() -> Option<PathBuf> {
    crate::recent::default_path().map(|p| p.with_file_name("prefs.txt"))
}

/// The preferences, or the defaults when none were set up (tests).
pub fn current(cx: &App) -> Prefs {
    cx.try_global::<Prefs>().cloned().unwrap_or_default()
}

/// Change the preferences and keep them.
pub fn update(cx: &mut App, f: impl FnOnce(&mut Prefs)) {
    let prefs = cx.default_global::<Prefs>();
    f(prefs);
    prefs.save();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_round_trip_and_ignore_what_they_do_not_know() {
        let prefs = Prefs {
            path: None,
            window: Some(WindowPlace {
                x: 120.,
                y: -8.,
                width: 1300.,
                height: 760.,
            }),
            maximized: true,
            agent_service: Some("gannet-agent".into()),
            cleared_before: Some(1_797_000_000),
            removed: vec!["j1797000000-00ff".into(), "sabc".into()],
            accent: crate::palette::Accent::Violet,
            no_smooth_graph: true,
            defaults: Some(crate::copy_form::Defaults {
                verify: true,
                exclude: "*.tmp".into(),
                ..Default::default()
            }),
            no_update_check: true,
            update_checked: Version::parse("0.4.0").map(|v| (1_797_000_000, v)),
            update_dismissed: Version::parse("0.4.0"),
            update_begun: Version::parse("0.5.0"),
            browse_from: Some("/mnt/scans = new".into()),
            browse_to: Some(r"\\nas\archive".into()),
            browse_lists: Some(r"D:\lists".into()),
            paste_keys: Shortcut::parse("Ctrl+Alt+F8"),
            firewall_done: vec!["ufw:7700".into(), "firewalld:7700:home".into()],
        };
        assert_eq!(Prefs::parse(&prefs.text()), prefs);
        let console = Prefs {
            agent_service: Some(String::new()),
            ..Prefs::default()
        };
        assert_eq!(Prefs::parse(&console.text()), console);
        let odd = Prefs::parse("theme = light\naccent = red\nwindow = 1 2 x 4\nzoom = 2\n");
        assert_eq!(odd, Prefs::default());
        let dir = std::env::temp_dir().join(format!("gannet-prefs-{}", std::process::id()));
        let path = dir.join("gui").join("prefs.txt");
        let mut on_disk = Prefs::load(Some(path.clone()));
        assert_eq!(on_disk.cleared_before, None);
        on_disk.cleared_before = Some(1);
        on_disk.save();
        assert_eq!(Prefs::load(Some(path)).cleared_before, Some(1));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_accent_chosen_is_kept_and_ice_is_the_default() {
        use crate::palette::Accent;
        assert_eq!(Prefs::parse("accent = teal\n").accent, Accent::Teal);
        assert_eq!(Prefs::parse("maximized = true\n").accent, Accent::Ice);
        let blue = Prefs {
            accent: Accent::Blue,
            ..Prefs::default()
        };
        assert_eq!(blue.text(), "accent = blue\n");
        assert_eq!(Prefs::parse(&blue.text()), blue);
    }

    #[test]
    fn a_window_comes_back_only_onto_a_screen() {
        let screen = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)));
        let mut prefs = Prefs {
            window: Some(WindowPlace {
                x: 100.,
                y: 50.,
                width: 600.,
                height: 300.,
            }),
            ..Prefs::default()
        };
        let b = prefs.restored_bounds(&[screen]).unwrap();
        assert_eq!(b.origin, point(px(100.), px(50.)));
        assert_eq!(
            b.size,
            size(px(MIN_SIZE.0), px(MIN_SIZE.1)),
            "never below the minimum"
        );
        // On a second screen that is gone now.
        prefs.window.as_mut().unwrap().x = 2500.;
        assert_eq!(prefs.restored_bounds(&[screen]), None);
        assert_eq!(Prefs::default().restored_bounds(&[screen]), None);
    }
}
