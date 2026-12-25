//! Encrypted connections (protocol 14): TLS 1.3, when either PC wants it.
//!
//! After [`Msg::Hello`](crate::proto::Msg::Hello) both sides say whether
//! they encrypt ([`Msg::Encryption`](crate::proto::Msg::Encryption)); if
//! one does, everything after that, the key handshake of [`crate::auth`]
//! included, goes through TLS.
//!
//! TLS itself runs with a key made for this run of the program, which says
//! nothing about who the other PC is. The key handshake does: with
//! encryption on, both sides also sign a value taken out of the TLS
//! connection ([`Wire::binding`]). Somebody in the middle has two TLS
//! connections with two such values, so their signatures don't fit. As
//! without encryption, that takes two PCs with keys, and a receiver that
//! knows which one it wants.
//!
//! A PC that encrypts never goes on without: each side refuses by itself,
//! whatever it was told. So nobody on the way can talk the two out of it.

use std::io::{self, Read, Write};
use std::sync::{Arc, OnceLock};

use ring::signature::KeyPair as _;
use rustls::client::Resumption;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{
    CertificateDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime,
};
use rustls::server::AlwaysResolvesServerRawPublicKeys;
use rustls::sign::CertifiedKey;
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, ServerConfig, ServerConnection,
    SignatureScheme, StreamOwned,
};

use crate::proto::{ENCRYPTION_VERSION, Frame, FrameReader, Msg, ProtoError, write_msg};

/// What a sender that encrypts tells an older receiver.
const SENDER_NEEDS: &str = "this PC only takes encrypted connections, and the gannet that \
     asks is too old for them (update it)";

/// Why a receiver that encrypts goes no further with an older sender.
const RECEIVER_NEEDS: &str = "this PC only uses encrypted connections, and the gannet on the \
     other PC is too old for them (update it there)";

/// Ties signatures to one TLS connection.
pub type Binding = [u8; 32];

const BINDING_LABEL: &[u8] = b"EXPORTER-gannet-binding-v1";

/// Receiver side, after both `Hello`s: tell the sender whether this PC
/// encrypts (`wanted`), and do so if either does.
pub fn agree_as_receiver<S: Read + Write>(
    conn: &mut Wire<S>,
    fr: &mut FrameReader,
    version: u32,
    wanted: bool,
) -> Result<(), ProtoError> {
    if version < ENCRYPTION_VERSION {
        return match wanted {
            true => Err(ProtoError::NotEncrypted(RECEIVER_NEEDS)),
            false => Ok(()),
        };
    }
    write_msg(conn, &Msg::Encryption { on: wanted })?;
    match fr.read(conn)? {
        Frame::Control(Msg::Encryption { on: true }) => Ok(conn.encrypt_as_receiver()?),
        Frame::Control(Msg::Encryption { on: false }) if !wanted => Ok(()),
        Frame::Control(Msg::Encryption { on: false }) => Err(ProtoError::NotEncrypted(
            "the other PC did not agree to encrypt the connection",
        )),
        _ => Err(ProtoError::Malformed("expected Encryption".into())),
    }
}

/// Sender side of [`agree_as_receiver`]. An older receiver is refused
/// before, in answer to its `Hello`.
pub fn agree_as_sender<S: Read + Write>(
    conn: &mut Wire<S>,
    fr: &mut FrameReader,
    version: u32,
    wanted: bool,
) -> Result<(), ProtoError> {
    if version < ENCRYPTION_VERSION {
        return match wanted {
            true => Err(ProtoError::NotEncrypted(SENDER_NEEDS)),
            false => Ok(()),
        };
    }
    let on = match fr.read(conn)? {
        Frame::Control(Msg::Encryption { on }) => on || wanted,
        _ => return Err(ProtoError::Malformed("expected Encryption".into())),
    };
    write_msg(conn, &Msg::Encryption { on })?;
    if on {
        conn.encrypt_as_sender()?;
    }
    Ok(())
}

fn provider() -> CryptoProvider {
    // Deprecated for having no key exchange that is safe from quantum
    // computers. The other provider has one, but encrypts at about half
    // the speed on some processors, and needs another C library.
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
}

/// Takes any key: see the module's text for what proves who it is. The
/// sender still has to prove that it has the key's private half.
#[derive(Debug)]
struct AnyKey(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyKey {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("only TLS 1.3 is used".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        key: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(key.as_ref()),
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

fn client_config(provider: CryptoProvider) -> Result<ClientConfig, rustls::Error> {
    let provider = Arc::new(provider);
    let mut cfg = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyKey(provider)))
        .with_no_client_auth();
    cfg.resumption = Resumption::disabled();
    cfg.enable_sni = false;
    Ok(cfg)
}

fn server_config(provider: CryptoProvider) -> Result<ServerConfig, rustls::Error> {
    let general = |e: &dyn std::fmt::Display| rustls::Error::General(e.to_string());
    let doc = ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
        .map_err(|e| general(&e))?;
    let pair =
        ring::signature::Ed25519KeyPair::from_pkcs8(doc.as_ref()).map_err(|e| general(&e))?;
    let public = crate::auth::public_key_info(pair.public_key().as_ref());
    let private = PrivatePkcs8KeyDer::from(doc.as_ref().to_vec());
    let key = provider.key_provider.load_private_key(private.into())?;
    let key = CertifiedKey::new(vec![CertificateDer::from(public)], key);
    let mut cfg = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(Arc::new(
            key,
        ))));
    // For resuming, which is not used.
    cfg.send_tls13_tickets = 0;
    Ok(cfg)
}

/// The same for every connection of this program.
fn shared<T>(
    cell: &'static OnceLock<Result<Arc<T>, rustls::Error>>,
    make: fn(CryptoProvider) -> Result<T, rustls::Error>,
) -> io::Result<Arc<T>> {
    cell.get_or_init(|| make(provider()).map(Arc::new))
        .clone()
        .map_err(io::Error::other)
}

/// A connection, encrypted or not.
pub struct Wire<S: Read + Write>(Kind<S>);

enum Kind<S: Read + Write> {
    Plain(S),
    /// This side connected.
    Client(Box<StreamOwned<ClientConnection, S>>),
    /// This side was connected to.
    Server(Box<StreamOwned<ServerConnection, S>>),
    /// The change to TLS failed.
    Broken,
}

impl<S: Read + Write> std::fmt::Debug for Wire<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wire")
            .field("encrypted", &self.is_encrypted())
            .finish_non_exhaustive()
    }
}

impl<S: Read + Write> Wire<S> {
    /// Not encrypted yet.
    pub fn new(socket: S) -> Self {
        Self(Kind::Plain(socket))
    }

    /// Whether it is encrypted.
    pub fn is_encrypted(&self) -> bool {
        matches!(self.0, Kind::Client(_) | Kind::Server(_))
    }

    /// The socket below, to set it up; not to read or write.
    pub fn socket(&self) -> Option<&S> {
        match &self.0 {
            Kind::Plain(s) => Some(s),
            Kind::Client(s) => Some(&s.sock),
            Kind::Server(s) => Some(&s.sock),
            Kind::Broken => None,
        }
    }

    /// What both sides of this encrypted connection know, and nobody else:
    /// another one has another. `None` if it is not encrypted.
    pub fn binding(&self) -> io::Result<Option<Binding>> {
        let out = Binding::default();
        match &self.0 {
            Kind::Plain(_) => return Ok(None),
            Kind::Client(s) => s.conn.export_keying_material(out, BINDING_LABEL, None),
            Kind::Server(s) => s.conn.export_keying_material(out, BINDING_LABEL, None),
            Kind::Broken => return Err(io::ErrorKind::NotConnected.into()),
        }
        .map(Some)
        .map_err(io::Error::other)
    }

    /// Encrypt from here on, as the side that connected. The other side
    /// has to do [`Wire::encrypt_as_sender`] now.
    pub fn encrypt_as_receiver(&mut self) -> io::Result<()> {
        static CONFIG: OnceLock<Result<Arc<ClientConfig>, rustls::Error>> = OnceLock::new();
        self.become_client(shared(&CONFIG, client_config)?)
    }

    /// Encrypt from here on, as the side that was connected to.
    pub fn encrypt_as_sender(&mut self) -> io::Result<()> {
        static CONFIG: OnceLock<Result<Arc<ServerConfig>, rustls::Error>> = OnceLock::new();
        self.become_server(shared(&CONFIG, server_config)?)
    }

    fn become_client(&mut self, cfg: Arc<ClientConfig>) -> io::Result<()> {
        // Not sent (`enable_sni`), but there has to be one.
        let name = ServerName::try_from("gannet").map_err(io::Error::other)?;
        let mut conn = ClientConnection::new(cfg, name).map_err(io::Error::other)?;
        let mut socket = self.take_plain()?;
        while conn.is_handshaking() || conn.wants_write() {
            conn.complete_io(&mut socket).map_err(tls)?;
        }
        self.0 = Kind::Client(Box::new(StreamOwned::new(conn, socket)));
        Ok(())
    }

    fn become_server(&mut self, cfg: Arc<ServerConfig>) -> io::Result<()> {
        let mut conn = ServerConnection::new(cfg).map_err(io::Error::other)?;
        let mut socket = self.take_plain()?;
        while conn.is_handshaking() || conn.wants_write() {
            conn.complete_io(&mut socket).map_err(tls)?;
        }
        self.0 = Kind::Server(Box::new(StreamOwned::new(conn, socket)));
        Ok(())
    }

    fn take_plain(&mut self) -> io::Result<S> {
        match std::mem::replace(&mut self.0, Kind::Broken) {
            Kind::Plain(s) => Ok(s),
            other => {
                self.0 = other;
                Err(io::Error::other("the connection is encrypted already"))
            }
        }
    }
}

/// A record that does not decrypt was damaged or altered on the way. That
/// ends the connection like a cable pulled out: what arrived before is
/// good, and a new connection may well work.
fn tls(e: io::Error) -> io::Error {
    match e.kind() {
        io::ErrorKind::InvalidData => io::Error::new(
            io::ErrorKind::ConnectionAborted,
            format!("the encrypted connection broke: {e}"),
        ),
        _ => e,
    }
}

/// The end of the socket without TLS's own goodbye reads as its end, as it
/// does without encryption: gannet's messages say themselves when one is
/// complete and when a job is.
fn read_tls(r: io::Result<usize>) -> io::Result<usize> {
    match r {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
        r => r.map_err(tls),
    }
}

impl<S: Read + Write> Read for Wire<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.0 {
            Kind::Plain(s) => s.read(buf),
            Kind::Client(s) => read_tls(s.read(buf)),
            Kind::Server(s) => read_tls(s.read(buf)),
            Kind::Broken => Err(io::ErrorKind::NotConnected.into()),
        }
    }
}

impl<S: Read + Write> Write for Wire<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.0 {
            Kind::Plain(s) => s.write(buf),
            Kind::Client(s) => s.write(buf).map_err(tls),
            Kind::Server(s) => s.write(buf).map_err(tls),
            Kind::Broken => Err(io::ErrorKind::NotConnected.into()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.0 {
            Kind::Plain(s) => s.flush(),
            Kind::Client(s) => s.flush().map_err(tls),
            Kind::Server(s) => s.flush().map_err(tls),
            Kind::Broken => Err(io::ErrorKind::NotConnected.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    fn pair() -> (Wire<TcpStream>, Wire<TcpStream>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        (Wire::new(c), Wire::new(l.accept().unwrap().0))
    }

    fn encrypted() -> (Wire<TcpStream>, Wire<TcpStream>) {
        let (mut c, mut s) = pair();
        std::thread::scope(|t| {
            t.spawn(|| s.encrypt_as_sender().unwrap());
            c.encrypt_as_receiver().unwrap();
        });
        (c, s)
    }

    fn data(len: usize) -> Vec<u8> {
        (0..len as u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect()
    }

    fn carries(from: &mut Wire<TcpStream>, to: &mut Wire<TcpStream>, data: &[u8]) {
        std::thread::scope(|t| {
            t.spawn(|| from.write_all(data).unwrap());
            let mut got = vec![0; data.len()];
            to.read_exact(&mut got).unwrap();
            assert!(got == data);
        });
    }

    #[test]
    fn bytes_arrive_both_ways_and_an_end_is_an_end() {
        let (mut c, mut s) = encrypted();
        assert!(c.is_encrypted() && s.is_encrypted());
        let data = data(3_000_001);
        carries(&mut s, &mut c, &data);
        carries(&mut c, &mut s, &data);
        drop(s);
        assert_eq!(c.read(&mut [0; 8]).unwrap(), 0);
    }

    #[test]
    fn both_ends_share_a_binding_that_no_other_connection_has() {
        let (c, s) = encrypted();
        let one = c.binding().unwrap().unwrap();
        assert_eq!(s.binding().unwrap(), Some(one));
        let (c, _s) = encrypted();
        assert_ne!(c.binding().unwrap(), Some(one));
        assert_eq!(pair().0.binding().unwrap(), None);
    }

    /// AES-GCM keys last for 2^24 records, about 256 GB: a stream of a
    /// large copy goes on past that with new keys.
    #[test]
    fn a_connection_outlives_its_keys() {
        let short_lived = || {
            let mut p = provider();
            p.cipher_suites.truncate(1);
            // It always is, unless something else in the build adds TLS 1.2.
            #[allow(irrefutable_let_patterns)]
            let rustls::SupportedCipherSuite::Tls13(suite) = p.cipher_suites[0] else {
                panic!("the first suite is not one of TLS 1.3");
            };
            let suite = Box::leak(Box::new(rustls::Tls13CipherSuite {
                common: rustls::crypto::CipherSuiteCommon {
                    suite: suite.common.suite,
                    hash_provider: suite.common.hash_provider,
                    confidentiality_limit: 20,
                },
                hkdf_provider: suite.hkdf_provider,
                aead_alg: suite.aead_alg,
                quic: None,
            }));
            p.cipher_suites = vec![rustls::SupportedCipherSuite::Tls13(suite)];
            p
        };
        let (mut c, mut s) = pair();
        std::thread::scope(|t| {
            t.spawn(|| {
                s.become_server(Arc::new(server_config(short_lived()).unwrap()))
                    .unwrap();
            });
            c.become_client(Arc::new(client_config(short_lived()).unwrap()))
                .unwrap();
        });
        // 16 KiB a record, 20 records a key.
        let data = data(8 << 20);
        carries(&mut s, &mut c, &data);
        carries(&mut c, &mut s, &data);
    }

    /// Passes everything on, but flips a bit of byte `at` of what it reads.
    struct Flips(TcpStream, usize);

    impl Read for Flips {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.0.read(buf)?;
            if self.1 < n {
                buf[self.1] ^= 1;
            }
            self.1 = self.1.wrapping_sub(n);
            Ok(n)
        }
    }

    impl Write for Flips {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn an_altered_byte_breaks_the_connection_and_never_arrives() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let sender = std::thread::spawn(move || {
            let mut s = Wire::new(l.accept().unwrap().0);
            s.encrypt_as_sender().unwrap();
            let _ = s.write_all(&vec![7; 400_000]);
        });
        // Well after the handshake.
        let mut c = Wire::new(Flips(TcpStream::connect(addr).unwrap(), 200_000));
        c.encrypt_as_receiver().unwrap();
        let mut got = Vec::new();
        let e = c.read_to_end(&mut got).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted, "{e}");
        assert!(got.len() < 200_000 && got.iter().all(|b| *b == 7));
        drop(c);
        sender.join().unwrap();
    }
}
