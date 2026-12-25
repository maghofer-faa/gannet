//! Encrypted copies between a real sender and receiver, with what goes over
//! the wire looked at, and somebody in the middle.

use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::Result;
use crate::auth::{Expect, LocalKey};
use crate::destfs::StdFs;
use crate::journal::MemJournal;
use crate::proto::{self, Frame, FrameReader, Msg, write_msg};
use crate::receiver::browse::{self, BrowseConfig};
use crate::receiver::{
    DirectSink, OnConnected, Progress, ReceiveConfig, ReceiveReport, Remote, receive,
};
use crate::secure::{self, Wire};
use crate::sender::{Sender, SenderConfig};

const SECRET: &[u8] = b"nobody on the way should read this";

struct Net {
    _tmp: tempfile::TempDir,
    dst: PathBuf,
    addr: SocketAddr,
    sender: Arc<Sender>,
    key: Arc<LocalKey>,
}

/// A sender with one file, `secret-name.txt`, a few MB of [`SECRET`].
fn net(encrypt: bool) -> Net {
    let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    fs::write(src.join("secret-name.txt"), SECRET.repeat(100_000)).unwrap();
    let key = Arc::new(LocalKey::generate());
    let sender = Sender::new(SenderConfig {
        exports: [("src".to_owned(), src)].into(),
        key: Some(Arc::clone(&key)),
        encrypt,
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let serving = Arc::clone(&sender);
    std::thread::spawn(move || serving.listen(listener));
    Net {
        _tmp: tmp,
        dst,
        addr,
        sender,
        key,
    }
}

impl Net {
    /// Copy through `addr`. Also returns whether it was encrypted.
    fn copy(&self, addr: SocketAddr, encrypt: bool) -> (Result<ReceiveReport>, Option<bool>) {
        let told = Arc::new(Mutex::new(None));
        let tell = Arc::clone(&told);
        let cfg = ReceiveConfig {
            streams: 3,
            encrypt,
            key: Some(Arc::new(LocalKey::generate())),
            expect: Expect::Device(*self.key.fingerprint()),
            progress: Some(Arc::new(Progress::default())),
            on_connected: Some(OnConnected(Arc::new(move |on| {
                assert_eq!(tell.lock().unwrap().replace(on), None, "told once");
            }))),
            ..Default::default()
        };
        let remote = Remote {
            addr,
            root: "src".into(),
            sub_path: None,
        };
        let r = receive(
            &remote,
            &mut MemJournal::default(),
            &mut StdFs::new(&self.dst),
            &DirectSink::new(&self.dst, 1 << 20),
            &cfg,
        );
        let told = *told.lock().unwrap();
        (r, told)
    }

    fn arrived(&self) -> bool {
        fs::read(self.dst.join("secret-name.txt")).is_ok_and(|b| b == SECRET.repeat(100_000))
    }
}

/// Passes connections on to `to`, keeping a copy of every byte.
fn listener_on_the_wire(to: SocketAddr) -> (SocketAddr, Arc<Mutex<Vec<u8>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let heard = Arc::new(Mutex::new(Vec::new()));
    let all = Arc::clone(&heard);
    std::thread::spawn(move || {
        for from in l.incoming() {
            let (from, to) = (from.unwrap(), TcpStream::connect(to).unwrap());
            let ways = [
                (from.try_clone().unwrap(), to.try_clone().unwrap()),
                (to, from),
            ];
            for (mut a, mut b) in ways {
                let all = Arc::clone(&all);
                std::thread::spawn(move || {
                    let mut buf = vec![0; 64 << 10];
                    while let Ok(n @ 1..) = a.read(&mut buf) {
                        all.lock().unwrap().extend_from_slice(&buf[..n]);
                        if b.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                    let _ = b.shutdown(Shutdown::Write);
                });
            }
        }
    });
    (addr, heard)
}

fn holds(heard: &[u8], what: &[u8]) -> bool {
    heard.windows(what.len()).any(|w| w == what)
}

#[test]
fn a_copy_is_encrypted_when_either_pc_wants_it() {
    for (sender, receiver) in [(false, false), (true, false), (false, true), (true, true)] {
        let n = net(sender);
        let (addr, heard) = listener_on_the_wire(n.addr);
        let (r, encrypted) = n.copy(addr, receiver);
        assert_eq!(r.unwrap().verified, 1);
        assert!(n.arrived());
        let wanted = sender || receiver;
        assert_eq!(
            encrypted,
            Some(wanted),
            "sender {sender}, receiver {receiver}"
        );
        let heard = heard.lock().unwrap();
        assert!(heard.len() > SECRET.len() * 100_000);
        assert_eq!(!holds(&heard, SECRET), wanted);
        assert_eq!(!holds(&heard, b"secret-name"), wanted);
        assert_eq!(!holds(&heard, n.key.public()), wanted);
    }
}

#[test]
fn a_sender_can_be_told_to_encrypt_while_it_runs() {
    let n = net(false);
    n.sender.set_encrypt(true);
    assert_eq!(n.copy(n.addr, false).1, Some(true));
}

/// Browsing, and everything else asked over short connections.
#[test]
fn browsing_is_encrypted_too() {
    let n = net(true);
    let (addr, heard) = listener_on_the_wire(n.addr);
    let listing = browse::list_dir(addr, &BrowseConfig::default(), "src", None).unwrap();
    assert_eq!(listing.entries[0].name, "secret-name.txt");
    assert!(!holds(&heard.lock().unwrap(), b"secret-name"));
}

#[test]
fn an_older_receiver_is_refused_by_a_sender_that_encrypts() {
    let answer = |encrypt| {
        let n = net(encrypt);
        let mut c = TcpStream::connect(n.addr).unwrap();
        let hello = Msg::Hello {
            min_version: proto::MIN_PROTO_VERSION,
            max_version: proto::ENCRYPTION_VERSION - 1,
            agent: "older".into(),
        };
        write_msg(&mut c, &hello).unwrap();
        let mut fr = FrameReader::new();
        match fr.read(&mut c).unwrap() {
            Frame::Control(m) => m,
            other => panic!("{other:?}"),
        }
    };
    match answer(true) {
        Msg::Error { msg, .. } => assert!(msg.contains("too old"), "{msg}"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(answer(false), Msg::Hello { .. }));
}

/// Speaks protocol 13 to whoever connects, until the key handshake.
fn older_sender(key: LocalKey) -> (SocketAddr, Arc<Mutex<Vec<Msg>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let heard = Arc::new(Mutex::new(Vec::new()));
    let all = Arc::clone(&heard);
    std::thread::spawn(move || {
        for c in l.incoming() {
            let mut c = c.unwrap();
            let mut fr = FrameReader::new();
            while let Ok(Frame::Control(m)) = fr.read(&mut c) {
                all.lock().unwrap().push(m.clone());
                match m {
                    Msg::Hello { .. } => {
                        let hello = Msg::Hello {
                            min_version: proto::MIN_PROTO_VERSION,
                            max_version: proto::ENCRYPTION_VERSION - 1,
                            agent: "older".into(),
                        };
                        write_msg(&mut c, &hello).unwrap();
                    }
                    Msg::AuthHello { key: k, nonce } => {
                        crate::auth::prove_as_sender(&mut c, &mut fr, Some(&key), k, nonce, None)
                            .unwrap();
                    }
                    _ => break,
                }
            }
        }
    });
    (addr, heard)
}

#[test]
fn a_receiver_that_encrypts_asks_an_older_sender_for_nothing_but_who_it_is() {
    let key = LocalKey::generate();
    let fp = *key.fingerprint();
    let (addr, heard) = older_sender(key);
    let n = net(false);
    let e = n.copy(addr, true).0.unwrap_err().to_string();
    assert!(e.contains("too old"), "{e}");
    let cfg = BrowseConfig {
        encrypt: true,
        ..Default::default()
    };
    let e = browse::list_exports(addr, &cfg).unwrap_err().to_string();
    assert!(e.contains("too old"), "{e}");
    let hellos = |m: &Msg| matches!(m, Msg::Hello { .. });
    assert!(heard.lock().unwrap().iter().all(hellos));
    // It is still found, so that people see which PC to update.
    let who = browse::who_answers(addr, &cfg).unwrap();
    assert_eq!(who, Some((fp, proto::ENCRYPTION_VERSION - 1)));
}

/// Somebody who takes the receiver's connection and makes one of their own
/// to the sender, `encrypt`ed or not, and passes on what each says.
fn in_the_middle(to: SocketAddr, tell_receiver: bool, tell_sender: bool) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let mut from = Wire::new(c.unwrap());
            let mut to = Wire::new(TcpStream::connect(to).unwrap());
            let (mut a, mut b) = (FrameReader::new(), FrameReader::new());
            let Ok(Frame::Control(hello)) = a.read(&mut from) else {
                return;
            };
            write_msg(&mut to, &hello).unwrap();
            let Ok(Frame::Control(hello)) = b.read(&mut to) else {
                return;
            };
            write_msg(&mut from, &hello).unwrap();
            let v = proto::PROTO_VERSION;
            if secure::agree_as_receiver(&mut to, &mut b, v, tell_sender).is_err() {
                return;
            }
            // Says what it likes to the receiver, whatever that one asked.
            if tell_receiver {
                if secure::agree_as_sender(&mut from, &mut a, v, true).is_err() {
                    return;
                }
            } else {
                let _ = a.read(&mut from);
                let _ = write_msg(&mut from, &Msg::Encryption { on: false });
            }
            // The key handshake: question, answer, proof.
            let Ok(Frame::Control(m)) = a.read(&mut from) else {
                return;
            };
            write_msg(&mut to, &m).unwrap();
            let Ok(Frame::Control(m)) = b.read(&mut to) else {
                return;
            };
            write_msg(&mut from, &m).unwrap();
            let _ = a.read(&mut from);
        }
    });
    addr
}

#[test]
fn somebody_in_the_middle_gets_nowhere() {
    for (sender, receiver, tell_receiver, tell_sender) in [
        // One connection to each, both encrypted.
        (true, true, true, true),
        (false, true, true, false),
        // The receiver doesn't insist, and is told there is no need.
        (true, false, false, true),
        // It does, and is told the same.
        (true, true, false, true),
    ] {
        let n = net(sender);
        let addr = in_the_middle(n.addr, tell_receiver, tell_sender);
        let (r, _) = n.copy(addr, receiver);
        assert!(r.is_err(), "sender {sender}, receiver {receiver}: {r:?}");
        assert!(!n.arrived());
    }
}
