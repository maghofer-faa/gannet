//! Receiver side: the commit logic (write to `.partial`, verify, rename), the
//! resume procedure that reconciles the journal with the destination after a
//! crash, and the network engine that pulls a job from a sender.

pub mod browse;
mod commit;
#[cfg(test)]
mod encrypted_tests;
mod keep;
mod net;
mod several;
mod sink;
mod tune;
mod write;

pub use commit::{FileOutcome, JobReport, Source, recover, run_job, transfer_file};
pub use net::{
    Activity, Amount, ConflictDetail, FinishedFile, MetaOptions, OnConnected, OnEnded, OnFinished,
    Progress, ReceiveConfig, ReceiveReport, Remote, Target, TargetOptions, receive, receive_all,
};
pub use sink::{DirectSink, PartialSink, PartialWriter};
