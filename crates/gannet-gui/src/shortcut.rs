//! The keys that paste with gannet: how they are written, and which ones can
//! be chosen.

use gpui_kit::Keystroke;

/// A combination of keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
    /// As GPUI names it: `v`, `7`, `f8`, `insert`, `space`.
    key: String,
}

impl Default for Shortcut {
    /// Ctrl+Shift+V.
    fn default() -> Self {
        Self {
            ctrl: true,
            alt: false,
            shift: true,
            win: false,
            key: "v".into(),
        }
    }
}

impl Shortcut {
    /// The combination in `keys`, pressed by someone who chooses one. `None`
    /// while only Ctrl, Alt, Shift or Win are held; an error says why it
    /// can't be had.
    pub fn pressed(keys: &Keystroke) -> Option<Result<Self, String>> {
        const HELD: [&str; 7] = [
            "control", "ctrl", "alt", "shift", "platform", "win", "function",
        ];
        if HELD.contains(&keys.key.as_str()) {
            return None;
        }
        let m = &keys.modifiers;
        let chosen = Self {
            ctrl: m.control,
            alt: m.alt,
            shift: m.shift,
            win: m.platform,
            key: keys.key.clone(),
        };
        // AltGr is Ctrl+Alt to Windows, and types a character with some keys.
        let typed = (keys.key_char.as_deref())
            .filter(|c| m.control && m.alt && !c.chars().any(char::is_control) && *c != " ");
        if let Some(typed) = typed {
            return Some(Err(format!("These keys type {typed} on this keyboard.")));
        }
        Some(chosen.checked())
    }

    /// `self`, if it can be a shortcut.
    fn checked(self) -> Result<Self, String> {
        // With one, it would be a key that file managers use, such as Ctrl+V.
        let held = [self.ctrl, self.alt, self.shift, self.win];
        if held.into_iter().filter(|h| *h).count() < 2 {
            return Err("Hold at least two of Ctrl, Alt, Shift and Win with a key.".into());
        }
        let ctrl_shift = self.ctrl && self.shift && !self.alt && !self.win;
        if ctrl_shift && matches!(self.key.as_str(), "c" | "e" | "n") {
            return Err(format!("Explorer uses {self} itself."));
        }
        if self.code().is_none() {
            return Err("Use a letter, F1 to F11, Insert, Space, or a digit without Shift.".into());
        }
        Ok(self)
    }

    /// Windows' number for the key.
    pub fn code(&self) -> Option<u16> {
        match self.key.as_bytes() {
            [c @ (b'a'..=b'z' | b'0'..=b'9')] => Some(u16::from(c.to_ascii_uppercase())),
            b"space" => Some(0x20),
            b"insert" => Some(0x2d),
            // Windows keeps F12 for debuggers.
            [b'f', digits @ ..] => match std::str::from_utf8(digits).ok()?.parse().ok()? {
                n @ 1..=11 => Some(0x6f + n),
                _ => None,
            },
            _ => None,
        }
    }

    /// What Windows needs to know to wait for it.
    #[cfg(windows)]
    pub fn keys(&self) -> gannet_sys::paste_key::Keys {
        gannet_sys::paste_key::Keys {
            ctrl: self.ctrl,
            alt: self.alt,
            shift: self.shift,
            win: self.win,
            // Only made with a key that has one.
            key: self.code().unwrap_or_default(),
        }
    }

    /// Read what [`Display`](std::fmt::Display) wrote.
    pub fn parse(text: &str) -> Option<Self> {
        let mut read = Self {
            ctrl: false,
            alt: false,
            shift: false,
            win: false,
            key: String::new(),
        };
        let mut parts = text.trim().split('+').peekable();
        while let Some(part) = parts.next() {
            let part = part.trim().to_ascii_lowercase();
            match part.as_str() {
                _ if parts.peek().is_none() => read.key = part,
                "ctrl" => read.ctrl = true,
                "alt" => read.alt = true,
                "shift" => read.shift = true,
                "win" => read.win = true,
                _ => return None,
            }
        }
        read.checked().ok()
    }
}

/// `Ctrl+Shift+V`.
impl std::fmt::Display for Shortcut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (held, name) in [
            (self.win, "Win"),
            (self.ctrl, "Ctrl"),
            (self.alt, "Alt"),
            (self.shift, "Shift"),
        ] {
            if held {
                write!(f, "{name}+")?;
            }
        }
        let mut key = self.key.chars();
        match key.next() {
            Some(first) => write!(f, "{}{}", first.to_ascii_uppercase(), key.as_str()),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(keys: &'static str) -> Option<Result<String, String>> {
        let keys = Keystroke::parse(keys).unwrap();
        Shortcut::pressed(&keys).map(|r| r.map(|s| s.to_string()))
    }

    #[test]
    fn combinations_are_written_as_on_the_keys_and_read_again() {
        for (keys, text, code) in [
            ("ctrl-shift-v", "Ctrl+Shift+V", 0x56),
            ("ctrl-alt-7", "Ctrl+Alt+7", 0x37),
            ("ctrl-shift-f11", "Ctrl+Shift+F11", 0x7a),
            ("alt-shift-insert", "Alt+Shift+Insert", 0x2d),
            ("ctrl-alt-space", "Ctrl+Alt+Space", 0x20),
        ] {
            assert_eq!(press(keys), Some(Ok(text.to_owned())));
            let read = Shortcut::parse(text).unwrap();
            assert_eq!(read.to_string(), text);
            assert_eq!(read.code(), Some(code), "{text}");
        }
        assert_eq!(Shortcut::default().to_string(), "Ctrl+Shift+V");
        assert_eq!(Shortcut::parse("Ctrl+Shift+V"), Some(Shortcut::default()));
    }

    #[test]
    fn keys_that_do_something_else_are_refused() {
        // Ctrl+V stays the usual paste.
        for keys in ["ctrl-v", "v", "f5", "alt-f4", "shift-insert"] {
            let why = press(keys).unwrap().unwrap_err();
            assert!(why.contains("at least two"), "{keys}: {why}");
        }
        for keys in ["ctrl-shift-f12", "ctrl-shift-tab", "ctrl-shift-delete"] {
            let why = press(keys).unwrap().unwrap_err();
            assert!(why.contains("Use a letter"), "{keys}: {why}");
        }
        for text in [
            "",
            "V",
            "Ctrl+V",
            "Ctrl+Hyper+V",
            "Ctrl+Shift+",
            "Ctrl+Shift",
        ] {
            assert_eq!(Shortcut::parse(text), None, "{text:?}");
        }
        // It makes a new folder.
        let why = press("ctrl-shift-n").unwrap().unwrap_err();
        assert_eq!(why, "Explorer uses Ctrl+Shift+N itself.");
        // AltGr+E on a German keyboard.
        let mut euro = Keystroke::parse("ctrl-alt-e").unwrap();
        euro.key_char = Some("€".into());
        let why = Shortcut::pressed(&euro).unwrap().unwrap_err();
        assert!(why.contains('€'), "{why}");
    }

    #[test]
    fn holding_ctrl_alone_is_no_choice_yet() {
        let mut held = Keystroke::parse("a").unwrap();
        held.key = "control".into();
        assert_eq!(Shortcut::pressed(&held), None);
    }
}
