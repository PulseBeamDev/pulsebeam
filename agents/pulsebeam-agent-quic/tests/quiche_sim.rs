//! Stock quiche and BoringSSL, driven by the simulator's UDP and clock adapters.

use std::{
    cell::RefCell,
    io,
    net::SocketAddr,
    rc::Rc,
    sync::mpsc::{self, Receiver, Sender},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use boring::{
    pkey::{PKey, Private},
    ssl::{SslContextBuilder, SslMethod, SslOptions, SslSessionCacheMode},
    x509::{X509, X509VerifyError},
};
use pulsebeam_udp::{BindOptions, SendDatagram, UdpSocket};
use quiche::{Config, Connection, ConnectionId, RecvInfo};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose, date_time_ymd,
};

use crate::sim_clock::{SimClocksGuard, unix_time};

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

const ALPN: &[u8] = b"pulsebeam-rt-v1";
const SERVER_NAME: &str = "server.example.test";
const SERVER_CID: &[u8] = b"server-0";
const SERVER_ALIAS: &[u8] = b"server-1";
const MTU: usize = 1200;
const TICK: Duration = Duration::from_millis(1);
const IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const DATAGRAM: &[u8] = b"queued datagram";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    LostInitial,
    WrongHostname,
    WrongIssuer,
    Expired,
    WrongAlpn,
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

    fn config(&self, side: Side, case: Case, verified: Sender<Verification>) -> Result<Config> {
        let mut tls = SslContextBuilder::new(SslMethod::tls())?;
        tls.set_options(SslOptions::NO_TICKET);
        tls.set_session_cache_mode(SslSessionCacheMode::OFF);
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

        let mut config = Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, tls)?;
        config.verify_peer(true);
        let alpn = if side == Side::Client && case == Case::WrongAlpn {
            &b"unsupported"[..]
        } else {
            ALPN
        };
        config.set_application_protos(&[alpn])?;
        config.set_max_idle_timeout(IDLE_TIMEOUT.as_millis().try_into()?);
        config.set_max_recv_udp_payload_size(MTU);
        config.set_max_send_udp_payload_size(MTU);
        config.set_initial_max_data(16_384);
        config.set_initial_max_streams_bidi(4);
        config.set_initial_max_stream_data_bidi_local(4096);
        config.set_initial_max_stream_data_bidi_remote(4096);
        config.set_active_connection_id_limit(4);
        config.set_disable_active_migration(true);
        config.enable_dgram(true, 8, 8);
        Ok(config)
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

struct Peer {
    conn: Connection,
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
        let mut packet = [0; MTU];
        let mut sent = false;
        loop {
            match self.conn.send(&mut packet) {
                Ok((len, info)) => {
                    assert_eq!(info.from, self.udp.local_addr());
                    let wait = info.at.saturating_duration_since(Instant::now());
                    if !wait.is_zero() {
                        tokio::time::sleep(wait).await;
                    }
                    let report = self.udp.try_send_batch(&[SendDatagram {
                        destination: info.to,
                        payload: packet.get(..len).ok_or("invalid quiche send length")?,
                        gso_segment_size: None,
                    }]);
                    assert_eq!(report.accepted, 1, "UDP send: {report:?}");
                    assert!(report.stop.is_none(), "UDP send: {report:?}");
                    sent = true;
                }
                Err(quiche::Error::Done) => return Ok(sent),
                Err(error) => return Err(format!("{:?}: QUIC send: {error:?}", self.side).into()),
            }
        }
    }

    fn recv(&mut self, packet: &mut [u8], info: RecvInfo) -> quiche::Result<usize> {
        let result = self.conn.recv(packet, info);
        for (accepted, verified) in self.verified.try_iter() {
            assert_eq!(accepted, verified.is_ok());
            self.record(Event::Verified(self.side, verified));
        }
        result
    }

    async fn step(&mut self) -> Result<quiche::Result<usize>> {
        let deadline = self
            .conn
            .timeout_instant()
            .ok_or("missing active QUIC deadline")?;
        let mut packet = [0; MTU];
        Ok(
            match recv_until(&mut self.udp, &mut packet, deadline).await? {
                Some((len, info)) => self.recv(
                    packet.get_mut(..len).ok_or("invalid UDP receive length")?,
                    info,
                ),
                None => {
                    self.conn.on_timeout();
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
        assert!(!self.conn.is_in_early_data());
        assert_eq!(self.conn.peer_cert(), Some(peer.leaf.to_der()?.as_slice()));
        assert_eq!(self.conn.application_proto(), ALPN);
        Ok(())
    }

    fn send_stream(&mut self, id: u64, msg: &[u8]) -> Result {
        assert_eq!(self.conn.stream_send(id, msg, true)?, msg.len());
        Ok(())
    }

    async fn expect_stream(&mut self, id: u64, expected: &[u8]) -> Result {
        let mut buf = [0; 64];
        let mut filled = 0usize;
        loop {
            let tail = buf.get_mut(filled..).ok_or("invalid stream offset")?;
            match self.conn.stream_recv(id, tail) {
                Ok((read, fin)) => {
                    filled = filled.checked_add(read).ok_or("invalid stream length")?;
                    if fin {
                        assert_eq!(buf.get(..filled), Some(expected));
                        return Ok(());
                    }
                    assert!(filled <= expected.len(), "extra stream data on {id}");
                }
                Err(quiche::Error::Done | quiche::Error::InvalidStreamState(_)) => {
                    self.pump().await?;
                }
                Err(error) => return Err(format!("stream {id}: {error:?}").into()),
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
    let conn = quiche::accept(
        &ConnectionId::from_ref(SERVER_CID),
        None,
        info.to,
        info.from,
        &mut credentials.config(Side::Server, case, verified)?,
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
    if case != Case::LostInitial {
        assert_ne!(
            handshake,
            Handshake::Established,
            "server accepted {case:?}"
        );
        return Ok(());
    }

    peer.assert_authenticated(&credentials.client)?;
    peer.expect_stream(0, b"before").await?;
    peer.record(Event::StreamBeforeMove);
    peer.conn
        .new_scid(&ConnectionId::from_ref(SERVER_ALIAS), 0x9171, false)?;
    let sent = peer.conn.stats().sent;
    peer.send_stream(0, b"after")?;
    peer.conn.dgram_send(DATAGRAM)?;
    // Move the live connection, not its UDP socket or Tokio runtime. No QUIC
    // timers or I/O run on the other thread, and neither queued frame was sent.
    let conn = peer.conn;
    peer.conn = std::thread::spawn(move || {
        assert_eq!(conn.source_id().as_ref(), SERVER_CID);
        assert!(conn.source_ids().any(|cid| cid.as_ref() == SERVER_ALIAS));
        assert_eq!(conn.stats().sent, sent);
        assert_eq!(conn.dgram_send_queue_len(), 1);
        conn
    })
    .join()
    .map_err(|_| "live connection thread failed")?;
    peer.record(Event::ConnectionMoved);

    peer.expect_stream(4, b"finish").await?;
    peer.send_stream(4, b"ok")?;
    peer.flush().await?;
    Ok(())
}

async fn client(case: Case, credentials: Rc<Credentials>, trace: Trace) -> turmoil::Result {
    let udp = bind(4321).await?;
    let (verified, rx) = mpsc::channel();
    let name = if case == Case::WrongHostname {
        "other.example.test"
    } else {
        SERVER_NAME
    };
    let conn = quiche::connect(
        Some(name),
        &ConnectionId::from_ref(b"client-0"),
        udp.local_addr(),
        SocketAddr::new(turmoil::lookup("server"), 4433),
        &mut credentials.config(Side::Client, case, verified)?,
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
        assert!(peer.flush().await?, "the client produced no Initial flight");
        peer.record(Event::InitialFlightLost);
        let deadline = peer.conn.timeout_instant().ok_or("missing Initial PTO")?;
        let wait = deadline.duration_since(Instant::now());
        assert!(
            wait > Duration::ZERO && wait < IDLE_TIMEOUT,
            "PTO: {wait:?}"
        );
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
        peer.conn.on_timeout();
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
    peer.send_stream(0, b"before")?;
    peer.expect_stream(0, b"after").await?;
    let mut datagram = [0; 64];
    loop {
        match peer.conn.dgram_recv(&mut datagram) {
            Ok(len) => {
                assert_eq!(datagram.get(..len), Some(DATAGRAM));
                break;
            }
            Err(quiche::Error::Done) => peer.pump().await?,
            Err(error) => return Err(format!("DATAGRAM receive: {error:?}").into()),
        }
    }
    peer.record(Event::QueuedOutputReceived);
    peer.send_stream(4, b"finish")?;
    peer.expect_stream(4, b"ok").await?;
    peer.record(Event::RoundTripAfterMove);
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
