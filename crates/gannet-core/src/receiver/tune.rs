//! Picks the number of streams while a job runs.
//!
//! More streams help when one stream cannot fill the link (latency, a
//! sender that serves one file at a time), but hurt when the source is a
//! spinning-disk RAID: parallel reads make the heads seek between files.
//! Measured on a 3-HDD RAID 0 behind SMB: 1 reader 490 MB/s, 4 readers
//! 427 MB/s. So the tuner starts small and only keeps a stream it adds if
//! throughput actually rises; otherwise it goes back and holds. Every so
//! often it probes one more stream again, in case conditions changed.

/// Relative gain a probe must show to keep the extra stream.
const GAIN: f64 = 0.10;

/// Measurement windows to hold a setting before probing again.
const HOLD_WINDOWS: u32 = 12;

/// What the caller should do with the streams after a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Keep the current count.
    Hold,
    /// Open one more stream.
    Add,
    /// Retire one stream (after its current files).
    Remove,
}

/// A probe down keeps the lower count if it loses less than this.
const KEEP_FEWER: f64 = 0.03;

#[derive(Debug, Clone, Copy)]
enum Phase {
    /// Adding streams while each one raises throughput.
    Up,
    /// Back at the best count after a step up that did not pay; measuring
    /// it again as the reference for probing down.
    Back,
    /// Removing streams while throughput holds (fewer streams = fewer seeks
    /// at the source).
    Down { reference: f64 },
    /// Settled, for this many windows.
    Hold(u32),
}

/// Hill-climbing controller for the stream count.
#[derive(Debug, Clone)]
pub struct Tuner {
    max: usize,
    current: usize,
    /// Best rate seen while climbing, and the count that reached it.
    best_rate: f64,
    best_n: usize,
    phase: Phase,
    /// Probe below the start only in the first round; later rounds only
    /// check whether one more stream now helps.
    probe_down: bool,
}

impl Tuner {
    /// Start with `start` streams, never more than `max` (and at least 1).
    pub fn new(start: usize, max: usize) -> Self {
        let max = max.max(1);
        let current = start.clamp(1, max);
        Self {
            max,
            current,
            best_rate: 0.0,
            best_n: current,
            phase: Phase::Up,
            probe_down: true,
        }
    }

    /// Streams the tuner wants right now.
    pub fn streams(&self) -> usize {
        self.current
    }

    /// Start over with `n` streams (at most the maximum), as if the job
    /// began with them.
    pub fn restart_at(&mut self, n: usize) {
        *self = Self::new(n, self.max);
    }

    /// The caller could not open a stream it was told to add (or one was
    /// lost): accept the lower count and hold there.
    pub fn set_actual(&mut self, n: usize) {
        if n < self.current {
            self.current = n.max(1);
            self.best_n = self.best_n.min(self.current);
            self.phase = Phase::Hold(0);
        }
    }

    /// Feed the throughput (bytes/s) of the last window, measured with
    /// [`streams`](Self::streams) streams running.
    pub fn observe(&mut self, rate: f64) -> Action {
        match self.phase {
            Phase::Hold(windows) => {
                let windows = windows + 1;
                if windows < HOLD_WINDOWS || self.current >= self.max {
                    self.phase = Phase::Hold(windows);
                    return Action::Hold;
                }
                // Probe one more stream from here.
                self.best_rate = rate;
                self.best_n = self.current;
                self.probe_down = false;
                self.phase = Phase::Up;
                self.current += 1;
                Action::Add
            }
            Phase::Up => {
                if rate > self.best_rate * (1.0 + GAIN) {
                    self.best_rate = rate;
                    self.best_n = self.current;
                    if self.current < self.max {
                        self.current += 1;
                        return Action::Add;
                    }
                    self.phase = Phase::Hold(0);
                    return Action::Hold;
                }
                if self.current > self.best_n {
                    self.current -= 1;
                    self.phase = Phase::Back;
                    return Action::Remove;
                }
                self.phase = Phase::Hold(0);
                Action::Hold
            }
            Phase::Back => {
                if self.probe_down && self.current > 1 {
                    self.current -= 1;
                    self.phase = Phase::Down { reference: rate };
                    return Action::Remove;
                }
                self.phase = Phase::Hold(0);
                Action::Hold
            }
            Phase::Down { reference } => {
                if rate >= reference * (1.0 - KEEP_FEWER) {
                    if self.current > 1 {
                        self.current -= 1;
                        self.phase = Phase::Down {
                            reference: reference.max(rate),
                        };
                        return Action::Remove;
                    }
                    self.phase = Phase::Hold(0);
                    return Action::Hold;
                }
                self.current += 1;
                self.phase = Phase::Hold(0);
                Action::Add
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive the tuner against a model throughput curve until it holds.
    fn settle(t: &mut Tuner, curve: impl Fn(usize) -> f64) -> usize {
        for _ in 0..20 {
            if t.observe(curve(t.streams())) == Action::Hold {
                return t.streams();
            }
        }
        panic!("did not settle");
    }

    #[test]
    fn stays_low_when_more_streams_hurt() {
        // HDD RAID: one reader is best.
        let mut t = Tuner::new(2, 16);
        let n = settle(&mut t, |n| match n {
            1 => 490.0,
            2 => 470.0,
            _ => 430.0,
        });
        // Probes 3 (worse), returns to 2, probes 1 (better) and keeps it.
        assert_eq!(n, 1);
    }

    #[test]
    fn climbs_while_it_pays_and_stops_at_the_knee() {
        // Latency-bound link: each stream adds until the link is full at 6.
        let mut t = Tuner::new(2, 16);
        let n = settle(&mut t, |n| (n.min(6) * 200) as f64);
        assert_eq!(n, 6);
        assert_eq!(t.streams(), 6);
    }

    #[test]
    fn respects_the_maximum() {
        let mut t = Tuner::new(2, 4);
        let n = settle(&mut t, |n| (n * 100) as f64);
        assert_eq!(n, 4);
        for _ in 0..50 {
            assert_eq!(t.observe(400.0), Action::Hold);
        }
    }

    #[test]
    fn probes_again_after_holding() {
        let mut t = Tuner::new(1, 8);
        assert_eq!(settle(&mut t, |_| 100.0), 1);
        let mut actions = vec![];
        for _ in 0..HOLD_WINDOWS {
            actions.push(t.observe(100.0));
        }
        assert_eq!(actions.last(), Some(&Action::Add));
        assert!(
            actions[..actions.len() - 1]
                .iter()
                .all(|a| *a == Action::Hold)
        );
        // The probe shows nothing: back to 1.
        assert_eq!(t.observe(100.0), Action::Remove);
        assert_eq!(t.streams(), 1);
    }

    #[test]
    fn lost_streams_lower_the_count() {
        let mut t = Tuner::new(4, 8);
        t.set_actual(2);
        assert_eq!(t.streams(), 2);
        assert_eq!(t.observe(100.0), Action::Hold);
    }
}
