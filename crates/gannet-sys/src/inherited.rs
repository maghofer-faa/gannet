//! Files that whoever started this program left open in it.
//!
//! An AppImage stays mounted for as long as any program has the pipe open
//! that its runtime made, and every program started from it inherits that
//! pipe. The agent, or a browser opened from the window, would keep the
//! AppImage mounted long after its window is gone, and an updated one's old
//! file on the disk.

use std::io;
use std::os::fd::RawFd;

/// Leave them open here, but don't pass them on to programs started from now
/// on.
pub fn keep_from_children() -> io::Result<()> {
    for fd in inherited()? {
        // SAFETY: fcntl with F_SETFD takes no pointers, and changes only
        // what a later exec does with the descriptor.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Close them. To be called first thing in `main`, before anything else could
/// have opened a file that is passed on.
pub fn close() -> io::Result<()> {
    for fd in inherited()? {
        // SAFETY: close takes no pointers. Nothing in this program owns the
        // descriptor: the standard library marks all that it opens
        // close-on-exec, and `inherited` leaves those out.
        unsafe { libc::close(fd) };
    }
    Ok(())
}

/// The open descriptors that a program started from here would get, other
/// than its input and outputs.
fn inherited() -> io::Result<Vec<RawFd>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fd")? {
        let name = entry?.file_name();
        let Some(fd) = name.to_str().and_then(|n| n.parse::<RawFd>().ok()) else {
            continue;
        };
        // SAFETY: fcntl with F_GETFD takes no pointers; for a descriptor
        // closed in the meantime it fails.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if fd > libc::STDERR_FILENO && flags != -1 && flags & libc::FD_CLOEXEC == 0 {
            found.push(fd);
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Read as _;
    use std::os::fd::FromRawFd as _;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    use super::*;

    /// A pipe as an AppImage's runtime makes it: passed on.
    fn pipe() -> (File, File) {
        let mut ends = [0; 2];
        // SAFETY: `ends` has room for the two descriptors.
        assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);
        // SAFETY: both are new, and owned by nothing else.
        unsafe { (File::from_raw_fd(ends[0]), File::from_raw_fd(ends[1])) }
    }

    /// Whether the pipe ends while `child`, started with it, still runs.
    fn ends_before(mut child: Child, (mut read, write): (File, File)) -> bool {
        drop(write);
        let (tell, told) = std::sync::mpsc::channel();
        std::thread::spawn(move || tell.send(read.read(&mut [0]).unwrap()));
        let ended = told.recv_timeout(Duration::from_secs(10)) == Ok(0);
        let runs = child.try_wait().unwrap().is_none();
        child.kill().unwrap();
        child.wait().unwrap();
        ended && runs
    }

    #[test]
    fn children_do_not_get_what_is_kept_from_them() {
        let pipe = pipe();
        keep_from_children().unwrap();
        let child = Command::new("sleep").arg("60").spawn().unwrap();
        assert!(ends_before(child, pipe));
    }

    /// Not a test: the program that the next one starts.
    #[test]
    #[ignore = "started by another test"]
    fn a_program_that_closes_what_it_got() {
        close().unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }

    #[test]
    fn a_program_can_close_what_it_got() {
        let pipe = pipe();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact"])
            .arg("inherited::tests::a_program_that_closes_what_it_got")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        assert!(ends_before(child, pipe));
    }
}
