//! Who is on the other end of a connection (protocol 7).
//!
//! Every agent has an Ed25519 key; its fingerprint (SHA-256 of the public
//! key's SubjectPublicKeyInfo) is who that PC is. After [`Msg::Hello`] two
//! protocol 7 peers prove their keys to each other:
//!
//! ```text
//! receiver → sender   AuthHello { key, nonce }
//! sender → receiver   AuthReply { key, nonce, sig }    sig over the transcript, role "sender"
//! receiver → sender   AuthProof { sig }                sig over the transcript, role "receiver"
//! ```
//!
//! The transcript holds both fresh nonces and both keys, so a signature
//! cannot be replayed on another connection or moved to another key. Either
//! side may have no key (then it sends none and stays anonymous); a
//! receiver can also insist on a sender's fingerprint ([`Expect`]) to pin
//! the device it picked.
//!
//! Without encryption, only the start of a connection is authenticated:
//! the data that follows is not signed. That keeps out a PC posing as
//! another one, not someone who can rewrite traffic on the wire between two
//! PCs. On an encrypted connection ([`crate::secure`]) the transcript also
//! holds the connection's [`Binding`], which keeps out that one too.

use std::io::{Read, Write};

use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};
use sha2::{Digest as _, Sha256};

use crate::proto::{self, ErrorCode, Frame, FrameReader, Msg, ProtoError, write_msg};
use crate::secure::Binding;

/// SHA-256 of a public key's SubjectPublicKeyInfo.
pub type Fingerprint = [u8; 32];

/// An Ed25519 public key, raw.
pub type PublicKey = [u8; 32];

/// DER prefix of an Ed25519 SubjectPublicKeyInfo; the raw key follows.
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

const CONTEXT: &[u8] = b"gannet-auth-v1\0";
/// On an encrypted connection, whose binding follows it.
const CONTEXT_BOUND: &[u8] = b"gannet-auth-v2-bound\0";

/// A raw Ed25519 public key as DER SubjectPublicKeyInfo.
pub(crate) fn public_key_info(key: &[u8]) -> Vec<u8> {
    [&ED25519_SPKI_PREFIX[..], key].concat()
}

/// The fingerprint of a raw Ed25519 public key.
pub fn fingerprint_of(key: &PublicKey) -> Fingerprint {
    let mut h = Sha256::new();
    h.update(ED25519_SPKI_PREFIX);
    h.update(key);
    h.finalize().into()
}

/// The six digits both PCs show while pairing: the same on both sides,
/// whichever asked, and different for any other pair of keys.
pub fn pair_code(a: &Fingerprint, b: &Fingerprint) -> String {
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let mut h = Sha256::new();
    h.update(b"gannet-pair-v1\0");
    h.update(lo);
    h.update(hi);
    let d = h.finalize();
    let n = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) % 1_000_000;
    format!("{n:06}")
}

/// This agent's key.
pub struct LocalKey {
    pair: Ed25519KeyPair,
    public: PublicKey,
    fingerprint: Fingerprint,
}

impl std::fmt::Debug for LocalKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalKey")
            .field("fingerprint", &hex(&self.fingerprint))
            .finish_non_exhaustive()
    }
}

impl LocalKey {
    /// From a PKCS#8 document (as `rcgen` writes it).
    pub fn from_pkcs8(der: &[u8]) -> Result<Self, String> {
        let pair = Ed25519KeyPair::from_pkcs8_maybe_unchecked(der).map_err(|e| e.to_string())?;
        let public: PublicKey = pair
            .public_key()
            .as_ref()
            .try_into()
            .map_err(|_| "unexpected public key length".to_string())?;
        Ok(Self {
            fingerprint: fingerprint_of(&public),
            pair,
            public,
        })
    }

    /// A new random key (tests, and agents run without a state folder).
    pub fn generate() -> Self {
        let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .expect("the system random source works");
        Self::from_pkcs8(doc.as_ref()).expect("a fresh key is valid")
    }

    /// The raw public key.
    pub fn public(&self) -> &PublicKey {
        &self.public
    }

    /// Who this key is.
    pub fn fingerprint(&self) -> &Fingerprint {
        &self.fingerprint
    }

    fn sign(&self, msg: &[u8]) -> Vec<u8> {
        self.pair.sign(msg).as_ref().to_vec()
    }
}

/// Which sender a receiver will accept.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Expect {
    /// Any sender, also one that proves no key (or speaks protocol 6 or
    /// older).
    #[default]
    Anyone,
    /// Only the sender with this fingerprint.
    Device(Fingerprint),
}

/// Lowercase hex.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A random token: 32 lowercase hex digits (128 bits), for drops.
pub fn random_token() -> String {
    let mut n = [0u8; 16];
    SystemRandom::new()
        .fill(&mut n)
        .expect("the system random source works");
    hex(&n)
}

fn nonce() -> [u8; 32] {
    let mut n = [0u8; 32];
    SystemRandom::new()
        .fill(&mut n)
        .expect("the system random source works");
    n
}

fn transcript(
    binding: Option<&Binding>,
    role: &[u8],
    receiver_nonce: &[u8; 32],
    sender_nonce: &[u8; 32],
    receiver_key: Option<&PublicKey>,
    sender_key: &PublicKey,
) -> Vec<u8> {
    let mut t = Vec::with_capacity(CONTEXT_BOUND.len() + role.len() + 1 + 32 * 5 + 1);
    match binding {
        Some(b) => {
            t.extend_from_slice(CONTEXT_BOUND);
            t.extend_from_slice(b);
        }
        None => t.extend_from_slice(CONTEXT),
    }
    t.extend_from_slice(role);
    t.push(0);
    t.extend_from_slice(receiver_nonce);
    t.extend_from_slice(sender_nonce);
    match receiver_key {
        Some(k) => {
            t.push(1);
            t.extend_from_slice(k);
        }
        None => t.push(0),
    }
    t.extend_from_slice(sender_key);
    t
}

fn verify(key: &PublicKey, msg: &[u8], sig: &[u8]) -> bool {
    UnparsedPublicKey::new(&ED25519, key)
        .verify(msg, sig)
        .is_ok()
}

fn bad(why: impl Into<String>) -> ProtoError {
    ProtoError::Malformed(why.into())
}

fn next<S: Read>(fr: &mut FrameReader, conn: &mut S) -> Result<Msg, ProtoError> {
    match fr.read(conn)? {
        Frame::Control(m) => Ok(m),
        Frame::Data(..) => Err(bad("data frame during the handshake")),
    }
}

/// Receiver side, right after both `Hello`s on a protocol 7 connection
/// (and the change to encryption, whose `binding` it is).
/// Returns the sender's fingerprint, `None` if it proved no key.
pub fn prove_as_receiver<S: Read + Write>(
    conn: &mut S,
    fr: &mut FrameReader,
    key: Option<&LocalKey>,
    expect: Expect,
    binding: Option<&Binding>,
) -> Result<Option<Fingerprint>, ProtoError> {
    let my_nonce = nonce();
    write_msg(
        conn,
        &Msg::AuthHello {
            key: key.map(|k| k.public),
            nonce: my_nonce,
        },
    )?;
    let (their_key, their_nonce, sig) = match next(fr, conn)? {
        Msg::AuthReply { key, nonce, sig } => (key, nonce, sig),
        Msg::Error { msg, .. } => return Err(bad(format!("sender refused: {msg}"))),
        other => return Err(bad(format!("expected AuthReply, got {other:?}"))),
    };
    let their_fp = match (their_key, sig) {
        (Some(k), Some(sig)) => {
            let t = transcript(
                binding,
                b"sender",
                &my_nonce,
                &their_nonce,
                key.map(|k| &k.public),
                &k,
            );
            if !verify(&k, &t, &sig) {
                return Err(bad("the sender's signature does not match its key"));
            }
            Some(fingerprint_of(&k))
        }
        (None, None) => None,
        _ => return Err(bad("the sender sent a key without a signature")),
    };
    if let Expect::Device(want) = expect
        && their_fp != Some(want)
    {
        return Err(bad(match their_fp {
            Some(fp) => format!(
                "this is not the device that was picked (it is {}, expected {})",
                &hex(&fp)[..8],
                &hex(&want)[..8]
            ),
            None => "the sender proves no key, so it cannot be the device that was picked".into(),
        }));
    }
    let proof = match (key, their_key) {
        (Some(k), Some(theirs)) => Some(k.sign(&transcript(
            binding,
            b"receiver",
            &my_nonce,
            &their_nonce,
            Some(&k.public),
            &theirs,
        ))),
        // Without a sender key there is nothing to bind the proof to, so
        // the receiver stays anonymous.
        _ => None,
    };
    write_msg(conn, &Msg::AuthProof { sig: proof })?;
    Ok(their_fp)
}

/// Sender side: answer the receiver's `AuthHello` (already read). Returns
/// the receiver's fingerprint, `None` if it proved no key. A receiver that
/// claims a key and fails to prove it gets an error and is refused.
pub fn prove_as_sender<S: Read + Write>(
    conn: &mut S,
    fr: &mut FrameReader,
    key: Option<&LocalKey>,
    their_key: Option<PublicKey>,
    their_nonce: [u8; 32],
    binding: Option<&Binding>,
) -> Result<Option<Fingerprint>, ProtoError> {
    let my_nonce = nonce();
    let sig = key.map(|k| {
        k.sign(&transcript(
            binding,
            b"sender",
            &their_nonce,
            &my_nonce,
            their_key.as_ref(),
            &k.public,
        ))
    });
    write_msg(
        conn,
        &Msg::AuthReply {
            key: key.map(|k| k.public),
            nonce: my_nonce,
            sig,
        },
    )?;
    let proof = match next(fr, conn)? {
        Msg::AuthProof { sig } => sig,
        other => return Err(bad(format!("expected AuthProof, got {other:?}"))),
    };
    let (Some(mine), Some(theirs)) = (key, their_key) else {
        return Ok(None);
    };
    let Some(proof) = proof else {
        // It named a key but proved nothing: treat it as anonymous.
        return Ok(None);
    };
    let t = transcript(
        binding,
        b"receiver",
        &their_nonce,
        &my_nonce,
        Some(&theirs),
        &mine.public,
    );
    if !verify(&theirs, &t, &proof) {
        let e = "the receiver's signature does not match its key";
        let _ = write_msg(
            conn,
            &Msg::Error {
                req: None,
                code: ErrorCode::Protocol,
                msg: e.into(),
            },
        );
        return Err(bad(e));
    }
    Ok(Some(fingerprint_of(&theirs)))
}

/// Whether a negotiated version authenticates.
pub fn authenticates(version: u32) -> bool {
    version >= proto::AUTH_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    /// What each side makes of the other: the receiver, the sender.
    type Shaken = (
        Result<Option<Fingerprint>, ProtoError>,
        Result<Option<Fingerprint>, ProtoError>,
    );

    /// Run the handshake over a real socket pair.
    fn shake(
        sender_key: Option<LocalKey>,
        receiver_key: Option<LocalKey>,
        expect: Expect,
    ) -> Shaken {
        shake_bound(sender_key, receiver_key, expect, None, None)
    }

    /// [`shake`], on encrypted connections with these bindings.
    fn shake_bound(
        sender_key: Option<LocalKey>,
        receiver_key: Option<LocalKey>,
        expect: Expect,
        at_receiver: Option<Binding>,
        at_sender: Option<Binding>,
    ) -> Shaken {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut fr = FrameReader::new();
            match next(&mut fr, &mut c).unwrap() {
                Msg::AuthHello { key, nonce } => prove_as_sender(
                    &mut c,
                    &mut fr,
                    sender_key.as_ref(),
                    key,
                    nonce,
                    at_sender.as_ref(),
                ),
                other => panic!("{other:?}"),
            }
        });
        let mut c = TcpStream::connect(addr).unwrap();
        let mut fr = FrameReader::new();
        let r = prove_as_receiver(
            &mut c,
            &mut fr,
            receiver_key.as_ref(),
            expect,
            at_receiver.as_ref(),
        );
        drop(c);
        (r, t.join().unwrap())
    }

    #[test]
    fn both_sides_learn_who_the_other_is() {
        let (s, r) = (LocalKey::generate(), LocalKey::generate());
        let (sfp, rfp) = (*s.fingerprint(), *r.fingerprint());
        let (at_receiver, at_sender) = shake(Some(s), Some(r), Expect::Device(sfp));
        assert_eq!(at_receiver.unwrap(), Some(sfp));
        assert_eq!(at_sender.unwrap(), Some(rfp));
    }

    #[test]
    fn both_have_to_be_on_the_same_encrypted_connection() {
        let try_with = |at_receiver, at_sender| {
            let (s, r) = (LocalKey::generate(), LocalKey::generate());
            let picked = Expect::Device(*s.fingerprint());
            shake_bound(Some(s), Some(r), picked, at_receiver, at_sender).0
        };
        assert!(try_with(Some([1; 32]), Some([1; 32])).unwrap().is_some());
        // Somebody between them, with a connection to each.
        assert!(try_with(Some([1; 32]), Some([2; 32])).is_err());
        // Or one that is encrypted on one side only.
        assert!(try_with(Some([1; 32]), None).is_err());
        assert!(try_with(None, Some([1; 32])).is_err());
    }

    #[test]
    fn a_side_without_a_key_stays_anonymous() {
        let s = LocalKey::generate();
        let sfp = *s.fingerprint();
        let (at_receiver, at_sender) = shake(Some(s), None, Expect::Anyone);
        assert_eq!(at_receiver.unwrap(), Some(sfp));
        assert_eq!(at_sender.unwrap(), None);

        let (at_receiver, at_sender) = shake(None, Some(LocalKey::generate()), Expect::Anyone);
        assert_eq!(at_receiver.unwrap(), None);
        assert_eq!(at_sender.unwrap(), None);
    }

    #[test]
    fn a_receiver_refuses_a_sender_that_is_not_the_device_it_picked() {
        let other = LocalKey::generate();
        let (at_receiver, _) = shake(
            Some(LocalKey::generate()),
            Some(LocalKey::generate()),
            Expect::Device(*other.fingerprint()),
        );
        let e = at_receiver.unwrap_err().to_string();
        assert!(e.contains("not the device that was picked"), "{e}");

        let (at_receiver, _) = shake(None, None, Expect::Device(*other.fingerprint()));
        assert!(at_receiver.is_err());
    }

    #[test]
    fn a_signature_does_not_pass_for_another_key_or_connection() {
        let k = LocalKey::generate();
        let other = LocalKey::generate();
        let (n1, n2) = (nonce(), nonce());
        let t = transcript(None, b"sender", &n1, &n2, None, k.public());
        let sig = k.sign(&t);
        assert!(verify(k.public(), &t, &sig));
        assert!(!verify(other.public(), &t, &sig));
        let replayed = transcript(None, b"sender", &nonce(), &n2, None, k.public());
        assert!(!verify(k.public(), &replayed, &sig));
        let as_receiver = transcript(None, b"receiver", &n1, &n2, None, k.public());
        assert!(!verify(k.public(), &as_receiver, &sig));
    }

    #[test]
    fn the_pairing_code_is_the_same_on_both_sides_and_six_digits() {
        let (a, b, c) = (
            *LocalKey::generate().fingerprint(),
            *LocalKey::generate().fingerprint(),
            *LocalKey::generate().fingerprint(),
        );
        assert_eq!(pair_code(&a, &b), pair_code(&b, &a));
        assert_eq!(pair_code(&a, &b).len(), 6);
        assert!(pair_code(&a, &b).chars().all(|c| c.is_ascii_digit()));
        // Different keys, different code (a collision is one in a million).
        assert_ne!(pair_code(&a, &b), pair_code(&a, &c));
    }

    #[test]
    fn the_fingerprint_is_the_hash_of_the_subject_public_key_info() {
        let k = LocalKey::generate();
        let mut spki = ED25519_SPKI_PREFIX.to_vec();
        spki.extend_from_slice(k.public());
        let want: Fingerprint = Sha256::digest(&spki).into();
        assert_eq!(k.fingerprint(), &want);
    }
}
