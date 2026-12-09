#![allow(
    clippy::disallowed_types,
    reason = "control uses the same immutable payloads as RTC writes and events"
)]

use std::time::Instant;

use bytes::Bytes;

use super::{CONTROL_CLOCK_RATE, CONTROL_MID, UdpRtpControl, UdpRtpRole};
use crate::{BoundedRtp, Event, RtcConnection, RtpWrite, WriteError};

/// Payload carrier for the immutable binding installed by
/// [`super::UdpRtpBootstrap::connect_with_control`]. Keep one stream for the
/// lifetime of that connection, including across path changes and retries.
pub struct UdpRtpControlStream {
    receive_primary: u32,
    send_primary: u32,
    payload_type: u8,
    clock_origin: Instant,
    initial_timestamp: u32,
    next_sequence: u64,
}

impl UdpRtpControlStream {
    pub(super) fn new(
        control: UdpRtpControl,
        role: UdpRtpRole,
        at: Instant,
        [a, b, c, d, e, f]: [u8; 6],
    ) -> Self {
        let ([receive_primary, _], [send_primary, _]) = control.receive_and_send(role);
        Self {
            receive_primary,
            send_primary,
            payload_type: control.payload_type,
            clock_origin: at,
            initial_timestamp: u32::from_be_bytes([a, b, c, d]),
            // Leave room for a receiver to acquire SRTP's initial rollover counter.
            next_sequence: u64::from(u16::from_be_bytes([e, f]) & 0x7fff),
        }
    }

    /// Check the negotiated control binding and its RTX envelope without
    /// consuming a sequence number or reserving queue space.
    pub fn check_payload(
        &self,
        connection: &RtcConnection,
        payload: &Bytes,
        max_wire_bytes: usize,
    ) -> Result<(), WriteError> {
        connection.check_rtp_layout(
            CONTROL_MID,
            self.send_primary,
            &self.packet(self.clock_origin, payload),
            Self::policy(max_wire_bytes),
        )
    }

    /// Admit one datagram to RTC, not a socket send. `max_wire_bytes` is an
    /// additional protected UDP payload ceiling (`usize::MAX` for only the
    /// selected path's limit). RTC accounts for the generated MID and RTX.
    ///
    /// `WouldBlock`, `RtpTooLarge` and `InvalidState` report queue pressure,
    /// an insufficient budget and an unwritable connection (including no secure
    /// path), respectively. Rejection leaves numbering and caller bytes intact.
    pub fn write_payload(
        &mut self,
        connection: &mut RtcConnection,
        at: Instant,
        payload: &Bytes,
        max_wire_bytes: usize,
    ) -> Result<(), WriteError> {
        connection
            .write_rtp_bounded(
                at,
                CONTROL_MID,
                Some(self.send_primary),
                self.packet(at, payload),
                Self::policy(max_wire_bytes),
            )
            .map_err(|rejected| rejected.reason)?;
        self.next_sequence = self.next_sequence.saturating_add(1);
        Ok(())
    }

    fn packet(&self, at: Instant, payload: &Bytes) -> RtpWrite {
        let elapsed = at.saturating_duration_since(self.clock_origin);
        let ticks = elapsed
            .as_nanos()
            .saturating_mul(u128::from(CONTROL_CLOCK_RATE))
            / 1_000_000_000;
        #[allow(
            clippy::cast_possible_truncation,
            reason = "RTP timestamps wrap at 32 bits"
        )]
        let timestamp = self.initial_timestamp.wrapping_add(ticks as u32);
        RtpWrite {
            sequence: self.next_sequence,
            timestamp,
            marker: true,
            payload: payload.clone(),
            extensions: Vec::new(),
        }
    }

    const fn policy(max_wire_bytes: usize) -> BoundedRtp {
        BoundedRtp {
            max_wire_bytes,
            max_primary_wire_bytes: None,
            clock: None,
            scope: None,
            replace_queued: false,
        }
    }

    /// Borrow an authenticated control datagram from this connection's event.
    /// RTC has already normalized RTX to the primary identity. Non-control
    /// events are left intact for the caller's media or lifecycle handling.
    pub fn receive_payload<'a>(&self, event: &'a Event) -> Option<&'a Bytes> {
        match event {
            Event::Rtp {
                mid,
                rid: None,
                packet,
            } if mid.as_ref() == CONTROL_MID
                && packet.header.ssrc == self.receive_primary
                && packet.header.payload_type == self.payload_type =>
            {
                Some(&packet.payload)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
