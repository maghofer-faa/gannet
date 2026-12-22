//! Receiver side: the commit logic (write to `.partial`, verify, rename), the
//! resume procedure that reconciles the journal with the destination after a
//! crash, and the network engine that pulls a job from a sender.

pub mod browse;
mod commit;
mod net;
mod several;
mod sink;
mod tune;

pub use commit::{FileOutcome, JobReport, Source, recover, run_job, transfer_file};
pub use net::{
    Activity, Amount, ConflictDetail, FinishedFile, MetaOptions, OnFinished, Progress,
    ReceiveConfig, ReceiveReport, Remote, receive,
};
pub use sink::{DirectSink, PartialSink, PartialWriter};
