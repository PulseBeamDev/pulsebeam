//! One provisioned Fabric adjacency. Ownership traffic is not multiplexed here.

mod lifecycle;
pub(super) use lifecycle::Renew;

#[cfg(any(test, feature = "sim"))]
pub mod fixture;
#[cfg(all(test, not(feature = "sim")))]
mod tests;

use super::super::pinned_tls::PinnedLeaf;
use super::{Alive, Body, Budget, Hello, Inbound, MAX_BODY, NonZeroU16, NonZeroU64, encode};
use anyhow::{Context, Result, ensure};
use pulsebeam_runtime::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, split},
    net::tcp::TcpStream,
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    time::{Duration, Instant, timeout_at},
};
use pulsebeam_transport::dtls_srtp::wan::{
    Limits,
    fabric::{Association, Reporting, Role as MediaRole},
};
use rustls::{
    ClientConfig, RootCertStore, ServerConfig,
    client::{Resumption, WebPkiServerVerifier},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime},
    server::{
        WebPkiClientVerifier,
        danger::{ClientCertVerified, ClientCertVerifier},
    },
};
use std::net::SocketAddr;
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};
use zeroize::Zeroizing;

#[derive(Clone, Copy)]
pub struct Router {
    pub id: NonZeroU64,
    pub udp_port: NonZeroU16,
}

#[derive(Clone, Copy)]
pub struct Policy {
    pub local: Router,
    pub peer: Router,
    pub remote: SocketAddr,
    pub ceiling: Budget,
    pub setup: Duration,
    pub idle: Duration,
    pub silence: Duration,
}

pub struct Identity {
    pub chain: Vec<CertificateDer<'static>>,
    pub key: PrivateKeyDer<'static>,
    pub roots: RootCertStore,
    pub peer_leaf: CertificateDer<'static>,
}

enum Role {
    Dial(TlsConnector, ServerName<'static>),
    Listen(TlsAcceptor),
}

#[allow(
    clippy::disallowed_types,
    reason = "rustls shares the immutable WebPKI verifier between control handshakes"
)]
#[derive(Debug)]
struct ClientPin {
    verifier: std::sync::Arc<dyn ClientCertVerifier>,
    leaf: CertificateDer<'static>,
}

impl ClientCertVerifier for ClientPin {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        self.verifier.root_hint_subjects()
    }
    fn verify_client_cert(
        &self,
        leaf: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        if leaf != &self.leaf {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ));
        }
        self.verifier.verify_client_cert(leaf, chain, now)
    }
    fn verify_tls12_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.verifier.verify_tls12_signature(msg, cert, sig)
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.verifier.verify_tls13_signature(msg, cert, sig)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.verifier.supported_verify_schemes()
    }
}

pub struct Neighbor {
    policy: Policy,
    not_after: std::time::SystemTime,
    role: Role,
    #[allow(
        clippy::disallowed_types,
        reason = "one permit per adjacency shared only with its provisional or active session"
    )]
    slot: std::sync::Arc<Semaphore>,
}

impl Neighbor {
    #[allow(
        clippy::disallowed_types,
        reason = "rustls requires shared configuration and the control session owns one adjacency permit"
    )]
    pub fn new(policy: Policy, identity: Identity, peer_name: ServerName<'static>) -> Result<Self> {
        use std::sync::Arc;
        ensure!(policy.local.id != policy.peer.id, "self adjacency");
        ensure!(
            !policy.setup.is_zero() && !policy.idle.is_zero() && policy.idle < policy.silence,
            "invalid Fabric deadlines"
        );
        ensure!(
            policy.remote.port() != 0 && !policy.remote.ip().is_unspecified(),
            "invalid peer address"
        );
        ensure!(!identity.peer_leaf.is_empty(), "missing peer identity");
        let not_after = lifecycle::not_after(&identity.chain)?.min(lifecycle::not_after(
            std::slice::from_ref(&identity.peer_leaf),
        )?);
        lifecycle::expiry(not_after)?;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let roots = Arc::new(identity.roots);
        let versions = &[&rustls::version::TLS13];
        let role = if policy.local.id < policy.peer.id {
            let webpki =
                WebPkiServerVerifier::builder_with_provider(roots, provider.clone()).build()?;
            let mut config = ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(versions)?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(PinnedLeaf {
                    webpki,
                    expected_leaf: identity.peer_leaf.as_ref().into(),
                }))
                .with_client_auth_cert(identity.chain, identity.key)?;
            config.resumption = Resumption::disabled();
            config.enable_early_data = false;
            Role::Dial(TlsConnector::from(Arc::new(config)), peer_name)
        } else {
            let verifier =
                WebPkiClientVerifier::builder_with_provider(roots, provider.clone()).build()?;
            let mut config = ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(versions)?
                .with_client_cert_verifier(Arc::new(ClientPin {
                    verifier,
                    leaf: identity.peer_leaf,
                }))
                .with_single_cert(identity.chain, identity.key)?;
            config.send_tls13_tickets = 0;
            config.max_early_data_size = 0;
            config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
            Role::Listen(TlsAcceptor::from(Arc::new(config)))
        };
        Ok(Self {
            role,
            policy,
            not_after,
            slot: Arc::new(Semaphore::new(1)),
        })
    }

    pub(super) fn policy(&self) -> Policy {
        self.policy
    }

    async fn dial(&self, local: std::net::IpAddr) -> Result<Session> {
        let Role::Dial(connector, name) = &self.role else {
            anyhow::bail!("higher router cannot dial")
        };
        self.establish(Instant::now(), async {
            let tcp = pulsebeam_runtime::net::tcp::connect_from(local, self.policy.remote).await?;
            tcp.set_nodelay(true)?;
            Ok(connector.connect(name.clone(), tcp).await?.into())
        })
        .await
    }

    async fn accept(&self, tcp: TcpStream, accepted_at: Instant) -> Result<Session> {
        let Role::Listen(acceptor) = &self.role else {
            anyhow::bail!("lower router cannot accept")
        };
        ensure!(
            tcp.peer_addr()?.ip() == self.policy.remote.ip(),
            "unprovisioned control peer"
        );
        self.establish(accepted_at, async {
            tcp.set_nodelay(true)?;
            Ok(acceptor.accept(tcp).await?.into())
        })
        .await
    }

    async fn establish(
        &self,
        start: Instant,
        connect: impl Future<Output = Result<TlsStream<TcpStream>>>,
    ) -> Result<Session> {
        let slot = self
            .slot
            .clone()
            .try_acquire_owned()
            .context("duplicate neighbor session")?;
        let policy = self.policy;
        let deadline = start
            .checked_add(policy.setup)
            .context("setup deadline overflow")?;
        lifecycle::before(deadline, "Fabric setup expired")?;
        let (stream, inbound) = exchange(policy, deadline, connect).await?;
        let peer = stream
            .get_ref()
            .1
            .peer_certificates()
            .context("missing peer chain")?;
        let expires = lifecycle::expiry(self.not_after.min(lifecycle::not_after(peer)?))?;
        let activated = Instant::now();
        lifecycle::before(deadline, "Fabric setup expired")?;
        Ok(Session {
            stream,
            inbound,
            policy,
            activated,
            expires,
            exported: false,
            _slot: slot,
        })
    }
}

// The deadline starts before TCP/TLS and is not renewed by either Hello.
async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    policy: Policy,
    deadline: Instant,
    connect: impl Future<Output = Result<S>>,
) -> Result<(S, Inbound)> {
    timeout_at(deadline, async {
        let (mut reader, mut writer) = split(connect.await?);
        let hello = Body::Hello(Hello {
            version: 0,
            node: policy.local.id.get(),
            udp_port: policy.local.udp_port.get().into(),
            receive_limit: u32::try_from(policy.ceiling.bytes())?,
        });
        let mut inbound = Inbound::new(policy.peer.id, policy.peer.udp_port, policy.ceiling);
        pulsebeam_runtime::try_join!(
            write_frame(&mut writer, hello),
            read_frame(&mut reader, &mut inbound)
        )?;
        Ok((reader.unsplit(writer), inbound))
    })
    .await
    .map_err(|_| lifecycle::timeout("Fabric setup expired"))?
}

pub struct Session {
    stream: TlsStream<TcpStream>,
    inbound: Inbound,
    policy: Policy,
    activated: Instant,
    pub(super) expires: Instant,
    exported: bool,
    _slot: OwnedSemaphorePermit,
}

async fn write_frame(stream: &mut (impl AsyncWrite + Unpin), body: Body) -> Result<()> {
    let frame = encode(body).map_err(|e| anyhow::anyhow!("invalid outbound record: {e:?}"))?;
    stream.write_all(&frame).await?;
    stream.flush().await?;
    #[cfg(feature = "sim")]
    crate::sim_metrics::record_fabric_control(frame.len());
    Ok(())
}

async fn read_frame(stream: &mut (impl AsyncRead + Unpin), inbound: &mut Inbound) -> Result<Body> {
    let len = usize::try_from(stream.read_u32().await?)?;
    ensure!((1..=MAX_BODY).contains(&len), "invalid frame length");
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    super::decode_body(&bytes)
        .and_then(|body| inbound.accept(body))
        .map_err(|e| anyhow::anyhow!("invalid incoming record: {e:?}"))
}

fn exporter_context(client: Router, server: Router) -> [u8; 24] {
    let mut bytes = [0u8; 24];
    bytes[2..10].copy_from_slice(&client.id.get().to_be_bytes());
    bytes[10..18].copy_from_slice(&server.id.get().to_be_bytes());
    bytes[18..20].copy_from_slice(&client.udp_port.get().to_be_bytes());
    bytes[20..22].copy_from_slice(&server.udp_port.get().to_be_bytes());
    bytes[22..24].copy_from_slice(&7u16.to_be_bytes());
    bytes
}

impl Session {
    /// Export into the association owner's buffer exactly once, in TLS role order.
    fn export_srtp(&mut self, output: &mut [u8; 56]) -> Result<()> {
        ensure!(Instant::now() < self.expires, "Fabric credential expired");
        ensure!(
            !self.exported && Instant::now().duration_since(self.activated) < self.policy.silence,
            "association unavailable"
        );
        const LABEL: &[u8] = b"EXPERIMENTAL-pulsebeam-fabric-srtp-v0";
        let Policy { local, peer, .. } = self.policy;
        match &self.stream {
            TlsStream::Client(stream) => stream.get_ref().1.export_keying_material(
                output,
                LABEL,
                Some(&exporter_context(local, peer)),
            )?,
            TlsStream::Server(stream) => stream.get_ref().1.export_keying_material(
                output,
                LABEL,
                Some(&exporter_context(peer, local)),
            )?,
        };
        self.exported = true;
        Ok(())
    }

    pub(super) fn policy(&self) -> Policy {
        self.policy
    }

    pub(super) fn association(
        &mut self,
        active: usize,
        epoch: usize,
        reporting: Reporting,
    ) -> Result<Association> {
        let mut material = Zeroizing::new([0; 56]);
        self.export_srtp(&mut material)?;
        let role = match self.stream {
            TlsStream::Client(_) => MediaRole::Client,
            TlsStream::Server(_) => MediaRole::Server,
        };
        let limits = Limits {
            packet_budget: self.policy.ceiling,
            active_bindings: active,
            epoch_bindings: epoch,
        };
        Association::new(
            &material,
            role,
            self.remote_udp(),
            limits,
            self.activated.into_std(),
            reporting,
        )
        .map_err(|error| anyhow::anyhow!("Fabric media setup: {error:?}"))
    }

    /// The UDP owner borrows the only association. Control failure cancels
    /// the owner, including pending writes, before another epoch can start.
    pub async fn run_protected(
        mut self,
        active_ssrcs: usize,
        epoch_ssrcs: usize,
        reporting: Reporting,
        output: mpsc::Receiver<Body>,
        apply: impl FnMut(Body) -> Result<()>,
        media: impl AsyncFnOnce(&mut Association) -> Result<()>,
    ) -> Result<()> {
        let mut association = self.association(active_ssrcs, epoch_ssrcs, reporting)?;
        pulsebeam_runtime::select! {
            biased;
            result = self.run(output, apply) => result,
            result = media(&mut association) => result,
        }
    }

    pub fn remote_udp(&self) -> SocketAddr {
        SocketAddr::new(self.policy.remote.ip(), self.policy.peer.udp_port.get())
    }

    /// The consumer must synchronously validate ordered state or reject it.
    pub(super) async fn run(
        &mut self,
        output: mpsc::Receiver<Body>,
        apply: impl FnMut(Body) -> Result<()>,
    ) -> Result<()> {
        ensure!(Instant::now() < self.expires, "Fabric credential expired");
        pulsebeam_runtime::select! {
            biased;
            _ = pulsebeam_runtime::time::sleep_until(self.expires) =>
                anyhow::bail!("Fabric credential expired"),
            result = control(
                &mut self.stream, self.policy, self.activated, &mut self.inbound, output, apply,
            ) => result,
        }
    }
}

async fn control(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    policy: Policy,
    activated: Instant,
    inbound: &mut Inbound,
    mut output: mpsc::Receiver<Body>,
    mut apply: impl FnMut(Body) -> Result<()>,
) -> Result<()> {
    let (mut reader, mut writer) = split(stream);
    let receive = async {
        let mut last = activated;
        loop {
            let due = last
                .checked_add(policy.silence)
                .context("silence deadline overflow")?;
            let record = timeout_at(due, read_frame(&mut reader, inbound))
                .await
                .map_err(|_| lifecycle::timeout("control silence"))??;
            let now = Instant::now();
            lifecycle::before(due, "control silence")?;
            if !matches!(record, Body::Alive(_)) {
                apply(record)?;
            }
            last = now;
        }
    };
    let send = async {
        let mut last = activated;
        loop {
            let due = last
                .checked_add(policy.idle)
                .context("idle deadline overflow")?;
            let frame = match timeout_at(due, output.recv()).await {
                Ok(Some(Body::Hello(_) | Body::Alive(_))) => {
                    anyhow::bail!("reserved session record")
                }
                Ok(Some(body)) => body,
                Ok(None) => return Ok(()),
                Err(_) => Body::Alive(Alive {}),
            };
            write_frame(&mut writer, frame).await?;
            last = Instant::now();
        }
    };
    pulsebeam_runtime::select! { result = receive => result, result = send => result }
}
