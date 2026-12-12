//! One bounded call at a time. The host supplies a monotonic clock and UDP
//! sockets. Drain outputs until idle or the host's own turn budget is exhausted.

use std::{net::SocketAddr, time::Instant};

use pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES;
pub use pulsebeam_rtc::{CloseReason, EcnCodepoint, ReceiveError};
use pulsebeam_rtc::{MediaScope, NetworkInput, RtcConnection, Transmit, TransmitTarget};

use crate::ClientSession;

/// Local and remote refer to this endpoint, on both input and output.
pub struct Datagram<'a> {
    pub local: SocketAddr,
    pub remote: SocketAddr,
    pub ecn: Option<EcnCodepoint>,
    pub payload: &'a [u8],
}

/// An authenticated RTC observation bound to the originating attempt. Resolve
/// packets, feedback and control on the live bindings before handing them off.
#[derive(Debug)]
pub struct Event {
    pub(crate) generation: u64,
    pub(crate) inner: pulsebeam_rtc::Event,
}

impl Event {
    pub fn connected(&self) -> bool {
        matches!(self.inner, pulsebeam_rtc::Event::Connected)
    }
}

pub enum Output<'a> {
    Send(Pending<'a>),
    Event(Event),
    /// A withdrawn write was discarded. Continue polling.
    Discarded,
    /// Wait for input or this absolute deadline, whichever comes first.
    Idle(Option<Instant>),
    Closed(CloseReason),
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("unexpected non-UDP output on a Lite connection")]
    Output,
    #[error("could not settle the protected UDP handoff")]
    Handoff,
}

/// An exclusive offer to the host's writer. Dropping it refuses submission.
/// The connection cannot advance or change its selected path during the offer.
#[must_use]
pub struct Pending<'a> {
    rtc: &'a mut RtcConnection,
    id: Option<u64>,
    transmit: Transmit,
}

impl Pending<'_> {
    pub fn datagram(&self) -> Result<Datagram<'_>, Error> {
        let TransmitTarget::Udp { local, remote, ecn } = self.transmit.target else {
            return Err(Error::Output);
        };
        Ok(Datagram {
            local,
            remote,
            ecn,
            payload: &self.transmit.payload,
        })
    }

    /// Report only a complete local datagram write, not remote delivery.
    pub fn complete(mut self, accepted: bool) -> Result<(), Error> {
        if let Some(id) = self.id.take()
            && !self.rtc.resolve_handoff(id, accepted)
        {
            return Err(Error::Handoff);
        }
        Ok(())
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.rtc.resolve_handoff(id, false);
        }
    }
}

impl ClientSession {
    /// Ingest one datagram. Network arrival may precede the current execution time.
    pub fn receive_udp(
        &mut self,
        at: Instant,
        arrival: Instant,
        input: Datagram<'_>,
    ) -> Result<(), ReceiveError> {
        if input.payload.len() > usize::from(MAX_UDP_PAYLOAD_BYTES) {
            return Err(ReceiveError::InputLimitExceeded);
        }
        self.rtc.receive(
            at,
            arrival,
            NetworkInput::Udp {
                local: input.local,
                remote: input.remote,
                ecn: input.ecn,
                payload: input.payload.to_vec().into(),
            },
        )
    }

    /// Drive ICE, DTLS and protected control before adding any media consumers.
    pub fn poll_output(&mut self, at: Instant) -> Result<Output<'_>, Error> {
        self.poll_authorized(at, |_| false)
    }

    pub(crate) fn poll_authorized(
        &mut self,
        at: Instant,
        authorized: impl FnOnce(MediaScope) -> bool,
    ) -> Result<Output<'_>, Error> {
        use pulsebeam_rtc::Output as Rtc;
        let rtc = &mut self.rtc;
        let (id, transmit) = match rtc.poll_for_handoff(at, None) {
            Rtc::Transmit(transmit) => (None, transmit),
            Rtc::Handoff {
                id,
                scope,
                transmit,
            } => {
                if !scope.is_none_or(authorized) || !rtc.handoff_pending(id) {
                    if !rtc.resolve_handoff(id, false) {
                        return Err(Error::Handoff);
                    }
                    return Ok(Output::Discarded);
                }
                (Some(id), transmit)
            }
            Rtc::Event(inner) => {
                return Ok(Output::Event(Event {
                    generation: self.generation.get(),
                    inner,
                }));
            }
            Rtc::Idle { next_wakeup } => return Ok(Output::Idle(next_wakeup)),
            Rtc::Closed(reason) => return Ok(Output::Closed(reason)),
            _ => return Err(Error::Output),
        };
        Ok(Output::Send(Pending { rtc, id, transmit }))
    }
}
