//! Keeping the system from going to sleep by itself while there is work.
//!
//! Only the sleep that comes when nobody uses the PC is held off. The screen
//! may still turn off.

use std::io;

/// While this is alive, the system does not go to sleep for being idle.
/// Dropping it lets go, and so does the end of the process, however it ends.
#[derive(Debug)]
pub struct StayAwake(#[allow(dead_code, reason = "kept for its Drop")] sys::Held);

impl StayAwake {
    /// Ask the system to stay awake. `why` is shown in its own list of what
    /// keeps it awake. Can take some seconds where a service answers slowly.
    pub fn new(why: &str) -> io::Result<Self> {
        sys::hold(why).map(Self)
    }
}

/// A power request: `powercfg /requests` lists it. Windows ends it when the
/// user sends the PC to sleep, so it has to be asked for again after that.
#[cfg(windows)]
mod sys {
    use std::io;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};

    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Power::{
        PowerClearRequest, PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest,
    };
    use windows_sys::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
    use windows_sys::Win32::System::Threading::{
        POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
    };

    #[derive(Debug)]
    pub struct Held(OwnedHandle);

    pub fn hold(why: &str) -> io::Result<Held> {
        let mut why: Vec<u16> = why.encode_utf16().chain([0]).collect();
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: why.as_mut_ptr(),
            },
        };
        // SAFETY: `context` and the NUL-terminated string it points to
        // outlive the call, which copies them.
        let handle = unsafe { PowerCreateRequest(&context) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a valid handle just made, owned by nothing else.
        let request = unsafe { OwnedHandle::from_raw_handle(handle) };
        // SAFETY: `request` is an open power request.
        if unsafe { PowerSetRequest(request.as_raw_handle(), PowerRequestSystemRequired) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Held(request))
    }

    impl Drop for Held {
        fn drop(&mut self) {
            // SAFETY: the handle is open until the field is dropped, after
            // this.
            unsafe { PowerClearRequest(self.0.as_raw_handle(), PowerRequestSystemRequired) };
        }
    }
}

/// A program of the system holds the lock for as long as its input is open,
/// which ends with this process too.
#[cfg(unix)]
mod sys {
    use std::io::{self, Read as _};
    use std::process::{Child, Command, Stdio};

    #[derive(Debug)]
    pub struct Held(Child);

    /// An inhibitor lock of systemd-logind. Closing the lid is by default
    /// not held off by one.
    #[cfg(target_os = "linux")]
    pub fn hold(why: &str) -> io::Result<Held> {
        let lock = |what: &str| {
            start(
                Command::new("systemd-inhibit")
                    .arg(format!("--what={what}"))
                    .args(["--who=gannet", "--mode=block"])
                    .arg(format!("--why={why}")),
            )
        };
        // An agent that runs as a service of the system may not hold off
        // sleep that something asks for, only being idle.
        lock("sleep:idle").or_else(|e| match e.kind() {
            io::ErrorKind::NotFound => Err(e),
            _ => lock("idle"),
        })
    }

    /// A power assertion: `pmset -g assertions` lists it.
    #[cfg(target_os = "macos")]
    pub fn hold(_why: &str) -> io::Result<Held> {
        start(Command::new("/usr/bin/caffeinate").arg("-i"))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub fn hold(_why: &str) -> io::Result<Held> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Run `holder`, which takes the lock and then runs what follows its
    /// arguments; that says when the lock is there, and waits for the end of
    /// its input.
    #[allow(dead_code, reason = "not used where nothing is known to hold")]
    fn start(holder: &mut Command) -> io::Result<Held> {
        let mut child = holder
            .args(["/bin/sh", "-c", "echo held; exec cat >/dev/null"])
            // Of an AppImage: its libraries are not for the system's programs.
            .env_remove("LD_LIBRARY_PATH")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut said = [0; 5];
        let held = match &mut child.stdout {
            Some(out) => out.read_exact(&mut said).is_ok() && &said == b"held\n",
            None => false,
        };
        if held {
            return Ok(Held(child));
        }
        drop(child.stdin.take());
        let out = child.wait_with_output()?;
        let why = String::from_utf8_lossy(&out.stderr);
        Err(io::Error::other(match why.trim() {
            "" => "the system refused".to_owned(),
            why => why.to_owned(),
        }))
    }

    impl Drop for Held {
        fn drop(&mut self) {
            // The end of its input ends the program, and the lock with it.
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn a_request_is_taken_and_let_go() {
        let held = StayAwake::new("gannet's test").unwrap();
        let again = StayAwake::new("gannet's test").unwrap();
        drop(held);
        drop(again);
    }

    /// Where the system has no such service, or refuses, that is an error
    /// and nothing hangs. Where it does not, its list has the lock.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_lock_is_listed_until_it_is_let_go() {
        let why = format!("gannet test {}", std::process::id());
        let listed = || {
            let out = std::process::Command::new("systemd-inhibit")
                .args(["--list", "--no-pager"])
                .env("COLUMNS", "400")
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).contains(&why)
        };
        match StayAwake::new(&why) {
            Ok(held) => {
                assert!(listed());
                drop(held);
                assert!(!listed());
            }
            Err(e) => eprintln!("no lock here: {e}"),
        }
    }
}
