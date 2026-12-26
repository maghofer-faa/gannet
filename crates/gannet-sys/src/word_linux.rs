//! A word to a program of the user's session that runs already: a socket
//! under a known name takes it.

use std::io::{self, Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use crate::mark::place;

/// How long the other program may take to answer.
const ANSWERS_WITHIN: Duration = Duration::from_secs(2);
/// More than any list of files that fits on a clipboard.
const LONGEST: u64 = 64 << 20;
/// The answer if something comes of a word.
const TAKEN: u8 = 1;

/// Take what other programs say to `name`, until this one ends. `take` is
/// called on another thread, and answers whether something comes of it. Only
/// one program may listen to a name; one that did before has ended.
pub fn listen(name: &str, take: impl Fn(&[u8]) -> bool + Send + 'static) -> io::Result<()> {
    let socket = place(name, "sock");
    match std::fs::remove_file(&socket) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    std::thread::Builder::new()
        .name("words".into())
        .spawn(move || {
            for caller in listener.incoming() {
                // One that hangs up early has nothing to say.
                let _ = caller.and_then(|caller| answer(caller, &take));
            }
        })?;
    Ok(())
}

fn answer(mut caller: UnixStream, take: &impl Fn(&[u8]) -> bool) -> io::Result<()> {
    caller.set_read_timeout(Some(ANSWERS_WITHIN))?;
    caller.set_write_timeout(Some(ANSWERS_WITHIN))?;
    let mut word = Vec::new();
    (&caller).take(LONGEST).read_to_end(&mut word)?;
    caller.write_all(&[if take(&word) { TAKEN } else { 0 }])
}

/// Say `word` to the program that listens to `name`. Returns whether it took
/// it; `false` also if there is none.
pub fn say(name: &str, word: &[u8]) -> bool {
    let ask = || {
        let mut other = UnixStream::connect(place(name, "sock"))?;
        other.set_read_timeout(Some(ANSWERS_WITHIN))?;
        other.set_write_timeout(Some(ANSWERS_WITHIN))?;
        other.write_all(word)?;
        other.shutdown(Shutdown::Write)?;
        let mut answer = [0];
        other.read_exact(&mut answer)?;
        io::Result::Ok(answer[0] == TAKEN)
    };
    ask().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn a_word_arrives_whole_and_is_answered() {
        let name = format!("gannet-test-word-{}", std::process::id());
        assert!(!say(&name, b"nobody is there"));
        let (send, heard) = mpsc::channel();
        listen(&name, move |word| {
            send.send(word.to_owned()).is_ok() && word != b"no"
        })
        .unwrap();
        let long: Vec<u8> = (0..300_000).map(|i| i as u8).collect();
        assert!(say(&name, &long));
        assert_eq!(heard.try_recv().unwrap(), long);
        assert!(!say(&name, b"no"));
        assert_eq!(heard.try_recv().unwrap(), b"no");
        std::fs::remove_file(place(&name, "sock")).unwrap();
    }
}
