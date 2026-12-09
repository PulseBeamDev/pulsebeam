//! Drive a Lite connection on the host's existing nonblocking UDP socket.
//! The host owns the socket lifetime, wakeups, and local media authority.

#[cfg(target_os = "linux")]
mod host;
#[cfg(target_os = "linux")]
pub use host::{bind_candidates, bind_host};

use std::{io, time::Instant};

use pulsebeam_rtc::{
    CloseReason, EcnCodepoint, Event, MediaScope, NetworkInput, Output, ReceiveError,
    RtcConnection, Transmit, TransmitTarget,
};
use pulsebeam_udp::{Ecn, SendStop, UdpSocket};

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
}

pub enum Step {
    Progress,
    Event(Event),
    Idle(Option<Instant>),
    Closed(CloseReason),
}

/// Ingest one bounded socket batch. Use the returned execution time in
/// subsequent polls, since a receive timestamp can be newer than `at`.
pub fn receive(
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
pub fn poll(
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
