//! A stand-in for GitHub, for the tests.

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;

use crate::Source;

/// A web server with one release, `v0.4.0`.
pub(crate) struct Site {
    address: SocketAddr,
    key: String,
}

/// A key to sign releases with.
pub(crate) struct TestKey(minisign::KeyPair);

impl TestKey {
    pub(crate) fn new() -> Self {
        let algorithm = minisign::KeyAlgorithm::Ed25519;
        Self(minisign::KeyPair::generate_unencrypted_keypair(algorithm).unwrap())
    }

    pub(crate) fn public(&self) -> String {
        self.0.pk.to_box().unwrap().into_string()
    }

    pub(crate) fn sign(&self, text: &str) -> String {
        minisign::sign(None, &self.0.sk, text.as_bytes(), None, None)
            .unwrap()
            .into_string()
    }
}

impl Site {
    /// Its release has these files, SHA256SUMS.txt being one of them, and is
    /// signed.
    pub(crate) fn with(files: &[(&str, &[u8])]) -> Self {
        let key = TestKey::new();
        let (_, sums) = files.iter().find(|(n, _)| *n == "SHA256SUMS.txt").unwrap();
        let signature = key.sign(std::str::from_utf8(sums).unwrap());
        let mut files = files.to_vec();
        files.push(("SHA256SUMS.txt.minisig", signature.as_bytes()));
        Self {
            key: key.public(),
            ..Self::unsigned(&files)
        }
    }

    /// Its release has only these files; whoever looks there has some key.
    pub(crate) fn unsigned(files: &[(&str, &[u8])]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let assets: Vec<_> = files
            .iter()
            .map(|(name, content)| {
                serde_json::json!({
                    "name": name,
                    "size": content.len(),
                    "browser_download_url": format!("http://{address}/{name}"),
                })
            })
            .collect();
        let latest = serde_json::json!({ "tag_name": "v0.4.0", "assets": assets });
        let mut pages: HashMap<String, Vec<u8>> = files
            .iter()
            .map(|(name, content)| (format!("/{name}"), content.to_vec()))
            .collect();
        pages.insert("/latest".into(), latest.to_string().into_bytes());
        // Runs until the test program ends.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let first = lines.next().unwrap().unwrap_or_default();
                lines
                    .take_while(|l| l.as_ref().is_ok_and(|l| !l.is_empty()))
                    .for_each(drop);
                let page = pages.get(first.split(' ').nth(1).unwrap_or_default());
                let (status, body) = match page {
                    Some(body) => ("200 OK", &body[..]),
                    None => ("404 Not Found", &b""[..]),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                // The other side may have seen enough.
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        Self {
            address,
            key: TestKey::new().public(),
        }
    }

    pub(crate) fn source(&self) -> Source {
        Source::at(format!("http://{}/latest", self.address), &self.key)
    }
}

/// A new folder for one test.
pub(crate) fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gannet-update-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
