use std::{io, net::SocketAddr, time::Instant};

use boring::rand::rand_bytes;
use pulsebeam_udp::{ReceivedDatagram, SendStop, UdpSocket};

use crate::{
    quiche_driver::{
        ClientConfig, ConnectionDriver, ConnectionId, Error, Output, OutputCutoff, Submission,
    },
    quiche_edge::dispatch::PlacementCid,
    records::Datagram,
};

use super::{
    APPLICATION_DATAGRAM_BYTES, CONNECTION_ID_BYTES, DatagramAdmission, NativeDatagram,
    UDP_PAYLOAD_BYTES, datagram_capacity, decode_native_datagram, framing, socket::Flush,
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
        tls: &ClientTls,
        local: SocketAddr,
        remote: SocketAddr,
        authority: &str,
        initial_dcid: PlacementCid,
    ) -> Result<Self, StartError> {
        let mut config =
            ClientConfig::new(tls.builder().map_err(StartError::Tls)?).map_err(StartError::Quic)?;
        let mut scid = [0; CONNECTION_ID_BYTES];
        rand_bytes(&mut scid).map_err(StartError::Tls)?;
        let connection = ConnectionDriver::connect_placed(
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

    pub fn deadline(&self) -> Option<Instant> {
        self.connection.next_deadline()
    }

    pub fn service_timer(&mut self) {
        self.connection.on_timeout();
    }

    pub fn receive(&mut self, datagram: ReceivedDatagram<'_>) {
        let mut scratch = [0; UDP_PAYLOAD_BYTES as usize];
        if let Some(packet) = scratch.get_mut(..datagram.payload.len()) {
            packet.copy_from_slice(datagram.payload);
            // Unauthenticated packet errors are not an application failure.
            // The driver separately records connection-level/TLS closure.
            let _ = self
                .connection
                .receive(packet, datagram.source, datagram.destination);
        }
    }

    pub fn rebind(&mut self, local: SocketAddr) -> io::Result<()> {
        self.connection
            .migrate_source(local)
            .map_err(io::Error::other)?;
        self.cancel_output()
    }

    pub fn cancel_output(&mut self) -> io::Result<()> {
        let id = match self.connection.output() {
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

    /// Try a single nonblocking send. No UDP loan spans an await.
    pub fn flush_authorized(
        &mut self,
        socket: &mut UdpSocket,
        mut live: impl FnMut(&A) -> bool,
    ) -> io::Result<Flush> {
        self.connection.fence_output(&mut live);
        if matches!(self.connection.output(), Output::Invalidated(_)) {
            self.cancel_output()?;
        }
        self.refresh_source_ids()?;
        let local = socket.local_addr();
        self.connection
            .prepare_output_on(Some(local))
            .map_err(io::Error::other)?;
        self.connection
            .submit_output(live, |packet| {
                if packet.from != local {
                    (
                        Submission::Cancelled,
                        Err(io::Error::other("invalid QUIC output source")),
                    )
                } else {
                    let report =
                        socket.try_send_one(packet.to, packet.payload, Some(local.ip()), false);
                    match (report.accepted, report.stop) {
                        (1, _) => (Submission::Submitted, Ok(Flush::Sent)),
                        (0, Some(SendStop::Blocked)) => (Submission::Blocked, Ok(Flush::Blocked)),
                        (0, Some(ref stop)) if stop.is_path_mtu_error() => {
                            (Submission::Failed, Ok(Flush::PathMtu))
                        }
                        (0, Some(SendStop::Error(error))) => (Submission::Failed, Err(error)),
                        _ => (
                            Submission::Failed,
                            Err(io::Error::other(
                                "UDP backend did not account for QUIC output",
                            )),
                        ),
                    }
                }
            })
            .unwrap_or(Ok(Flush::Empty))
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

    pub fn flush(&mut self, socket: &mut UdpSocket) -> io::Result<Flush> {
        self.flush_authorized(socket, |_| true)
    }
}
