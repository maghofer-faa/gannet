//! What stopping the agent now would cut off or lose.
//!
//! Asked before an agent is replaced: by the window of an AppImage, and by
//! the Windows installer (through `gannet agent-busy`).

use std::time::Duration;

use tonic::transport::Channel;
use tonic::{Code, Response, Status};

use crate::v1::agent_client::AgentClient;
use crate::v1::{
    DropList, DropState, JobState, JobStatus, ListDropsRequest, ListJobsRequest,
    ListOutboundRequest, ListPairingsRequest, OfferState, Outbound, PairingList, PairingState,
};

/// How long the agent may take for each answer.
const ANSWERS_WITHIN: Duration = Duration::from_secs(5);

/// What keeps the agent from being stopped, the first that applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Busy {
    /// Files are copied to or from this PC, or will be shortly.
    Copying,
    /// An offer from another PC waits for its answer.
    OfferWaits,
    /// A request to pair waits for its answer.
    PairingWaits,
    /// The files of something sent are being counted.
    Preparing,
}

/// What keeps the agent busy, from its lists (those an older agent does not
/// have: empty).
pub fn busy<'a>(
    jobs: impl IntoIterator<Item = &'a JobStatus>,
    outbound: &[Outbound],
    drops: Option<&DropList>,
    pairings: Option<&PairingList>,
) -> Option<Busy> {
    // A copy that waits for the other PC to come back is tried again only by
    // the agent that lost it.
    let copying = |j: &JobStatus| {
        j.state == JobState::Running as i32
            || j.state == JobState::Queued as i32
            || j.retry_in_ms > 0
    };
    if jobs.into_iter().any(copying) || outbound.iter().any(|o| !o.ended) {
        return Some(Busy::Copying);
    }
    // Offers and pairings that wait are only in the agent's memory.
    let mut offers = drops.into_iter().flat_map(|d| &d.offers);
    if offers.any(|o| o.state == OfferState::OfferWaiting as i32) {
        return Some(Busy::OfferWaits);
    }
    let mut pairings = pairings.into_iter().flat_map(|p| &p.pairings);
    if pairings.any(|p| p.state == PairingState::PairingWaiting as i32) {
        return Some(Busy::PairingWaits);
    }
    let mut sent = drops.into_iter().flat_map(|d| &d.sent);
    sent.any(|d| d.state == DropState::DropPreparing as i32)
        .then_some(Busy::Preparing)
}

/// Ask the agent what keeps it busy.
pub async fn ask(client: &mut AgentClient<Channel>) -> Result<Option<Busy>, Status> {
    let jobs = within(client.list_jobs(ListJobsRequest {})).await?.jobs;
    let outbound = known(within(client.list_outbound(ListOutboundRequest {})).await)?;
    let drops = known(within(client.list_drops(ListDropsRequest {})).await)?;
    let pairings = known(within(client.list_pairings(ListPairingsRequest {})).await)?;
    Ok(busy(
        &jobs,
        &outbound.unwrap_or_default().outbound,
        drops.as_ref(),
        pairings.as_ref(),
    ))
}

async fn within<T>(call: impl Future<Output = Result<Response<T>, Status>>) -> Result<T, Status> {
    tokio::time::timeout(ANSWERS_WITHIN, call)
        .await
        .unwrap_or_else(|_| {
            Err(Status::deadline_exceeded(
                "the agent did not answer in time",
            ))
        })
        .map(Response::into_inner)
}

/// `None` where the agent is too old to know the call.
fn known<T>(answer: Result<T, Status>) -> Result<Option<T>, Status> {
    match answer {
        Err(e) if e.code() == Code::Unimplemented => Ok(None),
        answer => answer.map(Some),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1::{IncomingOffer, Pairing, SentDrop};

    fn job(state: JobState) -> JobStatus {
        JobStatus {
            state: state as i32,
            ..Default::default()
        }
    }

    #[test]
    fn copies_in_either_direction() {
        let of = |j: JobStatus| busy(&[j], &[], None, None);
        assert_eq!(busy(&[], &[], None, None), None);
        assert_eq!(of(job(JobState::Running)), Some(Busy::Copying));
        assert_eq!(of(job(JobState::Queued)), Some(Busy::Copying));
        assert_eq!(of(job(JobState::Paused)), None, "the next agent knows it");
        assert_eq!(of(job(JobState::Failed)), None);
        let again = JobStatus {
            retry_in_ms: 5_000,
            ..job(JobState::Failed)
        };
        assert_eq!(of(again), Some(Busy::Copying), "tried again");

        let mut out = Outbound::default();
        assert_eq!(
            busy(&[], std::slice::from_ref(&out), None, None),
            Some(Busy::Copying)
        );
        out.ended = true;
        assert_eq!(busy(&[], &[out], None, None), None);
    }

    #[test]
    fn what_waits_for_an_answer() {
        let offer = |state: OfferState| DropList {
            offers: vec![IncomingOffer {
                state: state as i32,
                ..Default::default()
            }],
            ..Default::default()
        };
        let of = |d: &DropList| busy(&[], &[], Some(d), None);
        assert_eq!(of(&offer(OfferState::OfferWaiting)), Some(Busy::OfferWaits));
        assert_eq!(of(&offer(OfferState::OfferAccepted)), None);
        let sent = |state: DropState| DropList {
            sent: vec![SentDrop {
                state: state as i32,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(of(&sent(DropState::DropPreparing)), Some(Busy::Preparing));
        assert_eq!(of(&sent(DropState::DropOffered)), None, "kept on disk");
        let pairing = PairingList {
            pairings: vec![Pairing {
                state: PairingState::PairingWaiting as i32,
                ..Default::default()
            }],
        };
        assert_eq!(
            busy(&[], &[], None, Some(&pairing)),
            Some(Busy::PairingWaits)
        );
    }
}
