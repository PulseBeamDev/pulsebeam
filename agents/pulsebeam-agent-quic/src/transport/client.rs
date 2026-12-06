use std::{
    io,
    net::SocketAddr,
    time::{Instant, SystemTime},
};

use boring::rand::rand_bytes;

use crate::{
    quiche_driver::{
        ClientConfig, ConnectionDriver, ConnectionId, Error, Output, OutputCutoff, Submission,
    },
    records::Datagram,
};

use super::{
    APPLICATION_DATAGRAM_BYTES, CONNECTION_ID_BYTES, DatagramAdmission, NativeDatagram,
    UDP_PAYLOAD_BYTES, datagram_capacity, decode_native_datagram, framing,
};

pub mod admission;
mod tls;
pub use tls::ClientTls;

#[derive(Debug)]
pub enum StartError {
    Tls(boring::error::ErrorStack),
    Quic(Error),
}

/// The native client UDP and application adapter for a single quiche owner.
pub struct ClientTransport<A = ()> {
    connection: ConnectionDriver<A>,
}

impl<A> ClientTransport<A> {
    pub fn connect(
        now: Instant,
        tls: &ClientTls,
        local: SocketAddr,
        remote: SocketAddr,
        authority: &str,
        initial_dcid: [u8; pulsebeam_proto::NATIVE_QUIC_INITIAL_CID_BYTES],
    ) -> Result<Self, StartError> {
        let mut config =
            ClientConfig::new(tls.builder().map_err(StartError::Tls)?).map_err(StartError::Quic)?;
        let mut scid = [0; CONNECTION_ID_BYTES];
        rand_bytes(&mut scid).map_err(StartError::Tls)?;
        let connection = ConnectionDriver::connect_placed(
            now,
            &mut config,
            authority,
            &ConnectionId::from_ref(&scid),
            &ConnectionId::from_ref(&initial_dcid),
            local,
            remote,
        )
        .map_err(StartError::Quic)?;
        Ok(Self { connection })
    }

    pub fn connection(&mut self) -> &mut ConnectionDriver<A> {
        &mut self.connection
    }

    pub fn datagram_limit(&self) -> Option<usize> {
        self.connection.datagram_capacity()
    }

    /// The association owner must resolve the accepted binding before offering payload.
    pub fn offer_datagram_authorized(
        &mut self,
        datagram: Datagram<'_>,
        authority: A,
    ) -> Result<(), DatagramAdmission> {
        let bytes = datagram
            .encode(APPLICATION_DATAGRAM_BYTES)
            .map_err(|_| DatagramAdmission::Size)?;
        self.offer(&bytes, authority)
    }

    pub fn offer_packet_authorized(
        &mut self,
        sender: &mut framing::Sender,
        now: Instant,
        authority: A,
    ) -> Result<framing::SendProgress, framing::SendError> {
        sender.offer_with(now, |bytes| self.offer(bytes, authority))
    }

    fn offer(&mut self, bytes: &[u8], authority: A) -> Result<(), DatagramAdmission> {
        datagram_capacity(self.datagram_limit())?;
        if bytes.is_empty() || bytes.len() > APPLICATION_DATAGRAM_BYTES {
            return Err(DatagramAdmission::Size);
        }
        // Keep a single unsealed app DATAGRAM. quiche already alternates
        // DATAGRAM and STREAM emission when both have sendable work.
        if self.connection.datagram_send_pending() {
            return Err(DatagramAdmission::Full);
        }
        self.connection
            .send_datagram_authorized(bytes, Some(authority))
            .map_err(|error| match error {
                Error::Done => DatagramAdmission::Full,
                Error::BufferTooShort => DatagramAdmission::Size,
                _ => DatagramAdmission::Unsupported,
            })
    }

    pub fn read_datagram<T>(
        &mut self,
        receive: impl FnOnce(Datagram<'_>) -> T,
    ) -> Option<Result<T, crate::frame::Error>> {
        self.read(|bytes| Datagram::decode(bytes, APPLICATION_DATAGRAM_BYTES).map(receive))
    }

    pub fn read_native_datagram<T>(
        &mut self,
        receive: impl FnOnce(NativeDatagram<'_>) -> T,
    ) -> Option<Result<T, crate::frame::Error>> {
        self.read(|bytes| decode_native_datagram(bytes, receive))
    }

    fn read<T>(&mut self, read: impl FnOnce(&[u8]) -> T) -> Option<T> {
        let mut bytes = [0; APPLICATION_DATAGRAM_BYTES];
        let len = self.connection.read_datagram(&mut bytes).ok()?;
        bytes.get(..len).map(read)
    }

    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        self.connection.next_deadline(now)
    }

    pub fn service_timer(&mut self, now: Instant) {
        self.connection.on_timeout(now);
    }

    pub fn receive(
        &mut self,
        now: Instant,
        observed_utc: SystemTime,
        payload: &[u8],
        source: SocketAddr,
        destination: SocketAddr,
    ) {
        let mut scratch = [0; UDP_PAYLOAD_BYTES as usize];
        if let Some(packet) = scratch.get_mut(..payload.len()) {
            packet.copy_from_slice(payload);
            // Ignore packet-local failures; the engine reports terminal TLS and close state.
            let _ = self
                .connection
                .receive(now, observed_utc, packet, source, destination);
        }
    }

    pub fn rebind(&mut self, now: Instant, local: SocketAddr) -> io::Result<()> {
        self.connection
            .migrate_source(now, local)
            .map_err(io::Error::other)?;
        self.cancel_output(now)
    }

    fn cancel_output(&mut self, now: Instant) -> io::Result<()> {
        let id = match self.connection.output(now) {
            Output::Ready(packet) => packet.id,
            Output::Paced { id, .. } | Output::Invalidated(id) => id,
            Output::Empty => return Ok(()),
        };
        self.connection
            .settle_output(id, Submission::Cancelled)
            .map_err(io::Error::other)
    }

    pub fn fence_output(&mut self, live: impl FnMut(&A) -> bool) -> OutputCutoff {
        self.connection.fence_output(live)
    }

    pub fn prepare_output(
        &mut self,
        now: Instant,
        local: SocketAddr,
        mut live: impl FnMut(&A) -> bool,
    ) -> io::Result<()> {
        self.connection.fence_output(&mut live);
        if matches!(self.connection.output(now), Output::Invalidated(_)) {
            self.cancel_output(now)?;
        }
        self.refresh_source_ids()?;
        self.connection
            .prepare_output_on(now, Some(local))
            .map_err(io::Error::other)
    }

    fn refresh_source_ids(&mut self) -> io::Result<()> {
        if self.connection.is_established() {
            // All these IDs route to this one dedicated UDP socket. There is
            // no endpoint registration to transfer or retire for the client.
            while self.connection.take_retired_source_id().is_some() {}
            for _ in 0..self.connection.source_id_capacity() {
                let mut cid = [0; CONNECTION_ID_BYTES];
                let mut token = [0; 16];
                rand_bytes(&mut cid).map_err(io::Error::other)?;
                rand_bytes(&mut token).map_err(io::Error::other)?;
                self.connection
                    .issue_source_id(&ConnectionId::from_ref(&cid), u128::from_be_bytes(token))
                    .map_err(io::Error::other)?;
            }
        }
        Ok(())
    }
}

impl ClientTransport {
    pub fn offer_datagram(&mut self, datagram: Datagram<'_>) -> Result<(), DatagramAdmission> {
        self.offer_datagram_authorized(datagram, ())
    }

    pub fn offer_packet(
        &mut self,
        sender: &mut framing::Sender,
        now: Instant,
    ) -> Result<framing::SendProgress, framing::SendError> {
        self.offer_packet_authorized(sender, now, ())
    }
}
