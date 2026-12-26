//! One window for the user's agent. Whatever opens gannet (the start menu, the
//! icon of a pasted copy, a script) brings the window that is open to the
//! front, and tells it what to show.
//!
//! A window opened for another agent, with `--api`, stands by itself.

use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

/// What a window is opened for; nothing in particular if all is empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    /// The transfer to show.
    pub job: Option<u64>,
    /// Files and folders for a new transfer.
    pub files: Vec<String>,
}

/// Whether this window is about to close for the one that comes after an
/// update.
static GIVES_WAY: AtomicBool = AtomicBool::new(false);

/// Leave what is asked from now on to the next window, or no longer.
pub fn give_way(on: bool) {
    GIVES_WAY.store(on, Ordering::Relaxed);
}

#[cfg(any(windows, target_os = "linux"))]
pub use here::{Asks, First, claim, hand_over};

#[cfg(any(windows, target_os = "linux"))]
mod here {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use gannet_sys::mark::Mark;
    use gannet_sys::word;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    use super::{Ask, GIVES_WAY};

    /// What the first window holds and listens to. Windows of 0.10.0 and
    /// before don't know it.
    const NAME: &str = "gannet.one-window";
    /// How long a window may take to begin listening, or to go.
    const PATIENCE: Duration = Duration::from_secs(5);
    const AGAIN_AFTER: Duration = Duration::from_millis(50);

    /// What others ask of this window.
    pub type Asks = UnboundedReceiver<Ask>;
    /// What makes this program's window the one, for as long as the mark
    /// lives, and what others ask of it.
    pub type First = (Mark, Asks);

    /// Give `ask` to the open window. `false` if none takes it.
    pub fn hand_over(ask: &Ask) -> bool {
        hand_over_to(NAME, ask)
    }

    /// Become the one window, or give `ask` to the one there is: `Ok(None)`,
    /// and there is nothing left to do. An error means neither: better a
    /// second window than none.
    pub fn claim(ask: &Ask) -> std::io::Result<Option<First>> {
        claim_as(NAME, ask, PATIENCE)
    }

    pub(super) fn hand_over_to(name: &str, ask: &Ask) -> bool {
        serde_json::to_vec(ask).is_ok_and(|word| word::say(name, &word))
    }

    pub(super) fn claim_as(
        name: &str,
        ask: &Ask,
        patience: Duration,
    ) -> std::io::Result<Option<First>> {
        let until = Instant::now() + patience;
        loop {
            if let Some(mark) = Mark::only(name)? {
                let (send, asks) = unbounded_channel();
                word::listen(name, move |word| {
                    !GIVES_WAY.load(Ordering::Relaxed)
                        && serde_json::from_slice(word).is_ok_and(|ask| send.send(ask).is_ok())
                })?;
                return Ok(Some((mark, asks)));
            }
            // It may only just have started, or be closing.
            if hand_over_to(name, ask) {
                return Ok(None);
            }
            if Instant::now() > until {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(AGAIN_AFTER);
        }
    }
}

#[cfg(all(test, any(windows, target_os = "linux")))]
mod tests {
    use std::time::Duration;

    use super::here::{claim_as, hand_over_to};
    use super::*;

    #[test]
    fn the_second_window_leaves_it_to_the_first() {
        let name = format!("gannet-test-window-{}", std::process::id());
        let claim = |ask: &Ask, ms| claim_as(&name, ask, Duration::from_millis(ms));
        let shows = |job| Ask {
            job: Some(job),
            files: vec!["/scans/reel \u{fc}".into()],
        };
        assert!(!hand_over_to(&name, &shows(1)), "no window");
        let (mark, mut asks) = claim(&Ask::default(), 0).unwrap().unwrap();
        assert!(claim(&shows(2), 0).unwrap().is_none());
        assert!(hand_over_to(&name, &shows(3)));
        assert_eq!(asks.try_recv(), Ok(shows(2)));
        assert_eq!(asks.try_recv(), Ok(shows(3)));

        // One about to close for an update takes nothing; the next waits
        // until it is gone.
        give_way(true);
        assert!(claim(&shows(4), 0).is_err());
        let closes = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            assert!(asks.try_recv().is_err());
            drop((mark, asks));
            give_way(false);
        });
        #[cfg(windows)]
        {
            // The first window's program would have ended.
            closes.join().unwrap();
            assert!(!hand_over_to(&name, &shows(5)));
        }
        #[cfg(target_os = "linux")]
        {
            let second = claim(&shows(5), 10_000).unwrap();
            closes.join().unwrap();
            assert!(second.is_some());
        }
    }
}
