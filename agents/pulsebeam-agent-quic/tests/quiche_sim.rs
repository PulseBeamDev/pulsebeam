//! The native QUIC driver on the simulator's UDP and clock adapters.

use std::{
    cell::RefCell,
    io,
    net::SocketAddr,
    rc::Rc,
    sync::mpsc::{self, Receiver, Sender},
    task::{Context, Poll},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use boring::{
    pkey::{PKey, Private},
    ssl::{SslContextBuilder, SslMethod, SslVerifyMode},
    x509::{X509, X509VerifyError},
};
use pulsebeam_agent_quic::{
    quiche_driver::{
        ClientConfig, ConnectionDriver, Output, OutputCutoff, ServerConfig, Submission,
    },
    transport::{APPLICATION_DATAGRAM_BYTES, UDP_PAYLOAD_BYTES},
};
use pulsebeam_udp::{
    BindOptions, Capabilities, Mode, SendDatagram, SendStop, UdpSocket, simulation,
};
use quiche::{ConnectionId, RecvInfo};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose, date_time_ymd,
};

use crate::sim_clock::{SimClocksGuard, unix_time};

mod server_port;

unsafe extern "C" fn tls_time(_: *const boring_sys::SSL, out: *mut boring_sys::timeval) {
    let now = unix_time();
    // SAFETY: BoringSSL supplies writable storage for a timeval.
    unsafe {
        out.write(boring_sys::timeval {
            tv_sec: i64::try_from(now.as_secs()).unwrap_or(i64::MAX),
            tv_usec: i64::from(now.subsec_micros()),
        });
    }
}

const SERVER_NAME: &str = "server.example.test";
const SERVER_CID: &[u8; quiche::MAX_CONN_ID_LEN] = b"qualification-srv-00";
const SERVER_ALIAS: &[u8; quiche::MAX_CONN_ID_LEN] = b"qualification-srv-01";
const CLIENT_CID: &[u8; quiche::MAX_CONN_ID_LEN] = b"qualification-cli-00";
const MTU: usize = UDP_PAYLOAD_BYTES as usize;
const TICK: Duration = Duration::from_millis(1);
const DATAGRAM: &[u8] = &[0x73; APPLICATION_DATAGRAM_BYTES];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    LostInitial,
    WrongHostname,
    WrongIssuer,
    Expired,
    WrongAlpn,
    NoDatagrams,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Client,
    Server,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handshake {
    Established,
    LocalAlert(u64),
    PeerAlert(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    InitialFlightLost,
    PtoFired,
    FirstInitialReceived,
    Verified(Side, std::result::Result<(), X509VerifyError>),
    Handshake(Side, Handshake),
    StreamBeforeMove,
    ConnectionMoved,
    QueuedOutputReceived,
    RoundTripAfterMove,
}

type Trace = Rc<RefCell<Vec<Event>>>;
type Verification = (bool, std::result::Result<(), X509VerifyError>);
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Identity {
    leaf: X509,
    key: PKey<Private>,
}

struct Credentials {
    ca: X509,
    other_ca: X509,
    client: Identity,
    server: Identity,
    expired_server: Identity,
}

fn cert_params(names: Vec<String>) -> Result<CertificateParams> {
    let mut params = CertificateParams::new(names)?;
    // Bracket the shared simulator clock's epoch (2023-11-14), not the runner's date.
    params.not_before = date_time_ymd(2023, 1, 1);
    params.not_after = date_time_ymd(2024, 1, 1);
    Ok(params)
}

fn issuer(name: &str) -> Result<CertifiedIssuer<'static, KeyPair>> {
    let mut params = cert_params(Vec::new())?;
    params.distinguished_name.push(DnType::CommonName, name);
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    Ok(CertifiedIssuer::self_signed(params, KeyPair::generate()?)?)
}

fn identity(
    params: &CertificateParams,
    ca: &CertifiedIssuer<'_, KeyPair>,
    key: &KeyPair,
) -> Result<Identity> {
    let cert = params.signed_by(key, ca)?;
    Ok(Identity {
        leaf: X509::from_der(cert.der())?,
        key: PKey::private_key_from_der(&key.serialize_der())?,
    })
}

impl Credentials {
    fn generate() -> Result<Self> {
        let ca = issuer("Simulation CA")?;
        let other_ca = issuer("Untrusted simulation CA")?;
        let mut client = cert_params(vec!["client.example.test".to_owned()])?;
        client.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let mut server = cert_params(vec![SERVER_NAME.to_owned()])?;
        server.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let server_key = KeyPair::generate()?;
        let mut expired_server = server.clone();
        expired_server.not_after = date_time_ymd(2023, 11, 13);
        Ok(Self {
            ca: X509::from_der(ca.der())?,
            other_ca: X509::from_der(other_ca.der())?,
            client: identity(&client, &ca, &KeyPair::generate()?)?,
            server: identity(&server, &ca, &server_key)?,
            expired_server: identity(&expired_server, &ca, &server_key)?,
        })
    }

    fn tls(
        &self,
        side: Side,
        case: Case,
        verified: Sender<Verification>,
    ) -> Result<SslContextBuilder> {
        let mut tls = SslContextBuilder::new(SslMethod::tls())?;
        tls.set_verify(SslVerifyMode::PEER);
        // BoringSSL's TLS session bookkeeping reads its own wall clock.
        // SAFETY: The builder owns a live context and the callback has static lifetime.
        unsafe { boring_sys::SSL_CTX_set_current_time_cb(tls.as_ptr(), Some(tls_time)) };
        let identity = match (side, case) {
            (Side::Client, _) => &self.client,
            (Side::Server, Case::Expired) => &self.expired_server,
            (Side::Server, _) => &self.server,
        };
        let ca = if side == Side::Client && case == Case::WrongIssuer {
            &self.other_ca
        } else {
            &self.ca
        };
        tls.set_certificate(&identity.leaf)?;
        tls.set_private_key(&identity.key)?;
        tls.cert_store_mut().add_cert(ca.clone())?;
        tls.set_cert_verify_callback(move |store| {
            // BoringSSL's default verification clock is not std's simulated wall clock.
            // Keep the normal X509 checks (including quiche's hostname parameter) intact.
            let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
                return false;
            };
            let Ok(secs) = now.as_secs().try_into() else {
                return false;
            };
            store.verify_param_mut().set_time(secs);
            let Ok(accepted) = store.verify_cert() else {
                return false;
            };
            verified.send((accepted, store.verify_result())).is_ok() && accepted
        });

        Ok(tls)
    }
}

async fn bind(port: u16) -> io::Result<UdpSocket> {
    let local = SocketAddr::new(turmoil::current_ip(), port);
    pulsebeam_udp::bind(BindOptions::new(local))
        .await?
        .activate()
}

async fn recv_udp(udp: &mut UdpSocket, packet: &mut [u8; MTU]) -> io::Result<(usize, RecvInfo)> {
    loop {
        udp.readable().await?;
        match udp.try_recv_batch() {
            Ok(batch) => {
                let mut datagrams = batch.iter();
                let datagram = datagrams
                    .next()
                    .ok_or_else(|| io::Error::other("empty UDP batch"))?;
                assert!(datagrams.next().is_none());
                let len = datagram.payload.len();
                packet
                    .get_mut(..len)
                    .ok_or_else(|| io::Error::other("oversized UDP datagram"))?
                    .copy_from_slice(datagram.payload);
                return Ok((
                    len,
                    RecvInfo {
                        from: datagram.source,
                        to: datagram.destination,
                    },
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
            Err(error) => return Err(error),
        }
    }
}

async fn recv_until(
    udp: &mut UdpSocket,
    packet: &mut [u8; MTU],
    deadline: Instant,
) -> io::Result<Option<(usize, RecvInfo)>> {
    // Tokio's paused clock and quiche's interposed std clock have different
    // origins. Transfer a duration and let quiche's clock decide when due.
    while let Some(wait) = deadline.checked_duration_since(Instant::now()) {
        if wait.is_zero() {
            break;
        }
        if let Ok(received) = tokio::time::timeout(wait, recv_udp(udp, packet)).await {
            return received.map(Some);
        }
    }
    Ok(None)
}

fn submit(udp: &mut UdpSocket, from: SocketAddr, to: SocketAddr, payload: &[u8]) {
    assert_eq!(from, udp.local_addr());
    assert!(payload.len() <= 1200);
    let report = udp.try_send_batch(&[SendDatagram {
        destination: to,
        payload,
        gso_segment_size: None,
    }]);
    assert_eq!(report.accepted, 1, "UDP send: {report:?}");
    assert!(report.stop.is_none(), "UDP send: {report:?}");
}

// Use the real UDP short-batch accounting with one available socket slot.
// Only this capacity fault is simulated; the suffix is a real quiche seal.
struct PrefixOnly(SocketAddr, bool);

impl simulation::Io for PrefixOnly {
    fn local_addr(&self) -> SocketAddr {
        self.0
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            max_batch_messages: 2,
            max_gso_segments: 1,
            gro: false,
        }
    }
    fn poll_readable(&self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Pending
    }
    fn writable(&self) -> simulation::Readiness<'_> {
        Box::pin(std::future::pending())
    }
    fn receive(&mut self, _: &mut [u8]) -> io::Result<simulation::Metadata> {
        Err(io::ErrorKind::WouldBlock.into())
    }
    fn submit(&mut self, _: &SendDatagram<'_>) -> io::Result<()> {
        if std::mem::replace(&mut self.1, true) {
            Err(io::ErrorKind::WouldBlock.into())
        } else {
            Ok(())
        }
    }
}

struct Peer {
    conn: ConnectionDriver<u8>,
    udp: UdpSocket,
    side: Side,
    trace: Trace,
    verified: Receiver<Verification>,
}

impl Peer {
    fn record(&self, event: Event) {
        self.trace.borrow_mut().push(event);
    }

    async fn flush(&mut self) -> Result<bool> {
        let mut sent = false;
        loop {
            self.conn.prepare_output()?;
            match self.conn.output() {
                Output::Ready(packet) => {
                    assert!(packet.at <= Instant::now());
                    submit(&mut self.udp, packet.from, packet.to, packet.payload);
                    let id = packet.id;
                    self.conn.settle_output(id, Submission::Submitted)?;
                    sent = true;
                }
                Output::Paced { at, .. } => {
                    let deadline = self.conn.next_deadline().ok_or("missing pacing deadline")?;
                    assert!(deadline <= at);
                    tokio::time::sleep(deadline.saturating_duration_since(Instant::now())).await;
                    self.conn.on_timeout();
                }
                Output::Invalidated(id) => self.conn.settle_output(id, Submission::Cancelled)?,
                Output::Empty => return Ok(sent),
            }
        }
    }

    async fn pace(&mut self) -> Result {
        self.conn.prepare_output()?;
        if let Output::Paced { at, .. } = self.conn.output() {
            tokio::time::sleep(at.saturating_duration_since(Instant::now())).await;
        }
        assert!(matches!(self.conn.output(), Output::Ready(_)));
        Ok(())
    }

    fn recv(&mut self, packet: &mut [u8], info: RecvInfo) -> quiche::Result<usize> {
        let result = self.conn.receive(packet, info.from, info.to);
        for (accepted, verified) in self.verified.try_iter() {
            assert_eq!(accepted, verified.is_ok());
            self.record(Event::Verified(self.side, verified));
        }
        result
    }

    async fn step(&mut self) -> Result<quiche::Result<usize>> {
        let deadline = self
            .conn
            .next_deadline()
            .ok_or("missing active QUIC deadline")?;
        let mut packet = [0; MTU];
        Ok(
            match recv_until(&mut self.udp, &mut packet, deadline).await? {
                Some((len, info)) => self.recv(
                    packet.get_mut(..len).ok_or("invalid UDP receive length")?,
                    info,
                ),
                None => {
                    assert!(self.conn.on_timeout());
                    assert!(!self.conn.is_closed(), "{:?}: idle timeout", self.side);
                    Err(quiche::Error::Done)
                }
            },
        )
    }

    async fn handshake(&mut self, mut received: quiche::Result<usize>) -> Result<Handshake> {
        let state = loop {
            if let Some(error) = self.conn.local_error() {
                assert_eq!(received, Err(quiche::Error::TlsFail));
                assert!(!error.is_app && !self.conn.is_established(), "{error:?}");
                break Handshake::LocalAlert(error.error_code);
            }
            self.check_recv(received);
            if let Some(error) = self.conn.peer_error() {
                assert!(!error.is_app && !self.conn.is_established(), "{error:?}");
                break Handshake::PeerAlert(error.error_code);
            }
            if self.conn.is_established() {
                break Handshake::Established;
            }
            self.flush().await?;
            received = self.step().await?;
        };
        self.record(Event::Handshake(self.side, state));
        self.flush().await?;
        Ok(state)
    }

    fn check_recv(&self, result: quiche::Result<usize>) {
        assert!(
            matches!(result, Ok(_) | Err(quiche::Error::Done)),
            "{:?}: QUIC receive: {result:?}, local error: {:?}",
            self.side,
            self.conn.local_error()
        );
    }

    async fn pump(&mut self) -> Result {
        self.flush().await?;
        let received = self.step().await?;
        self.check_recv(received);
        assert!(self.conn.peer_error().is_none());
        Ok(())
    }

    fn assert_authenticated(&self, peer: &Identity) -> Result {
        assert!(self.conn.is_established());
        assert_eq!(self.conn.peer_cert(), Some(peer.leaf.to_der()?.as_slice()));
        assert_eq!(self.conn.datagram_capacity(), Some(1150));
        Ok(())
    }

    fn send_control(&mut self, msg: &[u8]) -> Result {
        assert_eq!(self.conn.write_control(msg)?, msg.len());
        Ok(())
    }

    async fn expect_control(&mut self, expected: &[u8]) -> Result {
        let mut buf = [0; 64];
        let mut filled = 0usize;
        loop {
            let tail = buf.get_mut(filled..).ok_or("invalid stream offset")?;
            match self.conn.read_control(tail) {
                Ok((read, fin)) => {
                    assert!(!fin);
                    filled = filled.checked_add(read).ok_or("invalid stream length")?;
                    assert!(filled <= expected.len(), "extra control bytes");
                    if filled == expected.len() {
                        assert_eq!(buf.get(..filled), Some(expected));
                        return Ok(());
                    }
                }
                Err(quiche::Error::Done | quiche::Error::InvalidStreamState(_)) => {
                    self.pump().await?;
                }
                Err(error) => return Err(format!("control stream: {error:?}").into()),
            }
        }
    }
}

async fn server(case: Case, credentials: Rc<Credentials>, trace: Trace) -> turmoil::Result {
    let mut udp = bind(4433).await?;
    let mut packet = [0; MTU];
    let (len, info) = recv_udp(&mut udp, &mut packet).await?;
    let initial = packet.get_mut(..len).ok_or("invalid Initial length")?;
    let header = quiche::Header::from_slice(initial, SERVER_CID.len())?;
    assert_eq!(header.ty, quiche::Type::Initial);
    trace.borrow_mut().push(Event::FirstInitialReceived);

    let (verified, rx) = mpsc::channel();
    let tls = credentials.tls(Side::Server, case, verified)?;
    let conn = ConnectionDriver::accept(
        &mut ServerConfig::new(tls)?,
        &ConnectionId::from_ref(SERVER_CID),
        None,
        None,
        info.to,
        info.from,
    )?;
    let mut peer = Peer {
        conn,
        udp,
        side: Side::Server,
        trace,
        verified: rx,
    };
    let first = peer.recv(initial, info);
    let handshake = peer.handshake(first).await?;
    if case == Case::NoDatagrams {
        assert_eq!(handshake, Handshake::Established);
        assert_eq!(peer.conn.datagram_capacity(), None);
        return Ok(());
    }
    if case != Case::LostInitial {
        assert_ne!(
            handshake,
            Handshake::Established,
            "server accepted {case:?}"
        );
        return Ok(());
    }

    peer.assert_authenticated(&credentials.client)?;
    peer.expect_control(b"before").await?;
    peer.record(Event::StreamBeforeMove);
    peer.conn
        .issue_source_id(&ConnectionId::from_ref(SERVER_ALIAS), 0x9171)?;
    peer.send_control(b"after")?;
    assert_eq!(
        peer.conn.send_datagram(&[0; 1151]),
        Err(quiche::Error::BufferTooShort)
    );
    peer.conn.send_datagram(DATAGRAM)?;
    peer.conn.prepare_output()?;
    let prepared_id = |conn: &ConnectionDriver<u8>| match conn.output() {
        Output::Ready(packet) => Ok(packet.id),
        Output::Paced { id, .. } => Ok(id),
        _ => Err("no prepared output"),
    };
    let id = prepared_id(&peer.conn)?;
    // Transfer the owner, not its socket. Neither prepared nor queued output
    // has entered UDP. The other thread does not drive timers or QUIC I/O.
    let conn = peer.conn;
    peer.conn = std::thread::spawn(move || {
        assert!(conn.source_ids().any(|cid| cid.as_ref() == SERVER_CID));
        assert!(conn.source_ids().any(|cid| cid.as_ref() == SERVER_ALIAS));
        conn
    })
    .join()
    .map_err(|_| "live connection thread failed")?;
    assert_eq!(prepared_id(&peer.conn)?, id);
    peer.record(Event::ConnectionMoved);

    peer.expect_control(b"finish").await?;
    peer.send_control(b"ok")?;
    peer.flush().await?;
    peer.expect_control(b"fence").await?;
    // One quiche seal can contain two different application DATAGRAM owners.
    // A blocked loan is still the original image, and revoking one contributor
    // is not permission to send the other contributor's encrypted bytes.
    peer.conn.send_datagram_authorized(b"revoked", Some(1))?;
    peer.conn.send_datagram_authorized(b"co-sealed", Some(2))?;
    peer.pace().await?;
    assert!(
        !peer.conn.datagram_send_pending(),
        "expected both contributors in one image"
    );
    let mut options = BindOptions::new(peer.udp.local_addr());
    options.mode = Mode::Batch;
    let mut short =
        simulation::from_io(options, Box::new(PrefixOnly(peer.udp.local_addr(), false)))?
            .activate()?;
    let id = peer
        .conn
        .submit_output(
            |_| true,
            |packet| {
                let report = short.try_send_batch(&[
                    SendDatagram {
                        destination: packet.to,
                        payload: b"unrelated prefix",
                        gso_segment_size: None,
                    },
                    SendDatagram {
                        destination: packet.to,
                        payload: packet.payload,
                        gso_segment_size: None,
                    },
                ]);
                assert_eq!(report.accepted, 1);
                assert!(matches!(report.stop, Some(SendStop::Blocked)));
                (Submission::Blocked, packet.id)
            },
        )
        .ok_or("missing mixed image at the short batch boundary")?;
    assert_eq!(short.counters().submitted_datagrams, 1);
    assert!(
        peer.conn
            .submit_output(|tag| *tag != 1, |_| (Submission::Failed, ()))
            .is_none()
    );
    assert!(peer.conn.settle_output(id, Submission::Submitted).is_err());
    // A denied unsealed DATAGRAM with identical bytes does not revoke its
    // neighbour. Only the still-authorized occurrence reaches the peer.
    peer.conn.send_datagram_authorized(b"fresh", Some(1))?;
    peer.conn.send_datagram_authorized(b"fresh", Some(2))?;
    assert_eq!(
        peer.conn.fence_output(|tag| *tag != 1),
        OutputCutoff::Enforced
    );
    peer.pace().await?;
    peer.conn
        .submit_output(
            |tag| *tag != 1,
            |packet| {
                submit(&mut peer.udp, packet.from, packet.to, packet.payload);
                (Submission::Submitted, ())
            },
        )
        .ok_or("fresh authorized UDP submission")?;
    peer.expect_control(b"fresh-ack").await?;

    // Submit a real reliable stream packet to a partition, then let quiche's
    // own loss timer prepare a retransmission. No peer ACK can clear the range.
    turmoil::partition_oneway("server", "client");
    assert_eq!(
        peer.conn
            .write_control_authorized(b"never deliver", Some(3))?,
        13
    );
    peer.pace().await?;
    peer.conn
        .submit_output(
            |_| true,
            |packet| {
                submit(&mut peer.udp, packet.from, packet.to, packet.payload);
                (Submission::Submitted, ())
            },
        )
        .ok_or("initial reliable submission")?;
    let deadline = peer
        .conn
        .quic_deadline()
        .ok_or("missing reliable timeout")?;
    tokio::time::sleep(deadline.saturating_duration_since(Instant::now())).await;
    assert!(peer.conn.on_timeout());
    peer.pace().await?;
    assert_eq!(
        peer.conn.fence_output(|tag| *tag != 3),
        OutputCutoff::AssociationRetired
    );
    turmoil::repair_oneway("server", "client");
    assert!(
        peer.conn
            .write_control_authorized(b"fresh grant", Some(4))
            .is_err()
    );
    peer.conn.prepare_output()?;
    assert!(matches!(peer.conn.output(), Output::Empty));
    Ok(())
}

// Raw quiche exercises peers outside the profile without weakening driver configuration.
async fn incompatible_client(
    case: Case,
    udp: &mut UdpSocket,
    tls: SslContextBuilder,
    remote: SocketAddr,
    trace: &Trace,
) -> turmoil::Result {
    let mut config = quiche::Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, tls)?;
    let alpn = if case == Case::WrongAlpn {
        b"unsupported".as_slice()
    } else {
        pulsebeam_agent_quic::transport::ALPN
    };
    config.set_application_protos(&[alpn])?;
    config.set_max_send_udp_payload_size(MTU);
    let mut conn = quiche::connect(
        Some(SERVER_NAME),
        &ConnectionId::from_ref(b"client-0"),
        udp.local_addr(),
        remote,
        &mut config,
    )?;
    let mut packet = [0; MTU];
    while conn.peer_error().is_none() {
        loop {
            match conn.send(&mut packet) {
                Ok((len, info)) => {
                    let wait = info.at.saturating_duration_since(Instant::now());
                    if !wait.is_zero() {
                        tokio::time::sleep(wait).await;
                    }
                    let payload = packet.get(..len).ok_or("invalid quiche send length")?;
                    submit(udp, info.from, info.to, payload);
                }
                Err(quiche::Error::Done) => break,
                Err(error) => return Err(error.into()),
            }
        }
        if conn.is_established() {
            assert_eq!(case, Case::NoDatagrams);
            return Ok(());
        }
        // The server can send an ACK before its TLS CONNECTION_CLOSE.
        let (len, info) = recv_udp(udp, &mut packet).await?;
        match conn.recv(
            packet.get_mut(..len).ok_or("invalid UDP receive length")?,
            info,
        ) {
            Ok(_) | Err(quiche::Error::Done) => (),
            Err(error) => return Err(error.into()),
        }
    }
    let error = conn.peer_error().ok_or("expected TLS alert")?;
    assert!(!error.is_app && !conn.is_established());
    trace.borrow_mut().push(Event::Handshake(
        Side::Client,
        Handshake::PeerAlert(error.error_code),
    ));
    Ok(())
}

async fn client(case: Case, credentials: Rc<Credentials>, trace: Trace) -> turmoil::Result {
    let mut udp = bind(4321).await?;
    let (verified, rx) = mpsc::channel();
    let name = if case == Case::WrongHostname {
        "other.example.test"
    } else {
        SERVER_NAME
    };
    let tls = credentials.tls(Side::Client, case, verified)?;
    let remote = SocketAddr::new(turmoil::lookup("server"), 4433);
    if matches!(case, Case::WrongAlpn | Case::NoDatagrams) {
        return incompatible_client(case, &mut udp, tls, remote, &trace).await;
    }
    let conn = ConnectionDriver::connect(
        &mut ClientConfig::new(tls)?,
        name,
        &ConnectionId::from_ref(CLIENT_CID),
        udp.local_addr(),
        remote,
    )?;
    let mut peer = Peer {
        conn,
        udp,
        side: Side::Client,
        trace,
        verified: rx,
    };
    if case == Case::LostInitial {
        // Drain the entire first flight into a partitioned link, not just its
        // first packet. The only way to resume is quiche's own timeout path.
        turmoil::partition_oneway("client", "server");
        peer.conn.prepare_output()?;
        let Output::Ready(initial) = peer.conn.output() else {
            return Err("the client produced no Initial".into());
        };
        let (id, bytes) = (initial.id, initial.payload.to_vec());
        assert_eq!(bytes.len(), 1200);
        peer.conn.settle_output(id, Submission::Blocked)?;
        peer.conn.prepare_output()?;
        let Output::Ready(retry) = peer.conn.output() else {
            return Err("blocked Initial was not retained".into());
        };
        assert_eq!((retry.id, retry.payload), (id, bytes.as_slice()));
        assert!(peer.flush().await?);
        assert!(peer.conn.settle_output(id, Submission::Submitted).is_err());
        peer.record(Event::InitialFlightLost);
        let deadline = peer.conn.quic_deadline().ok_or("missing Initial PTO")?;
        let wait = deadline.duration_since(Instant::now());
        assert!(
            wait > Duration::ZERO && wait < Duration::from_secs(5),
            "PTO: {wait:?}"
        );
        assert!(!peer.conn.on_timeout(), "PTO fired early");
        let mut packet = [0; MTU];
        assert!(
            recv_until(&mut peer.udp, &mut packet, deadline)
                .await?
                .is_none(),
            "the server replied to the lost flight"
        );
        let lateness = Instant::now()
            .checked_duration_since(deadline)
            .ok_or("PTO fired early")?;
        assert!(
            lateness <= Duration::from_millis(8),
            "PTO late by {lateness:?}"
        );
        assert!(peer.conn.on_timeout());
        peer.record(Event::PtoFired);
        turmoil::repair_oneway("client", "server");
        assert!(peer.flush().await?, "PTO produced no probe");
    }

    let handshake = peer.handshake(Ok(0)).await?;
    if case != Case::LostInitial {
        assert_ne!(
            handshake,
            Handshake::Established,
            "client accepted {case:?}"
        );
        return Ok(());
    }

    peer.assert_authenticated(&credentials.server)?;
    peer.send_control(b"before")?;
    peer.expect_control(b"after").await?;
    let mut datagram = [0; APPLICATION_DATAGRAM_BYTES];
    loop {
        match peer.conn.read_datagram(&mut []) {
            Err(quiche::Error::Done) => peer.pump().await?,
            Err(quiche::Error::BufferTooShort) => break,
            other => return Err(format!("unexpected empty DATAGRAM read: {other:?}").into()),
        }
    }
    match peer.conn.read_datagram(&mut datagram) {
        Ok(len) => assert_eq!(datagram.get(..len), Some(DATAGRAM)),
        Err(error) => return Err(format!("DATAGRAM receive: {error:?}").into()),
    }
    peer.record(Event::QueuedOutputReceived);
    peer.send_control(b"finish")?;
    peer.expect_control(b"ok").await?;
    peer.record(Event::RoundTripAfterMove);
    peer.send_control(b"fence")?;
    loop {
        match peer.conn.read_datagram(&mut datagram) {
            Ok(len) => {
                assert_eq!(datagram.get(..len), Some(b"fresh".as_slice()));
                break;
            }
            Err(quiche::Error::Done) => peer.pump().await?,
            Err(error) => return Err(error.into()),
        }
    }
    assert_eq!(
        peer.conn.read_datagram(&mut datagram),
        Err(quiche::Error::Done)
    );
    peer.send_control(b"fresh-ack")?;
    peer.flush().await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut packet = [0; MTU];
    let deadline = Instant::now()
        .checked_add(TICK)
        .ok_or("invalid cutoff receive deadline")?;
    while let Some((len, info)) = recv_until(&mut peer.udp, &mut packet, deadline).await? {
        let received = peer.recv(
            packet.get_mut(..len).ok_or("invalid UDP receive length")?,
            info,
        );
        peer.check_recv(received);
    }
    assert_eq!(
        peer.conn.read_control(&mut datagram),
        Err(quiche::Error::Done)
    );
    Ok(())
}

fn run(case: Case, credentials: &Rc<Credentials>) -> Result<Vec<Event>> {
    let _clocks = SimClocksGuard::init();
    let mut sim = turmoil::Builder::new()
        .rng_seed(307)
        .simulation_duration(Duration::from_secs(8))
        .tick_duration(TICK)
        .min_message_latency(TICK)
        .max_message_latency(TICK)
        .build();
    let trace = Trace::default();
    // Wait for both endpoints, so a negative case also sees the peer's close.
    sim.client("server", server(case, credentials.clone(), trace.clone()));
    sim.client("client", client(case, credentials.clone(), trace.clone()));
    sim.run()
        .map_err(|error| format!("{case:?}: {error}; {:?}", trace.borrow()))?;
    drop(sim);
    Ok(Rc::try_unwrap(trace)
        .map_err(|_| "live QUIC trace owner")?
        .into_inner())
}

#[test]
fn lost_initial_pto_and_live_send_preserve_authenticated_connection() -> Result {
    use Event::*;
    use Side::{Client, Server};

    let credentials = Rc::new(Credentials::generate()?);
    // Cache the event transcript, never the wire image: TLS and quiche use
    // real cryptographic randomness even at a fixed Turmoil seed.
    let transcript = run(Case::LostInitial, &credentials)?;
    assert_eq!(
        transcript,
        [
            InitialFlightLost,
            PtoFired,
            FirstInitialReceived,
            Verified(Client, Ok(())),
            Handshake(Client, self::Handshake::Established),
            Verified(Server, Ok(())),
            Handshake(Server, self::Handshake::Established),
            StreamBeforeMove,
            ConnectionMoved,
            QueuedOutputReceived,
            RoundTripAfterMove,
        ]
    );
    assert_eq!(run(Case::LostInitial, &credentials)?, transcript);
    Ok(())
}

#[test]
fn authenticated_peer_without_datagrams_has_no_datagram_capacity() -> Result {
    let credentials = Rc::new(Credentials::generate()?);
    run(Case::NoDatagrams, &credentials)?;
    Ok(())
}

#[test]
fn tls_rejects_wrong_hostname_issuer_date_and_alpn() -> Result {
    use self::Handshake::{LocalAlert, PeerAlert};
    use Event::*;
    use Side::{Client, Server};

    // RFC 9001: QUIC CRYPTO_ERROR = 0x100 + the TLS alert number.
    const BAD_CERTIFICATE: u64 = 0x100 + 42;
    const CERTIFICATE_EXPIRED: u64 = 0x100 + 45;
    const UNKNOWN_CA: u64 = 0x100 + 48;
    const NO_APPLICATION_PROTOCOL: u64 = 0x100 + 120;
    let credentials = Rc::new(Credentials::generate()?);
    for (case, verification, alert) in [
        (
            Case::WrongHostname,
            X509VerifyError::HOSTNAME_MISMATCH,
            BAD_CERTIFICATE,
        ),
        (
            Case::WrongIssuer,
            X509VerifyError::UNABLE_TO_GET_ISSUER_CERT_LOCALLY,
            UNKNOWN_CA,
        ),
        (
            Case::Expired,
            X509VerifyError::CERT_HAS_EXPIRED,
            CERTIFICATE_EXPIRED,
        ),
    ] {
        assert_eq!(
            run(case, &credentials)?,
            [
                FirstInitialReceived,
                Verified(Client, Err(verification)),
                Handshake(Client, LocalAlert(alert)),
                Handshake(Server, PeerAlert(alert)),
            ],
            "{case:?}"
        );
    }
    assert_eq!(
        run(Case::WrongAlpn, &credentials)?,
        [
            FirstInitialReceived,
            Handshake(Server, LocalAlert(NO_APPLICATION_PROTOCOL)),
            Handshake(Client, PeerAlert(NO_APPLICATION_PROTOCOL)),
        ]
    );
    Ok(())
}
