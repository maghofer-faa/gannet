//! Requests to where the releases are.

use std::sync::Arc;
use std::time::Duration;

use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig};

/// What answers the requests, for people.
fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split('/').next().unwrap_or(rest)
}

/// An HTTP client. With `https_only`, it goes to no other address, redirects
/// included.
pub(crate) fn client(https_only: bool) -> Agent {
    // Deprecated for having no key exchange that is safe from quantum
    // computers. What is fetched here is public.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let tls = TlsConfig::builder()
        .root_certs(RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(Arc::new(provider))
        .build();
    Agent::config_builder()
        .https_only(https_only)
        .tls_config(tls)
        // GitHub wants a name. It gets no more than that.
        .user_agent("gannet")
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        // A download may take long, but not stand still.
        .timeout_per_read(Some(Duration::from_secs(30)))
        .build()
        .new_agent()
}

/// Why `url` could not be read, as the end of "…: ".
pub(crate) fn explain(url: &str, e: &ureq::Error) -> String {
    let host = host(url);
    match e {
        ureq::Error::StatusCode(404) => "there is no release".to_owned(),
        // Too many requests from this network's address.
        ureq::Error::StatusCode(403 | 429) => {
            format!("{host} takes no more requests from here for now")
        }
        ureq::Error::StatusCode(code) => format!("{host} answered with error {code}"),
        ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::Timeout(_)
        | ureq::Error::Io(_) => format!("{host} can't be reached"),
        e => format!("{host}: {e}"),
    }
}
