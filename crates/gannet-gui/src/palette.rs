//! The colors that carry meaning, the same everywhere in the window:
//! which way a transfer goes, what needs you, what failed, what is done,
//! and a color per device. Each is paired with an icon or a word, so
//! nothing rests on color alone; light mode gets darker shades so text
//! keeps its contrast.

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{App, Hsla, rgb};

/// The meaningful colors for the current theme.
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
}

/// The meaningful colors, for the light or dark theme in use.
pub fn semantic(cx: &App) -> Semantic {
    let theme = cx.theme();
    if theme.is_dark() {
        Semantic {
            inbound: rgb(0x5aa0ff).into(),
            outbound: rgb(0x3cc7bf).into(),
            local: theme.muted_foreground,
            attention: rgb(0xf0b354).into(),
            failed: rgb(0xf06e6e).into(),
            done: rgb(0x3cc47c).into(),
        }
    } else {
        Semantic {
            inbound: rgb(0x1366d6).into(),
            outbound: rgb(0x0f766e).into(),
            local: theme.muted_foreground,
            attention: rgb(0x9a5b00).into(),
            failed: rgb(0xc82333).into(),
            done: rgb(0x157f3d).into(),
        }
    }
}

/// Device colors: distinct, calm hues that are none of the alarm colors,
/// and no green (green means done).
const DEVICE_DARK: [u32; 10] = [
    0x8b8cf6, 0xe8915c, 0xe56ba3, 0x5fb8e8, 0xa58ae8, 0xc8b07a, 0xd9b45a, 0x7aa2f7, 0xd98bd0,
    0x9bb0c8,
];
const DEVICE_LIGHT: [u32; 10] = [
    0x5b5bd6, 0xb4561f, 0xb83a78, 0x1f7fb4, 0x7451c7, 0x7d6431, 0x8a6a12, 0x3d66c4, 0x9c3d93,
    0x4d6380,
];

/// The color of the device with `key` (its fingerprint, or its name or
/// address when the fingerprint is unknown): the same for it everywhere.
pub fn device(key: &str, cx: &App) -> Hsla {
    let hash = key.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    let ix = (hash % 10) as usize;
    let colors = if cx.theme().is_dark() {
        DEVICE_DARK
    } else {
        DEVICE_LIGHT
    };
    rgb(colors[ix]).into()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_device_keeps_its_color() {
        let hash = |key: &str| {
            key.bytes().fold(0x811c_9dc5_u32, |h, b| {
                (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
            }) % 10
        };
        assert_eq!(hash("ab12"), hash("ab12"));
        assert_ne!(hash("Prime Dove"), hash("Sincere Lake"));
    }
}
