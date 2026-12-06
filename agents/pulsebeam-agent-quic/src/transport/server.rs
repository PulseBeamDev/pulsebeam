//! One native server association after edge admission. The listener owns CID
//! lookup, UDP, and admission budgets. The association carries the engine,
//! packet receipts, control progress, and path validation across owner moves.

use std::{
    net::SocketAddr,
    time::{Duration, Instant, SystemTime},
};

use pulsebeam_core::fabric::Profile;
use quiche::PathEvent;

use crate::{
    data_bindings::FabricOffer,
    frame::{Direction, Kind, Phase},
    quiche_driver::{
        ConnectionDriver, ConnectionId, Error as QuicError, Output, OutputCutoff, OutputId,
        OutputMismatch, PreparedDatagram, ServerConfig, Submission,
    },
    quiche_edge::{EdgeError, Route, ServerCid, ServerEdge, ValidatedInitial},
    records::{Admit, Datagram, decode_admit_result},
};

use super::{
    APPLICATION_DATAGRAM_BYTES, DatagramAdmission, NativeDatagram, Readiness,
    control::{ControlFrames, Error as ControlError, Read, Write},
    datagram_capacity, decode_native_datagram, framing,
};

const ADMISSION_TIMEOUT: Duration = Duration::from_secs(5);
const PATH_TIMEOUT: Duration = Duration::from_secs(5);

/// The first application message after TLS. Neither variant may be logged.
pub enum Bootstrap {
    Legacy(Vec<u8>),
    Attach {
        initial: [u8; pulsebeam_proto::NATIVE_QUIC_INITIAL_CID_BYTES],
        ticket: [u8; 32],
    },
}

#[derive(Debug)]
pub enum StartError {
    Edge(EdgeError),
    InvalidDeadline,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AdmitError {
    Profile(Readiness),
    Control(ControlError),
    Missing,
    Malformed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Admission {
    Awaiting,
    Redeeming,
    WritingResult { accepted: bool },
    ResultWritten,
    Denied,
    Admitted,
}

#[derive(Clone, Copy)]
struct Candidate {
    peer: SocketAddr,
    deadline: Instant,
}

pub struct ServerAssociation<A = ()> {
    driver: ConnectionDriver<A>,
    control: ControlFrames,
    control_authority: Option<A>,
    route: Route,
    initial_destination: Option<ServerCid>,
    candidate: Option<Candidate>,
    admission: Admission,
    admission_deadline: Instant,
    peer_fabric: Option<FabricOffer>,
    closing: bool,
}

impl<A: Copy + Eq> ServerAssociation<A> {
    /// Consume the exact Initial validated by the edge, registering its first
    /// server CID for `target`. The edge and its routing table stay with the
    /// caller; the association owns neither them nor a socket.
    pub fn admit<T: Copy + Eq>(
        edge: &mut ServerEdge<T>,
        proof: ValidatedInitial,
        target: T,
        config: &mut ServerConfig,
        now: Instant,
        observed_utc: SystemTime,
    ) -> Result<(ServerCid, Self), StartError> {
        let admission_deadline = now
            .checked_add(ADMISSION_TIMEOUT)
            .ok_or(StartError::InvalidDeadline)?;
        let route = proof.route();
        let (cid, initial_destination, driver) = edge
            .admit_authorized(now, observed_utc, proof, target, config)
            .map_err(StartError::Edge)?;
        Ok((
            cid,
            Self {
                driver,
                control: ControlFrames::new(Direction::Server),
                control_authority: None,
                route,
                initial_destination,
                candidate: None,
                admission: Admission::Awaiting,
                admission_deadline,
                peer_fabric: None,
                closing: false,
            },
        ))
    }

    /// Last validated, active application path. It does not authorize sending
    /// a prepared QUIC image on a different route than the image's own tuple.
    pub const fn published_route(&self) -> Route {
        self.route
    }

    /// The routing hint authenticated by Retry, not the current server CID.
    pub const fn initial_destination(&self) -> Option<ServerCid> {
        self.initial_destination
    }

    /// A packet already dispatched to this exact lifetime by its live CID.
    /// The listener must make that selection before calling this method. The
    /// ingress identity and local destination stay fixed during peer rebinding.
    pub fn receive(
        &mut self,
        now: Instant,
        observed_utc: SystemTime,
        route: Route,
        packet: &mut [u8],
    ) {
        if self.driver.is_closed()
            || route.ingress != self.route.ingress
            || route.local != self.route.local
        {
            return;
        }
        let alternate = route.peer != self.route.peer;
        if alternate
            && (!self.driver.is_established()
                || self.closing
                || self.candidate.is_some_and(|c| c.peer != route.peer))
        {
            return;
        }
        let before = alternate.then(|| self.path_received(route.peer).unwrap_or(0));
        // Input without an authenticated packet is not a new path. quiche can
        // report a datagram consumed even when it could not open any packet.
        let _ = self
            .driver
            .receive(now, observed_utc, packet, route.peer, route.local);
        if let Some(before) = before
            && self.candidate.is_none()
            && self
                .path_received(route.peer)
                .is_some_and(|after| after > before)
            && self.driver.path_validated(route.local, route.peer) == Ok(false)
        {
            let Some(deadline) = now.checked_add(PATH_TIMEOUT) else {
                self.close();
                return;
            };
            self.candidate = Some(Candidate {
                peer: route.peer,
                deadline,
            });
        }
        self.refresh_path(now);
    }

    fn path_received(&self, peer: SocketAddr) -> Option<usize> {
        self.driver
            .paths()
            .find(|p| p.local_addr == self.route.local && p.peer_addr == peer)
            .map(|p| p.recv)
    }

    fn refresh_path(&mut self, now: Instant) {
        // quiche retains events until drained; the owner uses the final path
        // state so a coalesced receive cannot publish a superseded route.
        let local = self.route.local;
        let mut failed = false;
        while let Some(event) = self.driver.take_path_event() {
            if let PathEvent::FailedValidation(from, to) | PathEvent::Closed(from, to) = event {
                failed |= from == local && self.candidate.is_some_and(|c| c.peer == to);
            }
        }
        if let Some(candidate) = self.candidate {
            let validated = self.driver.path_validated(local, candidate.peer);
            if failed || now >= candidate.deadline || validated.is_err() {
                // STREAM and DATAGRAM input queues are shared by paths. On
                // failure rolling back the tuple could expose buffered input.
                self.close();
                return;
            }
            if validated != Ok(true) {
                return;
            }
            self.candidate = None;
        }
        if !self.is_closing()
            && let Some(path) = self
                .driver
                .paths()
                .find(|p| p.local_addr == local && p.active)
            && self.driver.path_validated(local, path.peer_addr) == Ok(true)
        {
            self.route.peer = path.peer_addr;
        }
    }

    /// TLS/ALPN and active path readiness only. This is not authorization.
    pub fn application_ready(&self) -> bool {
        !self.closing
            && self.driver.is_established()
            && self.candidate.is_none()
            && self
                .driver
                .path_validated(self.route.local, self.route.peer)
                == Ok(true)
            && self.driver.paths().any(|p| {
                p.local_addr == self.route.local && p.peer_addr == self.route.peer && p.active
            })
    }

    // The legacy conformance adapters use this until they bootstrap over HTTPS.
    pub fn take_admit(&mut self, now: Instant) -> Result<Option<Vec<u8>>, AdmitError> {
        match self.take_bootstrap(now)? {
            Some(Bootstrap::Legacy(body)) => Ok(Some(body)),
            None => Ok(None),
            Some(Bootstrap::Attach { .. }) => Err(AdmitError::Malformed),
        }
    }

    pub fn take_bootstrap(&mut self, now: Instant) -> Result<Option<Bootstrap>, AdmitError> {
        if self.admission != Admission::Awaiting {
            return Ok(None);
        }
        self.check_deadlines(now);
        if self.is_closing() {
            return Err(AdmitError::Profile(Readiness::Closed));
        }
        if !self.application_ready() {
            return Ok(None);
        }
        datagram_capacity(self.driver.datagram_capacity())
            .map_err(|_| AdmitError::Profile(Readiness::InsufficientDatagramBudget))?;
        match self
            .control
            .read(&mut self.driver, Phase::Bootstrap, now)
            .map_err(AdmitError::Control)?
        {
            Read::Pending => Ok(None),
            Read::Finished => Err(AdmitError::Missing),
            Read::Frame(frame) if frame.kind == Kind::Admit => {
                let admit = Admit::decode(&frame.body).map_err(|_| AdmitError::Malformed)?;
                FabricOffer::CURRENT
                    .bind(admit.fabric, Profile::Data, 0)
                    .map_err(|_| AdmitError::Malformed)?;
                self.peer_fabric = Some(admit.fabric);
                self.admission = Admission::Redeeming;
                Ok(Some(Bootstrap::Legacy(frame.body)))
            }
            Read::Frame(frame) if frame.kind == Kind::Attach => {
                let initial = self.initial_destination.ok_or(AdmitError::Malformed)?;
                let ticket = frame
                    .body
                    .as_slice()
                    .try_into()
                    .map_err(|_| AdmitError::Malformed)?;
                self.admission = Admission::Redeeming;
                Ok(Some(Bootstrap::Attach {
                    initial: *initial.as_bytes(),
                    ticket,
                }))
            }
            Read::Frame(_) => Err(AdmitError::Malformed),
        }
    }

    pub const fn peer_fabric(&self) -> Option<FabricOffer> {
        self.peer_fabric
    }

    pub fn offer_control_authorized(
        &mut self,
        kind: Kind,
        bytes: &[u8],
        authority: Option<A>,
    ) -> Result<(), ControlError> {
        if !self.application_ready() {
            return Err(ControlError::Backpressure);
        }
        match self.admission {
            Admission::Redeeming if kind == Kind::AdmitResult => {
                let accepted = decode_admit_result(bytes)
                    .map_err(ControlError::Frame)?
                    .is_ok();
                self.control.offer(kind, bytes, Phase::Bootstrap)?;
                self.admission = Admission::WritingResult { accepted };
                Ok(())
            }
            Admission::WritingResult { .. } => Err(ControlError::Backpressure),
            Admission::Admitted => self.control.offer(kind, bytes, Phase::Admitted),
            _ => Err(ControlError::StreamWrite),
        }?;
        self.control_authority = authority;
        Ok(())
    }

    pub fn control_readable(&self) -> bool {
        matches!(self.admission, Admission::Awaiting | Admission::Admitted)
            && self.application_ready()
            && self.driver.control_readable()
    }

    pub fn read_control(&mut self, now: Instant) -> Result<Read, ControlError> {
        if self.admission != Admission::Admitted || !self.application_ready() {
            return Ok(Read::Pending);
        }
        self.control.read(&mut self.driver, Phase::Admitted, now)
    }

    /// One exact local frame receipt when all bytes enter the stream window.
    /// It is independent of whether quiche has sealed or UDP sent those bytes.
    pub fn write_control(&mut self, now: Instant) -> Result<Write, ControlError> {
        self.check_deadlines(now);
        if !self.control.has_pending_write() {
            return Ok(Write::Empty);
        }
        if !self.application_ready() {
            return Ok(Write::Pending);
        }
        let write = self
            .control
            .write_authorized(&mut self.driver, now, self.control_authority)?;
        if matches!(write, Write::Admitted { .. }) {
            self.control_authority = None;
        }
        if matches!(
            write,
            Write::Admitted {
                kind: Kind::AdmitResult,
                ..
            }
        ) && let Admission::WritingResult { accepted } = self.admission
        {
            self.admission = if accepted {
                Admission::ResultWritten
            } else {
                Admission::Denied
            };
        }
        Ok(write)
    }

    /// The application calls this only after controller commit and its
    /// successful AdmitResult receipt. A denial does not open the association.
    pub fn finish_admission(&mut self) -> bool {
        if self.admission != Admission::ResultWritten || !self.application_ready() {
            return false;
        }
        self.admission = Admission::Admitted;
        true
    }

    pub fn offer_datagram_authorized(
        &mut self,
        datagram: Datagram<'_>,
        authority: A,
    ) -> Result<(), DatagramAdmission> {
        let bytes = datagram
            .encode(APPLICATION_DATAGRAM_BYTES)
            .map_err(|_| DatagramAdmission::Size)?;
        self.offer_payload(&bytes, authority)
    }

    pub fn offer_packet_authorized(
        &mut self,
        sender: &mut framing::Sender,
        now: Instant,
        authority: A,
    ) -> Result<framing::SendProgress, framing::SendError> {
        sender.offer_with(now, |bytes| self.offer_payload(bytes, authority))
    }

    pub fn datagram_writable(&self) -> bool {
        self.admission == Admission::Admitted
            && !self.driver.datagram_send_pending()
            && self.application_ready()
    }

    fn offer_payload(&mut self, bytes: &[u8], authority: A) -> Result<(), DatagramAdmission> {
        if !self.datagram_writable() {
            return Err(DatagramAdmission::Full);
        }
        datagram_capacity(self.driver.datagram_capacity())?;
        if bytes.is_empty() || bytes.len() > APPLICATION_DATAGRAM_BYTES {
            return Err(DatagramAdmission::Size);
        }
        self.driver
            .send_datagram_authorized(bytes, Some(authority))
            .map_err(|err| match err {
                QuicError::Done => DatagramAdmission::Full,
                QuicError::BufferTooShort => DatagramAdmission::Size,
                _ => DatagramAdmission::Unsupported,
            })
    }

    pub fn read_native_datagram<T>(
        &mut self,
        receive: impl FnOnce(NativeDatagram<'_>) -> T,
    ) -> Option<Result<T, crate::frame::Error>> {
        if self.admission != Admission::Admitted || !self.application_ready() {
            return None;
        }
        let mut scratch = [0; APPLICATION_DATAGRAM_BYTES];
        let len = self.driver.read_datagram(&mut scratch).ok()?;
        Some(decode_native_datagram(scratch.get(..len)?, receive))
    }

    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let engine = self.driver.next_deadline(now);
        if self.is_closing() {
            return engine;
        }
        let admission = (self.admission != Admission::Admitted).then_some(self.admission_deadline);
        engine
            .into_iter()
            .chain(admission)
            .chain(self.control.deadline())
            .chain(self.candidate.map(|c| c.deadline))
            .min()
    }

    /// Drive an elapsed engine timer and the original application deadlines.
    /// Use quiche's monotonic clock domain (std, also interposed in simulation).
    pub fn tick(&mut self, now: Instant) {
        self.driver.on_timeout(now);
        self.refresh_path(now);
        self.check_deadlines(now);
    }

    fn check_deadlines(&mut self, now: Instant) {
        if (self.admission != Admission::Admitted && now >= self.admission_deadline)
            || self
                .control
                .deadline()
                .is_some_and(|deadline| deadline <= now)
        {
            self.close();
        }
    }

    pub fn close(&mut self) {
        if !self.closing {
            self.closing = true;
            let _ = self.driver.close(true, 0, &[]);
        }
    }

    pub fn is_closing(&self) -> bool {
        self.closing || self.driver.is_closing()
    }

    pub fn is_closed(&self) -> bool {
        self.driver.is_closed()
    }

    /// quiche may send protected, anti-amplification-limited traffic on a
    /// candidate while validating it, including already queued stream/data.
    /// This API does not claim probe-only output; it gates application I/O.
    pub fn prepare_output(&mut self, now: Instant) -> Result<(), QuicError> {
        self.driver.prepare_output(now)
    }

    /// Whether this association must participate in a resource cutoff. No
    /// authority can be added by processing packets or engine timers alone.
    pub fn has_output_authority(&self) -> bool {
        self.control_authority.is_some() || self.driver.has_output_authority()
    }

    /// Enforce before writing queued control or sealing a new image. A staged
    /// control record may be partially admitted and cannot be spliced out of
    /// the only control stream.
    pub fn fence_output(&mut self, mut live: impl FnMut(A) -> bool) -> OutputCutoff {
        if self
            .control_authority
            .is_some_and(|authority| !live(authority))
        {
            self.retire_output();
            return OutputCutoff::AssociationRetired;
        }
        self.driver.fence_output(|tag| live(*tag))
    }

    pub fn send_close_once(&mut self, now: Instant, submit: impl FnOnce(PreparedDatagram<'_>)) {
        self.closing = true;
        self.control_authority = None;
        self.driver.send_close_once(now, submit);
    }

    pub fn retire_output(&mut self) {
        self.closing = true;
        self.driver.retire();
    }

    pub fn submit_output<T>(
        &mut self,
        now: Instant,
        mut live: impl FnMut(A) -> bool,
        submit: impl FnOnce(PreparedDatagram<'_>) -> (Submission, T),
    ) -> Option<T> {
        if self
            .control_authority
            .is_some_and(|authority| !live(authority))
        {
            self.retire_output();
            return None;
        }
        self.driver.submit_output(now, |tag| live(*tag), submit)
    }

    pub fn output(&self, now: Instant) -> Output<'_> {
        self.driver.output(now)
    }

    pub fn settle_output(
        &mut self,
        id: OutputId,
        result: Submission,
    ) -> Result<(), OutputMismatch> {
        self.driver.settle_output(id, result)
    }

    pub fn is_admitted(&self) -> bool {
        self.admission == Admission::Admitted
    }

    pub fn source_id_capacity(&self) -> usize {
        self.driver.source_id_capacity()
    }

    pub fn source_ids(&self) -> impl Iterator<Item = &ConnectionId<'_>> {
        self.driver.source_ids()
    }

    pub fn take_retired_source_id(&mut self) -> Option<ConnectionId<'static>> {
        self.driver.take_retired_source_id()
    }

    pub fn issue_alias<T: Copy + Eq>(
        &mut self,
        edge: &mut ServerEdge<T>,
        anchor: ServerCid,
        target: T,
    ) -> Result<ServerCid, EdgeError> {
        edge.issue_alias(anchor, target, &mut self.driver)
    }
}

impl ServerAssociation {
    pub fn offer_control(&mut self, kind: Kind, bytes: &[u8]) -> Result<(), ControlError> {
        self.offer_control_authorized(kind, bytes, None)
    }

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
