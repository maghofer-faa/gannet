//! The newest release.

use std::time::Duration;

use serde::Deserialize;

use crate::signature::KEY;
use crate::{Version, web};

/// The newest release as GitHub's API has it: no drafts and no pre-releases.
/// A build for tests can look elsewhere: set `GANNET_RELEASES_URL` when
/// building.
const PUBLISHED: &str = match option_env!("GANNET_RELEASES_URL") {
    Some(url) => url,
    None => "https://api.github.com/repos/maghofer-faa/gannet/releases/latest",
};

/// Far more than a release's description needs.
const MAX_ANSWER: u64 = 4 * 1024 * 1024;

/// Where releases are listed.
#[derive(Debug, Clone)]
pub struct Source {
    url: String,
    /// What releases found there are signed with.
    key: String,
}

/// A released gannet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// Its version.
    pub version: Version,
    pub(crate) assets: Vec<Asset>,
    /// It was found over https, so its files are fetched that way too.
    pub(crate) https_only: bool,
    pub(crate) key: String,
}

/// A file of a release.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Asset {
    pub(crate) name: String,
    pub(crate) size: u64,
    #[serde(rename = "browser_download_url")]
    pub(crate) url: String,
}

/// The parts of GitHub's answer that are used.
#[derive(Deserialize)]
struct Answer {
    tag_name: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

impl Source {
    /// gannet's own releases.
    pub fn published() -> Self {
        Self::at(PUBLISHED, KEY)
    }

    /// The newest release is described at `url`, and signed with `key`.
    pub(crate) fn at(url: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            key: key.into(),
        }
    }

    /// The newest release, or why it can't be told (a sentence's end).
    pub fn latest(&self) -> Result<Release, String> {
        // Only a stand-in for tests is http.
        let https_only = !self.url.starts_with("http://");
        let text = web::client(https_only)
            .get(&self.url)
            .config()
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .call()
            .and_then(|mut answer| {
                answer
                    .body_mut()
                    .with_config()
                    .limit(MAX_ANSWER)
                    .read_to_string()
            })
            .map_err(|e| web::explain(&self.url, &e))?;
        read(&text, https_only, &self.key)
    }
}

fn read(text: &str, https_only: bool, key: &str) -> Result<Release, String> {
    let answer: Answer =
        serde_json::from_str(text).map_err(|_| "the answer is not a release".to_owned())?;
    let version = Version::parse(&answer.tag_name)
        .ok_or_else(|| format!("{:?} is not a version", answer.tag_name))?;
    Ok(Release {
        version,
        assets: answer.assets,
        https_only,
        key: key.to_owned(),
    })
}

impl Release {
    /// One without files.
    pub fn bare(version: Version) -> Self {
        Self {
            version,
            assets: Vec::new(),
            https_only: true,
            key: String::new(),
        }
    }

    /// Its page, with what is new and the downloads.
    pub fn page(version: Version) -> String {
        format!("{}/releases/tag/v{version}", env!("CARGO_PKG_REPOSITORY"))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    use super::*;

    /// Answers one request with `status` and `body`; returns its address and
    /// what was asked.
    fn answering(status: &str, body: &str) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/latest", listener.local_addr().unwrap());
        let answer = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let asked = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                s.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            s.write_all(answer.as_bytes()).unwrap();
            String::from_utf8(request).unwrap()
        });
        (url, asked)
    }

    #[test]
    fn finds_the_newest_release_and_says_nothing_about_this_pc() {
        let (url, asked) = answering("200 OK", r#"{"tag_name":"v0.4.0","draft":false}"#);
        let release = Source::at(url, "").latest().unwrap();
        assert_eq!(release.version.to_string(), "0.4.0");
        assert!(Release::page(release.version).ends_with("/gannet/releases/tag/v0.4.0"));

        let asked = asked.join().unwrap().to_lowercase();
        let mut names: Vec<_> = asked
            .lines()
            .skip(1)
            .filter_map(|l| l.split_once(':'))
            .collect();
        names.sort_unstable();
        let agent = names.iter().find(|(n, _)| *n == "user-agent").unwrap();
        assert_eq!(agent.1.trim(), "gannet");
        for (name, _) in names {
            assert!(
                ["accept", "host", "user-agent"].contains(&name),
                "also sends {name}"
            );
        }
    }

    #[test]
    fn says_why_there_is_no_answer() {
        let why = |status: &str, body: &str| {
            let (url, _) = answering(status, body);
            Source::at(url, "").latest().unwrap_err()
        };
        assert!(why("404 Not Found", "").contains("no release"));
        assert!(why("403 Forbidden", "").contains("no more requests"));
        assert!(why("500 Oops", "").contains("error 500"));
        assert!(why("200 OK", "<html>Sign in to this network</html>").contains("not a release"));
        assert!(why("200 OK", r#"{"tag_name":"nightly"}"#).contains("nightly"));

        // Nobody there.
        let gone = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", gone.local_addr().unwrap());
        drop(gone);
        let why = Source::at(url, "").latest().unwrap_err();
        assert!(why.contains("can't be reached"), "{why}");
    }
}
