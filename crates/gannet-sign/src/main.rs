//! Signs gannet's releases, on the maintainer's own computer.
//!
//! The Release workflow leaves a draft. `gannet-sign release v0.4.0` fetches
//! it, checks its files, signs the list of checksums and publishes it. The
//! key never gets to GitHub: whoever can change releases there still can't
//! make an installed gannet take one (see `gannet-update`).
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::{env, fs, io};

use minisign::{KeyAlgorithm, KeyPair, SecretKey, SecretKeyBox};
use sha2::{Digest as _, Sha256};

const HELP: &str = "\
Signs gannet's releases.

  gannet-sign key            make the key, once
  gannet-sign release TAG    check, sign and publish the draft of TAG
  gannet-sign folder DIR     sign the files in DIR, for a test

The key is in the file .gannet-release.key in your home folder, or where
GANNET_SIGN_KEY says, protected by a password. Keep a copy of it, and the
password: without them, installed versions take no more updates.
";

const REPO: &str = "maghofer-faa/gannet";
const SUMS: &str = "SHA256SUMS.txt";
const SIGNATURE: &str = "SHA256SUMS.txt.minisig";
/// The public half, compiled into gannet.
const PUBLIC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../gannet-update/release.pub");

type Result<T> = std::result::Result<T, String>;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = match args[..] {
        ["key"] => key_file().and_then(|file| make_key(&file, Path::new(PUBLIC))),
        ["release", tag] => release(tag),
        ["folder", dir] => sign_folder(Path::new(dir)),
        _ => {
            print!("{HELP}");
            return ExitCode::from(2);
        }
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("error: {why}");
            ExitCode::FAILURE
        }
    }
}

fn key_file() -> Result<PathBuf> {
    if let Some(file) = env::var_os("GANNET_SIGN_KEY") {
        return Ok(file.into());
    }
    let home = env::home_dir().ok_or("there is no home folder")?;
    Ok(home.join(".gannet-release.key"))
}

/// The password from a pipe, or `None` to have it asked for.
fn piped_password() -> Result<Option<String>> {
    if io::stdin().is_terminal() {
        return Ok(None);
    }
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    Ok(Some(line.trim_end_matches(['\r', '\n']).to_owned()))
}

fn make_key(file: &Path, public: &Path) -> Result<()> {
    if file.exists() {
        return Err(format!(
            "{} is there already. Installed versions only take what it signs.",
            file.display()
        ));
    }
    let password = piped_password()?;
    let pair = KeyPair::generate_encrypted_keypair(KeyAlgorithm::Ed25519, password)
        .map_err(|e| e.to_string())?;
    let secret = pair
        .sk
        .to_box(Some("gannet release key"))
        .map_err(|e| e.to_string())?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(file)
        .and_then(|mut f| f.write_all(secret.into_string().as_bytes()))
        .map_err(|e| format!("can't write {}: {e}", file.display()))?;
    let text = pair.pk.to_box().map_err(|e| e.to_string())?.into_string();
    fs::write(public, text).map_err(|e| format!("can't write {}: {e}", public.display()))?;
    println!("The key is in {}. Keep a copy of it.", file.display());
    println!("Commit its public half, crates/gannet-update/release.pub.");
    Ok(())
}

/// Checks the files in `dir` against its checksums, and signs those.
fn sign_folder(dir: &Path) -> Result<()> {
    let sums = fs::read_to_string(dir.join(SUMS)).map_err(|e| format!("can't read {SUMS}: {e}"))?;
    let files = checked(dir, &sums)?;
    for (name, sum) in &files {
        println!("{sum}  {name}");
    }
    let file = key_file()?;
    let secret = fs::read_to_string(&file)
        .map_err(|e| format!("can't read the key {}: {e}", file.display()))?;
    let signature = sign(&secret, piped_password()?, &sums)?;
    // As an installed gannet will check it.
    gannet_update::check_signature(&sums, &signature)
        .map_err(|_| "this key is not the one in crates/gannet-update/release.pub".to_owned())?;
    fs::write(dir.join(SIGNATURE), signature).map_err(|e| format!("can't write {SIGNATURE}: {e}"))
}

fn sign(secret: &str, password: Option<String>, sums: &str) -> Result<String> {
    let key = SecretKeyBox::from_string(secret)
        .and_then(|k| SecretKey::from_box(k, password))
        .map_err(|e| e.to_string())?;
    minisign::sign(None, &key, sums.as_bytes(), None, Some("gannet release"))
        .map(|s| s.into_string())
        .map_err(|e| e.to_string())
}

/// The files that `sums` lists, by name. All of them must be in `dir` with
/// these checksums, and nothing else.
fn checked(dir: &Path, sums: &str) -> Result<BTreeMap<String, String>> {
    let mut listed = BTreeMap::new();
    for line in sums.lines() {
        let (sum, name) = line
            .split_once("  ")
            .ok_or_else(|| format!("{SUMS} has a line that is no checksum: {line}"))?;
        listed.insert(name.to_owned(), sum.to_owned());
    }
    if listed.is_empty() {
        return Err(format!("{SUMS} is empty"));
    }
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let name = entry.map_err(|e| e.to_string())?.file_name();
        let name = name.to_string_lossy();
        if name != SUMS && name != SIGNATURE && !listed.contains_key(&*name) {
            return Err(format!("{name} is not in {SUMS}"));
        }
    }
    for (name, sum) in &listed {
        let content = fs::read(dir.join(name)).map_err(|e| format!("can't read {name}: {e}"))?;
        let real: String = Sha256::digest(content)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if real != *sum {
            return Err(format!("{name} does not have the checksum in {SUMS}"));
        }
    }
    Ok(listed)
}

fn release(tag: &str) -> Result<()> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let folder = dir.path().to_string_lossy();
    println!("Fetching the draft of {tag}…");
    gh(&["release", "download", tag, "--dir", &folder])?;
    sign_folder(dir.path())?;
    let signature = dir.path().join(SIGNATURE);
    let signature = signature.to_string_lossy();
    gh(&["release", "upload", tag, &signature, "--clobber"])?;
    gh(&["release", "edit", tag, "--draft=false"])?;
    println!("Published: https://github.com/{REPO}/releases/tag/{tag}");
    Ok(())
}

/// GitHub's own command, signed in as the maintainer.
fn gh(args: &[&str]) -> Result<()> {
    let status = Command::new("gh")
        .args(args)
        .args(["--repo", REPO])
        .status()
        .map_err(|e| format!("can't run gh, GitHub's command line: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("gh {} did not work", args[..2].join(" ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum(content: &str) -> String {
        let digest = Sha256::digest(content);
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn only_files_with_their_checksums_are_signed() {
        let dir = tempfile::tempdir().unwrap();
        let put = |name: &str, content: &str| fs::write(dir.path().join(name), content).unwrap();
        let sums = format!("{}  a.zip\n{}  b.zip\n", sum("a"), sum("b"));
        let refused = |sums: &str, expected: &str| {
            let why = checked(dir.path(), sums).unwrap_err();
            assert!(why.contains(expected), "{why}");
        };
        put(SUMS, &sums);
        put("a.zip", "a");
        refused(&sums, "can't read b.zip");
        put("b.zip", "b");
        assert_eq!(checked(dir.path(), &sums).unwrap().len(), 2);
        put("b.zip", "changed");
        refused(&sums, "b.zip does not have");
        put("b.zip", "b");
        put("c.zip", "c");
        refused(&sums, "c.zip is not in");
        refused("", "empty");
        refused("nonsense\n", "no checksum");
    }

    #[test]
    fn the_key_needs_its_password() {
        let pair = KeyPair::generate_encrypted_keypair(KeyAlgorithm::Ed25519, Some("right".into()))
            .unwrap();
        let secret = pair.sk.to_box(None).unwrap().into_string();
        assert!(sign(&secret, Some("wrong".into()), "text").is_err());
        assert!(sign(&secret, Some("right".into()), "text").is_ok());
    }
}
