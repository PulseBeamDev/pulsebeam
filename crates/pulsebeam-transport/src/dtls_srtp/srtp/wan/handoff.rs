//! Final handoff for one datagram from a live WAN path lease. The host must
//! use a nonfragmenting socket and report the exact kernel submission outcome.

use std::{net::SocketAddr, time::Instant};

use super::{
    Error, MAX_DATAGRAM_BYTES, Protector, SendRoute,
    path::{Lease, Path},
    write::{self, Handoff},
};

pub use super::write::{Dropped, SocketOutcome};

pub enum Submission {
    Accepted {
        bytes: usize,
    },
    Retry(Prepared),
    /// No socket attempt; wait for the pacer or fresh congestion feedback.
    Deferred {
        prepared: Prepared,
        deadline: Option<Instant>,
    },
    Dropped(Dropped),
}

/// An unsubmitted datagram under one exact path lease. Only a definite zero
/// handoff returns ownership for retry. Never re-seal it.
pub struct Prepared {
    payload: Vec<u8>,
    route: Option<SendRoute>,
    lease: Lease,
    expires: Instant,
}

impl Prepared {
    pub(super) fn route(&self) -> Option<(u32, u16)> {
        self.route
            .as_ref()
            .map(|route| (route.ssrc, route.spent.get()))
    }

    /// Exact UDP payload bytes that would be handed to the socket.
    pub fn wire_len(&self) -> usize {
        self.payload.len()
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum PrepareError {
    Stale,
    Seal(Error),
}

impl From<Error> for PrepareError {
    fn from(error: Error) -> Self {
        Self::Seal(error)
    }
}

impl Protector {
    pub fn prepare_rtp(
        &mut self,
        path: &Path,
        now: Instant,
        expires: Instant,
        plaintext: &[u8],
    ) -> Result<Prepared, PrepareError> {
        let lease = current_lease(path, now, expires)?;
        let (payload, route) = self.seal_rtp_with_route(plaintext)?;
        Ok(Prepared {
            payload,
            route: Some(route),
            lease,
            expires,
        })
    }

    pub(super) fn prepare_rtcp(
        &mut self,
        path: &Path,
        now: Instant,
        expires: Instant,
        plaintext: &[u8],
    ) -> Result<Prepared, PrepareError> {
        let lease = current_lease(path, now, expires)?;
        let payload = self.seal_rtcp(plaintext)?;
        Ok(Prepared {
            payload,
            route: None,
            lease,
            expires,
        })
    }

    pub fn submit(
        &mut self,
        path: &mut Path,
        now: Instant,
        prepared: Prepared,
        send: impl FnOnce(SocketAddr, &[u8]) -> SocketOutcome,
    ) -> Submission {
        self.handoff(path, now, prepared, send).into()
    }

    pub(super) fn handoff(
        &mut self,
        path: &mut Path,
        now: Instant,
        mut prepared: Prepared,
        send: impl FnOnce(SocketAddr, &[u8]) -> SocketOutcome,
    ) -> Handoff<Prepared> {
        if !path.advance(now)
            || current_lease(path, now, prepared.expires) != Ok(prepared.lease)
            || prepared
                .route()
                .is_some_and(|(ssrc, _)| !self.send.entries.get(&ssrc).is_some_and(Option::is_some))
            || prepared.wire_len() > MAX_DATAGRAM_BYTES
        {
            return Handoff::Dropped(Dropped::Stale);
        }
        let binding = path.binding();
        let outcome = send(binding.peer, &prepared.payload);
        let wire_len = prepared.wire_len();
        if outcome != SocketOutcome::WouldBlock {
            self.crypto.reclaim(std::mem::take(&mut prepared.payload));
        }
        let handoff = write::finish(prepared, wire_len, outcome);
        if matches!(handoff, Handoff::Dropped(Dropped::Mtu)) {
            path.invalidate(now, binding);
        }
        handoff
    }
}

impl From<Handoff<Prepared>> for Submission {
    fn from(value: Handoff<Prepared>) -> Self {
        match value {
            Handoff::Accepted(write) => Self::Accepted {
                bytes: write.bytes(),
            },
            Handoff::Retry(prepared) => Self::Retry(prepared),
            Handoff::Dropped(reason) => Self::Dropped(reason),
        }
    }
}

fn current_lease(path: &Path, now: Instant, expires: Instant) -> Result<Lease, PrepareError> {
    if now >= expires {
        return Err(PrepareError::Stale);
    }
    path.lease(now).ok_or(PrepareError::Stale)
}
