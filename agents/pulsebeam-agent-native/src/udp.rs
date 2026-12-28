//! Drive a Native connection on the host's existing nonblocking UDP socket.
//! The host owns the socket lifetime, wakeups, and local media authority.

#[cfg(target_os = "linux")]
mod host;
#[cfg(target_os = "linux")]
pub use host::{bind_candidates, bind_host};

use std::{io, time::Instant};

use pulsebeam_agent_core::resource_control::{ResourceControl, Update};
use pulsebeam_udp::{Ecn, SendStop, UdpSocket};

use crate::{
    ClientSession,
    bindings::{self, Bindings},
    pump::{self, CloseReason, Datagram, EcnCodepoint, Event, Output, ReceiveError},
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Socket(#[from] io::Error),
    #[error(transparent)]
    Receive(#[from] ReceiveError),
    #[error(transparent)]
    Pump(#[from] pump::Error),
    #[error(transparent)]
    Bindings(#[from] bindings::Error),
}

pub enum Turn<T> {
    Observed(T),
    Yield,
    /// Wait for socket writability before retrying the retained datagram.
    Blocked,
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
    control: &mut ResourceControl,
    now: Instant,
    clock_origin: Instant,
    budget: std::num::NonZeroUsize,
    mut observe: impl FnMut(&mut Bindings, Instant, Event, Option<Update>) -> Option<T>,
) -> Result<Turn<T>, Error> {
    let elapsed = |at: Instant| at.saturating_duration_since(clock_origin);
    bindings.offer_control(control, now, elapsed(now))?;
    let at = receive(socket, &mut bindings.session, now)?;
    let next = 'turn: {
        for _ in 0..budget.get() {
            let event = match bindings.poll_output(at)? {
                Output::Send(pending) => {
                    if !submit(socket, pending)? {
                        return Ok(Turn::Blocked);
                    }
                    continue;
                }
                Output::Discarded => continue,
                Output::Event(event) => event,
                Output::Idle(next) => break 'turn next,
                Output::Closed(reason) => return Ok(Turn::Closed(reason)),
            };
            let update = bindings.receive_control(control, &event, at, elapsed(at))?;
            if let Some(observed) = observe(bindings, at, event, update) {
                return Ok(Turn::Observed(observed));
            }
        }
        return Ok(Turn::Yield);
    };
    let control_wake = bindings
        .control_deadline(control)
        .and_then(|due| clock_origin.checked_add(due));
    Ok(Turn::Idle([next, control_wake].into_iter().flatten().min()))
}

/// Ingest one bounded socket batch. Use the returned execution time in
/// subsequent polls, since a receive timestamp can be newer than `at`.
pub fn receive(
    socket: &mut UdpSocket,
    session: &mut ClientSession,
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
        let input = Datagram {
            local: packet.destination,
            remote: packet.source,
            ecn: packet.ecn.map(|ecn| match ecn {
                Ecn::NotEct => EcnCodepoint::NotEct,
                Ecn::Ect0 => EcnCodepoint::Ect0,
                Ecn::Ect1 => EcnCodepoint::Ect1,
                Ecn::Ce => EcnCodepoint::Ce,
            }),
            payload: packet.payload,
        };
        match session.receive_udp(at, arrival, input) {
            Ok(())
            | Err(ReceiveError::InvalidNetworkEnvelope | ReceiveError::InputLimitExceeded) => (),
            Err(ReceiveError::Closed) => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(at)
}

/// Attempt exactly one immediate UDP write and settle the offer.
/// Returns false only when the caller should wait for writability.
pub fn submit(socket: &mut UdpSocket, pending: pump::Pending<'_>) -> Result<bool, Error> {
    let Datagram {
        local,
        remote,
        ecn,
        payload,
    } = pending.datagram()?;
    let report = socket.try_send_one(
        remote,
        payload,
        Some(local.ip()),
        socket.supports_ect0() && ecn == Some(EcnCodepoint::Ect0),
    );
    match report.stop {
        // One unreachable tuple must not end ICE while other pairs can work.
        Some(stop) if stop.is_path_mtu_error() => pending.discard()?,
        Some(SendStop::Error(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::HostUnreachable
                    | io::ErrorKind::NetworkDown
                    | io::ErrorKind::AddrNotAvailable
            ) =>
        {
            pending.discard()?;
        }
        Some(SendStop::Error(error)) => return Err(error.into()),
        None if report.accepted == 1 => pending.complete(true)?,
        Some(SendStop::Blocked) | None => return Ok(false),
    }
    Ok(true)
}
