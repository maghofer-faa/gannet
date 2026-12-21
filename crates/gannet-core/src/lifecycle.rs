//! File lifecycle on the receiver.
//!
//! ```text
//! Pending -> Sending -> Written -> Verified -> Committing -> Committed
//!     ^         |          |          |            |
//!     +---------+----------+----------+------------+   (restart on resume)
//!                          +--> Failed (hash or size mismatch)
//! ```
//!
//! Invariant: a file carrying its final name is always complete and verified.
//! Data is only ever written to `<name>.partial`; the rename to the final name
//! happens after the data is fsynced and its hash matched the sender's.

/// Receiver-side state of one file. Stored in the journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileState {
    /// Not started (or restarted).
    Pending,
    /// Data is being written to `.partial`.
    Sending,
    /// All bytes written and fsynced to `.partial`; the sender's hash is recorded.
    Written,
    /// Hash of the written data matches the sender's hash.
    Verified,
    /// About to rename `.partial` to the final name (written before the rename).
    Committing,
    /// Final name in place, directory synced, metadata applied.
    Committed,
    /// Gave up on this file (e.g. hash mismatch); reported to the user.
    Failed,
}

impl FileState {
    /// All states, for exhaustive tests and DB encoding.
    pub const ALL: [FileState; 7] = [
        FileState::Pending,
        FileState::Sending,
        FileState::Written,
        FileState::Verified,
        FileState::Committing,
        FileState::Committed,
        FileState::Failed,
    ];

    /// Whether the job has nothing more to do for this file.
    pub fn is_terminal(self) -> bool {
        matches!(self, FileState::Committed | FileState::Failed)
    }

    /// Whether no operation is in flight for the file: `Pending`, `Committed`
    /// or `Failed`. Only such rows may have their manifest entry replaced.
    pub fn is_at_rest(self) -> bool {
        matches!(
            self,
            FileState::Pending | FileState::Committed | FileState::Failed
        )
    }

    /// Whether `self -> to` is a legal lifecycle transition.
    pub fn can_transition_to(self, to: FileState) -> bool {
        use FileState::*;
        match (self, to) {
            // Forward path.
            (Pending, Sending)
            | (Sending, Written)
            | (Written, Verified)
            | (Verified, Committing)
            | (Committing, Committed) => true,
            // Restart from any in-flight state (resume, or file vanished).
            (Sending | Written | Verified | Committing | Committed, Pending) => true,
            // Verification failure.
            (Sending | Written, Failed) => true,
            // A failed file may be retried explicitly.
            (Failed, Pending) => true,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::FileState::{self, *};

    #[test]
    fn forward_path_is_legal() {
        let path = [Pending, Sending, Written, Verified, Committing, Committed];
        for w in path.windows(2) {
            assert!(w[0].can_transition_to(w[1]), "{:?} -> {:?}", w[0], w[1]);
        }
    }

    #[test]
    fn cannot_reach_committed_without_committing() {
        for s in FileState::ALL {
            if s != Committing {
                assert!(!s.can_transition_to(Committed), "{s:?} -> Committed");
            }
        }
    }

    #[test]
    fn cannot_skip_verification() {
        for s in [Pending, Sending, Written] {
            assert!(!s.can_transition_to(Committing), "{s:?} -> Committing");
        }
    }
}
