//! Keeps the PC awake while files are copied: a PC set to sleep after some
//! time would otherwise stop a long copy in the middle.

use std::io;
use std::time::{Duration, SystemTime};

/// How often the agent looks whether anything is copied.
pub(crate) const TICK: Duration = Duration::from_secs(1);
/// A longer time between two looks: the PC slept in between.
const SLEPT: Duration = Duration::from_secs(20);

/// Holds the PC awake while asked to, with what `take` returns.
pub(crate) struct Awake<T, F> {
    take: F,
    held: Option<T>,
    wanted: bool,
    looked: SystemTime,
    /// The log has been told that it does not work.
    told: bool,
}

impl<T, F: FnMut() -> io::Result<T>> Awake<T, F> {
    pub fn new(take: F) -> Self {
        Self {
            take,
            held: None,
            wanted: false,
            looked: SystemTime::UNIX_EPOCH,
            told: false,
        }
    }

    /// Hold the PC awake from now on, or let go. Returns why that does not
    /// work, the first time; a copy goes on all the same.
    pub fn set(&mut self, wanted: bool, now: SystemTime) -> Option<io::Error> {
        // Sent to sleep by hand, the system forgets what was asked of it.
        let slept = now
            .duration_since(self.looked)
            .is_ok_and(|since| since > SLEPT);
        self.looked = now;
        if wanted == self.wanted && !(wanted && slept) {
            return None;
        }
        self.wanted = wanted;
        self.held = None;
        if !wanted {
            return None;
        }
        match (self.take)() {
            Ok(held) => {
                self.held = Some(held);
                None
            }
            Err(_) if self.told => None,
            Err(e) => {
                self.told = true;
                Some(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    /// The time of the look `n` seconds in.
    fn at(n: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + n)
    }

    #[test]
    fn held_once_while_wanted() {
        let taken = Cell::new(0);
        let alive = Rc::new(());
        let mut awake = Awake::new(|| {
            taken.set(taken.get() + 1);
            Ok(Rc::clone(&alive))
        });
        let mut now = 0;
        let mut look = |wanted| {
            now += 1;
            assert!(awake.set(wanted, at(now)).is_none());
            (taken.get(), Rc::strong_count(&alive) - 1)
        };
        assert_eq!(look(false), (0, 0));
        assert_eq!(look(true), (1, 1));
        assert_eq!(look(true), (1, 1), "not asked for again");
        assert_eq!(look(false), (1, 0), "let go");
        assert_eq!(look(true), (2, 1));
    }

    #[test]
    fn asked_for_again_after_the_pc_slept() {
        let taken = Cell::new(0);
        let mut awake = Awake::new(|| {
            taken.set(taken.get() + 1);
            Ok(())
        });
        awake.set(true, at(1));
        awake.set(true, at(2));
        assert_eq!(taken.get(), 1);
        awake.set(true, at(3600));
        assert_eq!(taken.get(), 2);
        // A clock set back is no sleep.
        awake.set(true, at(10));
        assert_eq!(taken.get(), 2);
    }

    #[test]
    fn a_refusal_is_told_once() {
        let mut awake = Awake::new(|| Err::<(), _>(io::Error::other("no")));
        assert!(awake.set(true, at(1)).is_some());
        assert!(awake.set(true, at(2)).is_none());
        assert!(awake.set(false, at(3)).is_none());
        assert!(awake.set(true, at(4)).is_none(), "said already");
    }
}
