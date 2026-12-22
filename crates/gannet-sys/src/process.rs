//! Which process serves a Unix socket, and asking one to stop.

use std::io;
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;

/// The process at the other end of `stream`: for a connected client, the one
/// that listens on the socket.
#[cfg(target_os = "linux")]
pub fn peer_pid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd as _;
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the descriptor is open for as long as `stream` is borrowed, and
    // `cred` and `len` are valid for writes, `len` holding the size of `cred`.
    let r = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    u32::try_from(cred.pid)
        .ok()
        .filter(|&pid| pid > 0)
        .ok_or_else(|| io::Error::other("the socket's process is not known"))
}

/// Send `pid` an interrupt (as Ctrl+C does), which the agent takes as
/// "stop": running copies wind down so that they can go on later.
pub fn interrupt(pid: u32) -> io::Result<()> {
    // 0 and negative numbers mean groups of processes.
    let pid = libc::pid_t::try_from(pid)
        .ok()
        .filter(|&p| p > 1)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: kill takes no pointers; `pid` names a single process.
    if unsafe { libc::kill(pid, libc::SIGINT) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn the_peer_of_a_socket_pair_is_this_process() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert_eq!(peer_pid(&a).unwrap(), std::process::id());
    }

    #[test]
    fn interrupts_one_process_and_never_a_group() {
        use std::os::unix::process::ExitStatusExt as _;
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        interrupt(child.id()).unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGINT));
        assert!(interrupt(0).is_err());
        assert!(interrupt(1).is_err());
        assert!(interrupt(u32::MAX).is_err());
    }
}
