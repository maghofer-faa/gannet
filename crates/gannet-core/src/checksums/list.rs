//! Plain checksum lists, one file per line, as `xxhsum`, `md5sum`,
//! `sha1sum` and `sha256sum` write and check them:
//!
//! ```text
//! 06b05ab6733a618578af5f94892f3950  reel_1/f_0001.dpx
//! ```
//!
//! [`Entry::write`] writes that form. [`parse`] reads it and the form with
//! the algorithm in front (`--tag`), whatever kind of hash it holds.

use std::collections::HashMap;
use std::fmt;
use std::io;

use super::{HashKind, rel_path, unhex};
use crate::hash::Digest;

/// The extension of the lists gannet writes.
pub const EXTENSION: &str = "xxh128";

/// The largest list that is read: far more than a million files.
pub const MAX_SIZE: u64 = 512 * 1024 * 1024;

/// Write the line of the file at `path` (`/`-separated, relative to the
/// list's folder), as `xxh128sum` does.
pub fn write_line(out: &mut impl io::Write, path: &str, hash: &Digest) -> io::Result<()> {
    let hash = super::hex(&hash.0);
    if path.contains(['\\', '\n', '\r']) {
        let path = path
            .replace('\\', r"\\")
            .replace('\n', r"\n")
            .replace('\r', r"\r");
        writeln!(out, "\\{hash}  {path}")
    } else {
        writeln!(out, "{hash}  {path}")
    }
}

/// A hash a file should have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    /// The kinds it can be: two of them have the same length, and a list
    /// does not always say which it holds. None: gannet can't compute it.
    pub kinds: Vec<HashKind>,
    /// The hash.
    pub value: Vec<u8>,
}

/// A file a list names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Where it is, below the list's folder.
    pub path: String,
    /// What it should hash to; more than one if the list has several lines
    /// for it. All of them count.
    pub expected: Vec<Expected>,
}

/// A line that names no file that can be checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadLine {
    /// The line, counted from 1.
    pub line: usize,
    /// Its start, or the path it names.
    pub text: String,
    /// What is wrong with it.
    pub why: String,
}

/// What a list holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct List {
    /// Its files, in its order, each path once.
    pub entries: Vec<Entry>,
    /// Lines that are neither a file nor a comment.
    pub bad: Vec<BadLine>,
}

/// Why something is no checksum list at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListError {
    /// Nothing in it.
    Empty,
    /// No line of it is one of a list.
    NotAList,
}

impl fmt::Display for ListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "the list is empty",
            Self::NotAList => "this is not a checksum list gannet can read",
        })
    }
}

impl std::error::Error for ListError {}

/// Read a list. `name` is its file name: the extension tells apart hashes
/// of the same length.
pub fn parse(data: &[u8], name: &str) -> Result<List, ListError> {
    let text = decode(data);
    let hint = hint(name);
    let mut list = List::default();
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut known = false;
    // Not `lines()`: a lone CR belongs to what was written.
    for (n, line) in text.split(|b| *b == b'\n').enumerate() {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let mut bad = |text: &str, why: String| {
            list.bad.push(BadLine {
                line: n + 1,
                text: text.chars().take(200).collect(),
                why,
            });
        };
        let line = match std::str::from_utf8(line) {
            Ok(line) => line,
            Err(_) => {
                bad(
                    &String::from_utf8_lossy(line),
                    "the name is not UTF-8".to_owned(),
                );
                continue;
            }
        };
        if line.trim().is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        let Some((raw, expected)) = parse_line(line, hint) else {
            bad(line, "not a line of a checksum list".to_owned());
            continue;
        };
        known = true;
        match rel_path(&raw) {
            Err(why) => bad(&raw, why.to_string()),
            Ok(path) => match at.get(&path) {
                Some(&i) => {
                    let entry: &mut Entry = &mut list.entries[i];
                    if !entry.expected.contains(&expected) {
                        entry.expected.push(expected);
                    }
                }
                None => {
                    at.insert(path.clone(), list.entries.len());
                    list.entries.push(Entry {
                        path,
                        expected: vec![expected],
                    });
                }
            },
        }
    }
    if known {
        Ok(list)
    } else if list.bad.is_empty() {
        Err(ListError::Empty)
    } else {
        Err(ListError::NotAList)
    }
}

/// The text as UTF-8, without a byte order mark. Windows PowerShell writes
/// UTF-16 when output goes to a file.
fn decode(data: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let wide = |data: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = data.chunks_exact(2).map(|c| unit([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units).into_bytes().into()
    };
    match data {
        [0xef, 0xbb, 0xbf, rest @ ..] => rest.into(),
        [0xff, 0xfe, rest @ ..] => wide(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => wide(rest, u16::from_be_bytes),
        _ => data.into(),
    }
}

/// The kind of hash a list of this name holds, if the name says so:
/// `reel.md5`, `reel.md5.txt`, `MD5SUMS`.
fn hint(name: &str) -> Option<HashKind> {
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix(".txt").unwrap_or(&name);
    let last = name.rsplit('.').next().unwrap_or_default();
    let last = last.trim_end_matches('s').trim_end_matches("sum");
    Some(match last {
        "md5" => HashKind::Md5,
        "sha1" => HashKind::Sha1,
        "sha256" => HashKind::Sha256,
        "sha512" => HashKind::Sha512,
        "xxh32" => HashKind::Xxh32,
        "xxh64" => HashKind::Xxh64,
        "xxh3" => HashKind::Xxh3,
        "xxh128" => HashKind::Xxh128,
        _ => return None,
    })
}

/// The path as written and the hash of one line.
fn parse_line(line: &str, hint: Option<HashKind>) -> Option<(String, Expected)> {
    let line = line.trim_start_matches([' ', '\t']);
    // A backslash in front: some characters of the name are escaped.
    let (line, escaped) = match line.strip_prefix('\\') {
        Some(rest) => (rest, true),
        None => (line, false),
    };
    let (raw, expected) = tagged(line).or_else(|| untagged(line, hint))?;
    let raw = if escaped {
        unescape(raw)?
    } else {
        raw.to_owned()
    };
    Some((raw, expected))
}

/// `XXH128 (name) = hash`.
fn tagged(line: &str) -> Option<(&str, Expected)> {
    let (tag, rest) = line.split_once(" (")?;
    // The name may have the same characters in it: the last ones count.
    let (name, digits) = rest.rsplit_once(") = ")?;
    if tag.is_empty()
        || !tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_/".contains(&b))
    {
        return None;
    }
    let digits = digits.trim_end();
    let tag = tag.to_ascii_uppercase();
    let (tag, reversed) = match tag.strip_suffix("_LE") {
        Some(tag) => (tag, true),
        None => (tag.as_str(), false),
    };
    let kind = match tag {
        "MD5" => Some(HashKind::Md5),
        "SHA1" => Some(HashKind::Sha1),
        "SHA256" | "SHA2-256" => Some(HashKind::Sha256),
        "SHA512" | "SHA2-512" => Some(HashKind::Sha512),
        "XXH32" => Some(HashKind::Xxh32),
        "XXH64" => Some(HashKind::Xxh64),
        "XXH3" => Some(HashKind::Xxh3),
        "XXH128" => Some(HashKind::Xxh128),
        _ => None,
    };
    let mut value = match (unhex(digits), kind) {
        (Some(v), Some(k)) if v.len() == k.len() => v,
        (_, Some(_)) => return None,
        // Another algorithm, perhaps in base64: it can't be checked.
        (v, None) => v.unwrap_or_default(),
    };
    if reversed {
        value.reverse();
    }
    Some((
        name,
        Expected {
            kinds: kind.into_iter().collect(),
            value,
        },
    ))
}

/// `hash  name`, or `hash *name` for a file read as binary.
fn untagged(line: &str, hint: Option<HashKind>) -> Option<(&str, Expected)> {
    let end = line.find([' ', '\t'])?;
    let (digits, rest) = line.split_at(end);
    let (digits, xxh3) = match digits.strip_prefix("XXH3_") {
        Some(digits) => (digits, true),
        None => (digits, false),
    };
    let value = unhex(digits)?;
    let kinds: Vec<HashKind> = if xxh3 {
        if value.len() != HashKind::Xxh3.len() {
            return None;
        }
        vec![HashKind::Xxh3]
    } else {
        match hint.filter(|k| k.len() == value.len()) {
            Some(kind) => vec![kind],
            None => HashKind::ALL
                .into_iter()
                .filter(|k| k.len() == value.len())
                .collect(),
        }
    };
    // Shorter than any hash: a line of something else. (Lengths of hashes
    // gannet does not know, such as SHA-384, are told as not checked.)
    if kinds.is_empty() && value.len() < 16 {
        return None;
    }
    let mut name = rest.chars();
    name.next();
    let mut name = name.as_str();
    if let Some(rest) = name.strip_prefix([' ', '*']) {
        name = rest;
    }
    (!name.is_empty()).then_some((name, Expected { kinds, value }))
}

fn unescape(name: &str) -> Option<String> {
    let mut out = String::with_capacity(name.len());
    let mut chars = name.chars();
    while let Some(c) = chars.next() {
        out.push(match c {
            '\\' => match chars.next()? {
                'n' => '\n',
                'r' => '\r',
                '\\' => '\\',
                _ => return None,
            },
            c => c,
        });
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::Hasher;

    /// The files the lists below were made of.
    const FILES: [(&str, &[u8]); 4] = [
        ("Clips/b.mov", b"second"),
        ("leer.txt", b""),
        ("notes.txt", b"top level\n"),
        ("Clips/Köln Straße.mov", b"first clip\n"),
    ];

    /// From `xxh128sum` 0.8.3 on Windows.
    const XXH128: &str = "\
885b08846244feb4e13dcb4be2a53071  Clips/b.mov\r
99aa06d3014798d86001c324468d497f  leer.txt\r
167250005e9ff68fff125e2349cb10cd  notes.txt\r
0402eb3474012b7a6d8cd9e3dbf76df2  Clips/Köln Straße.mov\r
";

    fn paths(list: &List) -> Vec<&str> {
        list.entries.iter().map(|e| e.path.as_str()).collect()
    }

    fn only(line: &str, name: &str) -> (String, Vec<HashKind>) {
        let list = parse(line.as_bytes(), name).unwrap();
        assert_eq!((list.entries.len(), list.bad.len()), (1, 0), "{list:?}");
        let e = &list.entries[0];
        assert_eq!(e.expected.len(), 1);
        (e.path.clone(), e.expected[0].kinds.clone())
    }

    #[test]
    fn what_is_written_is_what_xxhsum_writes() {
        let mut out = Vec::new();
        for (path, data) in FILES {
            write_line(&mut out, path, &Hasher::digest(data)).unwrap();
        }
        assert_eq!(String::from_utf8(out).unwrap(), XXH128.replace('\r', ""));
    }

    #[test]
    fn a_list_of_xxhsum_is_read() {
        // As it is, with LF, with a byte order mark, and as UTF-16, which
        // PowerShell makes of it.
        let lf = XXH128.replace('\r', "");
        let bom = format!("\u{feff}{XXH128}");
        let wide: Vec<u8> = bom.encode_utf16().flat_map(u16::to_le_bytes).collect();
        for data in [XXH128.as_bytes(), lf.as_bytes(), bom.as_bytes(), &wide] {
            let list = parse(data, "reel.xxh128").unwrap();
            assert_eq!(paths(&list), FILES.map(|f| f.0));
            assert_eq!(list.bad, []);
            for (e, (_, data)) in list.entries.iter().zip(FILES) {
                let value = Hasher::digest(data).0.to_vec();
                let kinds = vec![HashKind::Xxh128];
                assert_eq!(e.expected, [Expected { kinds, value }]);
            }
        }
    }

    /// Lines of xxhsum 0.8.3 and of the coreutils, in every form.
    #[test]
    fn every_form_and_kind_is_read() {
        use HashKind as K;
        for (line, name, path, kinds) in [
            (
                "efd65ddd  Clips/b.mov",
                "l.xxh32",
                "Clips/b.mov",
                vec![K::Xxh32],
            ),
            (
                "ca7ffbd94d5e0037  b.mov",
                "l.xxh64",
                "b.mov",
                vec![K::Xxh64],
            ),
            (
                "XXH3_30584211054b083a  b.mov",
                "l.xxh3",
                "b.mov",
                vec![K::Xxh3],
            ),
            ("30584211054b083a  b.mov", "l.xxh3", "b.mov", vec![K::Xxh3]),
            (
                "XXH3 (b.mov) = 30584211054b083a",
                "x",
                "b.mov",
                vec![K::Xxh3],
            ),
            (
                "XXH128 (a (1) = 2.mov) = 885b08846244feb4e13dcb4be2a53071",
                "x",
                "a (1) = 2.mov",
                vec![K::Xxh128],
            ),
            (
                "a9f0e61a137d86aa9db53465e0801612 *Clips/b.mov",
                "reel.md5",
                "Clips/b.mov",
                vec![K::Md5],
            ),
            (
                "MD5 (Clips/b.mov) = a9f0e61a137d86aa9db53465e0801612",
                "x.xxh128",
                "Clips/b.mov",
                vec![K::Md5],
            ),
            (
                "352f7829a2384b001cc12b0c2613c756454a1f6a  a b.mov",
                "x",
                "a b.mov",
                vec![K::Sha1],
            ),
            (
                "16367AACB67A4A017C8DA8AB95682CCB390863780F7114DDA0A0E0C55644C7C4 *b.mov",
                "SHA256SUMS",
                "b.mov",
                vec![K::Sha256],
            ),
            // Which of the two it is, the list does not say.
            (
                "885b08846244feb4e13dcb4be2a53071  b.mov",
                "sums.txt",
                "b.mov",
                vec![K::Md5, K::Xxh128],
            ),
            (
                "885b08846244feb4e13dcb4be2a53071  b.mov",
                "MD5SUMS.txt",
                "b.mov",
                vec![K::Md5],
            ),
            // Made on Windows: the names between backslashes.
            (
                r"885b08846244feb4e13dcb4be2a53071 *Clips\b.mov",
                "x.xxh128",
                "Clips/b.mov",
                vec![K::Xxh128],
            ),
            (
                r"\885b08846244feb4e13dcb4be2a53071  Clips\\b.mov",
                "x.xxh128",
                "Clips/b.mov",
                vec![K::Xxh128],
            ),
        ] {
            assert_eq!(only(line, name), (path.to_owned(), kinds), "{line}");
        }
        let le = "XXH128_LE (b.mov) = 7130a5e24bcb3de1b4fe446284085b88";
        assert_eq!(
            parse(le.as_bytes(), "x").unwrap().entries[0].expected[0].value,
            Hasher::digest(b"second").0
        );
    }

    #[test]
    fn a_hash_gannet_does_not_know_is_kept_without_a_kind() {
        let sha384 = format!("{}  b.mov", "ab".repeat(48));
        assert_eq!(only(&sha384, "x.sha384"), ("b.mov".into(), vec![]));
        let blake = "BLAKE2b (b.mov) = 0011";
        assert_eq!(only(blake, "x"), ("b.mov".into(), vec![]));
    }

    #[test]
    fn bad_lines_are_told_and_the_rest_is_read() {
        let text = "\
# made by hand
; and this

885b08846244feb4e13dcb4be2a53071  good.mov
885b08846244feb4e13dcb4be2a53071  ../bad.mov
hello
MD5 (short.mov) = 00
885b08846244feb4e13dcb4be2a53071
885b08846244feb4e13dcb4be2a53071  C:\\x.mov
a9f0e61a137d86aa9db53465e0801612  good.mov
";
        let list = parse(text.as_bytes(), "x").unwrap();
        assert_eq!(paths(&list), ["good.mov"]);
        assert_eq!(list.entries[0].expected.len(), 2, "both lines count");
        let lines: Vec<usize> = list.bad.iter().map(|b| b.line).collect();
        assert_eq!(lines, [5, 6, 7, 8, 9]);
        let latin1 = b"885b08846244feb4e13dcb4be2a53071  K\xf6ln.mov\n";
        assert_eq!(parse(latin1, "x"), Err(ListError::NotAList));
    }

    #[test]
    fn what_is_no_list_is_an_error() {
        for nothing in ["", "\r\n \n", "# only a comment\n", "\u{feff}"] {
            assert_eq!(parse(nothing.as_bytes(), "x"), Err(ListError::Empty));
        }
        assert_eq!(parse(b"{\"a\": 1}", "x"), Err(ListError::NotAList));
        // Only a hostile line: a list, with nothing in it to check.
        let list = parse(b"885b08846244feb4e13dcb4be2a53071  /etc/x", "x").unwrap();
        assert_eq!((list.entries.len(), list.bad.len()), (0, 1));
    }

    proptest::proptest! {
        #[test]
        fn any_name_comes_back(name in "[^\0/]{1,40}") {
            let mut out = Vec::new();
            write_line(&mut out, &name, &Hasher::digest(b"x")).unwrap();
            let text = std::str::from_utf8(&out).unwrap();
            let (raw, _) = parse_line(text.strip_suffix('\n').unwrap(), None).unwrap();
            proptest::prop_assert_eq!(raw, name);
        }

        #[test]
        fn nothing_makes_it_panic(data: Vec<u8>, name: String) {
            let _ = parse(&data, &name);
        }

        #[test]
        fn no_line_makes_it_panic(line in "[ \\\\a-f0-9*()=XH_/:.\n-]{0,80}") {
            let _ = parse(line.as_bytes(), "x");
        }
    }
}
