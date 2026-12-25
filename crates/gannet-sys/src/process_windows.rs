//! Which processes run a program, stopping them, which process serves a named
//! pipe, and whether anyone is connected to one.

use std::ffi::{OsString, c_void};
use std::io;
use std::os::windows::ffi::OsStringExt as _;
use std::os::windows::io::{AsRawHandle, FromRawHandle as _, OwnedHandle};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE,
    NO_ERROR, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP_STATE_ESTAB, MIB_TCP_STATE_LISTEN, MIB_TCP6ROW_OWNER_PID,
    MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_ACCESS_RIGHTS, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
};

/// The process that serves `pipe`, the client's end of a named pipe.
pub fn pipe_server(pipe: &impl AsRawHandle) -> io::Result<u32> {
    let mut pid = 0;
    // SAFETY: the handle is open for as long as `pipe` is borrowed, and `pid`
    // is valid for writes.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

/// The processes that run the program file `exe`. One whose file this
/// account may not see (another user's) is left out.
pub fn running(exe: &Path) -> io::Result<Vec<u32>> {
    let name = exe.file_name().unwrap_or_default();
    let place = same_form(exe);
    Ok(processes()?
        .into_iter()
        .filter(|(_, n)| n.eq_ignore_ascii_case(name))
        .filter(|&(pid, _)| {
            open(pid, PROCESS_QUERY_LIMITED_INFORMATION)
                .and_then(|process| program_of(&process))
                .is_ok_and(|p| same_form(&p) == place)
        })
        .map(|(pid, _)| pid)
        .collect())
}

/// End the processes that run the program file `exe`, at once and without
/// asking them, and wait until they are gone: for all of them together no
/// longer than `patience`, then the error is `TimedOut`.
pub fn stop(exe: &Path, patience: Duration) -> io::Result<()> {
    let place = same_form(exe);
    let mut ending = Vec::new();
    for pid in running(exe)? {
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE;
        let process = match open(pid, access) {
            Ok(process) => process,
            // It has ended meanwhile.
            Err(e) if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => continue,
            Err(e) => return Err(e),
        };
        // It may have ended, and its id gone to another program. While the
        // handle is open, that can't happen any more.
        if !program_of(&process).is_ok_and(|p| same_form(&p) == place) {
            continue;
        }
        // SAFETY: the process handle is open.
        let refused = if unsafe { TerminateProcess(process.as_raw_handle(), 1) } == 0 {
            Some(io::Error::last_os_error())
        } else {
            None
        };
        ending.push((process, refused));
    }
    let deadline = Instant::now() + patience;
    for (process, refused) in ending {
        let left = deadline.saturating_duration_since(Instant::now());
        match (wait(&process, left)?, refused) {
            (true, _) => {}
            // One that is already ending refuses too, so only now is this
            // known to be an error.
            (false, Some(e)) => return Err(e),
            (false, None) => return Err(io::ErrorKind::TimedOut.into()),
        }
    }
    Ok(())
}

/// Whether `process` ends within `patience`.
fn wait(process: &OwnedHandle, patience: Duration) -> io::Result<bool> {
    // u32::MAX would be no limit.
    let ms = u32::try_from(patience.as_millis()).map_or(u32::MAX - 1, |ms| ms.min(u32::MAX - 1));
    // SAFETY: the process handle is open.
    match unsafe { WaitForSingleObject(process.as_raw_handle(), ms) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

/// One spelling for a path: links and short names resolved where the file
/// exists, and lower case.
fn same_form(path: &Path) -> OsString {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_owned())
        .into_os_string()
        .to_ascii_lowercase()
}

/// Every process, with the name of its program file.
fn processes() -> io::Result<Vec<(u32, OsString)>> {
    // SAFETY: takes no pointers.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new, valid handle that nothing else owns.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: PROCESSENTRY32W is plain data, for which zeros are valid.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut found = Vec::new();
    // SAFETY: the snapshot is open and `entry` is valid, its size set.
    let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while more != 0 {
        let name = &entry.szExeFile;
        let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        found.push((entry.th32ProcessID, OsString::from_wide(&name[..end])));
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    let end = io::Error::last_os_error();
    if end.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
        return Err(end);
    }
    Ok(found)
}

fn open(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> io::Result<OwnedHandle> {
    // SAFETY: takes no pointers.
    let raw = unsafe { OpenProcess(access, 0, pid) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new, valid handle that nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

/// The program file `process` runs.
fn program_of(process: &OwnedHandle) -> io::Result<PathBuf> {
    // The longest path Windows has.
    let mut path = vec![0u16; 32_768];
    let mut len = path.len() as u32;
    // SAFETY: the process handle is open; `path` has room for `len`
    // characters, and `len` is valid for writes.
    let ok = unsafe {
        QueryFullProcessImageNameW(process.as_raw_handle(), 0, path.as_mut_ptr(), &mut len)
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(OsString::from_wide(&path[..len as usize]).into())
}

/// Whether anyone is connected to a TCP port that `pid` listens on.
pub fn has_visitors(pid: u32) -> io::Result<bool> {
    let v4 = tcp_table::<MIB_TCPROW_OWNER_PID>(AF_INET)?;
    let v6 = tcp_table::<MIB_TCP6ROW_OWNER_PID>(AF_INET6)?;
    let ends: Vec<End> = v4
        .iter()
        .map(|r| End {
            pid: r.dwOwningPid,
            port: r.dwLocalPort,
            state: r.dwState,
        })
        .chain(v6.iter().map(|r| End {
            pid: r.dwOwningPid,
            port: r.dwLocalPort,
            state: r.dwState,
        }))
        .filter(|e| e.pid == pid)
        .collect();
    Ok(connected_to_listener(&ends))
}

/// This PC's end of a TCP connection.
struct End {
    pid: u32,
    /// In network byte order; only compared.
    port: u32,
    state: u32,
}

fn connected_to_listener(ends: &[End]) -> bool {
    ends.iter()
        .filter(|e| e.state == MIB_TCP_STATE_ESTAB as u32)
        .any(|e| {
            ends.iter()
                .any(|l| l.state == MIB_TCP_STATE_LISTEN as u32 && l.port == e.port)
        })
}

/// A row type of [`GetExtendedTcpTable`]'s tables.
///
/// # Safety
/// Plain data of 4-byte alignment, as the `TCP_TABLE_OWNER_PID_ALL` table of
/// one address family holds it.
unsafe trait TcpRow: Copy {}
// SAFETY: the row of the IPv4 table: six u32.
unsafe impl TcpRow for MIB_TCPROW_OWNER_PID {}
// SAFETY: the row of the IPv6 table: bytes and u32.
unsafe impl TcpRow for MIB_TCP6ROW_OWNER_PID {}

/// The TCP connections and listeners of one address family. `R` must be the
/// row type of `family`.
fn tcp_table<R: TcpRow>(family: u16) -> io::Result<Vec<R>> {
    let mut size = 0u32;
    let mut table: Vec<u32> = Vec::new();
    // It can grow between the calls.
    for _ in 0..10 {
        let to = if table.is_empty() {
            std::ptr::null_mut()
        } else {
            table.as_mut_ptr().cast::<c_void>()
        };
        // SAFETY: `to` is null with `size` 0, or a buffer of `size` bytes.
        let r = unsafe {
            GetExtendedTcpTable(
                to,
                &mut size,
                0,
                u32::from(family),
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        match r {
            NO_ERROR if !table.is_empty() => {
                // The number of rows, then the rows (all 4-byte aligned).
                let room = (table.len() - 1) * size_of::<u32>() / size_of::<R>();
                let rows = (table[0] as usize).min(room);
                // SAFETY: `rows` rows fit in the buffer after its first u32,
                // which is aligned for them, and Windows has filled them in;
                // see `TcpRow`.
                let rows =
                    unsafe { std::slice::from_raw_parts(table.as_ptr().add(1).cast::<R>(), rows) };
                return Ok(rows.to_vec());
            }
            NO_ERROR | ERROR_INSUFFICIENT_BUFFER => {
                let len = (size as usize).div_ceil(size_of::<u32>()).max(1) + 64;
                table = vec![0; len];
                size = (len * size_of::<u32>()) as u32;
            }
            e => return Err(io::Error::from_raw_os_error(e as i32)),
        }
    }
    Err(io::Error::other("the list of connections keeps growing"))
}

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, TcpStream};
    use std::process::{Child, Command, Stdio};

    use super::*;

    #[test]
    fn finds_this_process_by_its_program() {
        let me = std::env::current_exe().unwrap();
        assert!(running(&me).unwrap().contains(&std::process::id()));
        let upper = PathBuf::from(me.to_str().unwrap().to_uppercase());
        assert!(running(&upper).unwrap().contains(&std::process::id()));
        // The same name in another folder is another program.
        let elsewhere = std::env::temp_dir().join(me.file_name().unwrap());
        assert!(running(&elsewhere).unwrap().is_empty());
    }

    /// Not a test: what the programs run that the next one stops.
    #[test]
    #[ignore = "only sleeps, for stops_only_the_program_meant"]
    fn runs_for_a_while() {
        std::thread::sleep(Duration::from_secs(60));
    }

    #[test]
    fn stops_only_the_program_meant() {
        let dir = tempfile::tempdir().unwrap();
        let start = |folder: &str| -> (PathBuf, Child) {
            let folder = dir.path().join(folder);
            std::fs::create_dir(&folder).unwrap();
            let exe = folder.join("agent.exe");
            std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
            let child = Command::new(&exe)
                .args(["--ignored", "--exact", "process::tests::runs_for_a_while"])
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            (exe, child)
        };
        let (exe, mut meant) = start("it's here");
        let (other_exe, mut other) = start("elsewhere");
        let patience = Duration::from_secs(20);
        let stopped = stop(&exe, patience);
        let ended = meant.try_wait();
        let other_runs = other.try_wait();
        let again = stop(&exe, patience);
        // Before anything can fail, so that none is left running.
        let _ = meant.kill();
        let _ = meant.wait();
        let _ = other.kill();
        let _ = other.wait();
        stopped.unwrap();
        assert_eq!(ended.unwrap().and_then(|s| s.code()), Some(1));
        assert!(other_runs.unwrap().is_none(), "the other one ended too");
        again.unwrap();
        assert!(running(&other_exe).unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_server_of_a_pipe_is_this_process() {
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
        let name = format!(r"\\.\pipe\gannet-server-pid-{}", std::process::id());
        let _server = ServerOptions::new().create(&name).unwrap();
        let client = ClientOptions::new().open(&name).unwrap();
        assert_eq!(pipe_server(&client).unwrap(), std::process::id());
    }

    #[test]
    fn a_visitor_is_a_connection_to_a_listener() {
        let end = |port, state| End {
            pid: 1,
            port,
            state: state as u32,
        };
        let listening = end(7700, MIB_TCP_STATE_LISTEN);
        let outgoing = end(50_123, MIB_TCP_STATE_ESTAB);
        assert!(!connected_to_listener(&[]));
        assert!(!connected_to_listener(&[listening, outgoing]));
        assert!(connected_to_listener(&[
            end(7700, MIB_TCP_STATE_LISTEN),
            end(7700, MIB_TCP_STATE_ESTAB),
        ]));
    }

    // One test, as they all look at this process's connections.
    #[test]
    fn a_visitor_is_seen_until_it_leaves() {
        let me = std::process::id();
        for address in ["127.0.0.1:0", "[::1]:0"] {
            let Ok(listener) = TcpListener::bind(address) else {
                continue; // no IPv6
            };
            assert!(!has_visitors(me).unwrap());
            let visitor = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (inside, _) = listener.accept().unwrap();
            assert!(has_visitors(me).unwrap());
            assert!(!has_visitors(0).unwrap(), "another process");
            drop((visitor, inside, listener));
        }
    }
}
