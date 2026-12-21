//! Who may use the agent's local API.
//!
//! Always: the account the agent runs as, and administrators (Windows:
//! enabled members of Administrators and SYSTEM; Unix: root). Besides them,
//! the accounts in the settings file's `allowed_users`, resolved when the
//! agent starts (changes take effect at the next start):
//!
//! - Windows: account names (`NAME`, `DOMAIN\NAME`, `.\NAME`) or SIDs
//!   (`S-1-5-...`). The pipe's security descriptor grants exactly these and
//!   denies network logons.
//! - Linux and macOS: one group, written `group:NAME`. The socket becomes
//!   `0660` owned by that group (otherwise `0600`), and a peer is allowed
//!   when its uid or primary gid matches, or it is listed as a member in
//!   `/etc/group`. Single users are not supported there: put them in a group.

use std::io;

/// What a client prints when the agent's endpoint refuses its account.
pub const ACCESS_DENIED: &str = "this account is not allowed to use the gannet agent on this PC; \
     ask an administrator to add it to allowed_users in the agent's settings file \
     (settings.toml in its state folder)";

/// Whether `err` (or anything it wraps) is the endpoint refusing this
/// account.
pub fn is_access_denied(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur = Some(err);
    while let Some(e) = cur {
        if let Some(io) = e.downcast_ref::<io::Error>()
            && io.kind() == io::ErrorKind::PermissionDenied
        {
            return true;
        }
        cur = e.source();
    }
    false
}

/// The accounts allowed to use the API, resolved.
#[derive(Debug, Clone, Default)]
pub struct Access {
    /// Windows: SIDs allowed besides SYSTEM and Administrators, the agent's
    /// own account first.
    #[cfg(windows)]
    sids: Vec<String>,
    /// Unix: the allowed group.
    #[cfg(unix)]
    group: Option<UnixGroup>,
}

/// A Unix group from `/etc/group`.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnixGroup {
    /// Group name.
    pub name: String,
    /// Group ID.
    pub gid: u32,
    /// uids of the members listed for it in `/etc/group`.
    pub members: Vec<u32>,
}

impl Access {
    /// Only the agent's own account (and administrators / root).
    pub fn owner_only() -> io::Result<Self> {
        Self::resolve(&[])
    }

    /// The agent's own account plus `allowed_users`. Fails if an entry does
    /// not resolve, naming it.
    pub fn resolve(allowed_users: &[String]) -> io::Result<Self> {
        #[cfg(windows)]
        {
            let mut sids = vec![gannet_sys::access::current_user()?];
            for user in allowed_users {
                let sid = Self::check_entry(user)?;
                if !sids.contains(&sid) {
                    sids.push(sid);
                }
            }
            Ok(Self { sids })
        }
        #[cfg(unix)]
        {
            let mut group = None;
            for user in allowed_users {
                if group.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "only one group:NAME entry is supported on Linux and macOS",
                    ));
                }
                group = Some(unix::group(user)?);
            }
            Ok(Self { group })
        }
    }

    /// Check one `allowed_users` entry; returns what it resolves to (a SID
    /// on Windows, `group:NAME (gid N)` elsewhere).
    pub fn check_entry(entry: &str) -> io::Result<String> {
        #[cfg(windows)]
        {
            gannet_sys::access::resolve_account(entry)
                .map_err(|e| io::Error::new(e.kind(), format!("allowed_users {entry:?}: {e}")))
        }
        #[cfg(unix)]
        {
            let g = unix::group(entry)?;
            Ok(format!("group:{} (gid {})", g.name, g.gid))
        }
    }

    /// The allowed SIDs besides SYSTEM and Administrators.
    #[cfg(windows)]
    pub fn sids(&self) -> &[String] {
        &self.sids
    }

    /// The allowed group, if any.
    #[cfg(unix)]
    pub fn group(&self) -> Option<&UnixGroup> {
        self.group.as_ref()
    }

    /// Whether a Unix peer may connect: the agent's own uid (`owner`), root,
    /// or a member of the allowed group.
    #[cfg(unix)]
    pub fn allows_peer(&self, owner: u32, uid: u32, gid: u32) -> bool {
        uid == owner
            || uid == 0
            || self
                .group
                .as_ref()
                .is_some_and(|g| g.gid == gid || g.members.contains(&uid))
    }

    /// Readable list of who is allowed, for logs and the API.
    pub fn describe(&self) -> Vec<String> {
        #[cfg(windows)]
        {
            self.sids.clone()
        }
        #[cfg(unix)]
        {
            self.group
                .iter()
                .map(|g| format!("group:{} (gid {})", g.name, g.gid))
                .collect()
        }
    }
}

#[cfg(unix)]
mod unix {
    use std::io;

    use super::UnixGroup;

    /// Resolve `group:NAME` from `/etc/group` (members' uids from
    /// `/etc/passwd`).
    pub fn group(entry: &str) -> io::Result<UnixGroup> {
        let Some(name) = entry.trim().strip_prefix("group:") else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "allowed_users {entry:?}: on Linux and macOS, list a group as group:NAME \
                     and put the users in it"
                ),
            ));
        };
        let groups = std::fs::read_to_string("/etc/group").unwrap_or_default();
        let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
        parse_group(name, &groups, &passwd).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("allowed_users {entry:?}: no group {name:?} in /etc/group"),
            )
        })
    }

    /// Look `name` up in the contents of `/etc/group` and `/etc/passwd`.
    pub fn parse_group(name: &str, groups: &str, passwd: &str) -> Option<UnixGroup> {
        let line = groups
            .lines()
            .map(|l| l.split(':').collect::<Vec<_>>())
            .find(|f| f.len() >= 3 && f[0] == name)?;
        let gid = line[2].parse().ok()?;
        let member_names: Vec<&str> = line
            .get(3)
            .map(|m| m.split(',').filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        let members = passwd
            .lines()
            .map(|l| l.split(':').collect::<Vec<_>>())
            .filter(|f| f.len() >= 3 && member_names.contains(&f[0]))
            .filter_map(|f| f[2].parse().ok())
            .collect();
        Some(UnixGroup {
            name: name.to_string(),
            gid,
            members,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_denied_is_found_in_wrapped_errors() {
        #[derive(Debug)]
        struct Wrapper(io::Error);
        impl std::fmt::Display for Wrapper {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("transport error")
            }
        }
        impl std::error::Error for Wrapper {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let denied = Wrapper(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(is_access_denied(&denied));
        let other = Wrapper(io::Error::from(io::ErrorKind::NotFound));
        assert!(!is_access_denied(&other));
        assert!(ACCESS_DENIED.contains("allowed_users"));
    }

    #[cfg(unix)]
    #[test]
    fn groups_and_peers() {
        let groups = "root:x:0:\ngannet:x:1500:alice,bob\nother:x:9:\n";
        let passwd = "alice:x:1001:100::/h:/bin/sh\nbob:x:1002:100::/h:/bin/sh\ncarol:x:1003:1500::/h:/bin/sh\n";
        let g = unix::parse_group("gannet", groups, passwd).unwrap();
        assert_eq!((g.gid, g.members.clone()), (1500, vec![1001, 1002]));
        assert!(unix::parse_group("nope", groups, passwd).is_none());
        let access = Access { group: Some(g) };
        let owner = 1000;
        assert!(access.allows_peer(owner, 1000, 100), "the agent's own user");
        assert!(access.allows_peer(owner, 0, 0), "root");
        assert!(access.allows_peer(owner, 1001, 100), "listed member");
        assert!(access.allows_peer(owner, 1003, 1500), "primary group");
        assert!(!access.allows_peer(owner, 1004, 100), "anyone else");
        assert!(!Access::default().allows_peer(owner, 1001, 100));
        assert!(
            Access::check_entry("alice").is_err(),
            "single users need a group"
        );
    }
}
