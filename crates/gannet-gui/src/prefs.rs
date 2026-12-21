//! The window's own preferences, kept on this PC next to the recent
//! senders: light or dark, and where the window was. A missing or broken
//! file only means the defaults.
//!
//! The file is a few `key = value` lines:
//!
//! ```text
//! theme = system
//! window = 120 80 1100 700
//! maximized = false
//! ```

use std::path::{Path, PathBuf};

use gpui_kit::component::{Theme, ThemeMode, ThemeRegistry};
use gpui_kit::{App, Bounds, Global, Pixels, Window, point, px, size};

/// The window's size when nothing is remembered.
pub const DEFAULT_SIZE: (f32, f32) = (1100., 700.);
/// The smallest window at which every sheet still shows its main action.
pub const MIN_SIZE: (f32, f32) = (820., 480.);

/// Light or dark.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ThemeChoice {
    /// Follow the system's setting, also when it changes.
    #[default]
    System,
    /// Always light.
    Light,
    /// Always dark.
    Dark,
}

impl ThemeChoice {
    /// In the order the Settings sheet offers them.
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    /// The word in the file.
    fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    /// The word in the Settings sheet.
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "Same as the system",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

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
    /// Light or dark.
    pub theme: ThemeChoice,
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
    /// The options new drafts start with (Save as default).
    pub defaults: Option<crate::copy_form::Defaults>,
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
                "theme" => {
                    if let Some(t) = ThemeChoice::ALL.into_iter().find(|t| t.key() == value) {
                        prefs.theme = t;
                    }
                }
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
                "defaults" => prefs.defaults = serde_json::from_str(value).ok(),
                _ => {}
            }
        }
        prefs
    }

    fn text(&self) -> String {
        let mut text = format!("theme = {}\n", self.theme.key());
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
        if let Some(d) = self
            .defaults
            .as_ref()
            .and_then(|d| serde_json::to_string(d).ok())
        {
            text += &format!("defaults = {d}\n");
        }
        text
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

/// gannet's own light and dark themes (stepped cool greys and one accent,
/// Pelagic Cobalt), in gpui-kit's theme format.
const GANNET_THEME: &str = include_str!("../assets/themes/gannet.json");

/// Make gannet's themes the light and dark themes [`apply_theme`] switches
/// between. Safe to call more than once.
fn install_gannet_theme(cx: &mut App) {
    if !cx.has_global::<ThemeRegistry>() || !cx.has_global::<Theme>() {
        return;
    }
    let registry = ThemeRegistry::global_mut(cx);
    if let Err(e) = registry.load_themes_from_str(GANNET_THEME) {
        eprintln!("gannet theme not loaded: {e}");
        return;
    }
    let light = registry.themes().get("gannet Light").cloned();
    let dark = registry.themes().get("gannet Dark").cloned();
    if let (Some(light), Some(dark)) = (light, dark) {
        let theme = Theme::global_mut(cx);
        theme.light_theme = light;
        theme.dark_theme = dark;
    }
}

/// Light or dark as `choice` says; for the system's choice, as the window
/// shows it now.
pub fn apply_theme(choice: ThemeChoice, window: &mut Window, cx: &mut App) {
    install_gannet_theme(cx);
    match choice {
        ThemeChoice::System => Theme::sync_system_appearance(Some(window), cx),
        ThemeChoice::Light => Theme::change(ThemeMode::Light, Some(window), cx),
        ThemeChoice::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
    }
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
            theme: ThemeChoice::Dark,
            window: Some(WindowPlace {
                x: 120.,
                y: -8.,
                width: 1300.,
                height: 760.,
            }),
            maximized: true,
            agent_service: Some("gannet-agent".into()),
            cleared_before: Some(1_797_000_000),
            defaults: Some(crate::copy_form::Defaults {
                verify: true,
                exclude: "*.tmp".into(),
                ..Default::default()
            }),
        };
        assert_eq!(Prefs::parse(&prefs.text()), prefs);
        let console = Prefs {
            agent_service: Some(String::new()),
            ..Prefs::default()
        };
        assert_eq!(Prefs::parse(&console.text()), console);
        let odd = Prefs::parse("theme = purple\nwindow = 1 2 x 4\nzoom = 2\n");
        assert_eq!(odd, Prefs::default());
        let dir = std::env::temp_dir().join(format!("gannet-prefs-{}", std::process::id()));
        let path = dir.join("gui").join("prefs.txt");
        let mut on_disk = Prefs::load(Some(path.clone()));
        assert_eq!(on_disk.theme, ThemeChoice::System);
        on_disk.theme = ThemeChoice::Light;
        on_disk.save();
        assert_eq!(Prefs::load(Some(path)).theme, ThemeChoice::Light);
        let _ = std::fs::remove_dir_all(dir);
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
