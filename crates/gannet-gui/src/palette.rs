//! gannet's look: one dark theme, plain and dense, and the colors that carry
//! meaning, the same everywhere in the window: which way a transfer goes,
//! what needs you, what failed and what is done. Each is
//! paired with an icon or a word, so nothing rests on color alone.
//!
//! The accent (selection, main buttons, progress) can be chosen in Settings.
//! The colors that carry meaning stay the same with each.

use std::rc::Rc;

use gpui_kit::component::{ActiveTheme as _, Theme, ThemeMode, ThemeSet};
use gpui_kit::{App, Hsla, Rgba, Window, rgb};

/// The theme, in gpui-kit's format.
const GANNET_THEME: &str = include_str!("../assets/themes/gannet.json");

/// The accent's shades as the theme has them; another accent changes these
/// and nothing else. An alpha may follow one.
const BLUES: [&str; 8] = [
    "#1d3658", "#26466e", "#2b5080", "#2b5f9e", "#346fb6", "#3b7cc8", "#4a90e2", "#6ba6ea",
];

/// Ice's shades, in the order of [`BLUES`]. Its bright ones are paler than a
/// change of hue would make them.
const ICE: [&str; 8] = [
    "#193947", "#214b5c", "#265669", "#28667c", "#2f7890", "#5fb0ca", "#7cc6dd", "#a9dceb",
];

/// The accents offered: none is green, amber or red, which mean something.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Accent {
    /// The pale blue of the eye in gannet's icon.
    #[default]
    Ice,
    /// As the theme has it.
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

    /// Hue in degrees, and how much of the blue's saturation and lightness
    /// it has, so that white reads on each as well as on the blue. Ice has its
    /// own list, [`ICE`].
    fn tint(self) -> Option<(f32, f32, f32)> {
        match self {
            Self::Ice | Self::Blue => None,
            Self::Teal => Some((186., 0.85, 0.85)),
            Self::Violet => Some((262., 0.85, 1.05)),
            Self::Magenta => Some((308., 0.7, 0.95)),
            Self::Gray => Some((215., 0.1, 1.)),
        }
    }

    /// `blue` (a color of the theme, `#rrggbb`) in this accent.
    fn shade(self, blue: &str) -> String {
        if self == Self::Ice
            && let Some(at) = BLUES.iter().position(|b| *b == blue)
        {
            return ICE[at].to_owned();
        }
        let (Some((hue, saturation, lightness)), Ok(value)) =
            (self.tint(), u32::from_str_radix(&blue[1..], 16))
        else {
            return blue.to_owned();
        };
        let mut color = Hsla::from(rgb(value));
        color.h = hue / 360.;
        color.s *= saturation;
        color.l *= lightness;
        let c = Rgba::from(color);
        let byte = |v: f32| (v.clamp(0., 1.) * 255.).round() as u8;
        format!("#{:02x}{:02x}{:02x}", byte(c.r), byte(c.g), byte(c.b))
    }

    /// The color to show it by in Settings: that of a checked box, the
    /// theme's primary color.
    pub fn swatch(self) -> Hsla {
        let hex = self.shade("#4a90e2");
        u32::from_str_radix(&hex[1..], 16).map_or_else(|_| Hsla::default(), |v| rgb(v).into())
    }

    /// The theme in this accent.
    fn theme(self) -> String {
        BLUES.iter().fold(GANNET_THEME.to_owned(), |theme, blue| {
            theme.replace(blue, &self.shade(blue))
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
    Theme::update(cx, |theme| theme.table_active = theme.button_primary);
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
    fn an_accent_changes_the_blues_and_nothing_else() {
        assert_eq!(Accent::Blue.theme(), GANNET_THEME);
        for accent in Accent::ALL {
            assert_eq!(Accent::named(accent.name()), Some(accent));
            let theme = accent.theme();
            serde_json::from_str::<ThemeSet>(&theme).expect("still a theme");
            let changed: Vec<_> = GANNET_THEME
                .lines()
                .zip(theme.lines())
                .filter(|(was, is)| was != is)
                .map(|(was, _)| was)
                .collect();
            assert_eq!(changed.is_empty(), accent == Accent::Blue);
            for was in changed {
                assert!(BLUES.iter().any(|b| was.contains(b)), "{was}");
            }
        }
    }

    /// The relative luminance of WCAG, of `#rrggbb`.
    fn light(hex: &str) -> f32 {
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
    }

    #[test]
    fn a_checked_box_has_the_color_shown_in_settings_and_a_tick_that_reads() {
        for accent in Accent::ALL {
            let theme: serde_json::Value = serde_json::from_str(&accent.theme()).unwrap();
            let colors = &theme["themes"][0]["colors"];
            let color = |key: &str| colors[key].as_str().unwrap_or_else(|| panic!("{key}"));
            let fill = color("primary.background");
            let value = u32::from_str_radix(&fill[1..], 16).unwrap();
            assert_eq!(accent.swatch(), Hsla::from(rgb(value)), "{accent:?}");
            let tick = color("primary.foreground");
            assert_eq!(tick, "#1a1b1d");
            let contrast = (light(fill) + 0.05) / (light(tick) + 0.05);
            assert!(contrast >= 3.9, "{accent:?}: {contrast}");
        }
    }

    #[test]
    fn white_reads_on_every_accent() {
        for accent in Accent::ALL {
            // Buttons and selected rows, and the filled part of a bar.
            for blue in ["#26466e", "#2b5080", "#2b5f9e"] {
                let contrast = 1.05 / (light(&accent.shade(blue)) + 0.05);
                assert!(contrast >= 4.5, "{accent:?} {blue}: {contrast}");
            }
        }
    }
}
