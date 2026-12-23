//! gannet's look: one dark theme, plain and dense, and the colors that carry
//! meaning, the same everywhere in the window: which way a transfer goes,
//! what needs you, what failed and what is done. Each is
//! paired with an icon or a word, so nothing rests on color alone.
//!
//! The accent can be chosen in Settings. Everything filled with it has the
//! same color, with white on it: what is selected or checked, the main
//! buttons, progress. The colors that carry meaning stay the same with each.

use std::rc::Rc;

use gpui_kit::component::{ActiveTheme as _, Theme, ThemeMode, ThemeSet};
use gpui_kit::{App, Hsla, Window, rgb};

/// The theme, in gpui-kit's format.
const GANNET_THEME: &str = include_str!("../assets/themes/gannet.json");

/// An accent's shades, as `#rrggbb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shades {
    /// The accent itself: all that is filled with it, and lines and marks.
    fill: &'static str,
    /// A button under the pointer.
    hover: &'static str,
    /// A button held down.
    pressed: &'static str,
    /// Text on the window, for which the accent is too dark.
    text: &'static str,
}

impl Shades {
    const fn new(
        fill: &'static str,
        hover: &'static str,
        pressed: &'static str,
        text: &'static str,
    ) -> Self {
        Self {
            fill,
            hover,
            pressed,
            text,
        }
    }

    fn all(self) -> [&'static str; 4] {
        [self.fill, self.hover, self.pressed, self.text]
    }
}

/// The accents offered: none is green, amber or red, which mean something.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Accent {
    /// The pale blue of gannet's icon, deep enough for white text. The theme
    /// has its shades.
    #[default]
    Ice,
    /// Blue.
    Blue,
    /// Between blue and green.
    Teal,
    /// Violet.
    Violet,
    /// Magenta.
    Magenta,
    /// No color.
    Gray,
}

impl Accent {
    /// All, as Settings lists them.
    pub const ALL: [Self; 6] = [
        Self::Ice,
        Self::Blue,
        Self::Teal,
        Self::Violet,
        Self::Magenta,
        Self::Gray,
    ];

    /// Its name in the preferences file.
    pub fn name(self) -> &'static str {
        match self {
            Self::Ice => "ice",
            Self::Blue => "blue",
            Self::Teal => "teal",
            Self::Violet => "violet",
            Self::Magenta => "magenta",
            Self::Gray => "gray",
        }
    }

    /// Its name in the window.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ice => "Ice",
            Self::Blue => "Blue",
            Self::Teal => "Teal",
            Self::Violet => "Violet",
            Self::Magenta => "Magenta",
            Self::Gray => "Gray",
        }
    }

    /// The one called `name` in the preferences file.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.name() == name)
    }

    fn shades(self) -> Shades {
        match self {
            Self::Ice => Shades::new("#3a7c9d", "#367291", "#316883", "#7cc6dd"),
            Self::Blue => Shades::new("#2275d7", "#1f6bc6", "#1c61b3", "#5395e3"),
            Self::Teal => Shades::new("#21818c", "#1e7681", "#1b6b75", "#31bece"),
            Self::Violet => Shades::new("#8a5cd7", "#804fd4", "#7641d0", "#a481e0"),
            Self::Magenta => Shades::new("#c13faf", "#b239a1", "#a13492", "#d070c3"),
            Self::Gray => Shades::new("#6f7681", "#666c77", "#5d626c", "#8e959e"),
        }
    }

    /// The accent itself, to show it by in Settings.
    pub fn swatch(self) -> Hsla {
        let value = u32::from_str_radix(&self.shades().fill[1..], 16);
        value.map_or_else(|_| Hsla::default(), |v| rgb(v).into())
    }

    /// The theme in this accent.
    fn theme(self) -> String {
        let (from, to) = (Self::Ice.shades().all(), self.shades().all());
        (from.iter().zip(to)).fold(GANNET_THEME.to_owned(), |theme, (from, to)| {
            theme.replace(from, to)
        })
    }
}

/// Show the window in gannet's theme, whatever the system uses, with the
/// accent chosen in Settings. Safe to call more than once.
pub fn apply(window: &mut Window, cx: &mut App) {
    if !cx.has_global::<Theme>() {
        return;
    }
    // Not through the library's registry: it would load the theme once more
    // later, over the color set below.
    match serde_json::from_str::<ThemeSet>(&crate::prefs::current(cx).accent.theme()) {
        Ok(set) => {
            if let Some(dark) = set.themes.into_iter().next() {
                Theme::global_mut(cx).dark_theme = Rc::new(dark);
            }
        }
        Err(e) => eprintln!("gannet theme not loaded: {e}"),
    }
    Theme::change(ThemeMode::Dark, Some(window), cx);
    // The library washes a selected row's color out; here it is plain.
    Theme::update(cx, |theme| {
        theme.table_active = theme.primary;
        theme.list_active = theme.primary;
    });
}

/// The meaningful colors.
#[derive(Debug, Clone, Copy)]
pub struct Semantic {
    /// Coming to this PC.
    pub inbound: Hsla,
    /// Going from this PC to another.
    pub outbound: Hsla,
    /// On this PC only.
    pub local: Hsla,
    /// Waiting for you.
    pub attention: Hsla,
    /// Failed.
    pub failed: Hsla,
    /// Done (the mark only).
    pub done: Hsla,
    /// The bar of files that arrived and are read back.
    pub reading_back: Hsla,
    /// The empty part of a bar or graph.
    pub track: Hsla,
    /// A bar that stands still.
    pub idle: Hsla,
}

/// The meaningful colors.
pub fn semantic(cx: &App) -> Semantic {
    Semantic {
        inbound: rgb(0x5a9ee8).into(),
        outbound: rgb(0x45b3ac).into(),
        local: cx.theme().muted_foreground,
        attention: rgb(0xe0a84a).into(),
        failed: rgb(0xe06c6c).into(),
        done: rgb(0x5cb87a).into(),
        reading_back: rgb(0x2e6b44).into(),
        track: rgb(0x1a1b1d).into(),
        idle: rgb(0x4b4d52).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_accent_changes_its_shades_and_nothing_else() {
        let ice = Accent::Ice.shades().all();
        assert_eq!(Accent::Ice.theme(), GANNET_THEME);
        for accent in Accent::ALL {
            assert_eq!(Accent::named(accent.name()), Some(accent));
            let theme = accent.theme();
            serde_json::from_str::<ThemeSet>(&theme).expect("still a theme");
            for (was, is) in GANNET_THEME.lines().zip(theme.lines()) {
                let has_one = ice.iter().any(|shade| was.contains(shade));
                assert_eq!(was != is, has_one && accent != Accent::Ice, "{was}");
            }
        }
    }

    #[test]
    fn everything_filled_with_the_accent_has_the_same_color() {
        for accent in Accent::ALL {
            let theme: serde_json::Value = serde_json::from_str(&accent.theme()).unwrap();
            let color = |key: &str| theme["themes"][0]["colors"][key].as_str().unwrap();
            let fill = accent.shades().fill;
            for key in [
                "primary.background",
                "button.primary.background",
                "table.active.background",
                "list.active.background",
                "progress.bar.background",
            ] {
                assert_eq!(color(key), fill, "{accent:?} {key}");
            }
            for key in ["primary.foreground", "button.primary.foreground"] {
                assert_eq!(color(key), "#ffffff", "{accent:?} {key}");
            }
            let value = u32::from_str_radix(&fill[1..], 16).unwrap();
            assert_eq!(accent.swatch(), Hsla::from(rgb(value)), "{accent:?}");
        }
    }

    #[test]
    fn text_reads_on_every_accent_and_in_it() {
        // The relative luminance and contrast of WCAG.
        let light = |hex: &str| {
            let v = u32::from_str_radix(&hex[1..], 16).unwrap();
            let part = |shift: u32| {
                let c = ((v >> shift) & 0xff) as f32 / 255.;
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * part(16) + 0.7152 * part(8) + 0.0722 * part(0)
        };
        let theme: serde_json::Value = serde_json::from_str(GANNET_THEME).unwrap();
        let window = light(theme["themes"][0]["colors"]["background"].as_str().unwrap());
        for accent in Accent::ALL {
            let shades = accent.shades();
            for fill in [shades.fill, shades.hover, shades.pressed] {
                let contrast = 1.05 / (light(fill) + 0.05);
                assert!(contrast >= 4.5, "white on {accent:?} {fill}: {contrast}");
            }
            let contrast = (light(shades.text) + 0.05) / (window + 0.05);
            assert!(contrast >= 4.5, "{accent:?} on the window: {contrast}");
        }
    }
}
