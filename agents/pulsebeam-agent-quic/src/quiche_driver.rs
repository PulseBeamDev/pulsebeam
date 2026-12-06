//! One PulseBeam QUIC connection. The caller owns UDP, CID routing and TLS
//! credentials; no socket, task or runtime is stored here.

use std::{
    cell::Cell,
    collections::VecDeque,
    fmt,
    net::SocketAddr,
    ops::Range,
    sync::Weak,
    time::{Instant, SystemTime},
};

use boring::ssl::{SslContextBuilder, SslOptions, SslSessionCacheMode};
use quiche::{BufFactory, BufSplit, RecvInfo, SendInfo};
pub use quiche::{ConnectionError, ConnectionId, Error};

use crate::transport::{ALPN, APPLICATION_DATAGRAM_BYTES, CONTROL_WINDOW, UDP_PAYLOAD_BYTES};

const MTU: usize = UDP_PAYLOAD_BYTES as usize;
const CONTROL_STREAM: u64 = 0;
const DATAGRAM_QUEUE: usize = 8;

// An admitted stream range retains a strong reference in quiche until the
// bytes are ACKed or discarded. Packetization and loss recovery keep that
// buffer; a weak reference is a release witness, not a send receipt.
#[expect(
    clippy::disallowed_types,
    reason = "Immutable stream storage and its release witness stay inside one movable QUIC owner"
)]
type StreamBytes = std::sync::Arc<[u8]>;

#[derive(Clone, Debug)]
struct StreamBuffer {
    bytes: StreamBytes,
    range: Range<usize>,
}

impl StreamBuffer {
    fn new(bytes: &[u8]) -> Self {
        Self {
            bytes: StreamBytes::from(bytes),
            range: 0..bytes.len(),
        }
    }
}

impl AsRef<[u8]> for StreamBuffer {
    fn as_ref(&self) -> &[u8] {
        self.bytes.get(self.range.clone()).unwrap_or_default()
    }
}

impl BufSplit for StreamBuffer {
    fn split_at(&mut self, at: usize) -> Self {
        let middle = self.range.start.saturating_add(at).min(self.range.end);
        let end = std::mem::replace(&mut self.range.end, middle);
        Self {
            bytes: self.bytes.clone(),
            range: middle..end,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Buffers;

impl BufFactory for Buffers {
    type Buf = StreamBuffer;
    type DgramBuf = Vec<u8>;

    fn buf_from_slice(bytes: &[u8]) -> Self::Buf {
        StreamBuffer::new(bytes)
    }

    fn dgram_buf_from_slice(bytes: &[u8]) -> Self::DgramBuf {
        bytes.to_vec()
    }
}

pub struct ClientConfig(quiche::Config);
pub struct ServerConfig(quiche::Config);

impl ClientConfig {
    /// Use the roots and any client certificate installed on `tls`. The client
    /// always verifies the server, including its name passed to `connect`.
    pub fn new(tls: SslContextBuilder) -> Result<Self, Error> {
        let mut config = configure(tls, 0)?;
        config.verify_peer(true);
        Ok(Self(config))
    }
}

impl ServerConfig {
    /// Use the server identity and client verification policy installed on `tls`.
    pub fn new(tls: SslContextBuilder) -> Result<Self, Error> {
        configure(tls, 1).map(Self)
    }
}

fn configure(mut tls: SslContextBuilder, peer_bidi_streams: u64) -> Result<quiche::Config, Error> {
    tls.set_options(SslOptions::NO_TICKET);
    tls.set_session_cache_mode(SslSessionCacheMode::OFF);
    let mut config = quiche::Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, tls)?;
    config.set_application_protos(&[ALPN])?;
    config.set_max_recv_udp_payload_size(MTU);
    config.set_max_send_udp_payload_size(MTU);
    config.discover_pmtu(false);
    config.set_max_idle_timeout(15_000);
    let window = u64::from(CONTROL_WINDOW);
    config.set_initial_max_data(window);
    config.set_max_connection_window(window);
    config.set_initial_max_stream_data_bidi_local(window);
    config.set_initial_max_stream_data_bidi_remote(window);
    config.set_max_stream_window(window);
    config.set_initial_max_streams_bidi(peer_bidi_streams);
    config.set_initial_max_streams_uni(0);
    config.set_active_connection_id_limit(4);
    config.enable_pacing(true);
    config.enable_dgram(true, DATAGRAM_QUEUE, DATAGRAM_QUEUE);
    // No session or 0-RTT API is exposed. quiche uses a single active path.
    Ok(config)
}

/// Scoped to one connection lifetime. Route receipts to that lifetime before
/// passing this ID back to the driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Submission {
    /// The socket accepted this UDP datagram, not necessarily the remote peer.
    Submitted,
    /// The socket did not accept it; keep the exact bytes for a retry.
    Blocked,
    /// A terminal send error prevented submission. The caller still owns
    /// socket/path policy, including fencing an association on an MTU refusal.
    Failed,
    /// A submission deadline elapsed before local acceptance.
    Expired,
    /// The runtime or connection revoked this output before local acceptance.
    Cancelled,
}

#[derive(Debug, PartialEq, Eq)]
pub struct OutputMismatch;

impl fmt::Display for OutputMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("receipt does not match the pending QUIC datagram")
    }
}

impl std::error::Error for OutputMismatch {}

pub struct PreparedDatagram<'a> {
    pub id: OutputId,
    pub payload: &'a [u8],
    pub from: SocketAddr,
    pub to: SocketAddr,
    pub at: Instant,
}

pub enum Output<'a> {
    Empty,
    Paced {
        id: OutputId,
        at: Instant,
    },
    Ready(PreparedDatagram<'a>),
    /// A close invalidated this image. Resolve it before generating more output.
    /// If already in flight, report its actual outcome, not a guessed cancellation.
    Invalidated(OutputId),
}

struct Pending<A> {
    id: OutputId,
    len: usize,
    info: SendInfo,
    close: bool,
    datagrams: [Option<A>; DATAGRAM_QUEUE],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputCutoff {
    /// No later submission can carry an image denied by the check.
    Enforced,
    /// Separation could not be proved. The driver is inert and its owner must
    /// retire the association, including its routes and application resources.
    AssociationRetired,
}

/// Movable, single-owner QUIC state, including one fixed-size prepared output
/// slot. Do not generate ahead of a blocked socket: stock quiche accounts for
/// loss, pacing and congestion when it seals packets, not at UDP acceptance.
///
/// Drive `receive`/`on_timeout` and application I/O, then call `prepare_output`
/// and inspect `output`. Drain ready output up to the caller's work budget,
/// waiting on `next_deadline` for pacing and on socket readiness after `Blocked`.
/// An asynchronous sender must not offer the same ID twice while its receipt is
/// outstanding, and must enforce its own source binding and final TX cutoff.
pub struct ConnectionDriver<A = ()> {
    conn: quiche::Connection<Buffers>,
    bytes: [u8; MTU],
    pending: Option<Pending<A>>,
    datagrams: VecDeque<Option<A>>,
    // Stock quiche does not report which stream ranges contributed to each
    // image. Keep the original authority until the buffer is released. If a
    // live range is revoked, the entire association must be retired.
    stream: Vec<(A, Weak<[u8]>)>,
    retired: bool,
    last_id: u64,
}

impl<A> ConnectionDriver<A> {
    pub fn connect(
        now: Instant,
        config: &mut ClientConfig,
        server_name: &str,
        source_id: &ConnectionId<'_>,
        local: SocketAddr,
        peer: SocketAddr,
    ) -> Result<Self, Error> {
        check_cid(source_id)?;
        if server_name.is_empty() {
            return Err(Error::InvalidState);
        }
        quiche::connect_with_buffer_factory_at(
            Some(server_name),
            source_id,
            local,
            peer,
            &mut config.0,
            now,
        )
        .map(Self::new)
    }

    /// Start with the destination CID from the authenticated HTTPS placement.
    /// This is only a routing hint; TLS and application admission still run.
    pub fn connect_placed(
        now: Instant,
        config: &mut ClientConfig,
        server_name: &str,
        source_id: &ConnectionId<'_>,
        initial_destination_id: &ConnectionId<'_>,
        local: SocketAddr,
        peer: SocketAddr,
    ) -> Result<Self, Error> {
        check_cid(source_id)?;
        if server_name.is_empty()
            || initial_destination_id.len() != pulsebeam_proto::NATIVE_QUIC_INITIAL_CID_BYTES
        {
            return Err(Error::InvalidState);
        }
        quiche::connect_with_dcid_and_buffer_factory_at(
            Some(server_name),
            source_id,
            initial_destination_id,
            local,
            peer,
            &mut config.0,
            now,
        )
        .map(Self::new)
    }

    /// Accept after the caller has parsed/admitted an Initial. It must still be
    /// passed to `receive`. Supply the original destination CID only after Retry.
    pub fn accept(
        now: Instant,
        config: &mut ServerConfig,
        source_id: &ConnectionId<'_>,
        original_destination_id: Option<&ConnectionId<'_>>,
        reset_token: Option<u128>,
        local: SocketAddr,
        peer: SocketAddr,
    ) -> Result<Self, Error> {
        check_cid(source_id)?;
        config.0.set_stateless_reset_token(reset_token);
        quiche::accept_with_buf_factory_at(
            source_id,
            original_destination_id,
            local,
            peer,
            &mut config.0,
            now,
        )
        .map(Self::new)
    }

    fn new(conn: quiche::Connection<Buffers>) -> Self {
        Self {
            conn,
            bytes: [0; MTU],
            pending: None,
            datagrams: VecDeque::new(),
            stream: Vec::new(),
            retired: false,
            last_id: 0,
        }
    }

    /// Discard an oversized UDP payload as `Error::Done`, without feeding it
    /// to quiche. Pass exact source and local destination metadata from UDP.
    pub fn receive(
        &mut self,
        now: Instant,
        observed_utc: SystemTime,
        payload: &mut [u8],
        from: SocketAddr,
        to: SocketAddr,
    ) -> Result<usize, Error> {
        if self.retired || payload.len() > MTU {
            return Err(Error::Done);
        }
        if !self.conn.is_established() {
            let secs = observed_utc
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_err(|_| Error::TlsFail)?
                .as_secs();
            self.conn
                .set_certificate_verify_time(i64::try_from(secs).map_err(|_| Error::TlsFail)?);
        }
        self.conn.recv_at(payload, RecvInfo { from, to }, now)
    }

    /// Fill the empty slot, if quiche can generate a packet. Calling this again
    /// with any unsettled output is a no-op, including after a blocked attempt.
    pub fn prepare_output(&mut self, now: Instant) -> Result<(), Error> {
        self.prepare_output_on(now, None)
    }

    /// Restrict generation to an available bound local socket, e.g. after
    /// client source migration closes the old socket.
    pub fn prepare_output_on(
        &mut self,
        now: Instant,
        local: Option<SocketAddr>,
    ) -> Result<(), Error> {
        if self.retired || self.pending.is_some() {
            return Ok(());
        }
        let id = self.last_id.checked_add(1).ok_or(Error::InvalidState)?;
        let close = self.conn.local_error().is_some();
        let before = (!self.datagrams.is_empty()).then(|| self.conn.stats().dgram_sent);
        let sealed = self.conn.send_on_path_at(&mut self.bytes, local, None, now);
        // quiche 0.30.1 emits DATAGRAMs from the FIFO front. Only use that
        // correspondence if every removal is accounted for by a frame emitted
        // in this send call. A silent MTU purge (or a partial/error seal) is
        // ambiguous, so fail closed rather than shifting the authority queue.
        let emitted = before.map_or(Some(0), |before| {
            self.conn.stats().dgram_sent.checked_sub(before)
        });
        let Some(emitted) = emitted else {
            self.retire();
            return Err(Error::InvalidState);
        };
        if self
            .datagrams
            .len()
            .checked_sub(self.conn.dgram_send_queue_len())
            != Some(emitted)
            || (sealed.is_err() && emitted != 0)
        {
            self.retire();
            return Err(Error::InvalidState);
        }
        match sealed {
            Ok((len, info)) => {
                self.last_id = id;
                self.pending = Some(Pending {
                    id: OutputId(id),
                    len,
                    info,
                    close,
                    datagrams: std::array::from_fn(|i| {
                        if i < emitted {
                            self.datagrams.pop_front().flatten()
                        } else {
                            None
                        }
                    }),
                });
                Ok(())
            }
            Err(Error::Done) => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub fn output(&self, now: Instant) -> Output<'_> {
        let Some(packet) = &self.pending else {
            return Output::Empty;
        };
        let Some(payload) = self.bytes.get(..packet.len) else {
            return Output::Invalidated(packet.id);
        };
        if self.invalidated(packet) {
            return Output::Invalidated(packet.id);
        }
        if packet.info.at > now {
            return Output::Paced {
                id: packet.id,
                at: packet.info.at,
            };
        }
        Output::Ready(PreparedDatagram {
            id: packet.id,
            payload,
            from: packet.info.from,
            to: packet.info.to,
            at: packet.info.at,
        })
    }

    pub(crate) fn with_send_authorities(&self, mut visit: impl FnMut(&A)) {
        for (authority, _) in &self.stream {
            visit(authority);
        }
        for authority in self.datagrams.iter().filter_map(Option::as_ref) {
            visit(authority);
        }
        if let Some(packet) = &self.pending {
            for authority in packet.datagrams.iter().flatten() {
                visit(authority);
            }
        }
    }

    /// Visit the grants that a writer must recheck for this exact wire image.
    /// Stream ranges are conservative: quiche cannot identify which ranges
    /// contributed to a sealed datagram.
    pub(crate) fn with_output_authorities(&self, id: OutputId, mut visit: impl FnMut(&A)) -> bool {
        let Some(packet) = self.pending.as_ref().filter(|packet| packet.id == id) else {
            return false;
        };
        if self.invalidated(packet) {
            return false;
        }
        for (authority, _) in &self.stream {
            visit(authority);
        }
        for authority in packet.datagrams.iter().flatten() {
            visit(authority);
        }
        true
    }

    fn invalidated(&self, packet: &Pending<A>) -> bool {
        self.conn.is_closed()
            || self.conn.peer_error().is_some()
            || (!packet.close && self.conn.local_error().is_some())
    }

    /// A terminal receipt retires the ID exactly once. Failed, expired and
    /// cancelled images are local losses: quiche has no public submission or
    /// rollback hook. Do not reseal from or replay the discarded wire image.
    pub fn settle_output(
        &mut self,
        id: OutputId,
        result: Submission,
    ) -> Result<(), OutputMismatch> {
        if self.pending.as_ref().is_none_or(|packet| packet.id != id) {
            return Err(OutputMismatch);
        }
        if result != Submission::Blocked {
            self.pending = None;
        }
        Ok(())
    }

    /// Whether a cutoff needs to visit this driver. An acknowledged stream
    /// range may remain relevant until a sealed image receives its receipt.
    pub(crate) fn has_output_authority(&self) -> bool {
        !self.stream.is_empty()
            || self.datagrams.iter().any(Option::is_some)
            || self
                .pending
                .as_ref()
                .is_some_and(|packet| packet.datagrams.iter().any(Option::is_some))
    }

    /// Enforce the owner's current authorization before sealing or submitting.
    /// This is synchronous with this driver's UDP owner, not a claim about
    /// datagrams already accepted by the kernel. A sealed UDP image is atomic:
    /// any denied contributor cancels the entire image, even while paced or
    /// blocked. Reliable stream bytes cannot safely be retained after cutoff.
    pub fn fence_output(&mut self, mut live: impl FnMut(&A) -> bool) -> OutputCutoff {
        // A held wire image may contain bytes acknowledged since sealing
        // (e.g. a retransmission). Keep the release witnesses until that
        // image is resolved, too.
        if self.pending.is_none() {
            self.stream.retain(|(_, bytes)| bytes.strong_count() != 0);
        }
        if self.retired || self.stream.iter().any(|(authority, _)| !live(authority)) {
            self.retire();
            return OutputCutoff::AssociationRetired;
        }
        if self.pending.as_ref().is_some_and(|packet| {
            packet
                .datagrams
                .iter()
                .flatten()
                .any(|authority| !live(authority))
        }) {
            self.pending = None;
        }
        // The quiche purge API uses FIFO VecDeque::retain. Match positions,
        // not payload equality: identical bytes can have different owners.
        let keep: [bool; DATAGRAM_QUEUE] = std::array::from_fn(|i| {
            self.datagrams
                .get(i)
                .is_none_or(|tag| tag.as_ref().is_none_or(&mut live))
        });
        if keep.contains(&false) {
            let index = Cell::new(0usize);
            self.conn.dgram_purge_outgoing(|_| {
                let i = index.get();
                index.set(i.saturating_add(1));
                !keep.get(i).copied().unwrap_or(false)
            });
            if index.get() != self.datagrams.len() {
                self.retire();
                return OutputCutoff::AssociationRetired;
            }
            let mut i = 0usize;
            self.datagrams.retain(|_| {
                let retain = keep.get(i).copied().unwrap_or(false);
                i = i.saturating_add(1);
                retain
            });
        }
        OutputCutoff::Enforced
    }

    /// Gate the exact image at the synchronous physical submit boundary. A
    /// blocked retry re-enters this gate; there is no transferable send permit.
    pub fn submit_output<T>(
        &mut self,
        now: Instant,
        live: impl FnMut(&A) -> bool,
        submit: impl FnOnce(PreparedDatagram<'_>) -> (Submission, T),
    ) -> Option<T> {
        self.fence_output(live);
        match self.output(now) {
            Output::Ready(packet) => {
                let id = packet.id;
                let (receipt, result) = submit(packet);
                // Same exclusive slot, no await and no loan past the call.
                debug_assert!(self.pending.as_ref().is_some_and(|packet| packet.id == id));
                if receipt != Submission::Blocked {
                    self.pending = None;
                }
                Some(result)
            }
            Output::Invalidated(_) => {
                self.pending = None;
                None
            }
            Output::Empty | Output::Paced { .. } => None,
        }
    }

    /// Best-effort terminal notification. In closing mode quiche does not
    /// emit STREAM or DATAGRAM frames. The previously sealed image must not
    /// be reused, and no output from this call may be retained for retry.
    pub(crate) fn send_close_once(
        &mut self,
        now: Instant,
        submit: impl FnOnce(PreparedDatagram<'_>),
    ) {
        self.pending = None;
        if !self.retired
            && self.conn.close(true, 0, &[]).is_ok()
            && self.prepare_output(now).is_ok()
            && let Some(packet) = self.pending.as_ref().filter(|packet| packet.close)
            && let Some(payload) = self.bytes.get(..packet.len)
        {
            submit(PreparedDatagram {
                id: packet.id,
                payload,
                from: packet.info.from,
                to: packet.info.to,
                at: packet.info.at,
            });
        }
        self.retire();
    }

    pub fn retire(&mut self) {
        self.retired = true;
        self.pending = None;
        self.datagrams.clear();
        self.stream.clear();
    }

    pub fn quic_deadline(&self) -> Option<Instant> {
        (!self.retired)
            .then(|| self.conn.timeout_instant())
            .flatten()
    }

    /// Earliest protocol timeout or future pacing release. Ready, blocked or
    /// invalidated output does not create a timer; it needs egress or a receipt.
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let pace = match self.output(now) {
            Output::Paced { at, .. } => Some(at),
            _ => None,
        };
        self.quic_deadline().into_iter().chain(pace).min()
    }

    /// Drive only timers due at this observation. A pacing wake alone never fires PTO.
    pub fn on_timeout(&mut self, now: Instant) -> bool {
        if self.quic_deadline().is_some_and(|at| at <= now) {
            self.conn.on_timeout_at(now);
            true
        } else {
            false
        }
    }

    /// Handshake complete and not closing. Application admission/authorization
    /// remains with the caller; this is not a client HANDSHAKE_DONE signal.
    pub fn is_established(&self) -> bool {
        !self.retired
            && self.conn.is_established()
            && !self.conn.is_in_early_data()
            && !self.conn.is_draining()
            && !self.conn.is_closed()
            && self.conn.local_error().is_none()
            && self.conn.application_proto() == ALPN
    }

    pub fn peer_cert(&self) -> Option<&[u8]> {
        self.conn.peer_cert()
    }

    pub fn local_error(&self) -> Option<&ConnectionError> {
        self.conn.local_error()
    }

    pub fn peer_error(&self) -> Option<&ConnectionError> {
        self.conn.peer_error()
    }

    pub fn is_closed(&self) -> bool {
        self.retired || self.conn.is_closed()
    }

    pub fn is_closing(&self) -> bool {
        self.is_closed() || self.conn.is_draining() || self.conn.local_error().is_some()
    }

    pub fn control_readable(&self) -> bool {
        self.is_established() && self.conn.stream_readable(CONTROL_STREAM)
    }

    pub fn close(&mut self, app: bool, code: u64, reason: &[u8]) -> Result<(), Error> {
        self.conn.close(app, code, reason)
    }

    /// Stream zero is the only control stream. The caller owns framing and
    /// partial-write offsets. A peer stop closes the connection; there is no
    /// way to open a replacement control stream.
    pub fn write_control(&mut self, bytes: &[u8]) -> Result<usize, Error> {
        self.write_control_authorized(bytes, None)
    }

    pub fn write_control_authorized(
        &mut self,
        bytes: &[u8],
        authority: Option<A>,
    ) -> Result<usize, Error> {
        self.require_established()?;
        let result = if let Some(authority) = authority {
            let buf = StreamBuffer::new(bytes);
            let witness = StreamBytes::downgrade(&buf.bytes);
            self.conn
                .stream_send_zc(CONTROL_STREAM, buf, false)
                .map(|(written, _)| {
                    if written != 0 {
                        self.stream.push((authority, witness));
                    }
                    written
                })
        } else {
            self.conn.stream_send(CONTROL_STREAM, bytes, false)
        };
        if matches!(result, Err(Error::StreamStopped(_))) {
            self.close(true, 0, &[])?;
        }
        result
    }

    /// Returns bytes read and the peer's FIN flag. FIN/reset closes the
    /// connection rather than returning stream credit for another control stream.
    pub fn read_control(&mut self, bytes: &mut [u8]) -> Result<(usize, bool), Error> {
        self.require_established()?;
        let result = self.conn.stream_recv(CONTROL_STREAM, bytes);
        if matches!(result, Ok((_, true)) | Err(Error::StreamReset(_))) {
            self.close(true, 0, &[])?;
        }
        result
    }

    pub fn datagram_capacity(&self) -> Option<usize> {
        if !self.is_established() {
            return None;
        }
        self.conn
            .dgram_max_writable_len()
            .map(|size| size.min(APPLICATION_DATAGRAM_BYTES))
    }

    pub fn send_datagram(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.send_datagram_authorized(bytes, None)
    }

    pub fn send_datagram_authorized(
        &mut self,
        bytes: &[u8],
        authority: Option<A>,
    ) -> Result<(), Error> {
        self.require_established()?;
        if bytes.len() > APPLICATION_DATAGRAM_BYTES {
            return Err(Error::BufferTooShort);
        }
        let result = self.conn.dgram_send(bytes);
        if result.is_ok() {
            self.datagrams.push_back(authority);
        }
        if self.datagrams.len() != self.conn.dgram_send_queue_len()
            || self.datagrams.len() > DATAGRAM_QUEUE
        {
            self.retire();
            return Err(Error::InvalidState);
        }
        result
    }

    /// Drop peer DATAGRAMs above the profile cap. A short caller buffer does
    /// not consume an otherwise valid datagram.
    pub fn read_datagram(&mut self, bytes: &mut [u8]) -> Result<usize, Error> {
        self.require_established()?;
        while let Some(len) = self.conn.dgram_recv_front_len() {
            if len <= APPLICATION_DATAGRAM_BYTES {
                if len > bytes.len() {
                    return Err(Error::BufferTooShort);
                }
                return self.conn.dgram_recv(bytes);
            }
            self.conn.dgram_recv_buf()?;
        }
        Err(Error::Done)
    }

    fn require_established(&self) -> Result<(), Error> {
        if self.is_established() {
            Ok(())
        } else {
            Err(Error::InvalidState)
        }
    }

    pub fn datagram_send_pending(&self) -> bool {
        self.conn.dgram_send_queue_len() != 0
    }

    /// Initiate client path validation. The caller must still settle any
    /// pending old-path output before it drops the old socket.
    pub fn migrate_source(&mut self, now: Instant, local: SocketAddr) -> Result<(), Error> {
        self.conn.migrate_source_at(local, now).map(|_| ())
    }

    pub(crate) fn paths(&self) -> impl Iterator<Item = quiche::PathStats> + '_ {
        self.conn.path_stats()
    }

    pub(crate) fn path_validated(
        &self,
        local: SocketAddr,
        peer: SocketAddr,
    ) -> Result<bool, Error> {
        self.conn.is_path_validated(local, peer)
    }

    pub(crate) fn take_path_event(&mut self) -> Option<quiche::PathEvent> {
        self.conn.path_event_next()
    }

    pub fn source_id_capacity(&self) -> usize {
        self.conn.scids_left()
    }

    /// The caller must publish its exact routing binding before issuing a CID.
    pub fn issue_source_id(
        &mut self,
        cid: &ConnectionId<'_>,
        reset_token: u128,
    ) -> Result<u64, Error> {
        check_cid(cid)?;
        self.conn.new_scid(cid, reset_token, false)
    }

    pub fn source_ids(&self) -> impl Iterator<Item = &ConnectionId<'_>> {
        self.conn.source_ids()
    }

    #[cfg(feature = "sim")]
    pub fn destination_id(&self) -> ConnectionId<'_> {
        self.conn.destination_id()
    }

    pub fn take_retired_source_id(&mut self) -> Option<ConnectionId<'static>> {
        self.conn.retired_scid_next()
    }
}

fn check_cid(cid: &ConnectionId<'_>) -> Result<(), Error> {
    if cid.is_empty() || cid.len() > quiche::MAX_CONN_ID_LEN {
        return Err(Error::InvalidState);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{net::Ipv4Addr, time::Duration};

    use boring::ssl::SslMethod;

    use super::*;

    fn client(now: Instant) -> ConnectionDriver {
        let tls = SslContextBuilder::new(SslMethod::tls()).unwrap();
        let mut config = ClientConfig::new(tls).unwrap();
        ConnectionDriver::connect(
            now,
            &mut config,
            "server.example.test",
            &ConnectionId::from_ref(b"client-0"),
            SocketAddr::from((Ipv4Addr::LOCALHOST, 5432)),
            SocketAddr::from((Ipv4Addr::LOCALHOST, 4433)),
        )
        .unwrap()
    }

    #[test]
    fn paced_output_is_cut_off_without_waiting_for_its_release() {
        let now = Instant::now();
        let mut conn = client(now);
        conn.prepare_output(now).unwrap();
        let packet = conn.pending.as_mut().unwrap();
        let id = packet.id;
        packet.datagrams[0] = Some(());
        packet.info.at = packet.info.at.checked_add(Duration::from_secs(60)).unwrap();
        assert!(matches!(conn.output(now), Output::Paced { .. }));
        assert_eq!(conn.fence_output(|_| false), OutputCutoff::Enforced);
        assert!(matches!(conn.output(now), Output::Empty));
        assert_eq!(
            conn.settle_output(id, Submission::Cancelled),
            Err(OutputMismatch)
        );
    }

    #[test]
    fn paced_output_is_retained_until_an_exact_terminal_receipt() {
        for disposition in [
            Submission::Expired,
            Submission::Failed,
            Submission::Cancelled,
        ] {
            let now = Instant::now();
            let mut conn = client(now);
            conn.prepare_output(now).unwrap();
            let packet = conn.pending.as_mut().unwrap();
            let id = packet.id;
            // Exercise a pacing time beyond the current PTO without sleeping.
            let at = packet.info.at.checked_add(Duration::from_secs(60)).unwrap();
            packet.info.at = at;
            assert!(
                matches!(conn.output(now), Output::Paced { id: pending, at: pace } if (pending, pace) == (id, at))
            );
            assert_eq!(conn.next_deadline(now), conn.quic_deadline());
            conn.settle_output(id, Submission::Blocked).unwrap();
            conn.prepare_output(now).unwrap();
            assert!(matches!(conn.output(now), Output::Paced { id: pending, .. } if pending == id));
            assert_eq!(
                conn.settle_output(OutputId(0), disposition),
                Err(OutputMismatch)
            );
            if disposition == Submission::Cancelled {
                conn.close(true, 0, &[]).unwrap();
                assert!(matches!(conn.output(now), Output::Invalidated(pending) if pending == id));
            }
            conn.settle_output(id, disposition).unwrap();
            assert!(matches!(conn.output(now), Output::Empty));
            assert_eq!(
                conn.settle_output(id, Submission::Submitted),
                Err(OutputMismatch)
            );
        }
    }
}
