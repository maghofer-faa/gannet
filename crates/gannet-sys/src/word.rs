//! A word to a program of the user's session that runs already: a hidden
//! window under a known name takes it.

use std::io;

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, FindWindowW, GetWindowThreadProcessId, SMTO_ABORTIFHUNG,
    SendMessageTimeoutW, WM_COPYDATA,
};
use windows::core::HSTRING;

use crate::hidden_window;

/// What marks a message as one of these ("gnnt").
const WORD: usize = 0x746E_6E67;
/// How long the other program may take to answer.
const ANSWERS_MS: u32 = 2000;

/// Take what other programs say to `name`, until this one ends. `take` is
/// called on another thread, and answers whether something comes of it.
pub fn listen(name: &str, take: impl Fn(&[u8]) -> bool + Send + 'static) -> io::Result<()> {
    let name = name.to_owned();
    let (made, listens) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("words".into())
        .spawn(move || {
            let window = hidden_window::create(
                &name,
                Box::new(move |_, message, _, l| {
                    if message != WM_COPYDATA {
                        return None;
                    }
                    // SAFETY: with this message, Windows passes a description
                    // that is valid while it is answered.
                    let said = unsafe { &*(l.0 as *const COPYDATASTRUCT) };
                    if said.dwData != WORD || said.lpData.is_null() {
                        return None;
                    }
                    // SAFETY: as above, for as many bytes as it says.
                    let word = unsafe {
                        std::slice::from_raw_parts(said.lpData.cast::<u8>(), said.cbData as usize)
                    };
                    Some(LRESULT(take(word).into()))
                }),
            );
            let there = window.is_ok();
            let _ = made.send(window.map(drop));
            if there {
                hidden_window::run();
            }
        })?;
    listens.recv().map_err(io::Error::other)?
}

/// Say `word` to the program that listens to `name`, which may then come to
/// the front. Returns whether it took it; `false` also if there is none.
pub fn say(name: &str, word: &[u8]) -> bool {
    // SAFETY: the name is valid for the call.
    let Ok(window) = (unsafe { FindWindowW(&HSTRING::from(name), None) }) else {
        return false;
    };
    let said = COPYDATASTRUCT {
        dwData: WORD,
        cbData: word.len() as u32,
        lpData: word.as_ptr().cast_mut().cast(),
    };
    let (mut process, mut answer) = (0, 0);
    // SAFETY: the places for the answers, and `said` with its bytes, are valid
    // for the calls. The bytes are only read: Windows copies them for the
    // other program. Without the right to give the front away, its window
    // stays behind, and nothing else.
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut process));
        let _ = AllowSetForegroundWindow(process);
        SendMessageTimeoutW(
            window,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(&raw const said as isize),
            SMTO_ABORTIFHUNG,
            ANSWERS_MS,
            Some(&mut answer),
        );
    }
    answer == 1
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
    }
}
