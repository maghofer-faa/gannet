//! Who may use the agent's local API on Windows: the named pipe's security
//! descriptor, account name lookup, and the identity of a connected client.
//!
//! The pipe grants full access to SYSTEM, the Administrators group, the
//! account the agent runs as and the accounts listed in `allowed_users`, and
//! denies network logons, so it can never be used remotely. Each connection
//! is checked again with the client's token (defence in depth).

use std::ffi::c_void;
use std::io;
use std::path::Path;

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    ConvertStringSidToSidW,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, GetTokenInformation, ImpersonateLoggedOnUser,
    LOGON32_LOGON_INTERACTIVE, LOGON32_PROVIDER_DEFAULT, LogonUserW, LookupAccountNameW,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, RevertToSelf,
    SECURITY_ATTRIBUTES, SID_AND_ATTRIBUTES, SID_NAME_USE, SetFileSecurityW, TOKEN_GROUPS,
    TOKEN_QUERY, TOKEN_USER, TokenGroups, TokenUser,
};
use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken,
};

/// The built-in Administrators group.
pub const ADMINISTRATORS: &str = "S-1-5-32-544";
/// The local system account.
pub const SYSTEM: &str = "S-1-5-18";
/// Every network logon; denied so the pipe is local only.
pub const NETWORK: &str = "S-1-5-2";

/// winnt.h: the group is enabled for access checks.
const SE_GROUP_ENABLED: u32 = 0x4;
/// winnt.h: the group only matches deny entries (a UAC-filtered admin).
const SE_GROUP_USE_FOR_DENY_ONLY: u32 = 0x10;
/// sddl.h.
const SDDL_REVISION_1: u32 = 1;

/// The descriptor as SDDL: protected DACL, network logons denied first, full
/// access for SYSTEM, Administrators and each SID in `allowed`.
pub fn pipe_sddl(allowed: &[String]) -> String {
    let mut sddl = format!("D:P(D;;GA;;;{NETWORK})(A;;GA;;;{SYSTEM})(A;;GA;;;{ADMINISTRATORS})");
    let mut seen = vec![SYSTEM.to_string(), ADMINISTRATORS.to_string()];
    for sid in allowed {
        if !seen.contains(sid) {
            sddl.push_str(&format!("(A;;GA;;;{sid})"));
            seen.push(sid.clone());
        }
    }
    sddl
}

/// A security descriptor for pipe instances. Built once; every instance of
/// the pipe uses it.
#[derive(Debug)]
pub struct PipeSecurity {
    sd: PSECURITY_DESCRIPTOR,
    sddl: String,
}

// SAFETY: the descriptor is created once, never changed and only read (by
// CreateNamedPipeW) until it is freed in Drop; sharing a read-only buffer
// between threads is sound.
unsafe impl Send for PipeSecurity {}
// SAFETY: as above, all access after construction is read-only.
unsafe impl Sync for PipeSecurity {}

impl PipeSecurity {
    /// Build the descriptor granting `allowed` (SID strings) besides SYSTEM
    /// and Administrators.
    pub fn new(allowed: &[String]) -> io::Result<Self> {
        let sddl = pipe_sddl(allowed);
        let wide = wide(&sddl);
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the
        // call; `sd` receives a LocalAlloc'd descriptor that Drop frees.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { sd, sddl })
    }

    /// The descriptor as SDDL.
    pub fn sddl(&self) -> &str {
        &self.sddl
    }

    /// Create a pipe instance named `name` with `options` and this
    /// descriptor.
    pub fn create(&self, options: &ServerOptions, name: &Path) -> io::Result<NamedPipeServer> {
        let mut attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd,
            bInheritHandle: 0,
        };
        // SAFETY: `attrs` is a valid SECURITY_ATTRIBUTES whose descriptor
        // lives as long as `self`; CreateNamedPipeW only reads it during the
        // call.
        unsafe {
            options.create_with_security_attributes_raw(
                name,
                (&mut attrs as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
            )
        }
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        // SAFETY: `sd` was allocated by ConvertStringSecurityDescriptor... with
        // LocalAlloc and is freed exactly once.
        unsafe { LocalFree(self.sd) };
    }
}

/// Who is on the other end of a pipe connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientIdentity {
    /// The client's user SID.
    pub user: String,
    /// Group SIDs enabled in the client's token.
    pub groups: Vec<String>,
}

impl ClientIdentity {
    /// Whether this identity may use the API: its user is in `allowed`, it
    /// is SYSTEM, or it is an enabled member of Administrators.
    pub fn is_allowed(&self, allowed: &[String]) -> bool {
        self.user == SYSTEM
            || allowed.contains(&self.user)
            || self.groups.iter().any(|g| g == ADMINISTRATORS)
    }
}

/// The identity of the client connected to `pipe`, read from its token while
/// impersonating it briefly on this thread.
pub fn pipe_client(pipe: &NamedPipeServer) -> io::Result<ClientIdentity> {
    use std::os::windows::io::AsRawHandle as _;
    let handle = pipe.as_raw_handle() as HANDLE;
    // SAFETY: `handle` is the connected server end of the pipe, owned by
    // `pipe` for this whole function.
    if unsafe { ImpersonateNamedPipeClient(handle) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: reads this thread's impersonation token; `token` receives a
    // handle closed below. OpenAsSelf so the agent's own rights open it.
    let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) };
    let open_err = io::Error::last_os_error();
    // SAFETY: ends the impersonation started above on this thread, before
    // anything else runs here.
    let reverted = unsafe { RevertToSelf() };
    if reverted == 0 {
        // Continuing as the client would be wrong; there is no safe way on.
        std::process::abort();
    }
    if opened == 0 {
        return Err(open_err);
    }
    let identity = token_identity(token);
    // SAFETY: `token` was opened above and is closed exactly once.
    unsafe { CloseHandle(token) };
    identity
}

/// The DACL for a private file: full access for SYSTEM, Administrators and
/// `owner` only, nothing inherited from the folder.
pub fn private_file_sddl(owner: &str) -> String {
    format!("D:P(A;;FA;;;{SYSTEM})(A;;FA;;;{ADMINISTRATORS})(A;;FA;;;{owner})")
}

/// Make `path` private to the account this process runs as (with SYSTEM
/// and Administrators), the Windows counterpart of mode 0600: a file under
/// ProgramData would otherwise inherit read access for every local user.
pub fn make_private(path: &Path) -> io::Result<()> {
    let sddl = private_file_sddl(&current_user()?);
    let wide_sddl = wide(&sddl);
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `wide_sddl` is NUL-terminated and outlives the call; `sd`
    // receives a LocalAlloc'd descriptor freed below.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide_sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let wide_path = wide(&path.to_string_lossy());
    // SAFETY: `wide_path` is NUL-terminated; `sd` is a valid descriptor.
    let set = unsafe {
        SetFileSecurityW(
            wide_path.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            sd,
        )
    };
    let result = if set == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    };
    // SAFETY: `sd` came from LocalAlloc above and is freed exactly once.
    unsafe { LocalFree(sd as _) };
    result
}

/// The SID of the account this process runs as.
pub fn current_user() -> io::Result<String> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: GetCurrentProcess is a pseudo handle; `token` receives a handle
    // closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let identity = token_identity(token);
    // SAFETY: `token` was opened above and is closed exactly once.
    unsafe { CloseHandle(token) };
    Ok(identity?.user)
}

/// Resolve an account to its SID string: a SID as given (`S-1-5-...`), or
/// an account name (`NAME`, `DOMAIN\NAME`, `.\NAME`) looked up locally.
pub fn resolve_account(name: &str) -> io::Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty account name",
        ));
    }
    if name.starts_with("S-1-") || name.starts_with("s-1-") {
        let w = wide(name);
        let mut sid: PSID = std::ptr::null_mut();
        // SAFETY: `w` is NUL-terminated; `sid` receives a LocalAlloc'd SID
        // that is freed below.
        if unsafe { ConvertStringSidToSidW(w.as_ptr(), &mut sid) } == 0 {
            return Err(not_found(name));
        }
        let s = sid_string(sid);
        // SAFETY: frees the SID allocated by ConvertStringSidToSidW once.
        unsafe { LocalFree(sid) };
        return s;
    }
    // A bare name is tried as a local account first: on a PC whose user has
    // the same name as the computer, the bare name would find the computer.
    let local = std::env::var("COMPUTERNAME").ok();
    let bare = name.strip_prefix(r".\").unwrap_or(name);
    let mut tries = Vec::new();
    if !bare.contains('\\') {
        if let Some(pc) = &local {
            tries.push(format!("{pc}\\{bare}"));
        }
        if !name.starts_with(r".\") {
            tries.push(bare.to_string());
        }
    } else {
        tries.push(bare.to_string());
    }
    tries
        .iter()
        .find_map(|t| lookup_account(t).ok())
        .ok_or_else(|| not_found(name))
}

/// SID string of one account name, refusing names of domains and computers.
fn lookup_account(name: &str) -> io::Result<String> {
    /// winnt.h SID_NAME_USE values that are not accounts.
    const SID_TYPE_DOMAIN: SID_NAME_USE = 3;
    const SID_TYPE_COMPUTER: SID_NAME_USE = 9;
    let w = wide(name);
    let (mut sid_len, mut dom_len) = (0u32, 0u32);
    let mut kind: SID_NAME_USE = 0;
    // SAFETY: a size query: null buffers with zero lengths; the call only
    // writes the needed sizes.
    unsafe {
        LookupAccountNameW(
            std::ptr::null(),
            w.as_ptr(),
            std::ptr::null_mut(),
            &mut sid_len,
            std::ptr::null_mut(),
            &mut dom_len,
            &mut kind,
        )
    };
    if sid_len == 0 {
        return Err(not_found(name));
    }
    let mut sid = vec![0u8; sid_len as usize];
    let mut dom = vec![0u16; dom_len.max(1) as usize];
    // SAFETY: buffers of the sizes the first call asked for.
    let ok = unsafe {
        LookupAccountNameW(
            std::ptr::null(),
            w.as_ptr(),
            sid.as_mut_ptr().cast(),
            &mut sid_len,
            dom.as_mut_ptr(),
            &mut dom_len,
            &mut kind,
        )
    };
    if ok == 0 || kind == SID_TYPE_DOMAIN || kind == SID_TYPE_COMPUTER {
        return Err(not_found(name));
    }
    sid_string(sid.as_mut_ptr().cast())
}

/// Run `f` on this thread as the local account `user` (logged on with
/// `password`), then return to this process's own account. For tests that
/// need a second account; the caller must not move work to other threads
/// inside `f` and expect it to run as `user`.
pub fn run_as_local_user<T>(user: &str, password: &str, f: impl FnOnce() -> T) -> io::Result<T> {
    let (u, d, p) = (wide(user), wide("."), wide(password));
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: NUL-terminated UTF-16 strings that outlive the call; `token`
    // receives a handle closed below.
    let ok = unsafe {
        LogonUserW(
            u.as_ptr(),
            d.as_ptr(),
            p.as_ptr(),
            LOGON32_LOGON_INTERACTIVE,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `token` is the logon token from above.
    if unsafe { ImpersonateLoggedOnUser(token) } == 0 {
        let e = io::Error::last_os_error();
        // SAFETY: closes the token opened above, once.
        unsafe { CloseHandle(token) };
        return Err(e);
    }
    let out = f();
    // SAFETY: ends the impersonation started above on this thread.
    if unsafe { RevertToSelf() } == 0 {
        std::process::abort();
    }
    // SAFETY: closes the token opened above, once.
    unsafe { CloseHandle(token) };
    Ok(out)
}

fn not_found(name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("no account {name:?} on this PC"),
    )
}

/// User and enabled groups of `token`.
fn token_identity(token: HANDLE) -> io::Result<ClientIdentity> {
    let user_buf = token_info(token, TokenUser)?;
    // SAFETY: GetTokenInformation(TokenUser) filled the buffer with a
    // TOKEN_USER (followed by the SID it points into); the buffer is u64
    // aligned and outlives the read.
    let user = unsafe { &*(user_buf.as_ptr().cast::<TOKEN_USER>()) };
    let user = sid_string(user.User.Sid)?;
    let groups_buf = token_info(token, TokenGroups)?;
    // SAFETY: as above, a TOKEN_GROUPS with GroupCount entries in the buffer.
    let groups = unsafe {
        let g = &*(groups_buf.as_ptr().cast::<TOKEN_GROUPS>());
        std::slice::from_raw_parts(
            g.Groups.as_ptr().cast::<SID_AND_ATTRIBUTES>(),
            g.GroupCount as usize,
        )
    };
    let groups = groups
        .iter()
        .filter(|g| g.Attributes & SE_GROUP_ENABLED != 0)
        .filter(|g| g.Attributes & SE_GROUP_USE_FOR_DENY_ONLY == 0)
        .map(|g| sid_string(g.Sid))
        .collect::<io::Result<_>>()?;
    Ok(ClientIdentity { user, groups })
}

/// One token information class, in a u64-aligned buffer.
fn token_info(token: HANDLE, class: i32) -> io::Result<Vec<u64>> {
    let mut len = 0u32;
    // SAFETY: a size query with a null buffer.
    unsafe { GetTokenInformation(token, class, std::ptr::null_mut(), 0, &mut len) };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: the buffer holds at least `len` bytes.
    let ok = unsafe { GetTokenInformation(token, class, buf.as_mut_ptr().cast(), len, &mut len) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buf)
}

/// `S-1-...` for a SID.
fn sid_string(sid: PSID) -> io::Result<String> {
    let mut s: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` points to a valid SID; `s` receives a LocalAlloc'd
    // NUL-terminated string that is freed below.
    if unsafe { ConvertSidToStringSidW(sid, &mut s) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `s` is NUL-terminated; read up to the NUL.
    let text = unsafe {
        let mut n = 0;
        while *s.add(n) != 0 {
            n += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(s, n))
    };
    // SAFETY: frees the string allocated by ConvertSidToStringSidW once.
    unsafe { LocalFree(s.cast()) };
    Ok(text)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sddl_denies_network_and_grants_each_account_once() {
        let s = pipe_sddl(&["S-1-5-21-1-2-3-1001".into(), ADMINISTRATORS.into()]);
        assert_eq!(
            s,
            "D:P(D;;GA;;;S-1-5-2)(A;;GA;;;S-1-5-18)(A;;GA;;;S-1-5-32-544)\
             (A;;GA;;;S-1-5-21-1-2-3-1001)"
        );
        // The deny entry comes first so it wins.
        assert!(s.find("(D;").unwrap() < s.find("(A;").unwrap());
        // Windows accepts it.
        let sec = PipeSecurity::new(&["S-1-5-21-1-2-3-1001".into()]).unwrap();
        assert_eq!(sec.sddl(), pipe_sddl(&["S-1-5-21-1-2-3-1001".into()]));
        assert!(PipeSecurity::new(&["not-a-sid".into()]).is_err());
    }

    #[test]
    fn accounts_resolve_by_sid_and_name() {
        assert_eq!(resolve_account(ADMINISTRATORS).unwrap(), ADMINISTRATORS);
        let me = current_user().unwrap();
        assert!(me.starts_with("S-1-5-"), "{me}");
        let name = std::env::var("USERNAME").unwrap();
        assert_eq!(resolve_account(&name).unwrap(), me);
        assert_eq!(resolve_account(&format!(r".\{name}")).unwrap(), me);
        assert!(resolve_account("no-such-user-gannet-xyz").is_err());
        assert!(resolve_account("S-1-x").is_err());
        assert!(resolve_account("").is_err());
    }

    #[test]
    fn allowed_identities() {
        let id = |user: &str, groups: &[&str]| ClientIdentity {
            user: user.into(),
            groups: groups.iter().map(|g| g.to_string()).collect(),
        };
        let allowed = vec!["S-1-5-21-9-1001".to_string()];
        assert!(id("S-1-5-21-9-1001", &[]).is_allowed(&allowed));
        assert!(id(SYSTEM, &[]).is_allowed(&allowed));
        assert!(id("S-1-5-21-9-1002", &[ADMINISTRATORS]).is_allowed(&allowed));
        assert!(!id("S-1-5-21-9-1002", &["S-1-5-32-545"]).is_allowed(&allowed));
    }

    #[tokio::test]
    async fn the_agent_sees_who_connected() {
        let name = format!(r"\\.\pipe\gannet-sys-access-{}", std::process::id());
        let me = current_user().unwrap();
        let sec = PipeSecurity::new(std::slice::from_ref(&me)).unwrap();
        let server = sec
            .create(
                ServerOptions::new().first_pipe_instance(true),
                Path::new(&name),
            )
            .unwrap();
        // A second agent cannot take the same name.
        assert!(
            sec.create(
                ServerOptions::new().first_pipe_instance(true),
                Path::new(&name)
            )
            .is_err()
        );
        let client = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&name)
            .unwrap();
        server.connect().await.unwrap();
        let who = pipe_client(&server).unwrap();
        assert_eq!(who.user, me);
        assert!(who.is_allowed(&[me]));
        drop(client);
    }
}
