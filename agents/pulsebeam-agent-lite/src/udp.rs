//! Drive a Lite connection on the host's existing nonblocking UDP socket.
//! The host owns the socket lifetime, wakeups, and local media authority.

#[cfg(target_os = "linux")]
mod host;
#[cfg(target_os = "linux")]
pub use host::{bind_candidates, bind_host};

use std::{io, time::Instant};

use pulsebeam_agent_core::lite_control::{LiteControl, Update};
use pulsebeam_rtc::{
    CloseReason, EcnCodepoint, Event, MediaScope, NetworkInput, Output, ReceiveError,
    RtcConnection, Transmit, TransmitTarget,
};
use pulsebeam_udp::{Ecn, SendStop, UdpSocket};

use crate::bindings::{self, Bindings};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Socket(#[from] io::Error),
    #[error(transparent)]
    Receive(#[from] ReceiveError),
    #[error("the Lite connection produced a non-UDP transmit")]
    NonUdp,
    #[error("the Lite connection could not settle its UDP handoff")]
    Handoff,
    #[error("unexpected Lite RTC output")]
    Output,
    #[error(transparent)]
    Bindings(#[from] bindings::Error),
}

pub enum Turn<T> {
    Observed(T),
    Yield,
    Idle(Option<Instant>),
    Closed(CloseReason),
}

/// Offer due control, receive one bounded socket batch, and drain one RTC
/// turn. The socket owner waits for readability or the next deadline after
/// `Idle` and schedules another turn after `Yield`. Observers can end a turn
/// early once their transition has been reached.
pub fn drive<T>(
    socket: &mut UdpSocket,
    bindings: &mut Bindings,
    control: &mut LiteControl,
    now: Instant,
    clock_origin: Instant,
    mut observe: impl FnMut(&mut Bindings, Instant, Event, Option<Update>) -> Option<T>,
) -> Result<Turn<T>, Error> {
    let elapsed = |at: Instant| at.saturating_duration_since(clock_origin);
    bindings.offer_control(control, now, elapsed(now))?;
    let at = receive(socket, bindings.transport_mut().0, now)?;
    for _ in 0..32 {
        match bindings.poll_udp(socket, at)? {
            Step::Progress => (),
            Step::Event(event) => {
                let update = bindings.receive_control(control, &event, at, elapsed(at))?;
                if let Some(observed) = observe(bindings, at, event, update) {
                    return Ok(Turn::Observed(observed));
                }
            }
            Step::Idle(next) => {
                let control_wake = bindings
                    .control_deadline(control)
                    .and_then(|due| clock_origin.checked_add(due));
                let next = [next, control_wake].into_iter().flatten().min();
                return Ok(Turn::Idle(next));
            }
            Step::Closed(reason) => return Ok(Turn::Closed(reason)),
        }
    }
    Ok(Turn::Yield)
}

pub(crate) enum Step {
    Progress,
    Event(Event),
    Idle(Option<Instant>),
    Closed(CloseReason),
}

/// Ingest one bounded socket batch. Use the returned execution time in
/// subsequent polls, since a receive timestamp can be newer than `at`.
fn receive(
    socket: &mut UdpSocket,
    rtc: &mut RtcConnection,
    mut at: Instant,
) -> Result<Instant, Error> {
    let batch = match socket.try_recv_batch() {
        Ok(batch) => batch,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(at),
        Err(error) => return Err(error.into()),
    };
    for packet in batch.iter() {
        let arrival = packet.received_at.monotonic.into_std();
        at = at.max(arrival);
        let input = NetworkInput::Udp {
            local: packet.destination,
            remote: packet.source,
            ecn: packet.ecn.map(|ecn| match ecn {
                Ecn::NotEct => EcnCodepoint::NotEct,
                Ecn::Ect0 => EcnCodepoint::Ect0,
                Ecn::Ect1 => EcnCodepoint::Ect1,
                Ecn::Ce => EcnCodepoint::Ce,
            }),
            payload: packet.payload.to_vec().into(),
        };
        match rtc.receive(at, arrival, input) {
            Ok(())
            | Err(ReceiveError::InvalidNetworkEnvelope | ReceiveError::InputLimitExceeded) => (),
            Err(ReceiveError::Closed) => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(at)
}

/// One RTC output. The host bounds the number of steps per turn. A rejected or
/// blocked UDP offer is never queued a second time outside RTC.
pub(crate) fn poll(
    socket: &mut UdpSocket,
    rtc: &mut RtcConnection,
    at: Instant,
    authorized: impl FnOnce(MediaScope) -> bool,
) -> Result<Step, Error> {
    match rtc.poll_for_handoff(at, None) {
        Output::Transmit(transmit) => {
            send(socket, transmit)?;
            Ok(Step::Progress)
        }
        Output::Handoff {
            id,
            scope,
            transmit,
        } => {
            let result = if scope.is_none_or(authorized) && rtc.handoff_pending(id) {
                send(socket, transmit)
            } else {
                Ok(false)
            };
            if !rtc.resolve_handoff(id, matches!(result, Ok(true))) {
                return Err(Error::Handoff);
            }
            result?;
            Ok(Step::Progress)
        }
        Output::Event(event) => Ok(Step::Event(event)),
        Output::Idle { next_wakeup } => Ok(Step::Idle(next_wakeup)),
        Output::Closed(reason) => Ok(Step::Closed(reason)),
        _ => Err(Error::Output),
    }
}

fn send(socket: &mut UdpSocket, transmit: Transmit) -> Result<bool, Error> {
    let TransmitTarget::Udp { local, remote, ecn } = transmit.target else {
        return Err(Error::NonUdp);
    };
    let report = socket.try_send_one(
        remote,
        &transmit.payload,
        Some(local.ip()),
        socket.supports_ect0() && ecn == Some(EcnCodepoint::Ect0),
    );
    match report.stop {
        // One unreachable tuple must not end ICE while other pairs can work.
        Some(stop) if stop.is_path_mtu_error() => Ok(false),
        Some(SendStop::Error(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::HostUnreachable
                    | io::ErrorKind::NetworkDown
                    | io::ErrorKind::AddrNotAvailable
            ) =>
        {
            Ok(false)
        }
        Some(SendStop::Error(error)) => Err(error.into()),
        _ => Ok(report.accepted == 1),
    }
}
