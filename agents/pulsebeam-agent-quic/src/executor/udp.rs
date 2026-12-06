use std::{
    io,
    net::{IpAddr, SocketAddr},
    time::Instant,
};

use pulsebeam_agent_core::{Generation, QuicAdmit, QuicEffect, QuicEvent};
use pulsebeam_udp::{SendStop, UdpSocket};

use crate::quiche_driver::Submission;
use tokio::time;

use crate::transport::{
    client::ClientTls,
    socket::{self, Flush},
};

use super::{Association, Event, OutputAuthority, SubmitError};

#[derive(Debug)]
pub enum OpenError {
    Socket(io::Error),
    Admission(QuicEvent),
}

/// UDP reactor owner for one association. It retains the committed packet
/// across backpressure and cancellation of an in-progress wait.
pub struct UdpAssociation {
    socket: UdpSocket,
    peer: SocketAddr,
    association: Association,
    io_error: Option<io::Error>,
}

impl UdpAssociation {
    pub async fn connect(
        clock_origin: Instant,
        local: IpAddr,
        remote: IpAddr,
        tls: ClientTls,
        admit: QuicAdmit,
    ) -> Result<Self, OpenError> {
        if local.is_ipv4() != remote.is_ipv4() {
            return Err(OpenError::Socket(io::Error::new(
                io::ErrorKind::InvalidInput,
                "QUIC address family mismatch",
            )));
        }
        let socket = socket::bind(SocketAddr::new(local, 0))
            .await
            .map_err(OpenError::Socket)?
            .activate()
            .map_err(OpenError::Socket)?;
        let resolved = SocketAddr::new(remote, admit.placement.port.get());
        let association = Association::connect(
            clock_origin,
            time::Instant::now().into_std(),
            &tls,
            socket.local_addr(),
            resolved,
            admit,
        )
        .map_err(OpenError::Admission)?;
        Ok(Self {
            socket,
            peer: resolved,
            association,
            io_error: None,
        })
    }

    pub(super) async fn rebind(&mut self, local: IpAddr) -> io::Result<()> {
        if !matches!(self.association.stage, super::Stage::Active { .. }) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "QUIC association is not active",
            ));
        }
        if local.is_ipv4() != self.socket.local_addr().is_ipv4() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "QUIC address family mismatch",
            ));
        }
        let socket = socket::bind(SocketAddr::new(local, 0)).await?.activate()?;
        self.association
            .transport
            .rebind(time::Instant::now().into_std(), socket.local_addr())?;
        self.socket = socket;
        Ok(())
    }

    pub(super) fn peer(&self) -> SocketAddr {
        self.peer
    }

    pub fn generation(&self) -> Generation {
        self.association.generation()
    }

    pub(super) fn io_failure(&self) -> QuicEvent {
        let generation = self.generation();
        let failure = super::transient("QUIC UDP reactor failed");
        match self.association.stage {
            super::Stage::Admitting(_) => QuicEvent::AdmissionFailed {
                generation,
                failure,
            },
            super::Stage::Closing(_) => QuicEvent::Closed { generation },
            super::Stage::Active { .. } | super::Stage::Finished => QuicEvent::TransportLost {
                generation,
                failure,
            },
        }
    }

    #[cfg(feature = "sim")]
    pub(super) fn data_staging(&self) -> super::DataStaging {
        self.association.data_staging
    }

    pub(super) fn peer_fabric(&self) -> Option<crate::data_bindings::FabricOffer> {
        self.association.peer_fabric()
    }

    pub(super) fn offer_media_packet(
        &mut self,
        sender: &mut crate::transport::framing::Sender,
        now: std::time::Instant,
        authority: OutputAuthority,
    ) -> Result<crate::transport::framing::SendProgress, crate::transport::framing::SendError> {
        self.association.offer_media_packet(sender, now, authority)
    }

    pub(super) fn offer_media(
        &mut self,
        datagram: crate::records::Datagram<'_>,
        authority: OutputAuthority,
    ) -> Result<(), crate::transport::DatagramAdmission> {
        self.association.offer_media(datagram, authority)
    }

    pub fn submit(&mut self, effect: QuicEffect) -> Result<(), SubmitError> {
        self.association
            .submit(effect, time::Instant::now().into_std())
    }

    /// One bounded reactor turn. `None` means the owner can poll again or run
    /// other ready Core work. With no progress, waits for I/O or the next deadline.
    pub(super) async fn progress(
        &mut self,
        retry_payload_turn: bool,
        authorize: impl Fn(std::num::NonZeroU16) -> Option<(super::ReceiveBinding, bool)>,
        media_live: impl Fn(&OutputAuthority) -> bool,
    ) -> io::Result<Option<Event>> {
        if let Some(error) = self.io_error.take() {
            return Err(error);
        }
        let now = time::Instant::now().into_std();
        self.association.transport.service_timer(now);
        let mut more = false;
        match self.socket.try_recv_batch() {
            Ok(batch) => {
                for datagram in batch.iter() {
                    more = true;
                    self.association.receive(now, datagram);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        let event = self.association.poll_event(now, authorize);
        let active = matches!(self.association.stage, super::Stage::Active { .. });
        let data_senders = &self.association.data_senders;
        let live = |tag: &OutputAuthority| {
            active
                && match tag {
                    OutputAuthority::Control | OutputAuthority::DataControl => true,
                    OutputAuthority::Data { channel, binding } => data_senders
                        .get(binding)
                        .is_some_and(|sender| sender.channel == *channel),
                    _ => media_live(tag),
                }
        };
        let local = self.socket.local_addr();
        let transport = &mut self.association.transport;
        let flush = transport.prepare_output(now, local, live).and_then(|()| {
            transport
                .connection()
                .submit_output(now, live, |packet| {
                    if packet.from != local {
                        return (
                            Submission::Cancelled,
                            Err(io::Error::other("invalid QUIC output source")),
                        );
                    }
                    let report = self.socket.try_send_one(
                        packet.to,
                        packet.payload,
                        Some(local.ip()),
                        false,
                    );
                    match (report.accepted, report.stop) {
                        (1, _) => (Submission::Submitted, Ok(Flush::Sent)),
                        (0, Some(SendStop::Blocked)) => (Submission::Blocked, Ok(Flush::Blocked)),
                        (0, Some(ref stop)) if stop.is_path_mtu_error() => (
                            Submission::Failed,
                            Err(io::Error::other("QUIC path MTU below transport minimum")),
                        ),
                        (0, Some(SendStop::Error(error))) => (Submission::Failed, Err(error)),
                        _ => (
                            Submission::Failed,
                            Err(io::Error::other(
                                "UDP backend did not account for QUIC output",
                            )),
                        ),
                    }
                })
                .unwrap_or(Ok(Flush::Empty))
        });
        if let Some(event) = event {
            // A local application receipt is already committed. Do not
            // replace it with a concurrent terminal socket outcome.
            self.io_error = flush.err();
            return Ok(Some(event));
        }
        let flush = flush?;
        let blocked = flush == Flush::Blocked;
        let retry_payload = retry_payload_turn
            && !blocked
            && !self
                .association
                .transport
                .connection()
                .datagram_send_pending();
        if !(more || self.association.more_work() || flush == Flush::Sent || retry_payload) {
            let socket = &self.socket;
            let sleep = async {
                let wait = self.association.deadline(now).map(|at| {
                    time::Instant::from_std(at).saturating_duration_since(time::Instant::now())
                });
                match wait {
                    Some(wait) if !wait.is_zero() => time::sleep(wait).await,
                    Some(_) => (),
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                ready = socket.readable() => ready?,
                ready = async {
                    if blocked { socket.writable().await } else { std::future::pending().await }
                } => ready?,
                () = sleep => {},
            }
        }
        Ok(None)
    }
}
