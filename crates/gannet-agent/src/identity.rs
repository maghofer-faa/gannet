//! The agent's identity: an Ed25519 key kept in `identity.key` in its state
//! folder, made on first start. Its fingerprint (SHA-256 of the public key's
//! SubjectPublicKeyInfo) is who this PC is to other agents, and gives it the
//! two-word name people see (`gannet_api::identity`). The same key signs the
//! start of every connection to another agent (protocol 7, see
//! `gannet_core::auth`), so a peer that pins the fingerprint pins the key.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gannet_api::identity::{FINGERPRINT_LEN, fingerprint_hex, short_code, words};
use gannet_core::auth::LocalKey;
use rcgen::{KeyPair, PKCS_ED25519, PublicKeyData as _};
use sha2::{Digest as _, Sha256};

/// File name inside the state directory.
pub const FILE_NAME: &str = "identity.key";

/// This agent's key and what it is known by.
#[derive(Debug)]
pub struct Identity {
    key: KeyPair,
    fingerprint: [u8; FINGERPRINT_LEN],
    /// The same key, for signing connections.
    signing: Arc<LocalKey>,
}

/// Why the identity could not be read or made.
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    /// The key file exists but cannot be read.
    #[error("cannot read {path}: {source}")]
    Read {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: std::io::Error,
    },
    /// The key file is not a key this agent can use.
    #[error("{path} is not a usable key ({why}); move it away to make a new identity")]
    Invalid {
        /// The file.
        path: PathBuf,
        /// What is wrong with it.
        why: String,
    },
    /// The new key could not be made or saved.
    #[error("cannot make the identity key {path}: {why}")]
    Create {
        /// The file.
        path: PathBuf,
        /// The cause.
        why: String,
    },
}

impl Identity {
    /// Read the key in `state_dir`, or make and save one if there is none.
    /// A key file that exists but cannot be used is an error, never
    /// replaced: other PCs may already know this PC by it.
    pub fn load_or_create(state_dir: &Path) -> Result<Self, IdentityError> {
        let path = state_dir.join(FILE_NAME);
        match std::fs::read_to_string(&path) {
            Ok(pem) => {
                let key = KeyPair::from_pem(&pem).map_err(|e| IdentityError::Invalid {
                    path: path.clone(),
                    why: e.to_string(),
                })?;
                if !key.is_compatible(&PKCS_ED25519) {
                    return Err(IdentityError::Invalid {
                        path,
                        why: "not an Ed25519 key".into(),
                    });
                }
                // A key written by an older version kept the folder's
                // permissions; make it private now (best effort).
                #[cfg(windows)]
                if let Err(e) = gannet_sys::access::make_private(&path) {
                    eprintln!("cannot make {} private: {e}", path.display());
                }
                Self::from_key(key).map_err(|why| IdentityError::Invalid { path, why })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let create = |why: String| IdentityError::Create {
                    path: path.clone(),
                    why,
                };
                let key =
                    KeyPair::generate_for(&PKCS_ED25519).map_err(|e| create(e.to_string()))?;
                save(&path, &key.serialize_pem()).map_err(|e| create(e.to_string()))?;
                Self::from_key(key).map_err(create)
            }
            Err(source) => Err(IdentityError::Read { path, source }),
        }
    }

    fn from_key(key: KeyPair) -> Result<Self, String> {
        let fingerprint: [u8; FINGERPRINT_LEN] =
            Sha256::digest(key.subject_public_key_info()).into();
        let signing = LocalKey::from_pkcs8(&key.serialize_der())?;
        if signing.fingerprint() != &fingerprint {
            return Err("the key's two encodings disagree".into());
        }
        Ok(Self {
            key,
            fingerprint,
            signing: Arc::new(signing),
        })
    }

    /// The key for signing connections to other agents.
    pub fn signing_key(&self) -> Arc<LocalKey> {
        Arc::clone(&self.signing)
    }

    /// SHA-256 of the public key.
    pub fn fingerprint(&self) -> &[u8; FINGERPRINT_LEN] {
        &self.fingerprint
    }

    /// The fingerprint as lowercase hex.
    pub fn fingerprint_hex(&self) -> String {
        fingerprint_hex(&self.fingerprint)
    }

    /// The two words: "Wise Cherry".
    pub fn words(&self) -> String {
        words(&self.fingerprint)
    }

    /// The four hex digits that tell two same-worded PCs apart.
    pub fn short_code(&self) -> String {
        short_code(&self.fingerprint)
    }

    /// The key, for the agent's certificate.
    pub fn key(&self) -> &KeyPair {
        &self.key
    }
}

/// Write the key so only this account can read it, atomically: a half
/// written key would be a new identity at the next start.
fn save(path: &Path, pem: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("key.tmp");
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut f = options.open(&tmp)?;
        // Private before the key is written, so it is never readable by
        // other accounts; the rename keeps the file's DACL.
        #[cfg(windows)]
        gannet_sys::access::make_private(&tmp)?;
        f.write_all(pem.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_made_once_and_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let first = Identity::load_or_create(tmp.path()).unwrap();
        assert!(tmp.path().join(FILE_NAME).exists());
        let again = Identity::load_or_create(tmp.path()).unwrap();
        assert_eq!(first.fingerprint(), again.fingerprint());
        assert_eq!(first.words(), again.words());
        assert_eq!(first.fingerprint_hex().len(), 64);
        assert_eq!(first.short_code().len(), 4);
        // Another state folder is another PC.
        let other = tempfile::tempdir().unwrap();
        let second = Identity::load_or_create(other.path()).unwrap();
        assert_ne!(first.fingerprint(), second.fingerprint());
    }

    /// Only SYSTEM, Administrators and this account may open the key.
    #[cfg(windows)]
    #[test]
    fn the_key_is_private_to_this_account() {
        let tmp = tempfile::tempdir().unwrap();
        Identity::load_or_create(tmp.path()).unwrap();
        let out = std::process::Command::new("icacls")
            .arg(tmp.path().join(FILE_NAME))
            .output()
            .unwrap();
        let acl = String::from_utf8_lossy(&out.stdout).to_lowercase();
        assert!(!acl.contains("(i)"), "inherits from the folder: {acl}");
        assert!(
            !acl.contains("users:") && !acl.contains("everyone"),
            "{acl}"
        );
        let lines = acl.lines().filter(|l| l.contains(":(")).count();
        assert_eq!(lines, 3, "{acl}");
    }

    #[test]
    fn a_broken_key_is_an_error_not_a_new_identity() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(FILE_NAME), "not a key").unwrap();
        let e = Identity::load_or_create(tmp.path()).unwrap_err();
        assert!(matches!(e, IdentityError::Invalid { .. }), "{e}");
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(FILE_NAME)).unwrap(),
            "not a key",
            "the file is left for the user"
        );
    }
}
