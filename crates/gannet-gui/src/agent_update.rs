//! An agent left running by an older gannet.
//!
//! The agent outlives the window, so after an update the old one can still
//! be running. The Windows installer stops the agent it replaces. An AppImage
//! is just a new file: its window finds the old agent answering and uses it.
//! So the window compares versions. Where the running agent is the one an
//! AppImage started, the window replaces it, but only while nothing is being
//! copied to or from this PC; anywhere else it says that the agent is older.

use std::sync::Arc;

use gannet_api::busy::{self, Busy};
use gannet_update::Version;

use crate::model::Snapshot;

/// This window's version, which is also that of the agent beside it.
pub const WINDOW_VERSION: &str = env!("CARGO_PKG_VERSION");

/// What came of trying to replace the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The new agent answers.
    Updated,
    /// Another PC is connected to it: ask again later.
    Busy,
    /// It was started some other way (a service, by hand): left alone.
    NotOurs,
    /// Why it did not work.
    Failed(String),
}

/// Replaces the running agent, which listens on the address given (empty:
/// it does not). Blocks for as long as that takes.
pub type AgentUpdater = Arc<dyn Fn(&str) -> Outcome + Send + Sync>;

/// Whether version `agent` is older than `window` (both `1.2.3`). One that
/// cannot be read is not, so nothing is replaced by mistake.
pub fn is_older(agent: &str, window: &str) -> bool {
    matches!((Version::parse(agent), Version::parse(window)), (Some(a), Some(w)) if a < w)
}

/// What replacing the agent now would cut off or lose, as the end of "It is
/// updated by itself once …"; `None` when nothing is.
pub fn waits_for(s: &Snapshot) -> Option<&'static str> {
    let busy = busy::busy(
        s.jobs.values(),
        &s.outbound,
        s.drops.as_ref(),
        s.pairings.as_ref(),
    )?;
    Some(match busy {
        Busy::Copying => "the running copies are done",
        Busy::OfferWaits => "the waiting offers are answered",
        Busy::PairingWaits => "the request to pair is answered",
        Busy::Preparing => "what you send is ready",
    })
}

/// What stopping the agent now interrupts, for whoever wants to quit; `None`
/// when nothing.
pub fn quitting_interrupts(s: &Snapshot) -> Option<&'static str> {
    let busy = busy::busy(
        s.jobs.values(),
        &s.outbound,
        s.drops.as_ref(),
        s.pairings.as_ref(),
    )?;
    Some(match busy {
        Busy::Copying => {
            "gannet is copying files to or from this PC. What it copies to this PC goes on when \
             gannet starts again. Another PC that copies from this one may have to start again."
        }
        Busy::OfferWaits => {
            "An offer from another PC waits for your answer. It is lost if you quit now."
        }
        Busy::PairingWaits => "A request to pair waits for an answer. It is lost if you quit now.",
        Busy::Preparing => {
            "gannet is preparing something you send to another PC. That stops if you quit now."
        }
    })
}

#[cfg(target_os = "linux")]
pub use appimage::AppImageAgent;

#[cfg(target_os = "linux")]
mod appimage {
    use std::ffi::OsString;
    use std::fs;
    use std::io;
    use std::os::unix::ffi::OsStringExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use gannet_api::Endpoint;

    use super::Outcome;
    use crate::autostart;

    /// The agent winds down within 30 s; a little more for the rest.
    const STOPS_WITHIN: Duration = Duration::from_secs(40);
    /// How long the new agent may take to answer.
    const ANSWERS_WITHIN: Duration = Duration::from_secs(10);

    /// The agent an AppImage brings, and the copy of it that runs (made by
    /// the AppImage's start script, see `scripts/build-appimage.sh`).
    #[derive(Debug, Clone)]
    pub struct AppImageAgent {
        /// In the mounted AppImage.
        pub bundled: PathBuf,
        /// Outside it, where it keeps running when the window closes.
        pub installed: PathBuf,
    }

    impl AppImageAgent {
        /// The one of the AppImage this window runs from, if it does.
        pub fn of_this_window() -> Option<Self> {
            std::env::var_os("APPIMAGE")?;
            let bundled = std::env::current_exe().ok()?.with_file_name("gannet-agent");
            let data = std::env::var_os("XDG_DATA_HOME")
                .filter(|d| !d.is_empty())
                .map(PathBuf::from)
                .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))?;
            bundled.is_file().then(|| Self {
                bundled,
                installed: data.join("gannet/gannet-agent"),
            })
        }

        /// Replace the agent that answers on `endpoint` and listens on
        /// `listen`, unless another PC is connected to it.
        pub fn update(&self, endpoint: &Endpoint, listen: &str) -> Outcome {
            let pid = match UnixStream::connect(&endpoint.0)
                .and_then(|s| gannet_sys::process::peer_pid(&s))
            {
                Ok(pid) => pid,
                Err(e) => return Outcome::Failed(format!("cannot find it: {e}")),
            };
            if !self.started(pid) {
                return Outcome::NotOurs;
            }
            // The new file first: if that fails, the old agent still runs.
            if let Err(e) = self.install() {
                return Outcome::Failed(format!("cannot write {}: {e}", self.installed.display()));
            }
            // As late as possible, and also for agents that cannot tell what
            // other PCs copy from them (0.1).
            match has_visitors(pid, listen) {
                Ok(false) => {}
                Ok(true) => return Outcome::Busy,
                Err(e) => return Outcome::Failed(format!("cannot see its connections: {e}")),
            }
            if let Err(e) = gannet_sys::process::interrupt(pid) {
                return Outcome::Failed(format!("cannot stop it: {e}"));
            }
            if !within(STOPS_WITHIN, || !is_alive(pid)) {
                return Outcome::Failed("it does not stop".into());
            }
            if let Err(e) = autostart::spawn_logging(&self.installed) {
                return Outcome::Failed(format!("cannot start the new one: {e}"));
            }
            if within(ANSWERS_WITHIN, || autostart::agent_answers(endpoint)) {
                Outcome::Updated
            } else {
                Outcome::Failed("the new one does not answer".into())
            }
        }

        /// Whether process `pid` is the agent as the AppImage starts it: that
        /// file, without options (one started by hand may have some, which
        /// would be lost).
        fn started(&self, pid: u32) -> bool {
            let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) else {
                return false;
            };
            // What Linux adds once the file was replaced or deleted.
            let exe = exe.into_os_string().into_vec();
            let exe = exe.strip_suffix(b" (deleted)").unwrap_or(&exe);
            let exe = PathBuf::from(OsString::from_vec(exe.to_vec()));
            let args = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            same_place(&exe, &self.installed) && args.iter().filter(|&&b| b == 0).count() == 1
        }

        /// Put the bundled agent in place, whole or not at all. The running
        /// one keeps its own file until it stops.
        fn install(&self) -> io::Result<()> {
            let new = self.installed.with_file_name("gannet-agent.new");
            fs::copy(&self.bundled, &new)?;
            fs::set_permissions(&new, fs::Permissions::from_mode(0o755))?;
            fs::rename(&new, &self.installed)
        }
    }

    /// Whether two paths are the same file name in the same folder, whatever
    /// links lead there. (The file itself may be gone.)
    fn same_place(a: &Path, b: &Path) -> bool {
        let folder = |p: &Path| fs::canonicalize(p.parent()?).ok();
        a.file_name() == b.file_name() && folder(a).is_some() && folder(a) == folder(b)
    }

    /// Whether `pid` runs (one that ended but was not collected does not).
    fn is_alive(pid: u32) -> bool {
        fs::read(format!("/proc/{pid}/stat")).is_ok_and(|s| {
            // The state follows the name, which ends at the last bracket.
            let after = s.iter().rposition(|&b| b == b')').map_or(0, |i| i + 2);
            s.get(after).is_some_and(|&b| b != b'Z' && b != b'X')
        })
    }

    fn within(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        loop {
            if done() {
                return true;
            }
            if start.elapsed() >= limit {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Whether anyone is connected to the port of `listen` ("host:port").
    fn has_visitors(pid: u32, listen: &str) -> io::Result<bool> {
        if listen.is_empty() {
            return Ok(false);
        }
        let port = listen
            .rsplit(':')
            .next()
            .and_then(|p| p.parse::<u16>().ok())
            .ok_or_else(|| io::Error::other(format!("no port in {listen:?}")))?;
        let v4 = fs::read_to_string(format!("/proc/{pid}/net/tcp"))?;
        // Not there without IPv6.
        let v6 = fs::read_to_string(format!("/proc/{pid}/net/tcp6")).unwrap_or_default();
        Ok(connected_to(&v4, port) || connected_to(&v6, port))
    }

    /// Whether a table such as `/proc/net/tcp` has an established connection
    /// to local port `port`.
    fn connected_to(table: &str, port: u16) -> bool {
        const ESTABLISHED: &str = "01";
        table.lines().skip(1).any(|line| {
            let mut fields = line.split_whitespace().skip(1);
            let local = fields.next().and_then(|a| a.rsplit(':').next());
            let state = fields.nth(1);
            state == Some(ESTABLISHED)
                && local.and_then(|p| u16::from_str_radix(p, 16).ok()) == Some(port)
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_open_connections_to_the_port_count() {
            let table = "  sl  local_address rem_address   st tx_queue rx_queue\n   \
                         0: 00000000:1E14 00000000:0000 0A 00000000:00000000\n   \
                         1: 2500A8C0:1E14 2300A8C0:F6F1 06 00000000:00000000\n   \
                         2: 2500A8C0:9C42 2300A8C0:1E14 01 00000000:00000000\n";
            assert!(!connected_to(table, 7700), "listening, closing, outgoing");
            let table = format!("{table}   3: 2500A8C0:1E14 2300A8C0:F6F2 01 00000000:00000000\n");
            assert!(connected_to(&table, 7700));
            assert!(!connected_to(&table, 7710));
        }

        #[test]
        fn a_visitor_is_seen_until_it_leaves() {
            let me = std::process::id();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let listen = listener.local_addr().unwrap().to_string();
            assert!(!has_visitors(me, &listen).unwrap());
            let visitor = std::net::TcpStream::connect(&listen).unwrap();
            assert!(has_visitors(me, &listen).unwrap());
            drop(visitor);
            assert!(within(Duration::from_secs(5), || {
                !has_visitors(me, &listen).unwrap()
            }));
            assert!(!has_visitors(me, "").unwrap(), "receives only");
            assert!(has_visitors(me, "nonsense").is_err());
        }

        #[test]
        fn another_program_is_not_the_agent() {
            let dir = std::env::temp_dir();
            let agent = AppImageAgent {
                bundled: dir.join("nothing"),
                installed: dir.join("gannet-agent"),
            };
            assert!(!agent.started(std::process::id()));
        }

        #[test]
        fn an_ended_process_is_not_alive() {
            let mut child = std::process::Command::new("true").spawn().unwrap();
            let pid = child.id();
            assert!(within(Duration::from_secs(5), || !is_alive(pid)));
            child.wait().unwrap();
            assert!(!is_alive(pid));
            assert!(is_alive(std::process::id()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gannet_api::v1::{DropList, IncomingOffer, JobState, JobStatus, OfferState, Outbound};

    #[test]
    fn versions_compare_by_number() {
        assert!(is_older("0.1.0", "0.3.0"));
        assert!(is_older("0.9.0", "0.10.0"));
        assert!(!is_older("0.3.0", "0.3.0"));
        assert!(!is_older("0.4.0", "0.3.0"), "an older window");
        assert!(!is_older("", "0.3.0"));
        assert!(!is_older("0.1", "0.3.0"));
        assert!(!is_older("0.1.0-dev", "0.3.0"));
    }

    #[test]
    fn waits_for_copies_and_offers() {
        let mut s = Snapshot::default();
        assert_eq!(waits_for(&s), None);
        let job = |state: JobState| JobStatus {
            id: 1,
            state: state as i32,
            ..Default::default()
        };
        for state in [JobState::Running, JobState::Queued] {
            s.jobs.insert(1, job(state));
            assert!(waits_for(&s).unwrap().contains("copies"));
        }
        s.jobs.insert(1, job(JobState::Paused));
        assert_eq!(waits_for(&s), None, "the next agent knows it");
        s.jobs.insert(1, job(JobState::Failed));
        assert_eq!(waits_for(&s), None);
        s.jobs.get_mut(&1).unwrap().retry_in_ms = 5_000;
        assert!(waits_for(&s).unwrap().contains("copies"), "tried again");
        s.jobs.clear();

        s.outbound = vec![Outbound::default()];
        assert!(waits_for(&s).unwrap().contains("copies"));
        s.outbound[0].ended = true;
        assert_eq!(waits_for(&s), None);

        let offer = |state: OfferState| IncomingOffer {
            state: state as i32,
            ..Default::default()
        };
        s.drops = Some(DropList {
            offers: vec![offer(OfferState::OfferWaiting)],
            ..Default::default()
        });
        assert!(waits_for(&s).unwrap().contains("offers"));
        s.drops.as_mut().unwrap().offers = vec![offer(OfferState::OfferAccepted)];
        assert_eq!(waits_for(&s), None);
    }
}
