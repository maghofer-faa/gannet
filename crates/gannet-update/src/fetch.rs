//! Downloading a release's file, and checking it.

use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use sha2::{Digest as _, Sha256};

use crate::{Release, release::Asset, signature, web};

/// The release's file with the SHA-256 sums of the others.
const SUMS: &str = "SHA256SUMS.txt";
/// And its signature.
const SIGNATURE: &str = "SHA256SUMS.txt.minisig";
const MAX_TEXT: u64 = 1024 * 1024;

/// How far a download is. Shared with whoever shows it, who can also stop it.
#[derive(Debug, Default)]
pub struct Progress {
    done: AtomicU64,
    total: AtomicU64,
    cancelled: AtomicBool,
}

impl Progress {
    /// Bytes here so far, and how many there are (0: not known yet).
    pub fn bytes(&self) -> (u64, u64) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }

    /// Stop the download.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// Whether it was stopped.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

impl Release {
    /// Download the release's file `name` to `to`. It is there afterwards
    /// only if it has the size and the SHA-256 sum that the release lists,
    /// and the list is signed.
    /// The error is a sentence's end; that of a stopped download says little.
    pub fn fetch(&self, name: &str, to: &Path, progress: &Progress) -> Result<(), String> {
        let asset = self.asset(name)?;
        let sum = self.sum_of(name)?;
        progress.total.store(asset.size, Ordering::Relaxed);
        let fetched = self.fetch_checked(asset, &sum, to, progress);
        if fetched.is_err() {
            let _ = fs::remove_file(to);
        }
        fetched
    }

    fn asset(&self, name: &str) -> Result<&Asset, String> {
        self.assets
            .iter()
            .find(|a| a.name == name)
            .ok_or_else(|| format!("the release has no {name}"))
    }

    fn sum_of(&self, name: &str) -> Result<[u8; 32], String> {
        let sums = self.text(SUMS)?;
        // One that is there without it is not one of gannet's.
        let signature = self
            .asset(SIGNATURE)
            .map_err(|_| "the release is not signed".to_owned())
            .and_then(|_| self.text(SIGNATURE))?;
        signature::check(&self.key, &sums, &signature)?;
        listed(&sums, name).ok_or_else(|| format!("{SUMS} has no checksum for {name}"))
    }

    /// The release's small text file `name`.
    fn text(&self, name: &str) -> Result<String, String> {
        let url = &self.asset(name)?.url;
        web::client(self.https_only)
            .get(url)
            .config()
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .call()
            .and_then(|mut a| a.body_mut().with_config().limit(MAX_TEXT).read_to_string())
            .map_err(|e| web::explain(url, &e))
    }

    fn fetch_checked(
        &self,
        asset: &Asset,
        sum: &[u8; 32],
        to: &Path,
        progress: &Progress,
    ) -> Result<(), String> {
        let cannot_write = |e: io::Error| format!("can't write {}: {e}", to.display());
        // Nothing left there by another try, nor a link that leads elsewhere.
        match fs::remove_file(to) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(cannot_write(e)),
            _ => {}
        }
        let mut file = File::create_new(to).map_err(cannot_write)?;
        let mut answer = web::client(self.https_only)
            .get(&asset.url)
            .call()
            .map_err(|e| web::explain(&asset.url, &e))?;
        // One byte more shows that there is more.
        let mut body = answer
            .body_mut()
            .with_config()
            .limit(asset.size.saturating_add(1))
            .reader();
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 256 * 1024];
        let mut done = 0;
        loop {
            if progress.is_cancelled() {
                return Err("stopped".into());
            }
            let n = match body.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err("the download was cut off".into()),
            };
            hash.update(&buffer[..n]);
            file.write_all(&buffer[..n]).map_err(cannot_write)?;
            done += n as u64;
            progress.done.store(done, Ordering::Relaxed);
        }
        if done != asset.size {
            return Err("the download was cut off".into());
        }
        if hash.finalize()[..] != sum[..] {
            return Err("the download does not match its checksum".into());
        }
        file.sync_all().map_err(cannot_write)
    }
}

/// The sum of file `name` in the output of `sha256sum`.
fn listed(sums: &str, name: &str) -> Option<[u8; 32]> {
    let sum = sums.lines().find_map(|line| {
        let (sum, file) = line.split_once(' ')?;
        // " name" for text, "*name" for binary.
        (file.strip_prefix([' ', '*'])? == name).then_some(sum)
    })?;
    if sum.len() != 64 || !sum.is_ascii() {
        return None;
    }
    let mut bytes = [0; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&sum[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Site, TestKey, scratch};

    const NAME: &str = "gannet-v0.4.0-setup.exe";

    fn sum(content: &[u8]) -> String {
        Sha256::digest(content)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// The release of a site with `content` as its file, listed with `sum`.
    fn release(content: &[u8], sum: &str) -> (Site, Release) {
        let sums = format!("{}  other.zip\n{sum}  {NAME}\n", "00".repeat(32));
        let site = Site::with(&[(NAME, content), (SUMS, sums.as_bytes())]);
        let release = site.source().latest().unwrap();
        (site, release)
    }

    #[test]
    fn a_file_with_its_checksum_is_kept() {
        let dir = scratch("kept");
        let content = vec![7; 1_000_000];
        let (_site, release) = release(&content, &sum(&content));
        let to = dir.join("setup.exe");
        // What an earlier try left does not matter.
        fs::write(&to, vec![1; 2_000_000]).unwrap();
        let progress = Progress::default();
        release.fetch(NAME, &to, &progress).unwrap();
        assert_eq!(fs::read(&to).unwrap(), content);
        assert_eq!(progress.bytes(), (1_000_000, 1_000_000));
        let why = release.fetch("gannet.dmg", &to, &progress).unwrap_err();
        assert!(why.contains("no gannet.dmg"), "{why}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn anything_else_is_not() {
        let dir = scratch("refused");
        let to = dir.join("setup.exe");
        let refused = |release: &Release, expected: &str| {
            let why = release.fetch(NAME, &to, &Progress::default()).unwrap_err();
            assert!(why.contains(expected), "{why}");
            assert!(!to.exists());
        };
        let content = vec![7; 1_000];
        let (_site, changed) = release(&content, &sum(b"something else"));
        refused(&changed, "does not match");
        let (_site, unlisted) = release(&content, "none");
        refused(&unlisted, "no checksum");
        // The file and its checksum changed together, as someone could who
        // got into the release but does not have the key.
        let sums = format!("{}  {NAME}\n", sum(&content));
        let forged = TestKey::new().sign(&sums);
        for signature in [Some(&forged), None] {
            let mut files = vec![(NAME, &content[..]), (SUMS, sums.as_bytes())];
            files.extend(signature.map(|s| (SIGNATURE, s.as_bytes())));
            let site = Site::unsigned(&files);
            refused(&site.source().latest().unwrap(), "not signed");
        }
        let (_site, mut short) = release(&content, &sum(&content));
        for asset in &mut short.assets {
            asset.size += u64::from(asset.name == NAME);
        }
        refused(&short, "cut off");
        for asset in &mut short.assets {
            asset.size -= 2 * u64::from(asset.name == NAME);
        }
        refused(&short, "cut off");
        // A release found over https is fetched over https.
        let (_site, mut https) = release(&content, &sum(&content));
        https.https_only = true;
        refused(&https, "127.0.0.1");

        let stopped = Progress::default();
        stopped.cancel();
        let (_site, good) = release(&content, &sum(&content));
        assert!(good.fetch(NAME, &to, &stopped).is_err());
        assert!(!to.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sums_are_read_as_sha256sum_writes_them() {
        let sum = "0a".repeat(32);
        let expected = Some([10; 32]);
        assert_eq!(listed(&format!("{sum}  a b.zip\n"), "a b.zip"), expected);
        assert_eq!(listed(&format!("{sum} *a.zip\r\n"), "a.zip"), expected);
        for odd in [
            String::new(),
            format!("{sum}  xa.zip"),
            format!("{sum}  a.zip.txt"),
            format!("{}  a.zip", &sum[1..]),
            format!("{}g  a.zip", &sum[1..]),
            format!("{sum}00  a.zip"),
            "a.zip".into(),
        ] {
            assert_eq!(listed(&odd, "a.zip"), None, "{odd:?}");
        }
    }
}
