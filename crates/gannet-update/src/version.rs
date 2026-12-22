//! Version numbers.

use std::fmt;

/// A released version: three numbers. Anything else, such as a version with
/// "-rc1" at its end, is not one, so it is never offered as an update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version([u32; 3]);

impl Version {
    /// `1.2.3`, or `v1.2.3` as release tags have it.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.strip_prefix('v').unwrap_or(text).split('.');
        let mut number = || {
            let part = parts.next()?;
            // `parse` alone would take "+1".
            part.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| part.parse().ok())?
        };
        let version = Self([number()?, number()?, number()?]);
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.0;
        write!(f, "{major}.{minor}.{patch}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_three_numbers_and_compare_as_such() {
        let v = |t: &str| Version::parse(t).unwrap();
        assert!(v("0.9.0") < v("0.10.0"));
        assert!(v("0.3.9") < v("v1.0.0"));
        assert_eq!(v("v0.4.0").to_string(), "0.4.0");
        for odd in [
            "",
            "v",
            "0.1",
            "0.1.2.3",
            "0.4.0-rc1",
            "0.4.x",
            "0.+4.0",
            "0..1",
            "../..",
            "vv1.2.3",
        ] {
            assert_eq!(Version::parse(odd), None, "{odd:?}");
        }
    }
}
