//! The firewall of this PC (Linux: firewalld, ufw), which can keep other PCs
//! out although this one is visible: what the window says about it.

use std::net::SocketAddr;
use std::sync::Arc;

use gannet_sys::firewall::{Closed, OpenError};
use gpui_kit::{App, Global};

type Check = dyn Fn(SocketAddr) -> Option<Closed> + Send + Sync;
type Open = dyn Fn(&Closed) -> Result<(), OpenError> + Send + Sync;

/// How the window looks at the firewall and opens ports in it. Without this
/// (tests) it does neither.
#[derive(Clone)]
pub struct Firewall {
    /// Whether it keeps other PCs from this one, which listens there.
    pub check: Arc<Check>,
    /// Open what is closed, once the user has given a password.
    pub open: Arc<Open>,
}

impl Global for Firewall {}

impl std::fmt::Debug for Firewall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Firewall").finish_non_exhaustive()
    }
}

impl Firewall {
    /// This PC's own.
    pub fn of_this_pc() -> Self {
        Self {
            check: Arc::new(gannet_sys::firewall::check),
            open: Arc::new(Closed::open),
        }
    }

    /// The one to use, if any.
    pub fn current(cx: &App) -> Option<Self> {
        cx.try_global::<Self>().cloned()
    }
}

/// What the closed ports mean for the user.
pub fn meaning(closed: &Closed) -> String {
    let (name, port) = (closed.firewall, closed.port);
    match (closed.sure, closed.listening, closed.finding) {
        (true, true, true) => format!(
            "The firewall ({name}) blocks gannet: other PCs can't find this one or copy from it."
        ),
        (true, true, false) => format!(
            "The firewall ({name}) blocks port {port}, so other PCs can't copy from this one."
        ),
        (true, false, _) => {
            format!("The firewall ({name}) keeps other PCs from finding this one by themselves.")
        }
        (false, false, _) => format!(
            "The firewall ({name}) is on, and may keep other PCs from finding this one by themselves."
        ),
        (false, true, _) => format!(
            "The firewall ({name}) is on. Unless port {port} is open in it, other PCs can't copy \
             from this one."
        ),
    }
}

/// Why the ports are not open yet, and what to do.
pub fn why_not(e: &OpenError) -> String {
    match e {
        OpenError::Declined => "Nothing was changed: no password was given.".to_owned(),
        OpenError::CannotAsk => "Nothing here can ask for the administrator's password. Copy the \
                                 commands and run them in a terminal."
            .to_owned(),
        OpenError::Failed(why) => format!("Couldn't open the ports: {why}."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_says_what_is_blocked_and_only_what_is_known() {
        let zone = |listening, finding| {
            meaning(&Closed::in_firewalld(7701, true, &[("home", listening, finding)]).unwrap())
        };
        assert!(zone(false, false).contains("can't find this one or copy from it"));
        assert!(zone(false, true).contains("blocks port 7701"));
        assert!(zone(true, false).contains("from finding this one"));
        let maybe = Closed::in_firewalld(7701, false, &[("home", true, false)]).unwrap();
        assert!(meaning(&maybe).contains("may keep other PCs from finding"));
        let ufw = meaning(&Closed::in_ufw(7700));
        assert!(ufw.contains("(ufw) is on. Unless port 7700 is open"));
    }
}
