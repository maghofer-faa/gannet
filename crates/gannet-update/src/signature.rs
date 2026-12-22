//! The signature of a release.
//!
//! The maintainer signs the list of checksums with a key that is not on
//! GitHub (`gannet-sign`), in minisign's format. As the files' names have the
//! version in them, an old list does not pass for a new release.

use minisign_verify::{PublicKey, Signature};

/// The public half of the key. A build for tests can have another one: set
/// `GANNET_RELEASE_KEY` when building.
pub(crate) const KEY: &str = match option_env!("GANNET_RELEASE_KEY") {
    Some(key) => key,
    None => include_str!("../release.pub"),
};

/// Whether `signature` is one of `sums`, a release's list of checksums, by
/// gannet's key. The error is a sentence's end.
pub fn check_signature(sums: &str, signature: &str) -> Result<(), String> {
    check(KEY, sums, signature)
}

/// The same, by `key`: a minisign public key, with or without its comment.
pub(crate) fn check(key: &str, sums: &str, signature: &str) -> Result<(), String> {
    let key = key.lines().last().unwrap_or_default().trim();
    let key = PublicKey::from_base64(key)
        .map_err(|_| "this gannet has no key to check releases with".to_owned())?;
    Signature::decode(signature)
        .and_then(|s| key.verify(sums.as_bytes(), &s, false))
        .map_err(|_| "the release is not signed with gannet's key".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestKey;

    #[test]
    fn only_the_right_key_for_the_right_text_will_do() {
        let key = TestKey::new();
        let sums = "00  gannet-v0.4.0.zip\n";
        let signature = key.sign(sums);
        check(&key.public(), sums, &signature).unwrap();
        let refused = |key: &str, sums: &str, signature: &str, expected: &str| {
            let why = check(key, sums, signature).unwrap_err();
            assert!(why.contains(expected), "{why}");
        };
        refused(
            &key.public(),
            "01  gannet-v0.4.0.zip\n",
            &signature,
            "not signed",
        );
        refused(&TestKey::new().public(), sums, &signature, "not signed");
        refused(&key.public(), sums, "", "not signed");
        refused(&key.public(), sums, "<html>", "not signed");
        refused("untrusted comment: none\n", sums, &signature, "no key");
        refused("", sums, &signature, "no key");
    }

    /// Without it, no gannet could update itself.
    #[test]
    #[ignore = "for the Release workflow"]
    fn gannet_has_a_key() {
        let key = KEY.lines().last().unwrap_or_default();
        assert!(
            PublicKey::from_base64(key).is_ok(),
            "make one with: cargo run -p gannet-sign -- key"
        );
    }
}
