//! Account rights through the Local Security Authority.

use std::io;

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authentication::Identity::{
    LSA_HANDLE, LSA_OBJECT_ATTRIBUTES, LSA_UNICODE_STRING, LsaAddAccountRights, LsaClose,
    LsaNtStatusToWinError, LsaOpenPolicy, POLICY_CREATE_ACCOUNT, POLICY_LOOKUP_NAMES,
};
use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows_sys::Win32::Security::PSID;

/// Give `account` the right to log on as a service, which a service running
/// as that account needs. Needs an administrator; granting it again is
/// harmless.
pub fn grant_service_logon(account: &str) -> io::Result<()> {
    let sid = crate::access::resolve_account(account)?;
    let sid_w: Vec<u16> = sid.encode_utf16().chain(Some(0)).collect();
    let mut psid: PSID = std::ptr::null_mut();
    // SAFETY: `sid_w` is NUL-terminated; `psid` receives a LocalAlloc'd SID
    // freed below.
    if unsafe { ConvertStringSidToSidW(sid_w.as_ptr(), &mut psid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = add_right(psid, "SeServiceLogonRight");
    // SAFETY: allocated by ConvertStringSidToSidW above.
    unsafe { LocalFree(psid) };
    result
}

fn add_right(sid: PSID, right: &str) -> io::Result<()> {
    let mut name: Vec<u16> = right.encode_utf16().collect();
    let bytes = u16::try_from(name.len() * 2).map_err(io::Error::other)?;
    let lsa_name = LSA_UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: name.as_mut_ptr(),
    };
    // SAFETY: a zeroed LSA_OBJECT_ATTRIBUTES is what LsaOpenPolicy expects.
    let attrs: LSA_OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    let mut policy: LSA_HANDLE = 0;
    // SAFETY: plain out-parameter call; the handle is closed below.
    let status = unsafe {
        LsaOpenPolicy(
            std::ptr::null(),
            &attrs,
            (POLICY_CREATE_ACCOUNT | POLICY_LOOKUP_NAMES) as u32,
            &mut policy,
        )
    };
    check(status)?;
    // SAFETY: `policy` is open, `sid` valid, `lsa_name` points into `name`,
    // which outlives the call.
    let status = unsafe { LsaAddAccountRights(policy, sid, &lsa_name, 1) };
    // SAFETY: opened above.
    unsafe { LsaClose(policy) };
    check(status)
}

fn check(status: i32) -> io::Result<()> {
    if status == 0 {
        return Ok(());
    }
    // SAFETY: pure conversion.
    let code = unsafe { LsaNtStatusToWinError(status) };
    Err(io::Error::from_raw_os_error(code as i32))
}
