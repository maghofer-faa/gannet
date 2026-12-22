//! gannet's look: one dark theme, plain and dense, and the colors that carry
//! meaning, the same everywhere in the window: which way a transfer goes,
//! what needs you, what failed, what is done, and a color per device. Each is
//! paired with an icon or a word, so nothing rests on color alone.

use std::rc::Rc;

use gpui_kit::component::{ActiveTheme as _, Theme, ThemeMode, ThemeSet};
use gpui_kit::{App, Hsla, Window, rgb};

/// The theme, in gpui-kit's format.
const GANNET_THEME: &str = include_str!("../assets/themes/gannet.json");

/// Show the window in gannet's theme, whatever the system uses. Safe to call
/// more than once.
pub fn apply(window: &mut Window, cx: &mut App) {
    if !cx.has_global::<Theme>() {
        return;
    }
    // Not through the library's registry: it would load the theme once more
    // later, over the color set below.
    match serde_json::from_str::<ThemeSet>(GANNET_THEME) {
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
        track: rgb(0x1a1b1d).into(),
        idle: rgb(0x4b4d52).into(),
    }
}
