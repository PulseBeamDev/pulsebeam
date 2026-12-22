//! Dedicated IPv6 gRPC carrier for neighbor control frames. Fabric media does
//! not use this listener or its stream lifecycle.

use super::admission::BootSession;

mod boot;
use super::pinned_tls;

use std::{
    net::SocketAddrV6,
    num::{NonZeroU64, NonZeroUsize},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use pulsebeam_core::identity::NodeId;

use pulsebeam_link::{LinkTime, PeerControl, StreamControl};
use pulsebeam_runtime::{
    net::tcp,
    sync::{CancellationToken, Semaphore, mpsc},
    task,
    time::Instant,
};
use tokio_stream::{
    Stream, StreamExt,
    wrappers::{ReceiverStream, TcpListenerStream},
};
use tonic::{
    Request, Response, Status, Streaming,
    metadata::{Ascii, MetadataMap, MetadataValue},
    transport,
};

use super::config::read_identity_file;
use super::{OwnershipTls, REGIONAL_FRAME_BYTES, declarations::Role};
#[cfg(not(all(test, feature = "cluster-tests")))]
use super::{RegionTree, RegionalControlConfig};

#[allow(
    clippy::disallowed_types,
    reason = "generated tonic RPC body and service ownership; not service media state"
)]
mod wire {
    tonic::include_proto!("pulsebeam.cluster.v1");
}

use wire::{
    ControlFrame,
    neighbor_control_client::NeighborControlClient,
    neighbor_control_server::{NeighborControl, NeighborControlServer},
};

// Protobuf adds a single field tag and a length varint. The exact payload
// bound is checked again at the lane, before allocating mailbox space.
const MAX_MESSAGE_BYTES: usize = REGIONAL_FRAME_BYTES + 6;
const FRAME_LIMIT: NonZeroUsize = const { NonZeroUsize::new(REGIONAL_FRAME_BYTES).unwrap() };
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

const ORIGIN: &str = "pulsebeam-origin";
const TARGET: &str = "pulsebeam-target";
const BOOT: &str = "pulsebeam-boot-v2-bin";

type Generation = (NodeId, NonZeroU64);

#[derive(Clone)]
struct Binding {
    local: MetadataValue<Ascii>,
    peer: MetadataValue<Ascii>,
}

impl Binding {
    fn new(
        region: &str,
        local: (Generation, Role),
        peer: (Generation, Role),
    ) -> anyhow::Result<Self> {
        Self::with_regions((region, region), None, local, peer)
    }

    fn with_regions(
        regions: (&str, &str),
        tree: Option<&[u8; 32]>,
        local: (Generation, Role),
        peer: (Generation, Role),
    ) -> anyhow::Result<Self> {
        let tree = tree.map(|hash| URL_SAFE_NO_PAD.encode(hash));
        let encode = |region: &str, ((node, generation), role): (Generation, Role)| {
            let role = role.wire_name();
            match &tree {
                Some(tree) => format!("{tree}/{region}/{role}/{node}/{generation}"),
                None => format!("{region}/{role}/{node}/{generation}"),
            }
            .parse()
        };
        Ok(Self {
            local: encode(regions.0, local)?,
            peer: encode(regions.1, peer)?,
        })
    }

    fn matches(&self, metadata: &MetadataMap) -> bool {
        metadata.get_bin(BOOT).is_none()
            && metadata.get(ORIGIN) == Some(&self.peer)
            && metadata.get(TARGET) == Some(&self.local)
    }

    fn write(&self, metadata: &mut MetadataMap) {
        metadata.insert(ORIGIN, self.local.clone());
        metadata.insert(TARGET, self.peer.clone());
    }
}

#[derive(Clone, Copy)]
struct BootMode {
    scope: boot::Scope,
    local: boot::Boot,
}

#[derive(Clone)]
enum Handshake {
    Exact(Binding),
    Boot(BootMode),
}

#[derive(Clone)]
pub(crate) enum Sessions {
    Exact(mpsc::Sender<PeerControl>),
    Boot(mpsc::Sender<BootSession>),
}

enum SessionSlot {
    Exact(mpsc::OwnedPermit<PeerControl>),
    Boot(mpsc::OwnedPermit<BootSession>),
}

impl Sessions {
    async fn closed(&self) {
        match self {
            Self::Exact(sessions) => sessions.closed().await,
            Self::Boot(sessions) => sessions.closed().await,
        }
    }

    fn reserve(&self) -> Result<SessionSlot, Status> {
        let unavailable = || Status::unavailable("controller cannot accept a stream");
        match self {
            Self::Exact(sessions) => sessions
                .clone()
                .try_reserve_owned()
                .map(SessionSlot::Exact)
                .map_err(|_| unavailable()),
            Self::Boot(sessions) => sessions
                .clone()
                .try_reserve_owned()
                .map(SessionSlot::Boot)
                .map_err(|_| unavailable()),
        }
    }
}

impl SessionSlot {
    fn publish(self, binding: Option<boot::Binding>) -> Result<StreamControl, Status> {
        let (control, stream) = StreamControl::new_authenticated(FRAME_LIMIT);
        match (self, binding) {
            (Self::Exact(slot), None) => {
                slot.send(control);
            }
            (Self::Boot(slot), Some(binding)) => {
                slot.send(BootSession {
                    peer: binding.peer,
                    boot_id: binding.boot_id,
                    #[cfg(all(test, not(feature = "sim")))]
                    session: binding.session,
                    control,
                });
            }
            _ => {
                return Err(Status::failed_precondition(
                    "controller and stream admission modes differ",
                ));
            }
        }
        Ok(stream)
    }
}

fn boot_challenge() -> Result<[u8; 16], Status> {
    let mut nonce = [0; 16];
    rustls::crypto::aws_lc_rs::default_provider()
        .secure_random
        .fill(&mut nonce)
        .map_err(|_| Status::internal("cannot create regional boot challenge"))?;
    Ok(nonce)
}

fn reject_boot() -> Status {
    Status::failed_precondition("regional boot transcript did not match")
}

fn boot_metadata(metadata: &MetadataMap) -> Result<[u8; boot::FRAME_BYTES], Status> {
    if metadata.get(ORIGIN).is_some() || metadata.get(TARGET).is_some() {
        return Err(Status::failed_precondition(
            "mixed regional admission modes",
        ));
    }
    let invalid = |_| Status::invalid_argument("invalid regional boot negotiation");
    let bytes = metadata
        .get_bin(BOOT)
        .ok_or_else(|| Status::failed_precondition("regional boot negotiation is required"))?
        .to_bytes()
        .map_err(invalid)?;
    bytes
        .as_ref()
        .try_into()
        .map_err(|_| Status::invalid_argument("invalid regional boot negotiation"))
}

#[cfg(not(all(test, feature = "cluster-tests")))]
pub(crate) enum Adjacency {
    Listen {
        listener: Box<NeighborListener>,
        peer_certificate: Box<[u8]>,
    },
    Dial(Box<NeighborDialer>),
}

/// Captured on the provisioning worker. Activation must not reopen key paths.
pub struct OwnershipChannel {
    pub(crate) config: OwnershipTls,
    identity: transport::Identity,
    ca_pem: Vec<u8>,
    peer_leaf: Box<[u8]>,
}

impl OwnershipChannel {
    pub(crate) fn load(config: OwnershipTls) -> anyhow::Result<Self> {
        use anyhow::{Context, ensure};
        use rustls::{
            RootCertStore,
            pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
            server::ParsedCertificate,
            sign::CertifiedKey,
        };
        let certificate = read_identity_file(&config.certificate_pem)?;
        let private_key = zeroize::Zeroizing::new(read_identity_file(&config.private_key_pem)?);
        let chain = CertificateDer::pem_slice_iter(&certificate).collect::<Result<Vec<_>, _>>()?;
        let mut keys = PrivateKeyDer::pem_slice_iter(&private_key);
        let key = keys.next().context("missing ownership private key")??;
        ensure!(keys.next().is_none(), "multiple ownership private keys");
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let local = CertifiedKey::from_der(chain, key, &provider)?;
        local.keys_match()?;
        let ca_pem = read_identity_file(&config.peer_ca_pem)?;
        let mut roots = RootCertStore::empty();
        for ca in CertificateDer::pem_slice_iter(&ca_pem) {
            roots.add(ca?)?;
        }
        ensure!(!roots.is_empty(), "missing ownership trust roots");
        let peer_leaf = read_identity_file(&config.peer_certificate_der)?.into_boxed_slice();
        let peer = CertificateDer::from(peer_leaf.as_ref());
        ensure!(
            local.cert.first() != Some(&peer),
            "ownership peer uses local identity"
        );
        let name = ServerName::try_from(config.peer_name.as_str())?;
        rustls::client::verify_server_name(&ParsedCertificate::try_from(&peer)?, &name)?;
        let identity = transport::Identity::from_pem(certificate, private_key.as_slice());
        Ok(Self {
            config,
            identity,
            ca_pem,
            peer_leaf,
        })
    }

    #[cfg(not(all(test, feature = "cluster-tests")))]
    async fn prepare(config: OwnershipTls) -> anyhow::Result<Self> {
        task::spawn_blocking(move || Self::load(config)).await?
    }
}

#[cfg(not(all(test, feature = "cluster-tests")))]
impl Adjacency {
    pub(crate) async fn open(
        config: RegionalControlConfig,
        local: Generation,
        peer: Generation,
        tree: Option<&RegionTree>,
    ) -> anyhow::Result<Self> {
        let initiator = local.0 < peer.0;
        let identities = ((local, config.role), (peer, config.peer_role));
        let binding = if let Some(tree) = tree {
            let scope = config.scoped(tree, local, peer)?;
            Binding::with_regions(
                (scope.local_region, scope.peer_region),
                Some(tree.fingerprint()),
                identities.0,
                identities.1,
            )?
        } else {
            Binding::new(&config.region, identities.0, identities.1)?
        };
        Self::open_pinned(
            OwnershipChannel::prepare(config.tls).await?,
            initiator,
            Handshake::Exact(binding),
        )
        .await
    }

    pub(crate) async fn open_ownership(
        config: OwnershipChannel,
        peer: &super::ReceiptPeer,
        enrolled: Option<&super::admission::LocalBoot>,
    ) -> anyhow::Result<Self> {
        use sha3::{Digest, Sha3_256};
        let mut owners = [
            (peer.local.0, peer.receipt_key.public_key()),
            (peer.remote.0, peer.peer_receipt_key),
        ];
        owners.sort_unstable_by_key(|(id, _)| *id);
        let mut scope = Sha3_256::new();
        scope.update(b"pulsebeam-ownership-pair\0");
        scope.update(peer.authority_epoch);
        for (node, key) in owners {
            scope.update(node.as_bytes());
            scope.update(key.as_bytes());
        }
        let roster = scope.finalize().into();
        if let Some(local) = enrolled {
            return Self::open_enrolled(
                config,
                local.member,
                peer.remote.0,
                peer.authority_epoch,
                local.boot_id,
                roster,
            )
            .await;
        }
        let realm = URL_SAFE_NO_PAD.encode(roster);
        let encode =
            |(node, generation): Generation| format!("{realm}/{node}/{generation}").parse();
        let binding = Binding {
            local: encode(peer.local)?,
            peer: encode(peer.remote)?,
        };
        Self::open_pinned(
            config,
            peer.local.0 < peer.remote.0,
            Handshake::Exact(binding),
        )
        .await
    }

    pub(crate) async fn open_boot(
        config: RegionalControlConfig,
        local: super::mesh::Member,
        peer: NodeId,
        epoch: [u8; 16],
        boot_id: [u8; 32],
        tree: &RegionTree,
    ) -> anyhow::Result<Self> {
        use anyhow::Context;
        let slot = tree
            .enrolled_adjacency(local.node, peer)
            .context("neighbor is not enrolled for this adjacency")?;
        anyhow::ensure!(
            tree.region(local) == Some(slot.local_region)
                && slot.local_region == config.region
                && slot.roles == (config.role, config.peer_role),
            "regional enrollment does not match local adjacency scope"
        );
        Self::open_enrolled(
            OwnershipChannel::prepare(config.tls).await?,
            local,
            peer,
            epoch,
            boot_id,
            *tree.fingerprint(),
        )
        .await
    }

    async fn open_enrolled(
        config: OwnershipChannel,
        local: super::mesh::Member,
        peer: NodeId,
        epoch: [u8; 16],
        boot_id: [u8; 32],
        roster: [u8; 32],
    ) -> anyhow::Result<Self> {
        let dial = local.node < peer;
        let (initiator, responder) = if dial {
            (local.node, peer)
        } else {
            (peer, local.node)
        };
        let handshake = Handshake::Boot(BootMode {
            scope: boot::Scope {
                epoch,
                roster,
                initiator,
                responder,
            },
            local: boot::Boot {
                generation: local.generation,
                boot_id,
            },
        });
        Self::open_pinned(config, dial, handshake).await
    }

    async fn open_pinned(
        config: OwnershipChannel,
        dial: bool,
        handshake: Handshake,
    ) -> anyhow::Result<Self> {
        let OwnershipChannel {
            config,
            identity,
            ca_pem,
            peer_leaf,
        } = config;
        if dial {
            let endpoint = OwnershipTls::ipv6(config.endpoint, false)?;
            Ok(Self::Dial(Box::new(NeighborDialer::new(
                endpoint,
                config.peer_name,
                DialTrust {
                    ca_pem,
                    server_leaf: peer_leaf,
                },
                identity,
                handshake,
            )?)))
        } else {
            let listen = OwnershipTls::ipv6(config.listen, true)?;
            let listener = NeighborListener::bind(
                listen,
                identity,
                transport::Certificate::from_pem(ca_pem),
                handshake,
            )
            .await?;
            Ok(Self::Listen {
                listener: Box::new(listener),
                peer_certificate: peer_leaf,
            })
        }
    }

    pub(crate) async fn run(
        self,
        origin: Instant,
        sessions: mpsc::Sender<PeerControl>,
        shutdown: CancellationToken,
    ) -> anyhow::Result<()> {
        self.run_adjacency(origin, Sessions::Exact(sessions), shutdown)
            .await
    }

    pub(crate) async fn run_boot(
        self,
        origin: Instant,
        sessions: mpsc::Sender<BootSession>,
        shutdown: CancellationToken,
    ) -> anyhow::Result<()> {
        self.run_adjacency(origin, Sessions::Boot(sessions), shutdown)
            .await
    }

    pub(crate) async fn run_adjacency(
        self,
        origin: Instant,
        sessions: Sessions,
        shutdown: CancellationToken,
    ) -> anyhow::Result<()> {
        match self {
            Self::Listen {
                listener,
                peer_certificate,
            } => {
                listener
                    .serve_sessions(peer_certificate, origin, sessions, shutdown)
                    .await?;
            }
            Self::Dial(dialer) => dialer.reconnect(origin, sessions, shutdown).await,
        }
        Ok(())
    }
}

pub(crate) struct NeighborListener {
    listener: tcp::TcpListener,
    server: transport::Server,
    handshake: Handshake,
}

impl NeighborListener {
    async fn bind(
        listen: SocketAddrV6,
        identity: transport::Identity,
        client_ca: transport::Certificate,
        handshake: Handshake,
    ) -> anyhow::Result<Self> {
        let server = transport::Server::builder()
            .tls_config(
                transport::ServerTlsConfig::new()
                    .identity(identity)
                    .client_ca_root(client_ca)
                    .timeout(HANDSHAKE_TIMEOUT),
            )?
            .max_concurrent_streams(Some(1));
        Ok(Self {
            listener: tcp::bind_ipv6(listen).await?,
            server,
            handshake,
        })
    }

    #[cfg(test)]
    async fn serve(
        self,
        expected_client_cert_der: Box<[u8]>,
        origin: Instant,
        sessions: mpsc::Sender<PeerControl>,
        shutdown: CancellationToken,
    ) -> Result<(), transport::Error> {
        self.serve_sessions(
            expected_client_cert_der,
            origin,
            Sessions::Exact(sessions),
            shutdown,
        )
        .await
    }

    async fn serve_sessions(
        mut self,
        expected_client_cert_der: Box<[u8]>,
        origin: Instant,
        sessions: Sessions,
        shutdown: CancellationToken,
    ) -> Result<(), transport::Error> {
        let service = Service::new(
            expected_client_cert_der,
            self.handshake,
            origin,
            sessions,
            shutdown.clone(),
        );
        let service = NeighborControlServer::new(service)
            .max_decoding_message_size(MAX_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_MESSAGE_BYTES);
        self.server
            .add_service(service)
            .serve_with_incoming_shutdown(
                TcpListenerStream::new(self.listener),
                shutdown.cancelled_owned(),
            )
            .await
    }
}

struct DialTrust {
    ca_pem: Vec<u8>,
    server_leaf: Box<[u8]>,
}

#[derive(Clone)]
pub(crate) struct NeighborDialer {
    endpoint: transport::Endpoint,
    handshake: Handshake,
}

impl NeighborDialer {
    fn new(
        remote: SocketAddrV6,
        expected_name: String,
        trust: DialTrust,
        identity: transport::Identity,
        handshake: Handshake,
    ) -> anyhow::Result<Self> {
        OwnershipTls::ipv6(remote.into(), false)?;
        let endpoint = transport::Endpoint::from_shared(format!("https://{remote}"))?
            .connect_timeout(HANDSHAKE_TIMEOUT);
        let tls = transport::ClientTlsConfig::new()
            .domain_name(expected_name)
            .identity(identity)
            .timeout(HANDSHAKE_TIMEOUT);
        let endpoint = pinned_tls::configure(endpoint, tls, &trust.ca_pem, trust.server_leaf)?;
        Ok(Self {
            endpoint,
            handshake,
        })
    }

    async fn reconnect(&self, origin: Instant, sessions: Sessions, shutdown: CancellationToken) {
        loop {
            if let Err(error) = self.run_sessions(origin, &sessions, shutdown.clone()).await {
                tracing::debug!(%error, "regional control connection closed");
            }
            pulsebeam_runtime::select! {
                _ = shutdown.cancelled() => break,
                _ = sessions.closed() => break,
                _ = pulsebeam_runtime::time::sleep(RECONNECT_DELAY) => {},
            }
        }
    }

    #[cfg(test)]
    async fn run(
        &self,
        origin: Instant,
        sessions: &mpsc::Sender<PeerControl>,
        shutdown: CancellationToken,
    ) -> anyhow::Result<()> {
        self.run_sessions(origin, &Sessions::Exact(sessions.clone()), shutdown)
            .await
    }

    async fn run_sessions(
        &self,
        origin: Instant,
        sessions: &Sessions,
        shutdown: CancellationToken,
    ) -> anyhow::Result<()> {
        let (tx, rx) = mpsc::channel(1);
        let open = async {
            let channel = self.endpoint.connect().await?;
            let mut client = NeighborControlClient::new(channel)
                .max_decoding_message_size(MAX_MESSAGE_BYTES)
                .max_encoding_message_size(MAX_MESSAGE_BYTES);
            let mut request = Request::new(ReceiverStream::new(rx));
            let awaiting = match &self.handshake {
                Handshake::Exact(binding) => {
                    binding.write(request.metadata_mut());
                    None
                }
                Handshake::Boot(mode) => {
                    let (offer, awaiting) = boot::start(mode.scope, mode.local, boot_challenge()?);
                    request
                        .metadata_mut()
                        .insert_bin(BOOT, MetadataValue::from_bytes(&offer));
                    Some(awaiting)
                }
            };
            let response = client.exchange(request).await?;
            if let Some(awaiting) = awaiting {
                let reply = boot_metadata(response.metadata())?;
                let (confirm, binding) = awaiting.finish(&reply).ok_or_else(reject_boot)?;
                let mut rx = response.into_inner();
                tx.send(ControlFrame { payload: confirm })
                    .await
                    .map_err(|_| reject_boot())?;
                let accepted = rx.message().await?.ok_or_else(reject_boot)?;
                if !binding.accepted(&accepted.payload) {
                    return Err(reject_boot().into());
                }
                Ok((rx, Some(binding)))
            } else if matches!(&self.handshake, Handshake::Exact(binding) if binding.matches(response.metadata()))
            {
                Ok((response.into_inner(), None))
            } else {
                Err(anyhow::Error::from(Status::failed_precondition(
                    "neighbor origin does not match provisioning",
                )))
            }
        };
        let (rx, binding) = pulsebeam_runtime::select! {
            result = pulsebeam_runtime::time::timeout(HANDSHAKE_TIMEOUT, open) => result??,
            _ = shutdown.cancelled() => return Ok(()),
        };
        let stream = sessions.reserve()?.publish(binding)?;
        drive(stream, rx, &tx, std::convert::identity, origin, shutdown).await?;
        Ok(())
    }
}

struct Service {
    expected_client_cert_der: Box<[u8]>,
    handshake: Handshake,
    origin: Instant,
    sessions: Sessions,
    shutdown: CancellationToken,
    #[allow(
        clippy::disallowed_types,
        reason = "one permit fences concurrent control RPCs, outside the media path"
    )]
    active: std::sync::Arc<Semaphore>,
}

impl Service {
    #[allow(
        clippy::disallowed_types,
        reason = "one permit fences concurrent control RPCs, outside the media path"
    )]
    fn new(
        expected_client_cert_der: Box<[u8]>,
        handshake: Handshake,
        origin: Instant,
        sessions: Sessions,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            expected_client_cert_der,
            handshake,
            origin,
            sessions,
            shutdown,
            active: std::sync::Arc::new(Semaphore::new(1)),
        }
    }
}

#[tonic::async_trait]
impl NeighborControl for Service {
    type ExchangeStream = ReceiverStream<Result<ControlFrame, Status>>;

    async fn exchange(
        &self,
        request: Request<Streaming<ControlFrame>>,
    ) -> Result<Response<Self::ExchangeStream>, Status> {
        let certs = request
            .peer_certs()
            .ok_or_else(|| Status::unauthenticated("client certificate required"))?;
        if certs
            .first()
            .is_none_or(|leaf| leaf.as_ref() != self.expected_client_cert_der.as_ref())
        {
            return Err(Status::permission_denied(
                "client is not the pinned neighbor",
            ));
        }
        let (send, receive) = mpsc::channel(1);
        let mut response = Response::new(ReceiverStream::new(receive));
        let confirmation = match &self.handshake {
            Handshake::Exact(binding) if binding.matches(request.metadata()) => {
                binding.write(response.metadata_mut());
                None
            }
            Handshake::Exact(_) => {
                return Err(Status::failed_precondition(
                    "neighbor origin does not match provisioning",
                ));
            }
            Handshake::Boot(mode) => {
                let offer = boot_metadata(request.metadata())?;
                let (reply, confirmation) =
                    boot::answer(mode.scope, &offer, mode.local, boot_challenge()?)
                        .ok_or_else(reject_boot)?;
                response
                    .metadata_mut()
                    .insert_bin(BOOT, MetadataValue::from_bytes(&reply));
                Some(confirmation)
            }
        };
        let permit =
            self.active.clone().try_acquire_owned().map_err(|_| {
                Status::resource_exhausted("neighbor control stream is already active")
            })?;
        let slot = self.sessions.reserve()?;
        let origin = self.origin;
        let shutdown = self.shutdown.clone();
        let mut rx = request.into_inner();
        task::spawn(async move {
            let _permit = permit;
            let status = async {
                let peer = if let Some(confirmation) = confirmation {
                    let frame = pulsebeam_runtime::select! {
                        result = pulsebeam_runtime::time::timeout(HANDSHAKE_TIMEOUT, rx.message()) => {
                            result.map_err(|_| Status::deadline_exceeded("regional boot confirmation timed out"))??
                        }
                        _ = shutdown.cancelled() => return Ok(()),
                    }.ok_or_else(reject_boot)?;
                    Some(confirmation.finish(&frame.payload).ok_or_else(reject_boot)?)
                } else { None };
                let stream = slot.publish(peer)?;
                if let Some(peer) = peer {
                    send.try_send(Ok(ControlFrame { payload: peer.acceptance() })).map_err(|_| reject_boot())?;
                }
                drive(stream, rx, &send, Ok, origin, shutdown).await
            }.await;
            if let Err(status) = status {
                let _ = send.try_send(Err(status));
            }
        });
        Ok(response)
    }
}

async fn drive<T>(
    mut stream: StreamControl,
    mut rx: impl Stream<Item = Result<ControlFrame, Status>> + Unpin,
    tx: &mpsc::Sender<T>,
    envelope: impl Fn(ControlFrame) -> T,
    origin: Instant,
    shutdown: CancellationToken,
) -> Result<(), Status> {
    let (outbound, inbound, peer_closed) = stream.directions_and_peer_closed();
    let receive = async {
        while let Some(frame) = rx.next().await {
            inbound
                .send(frame?.payload.into_boxed_slice())
                .await
                .map_err(|error| match error {
                    pulsebeam_link::SendErrorKind::TooLarge => {
                        Status::resource_exhausted("control frame exceeds limit")
                    }
                    _ => Status::unavailable("controller closed the stream"),
                })?;
        }
        Ok(())
    };
    let now = || {
        let elapsed = Instant::now().saturating_duration_since(origin).as_nanos();
        LinkTime::from_nanos(u64::try_from(elapsed).unwrap_or(u64::MAX))
    };
    let send = async {
        while let Some((frame, deadline)) = outbound.recv().await {
            if deadline <= now() {
                continue;
            }
            let Ok(slot) = tx.reserve().await else {
                break;
            };
            if deadline > now() {
                slot.send(envelope(ControlFrame {
                    payload: frame.into_vec(),
                }));
            }
        }
        Ok(())
    };
    let exchange = async {
        pulsebeam_runtime::select! {
            result = receive => result,
            result = send => result,
        }
    };
    pulsebeam_runtime::select! {
        biased;
        _ = shutdown.cancelled() => Ok(()),
        _ = peer_closed => Ok(()),
        _ = tx.closed() => Ok(()),
        result = exchange => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::declarations::{Declaration, Exchange, Kind};
    use pulsebeam_core::identity::{ProjectId, RoomId};
    use pulsebeam_link::SendErrorKind;
    use rcgen::{
        BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    };
    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn delivery_checks_expiry_and_owner_close_while_backpressured() {
        use std::{
            future::{Future, poll_fn},
            pin::pin,
            task::Poll,
        };

        let (peer, stream) = StreamControl::new_authenticated(FRAME_LIMIT);
        let (tx, mut rx) = mpsc::channel(1);
        let origin = Instant::now();
        let mut driver = pin!(drive(
            stream,
            tokio_stream::pending(),
            &tx,
            std::convert::identity,
            origin,
            CancellationToken::new(),
        ));
        let live = LinkTime::from_nanos(u64::MAX);
        for (byte, expiry) in [
            (0, LinkTime::from_nanos(0)),
            (1, live),
            (2, LinkTime::from_nanos(1)),
            (3, live),
        ] {
            assert_eq!(peer.try_send(Box::from([byte]), expiry), Ok(()));
        }
        assert!(
            poll_fn(|cx| Poll::Ready(driver.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        pulsebeam_runtime::time::advance(Duration::from_nanos(1)).await;
        assert_eq!(rx.try_recv().unwrap().payload, [1]);
        assert!(
            poll_fn(|cx| Poll::Ready(driver.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        assert_eq!(rx.try_recv().unwrap().payload, [3]);
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        assert_eq!(peer.try_send(Box::from([4]), live), Ok(()));
        assert_eq!(peer.try_send(Box::from([5]), live), Ok(()));
        assert!(
            poll_fn(|cx| Poll::Ready(driver.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        drop(peer);
        pulsebeam_runtime::time::timeout(Duration::ZERO, driver)
            .await
            .expect("controller drop must end delivery without waiting for gRPC capacity")
            .unwrap();
        assert_eq!(rx.try_recv().unwrap().payload, [4]);
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn border_binding_pins_both_regions_and_exact_tree() {
        let a = ((NodeId::new(), NonZeroU64::MIN), Role::Gateway);
        let b = ((NodeId::new(), NonZeroU64::MIN), Role::Gateway);
        let sender = Binding::with_regions(("child", "parent"), Some(&[1; 32]), a, b).unwrap();
        let mut metadata = MetadataMap::new();
        sender.write(&mut metadata);
        let matching = Binding::with_regions(("parent", "child"), Some(&[1; 32]), b, a).unwrap();
        assert!(matching.matches(&metadata));
        let wrong_tree = Binding::with_regions(("parent", "child"), Some(&[2; 32]), b, a).unwrap();
        let wrong_border =
            Binding::with_regions(("parent", "sibling"), Some(&[1; 32]), b, a).unwrap();
        let unscoped = Binding::new("parent", b, a).unwrap();
        assert!(!wrong_tree.matches(&metadata));
        assert!(!wrong_border.matches(&metadata));
        assert!(!unscoped.matches(&metadata));
    }

    async fn finalize_interest(
        client: &mut PeerControl,
        peer: &mut PeerControl,
        wanted: Declaration,
        present: bool,
    ) {
        let mut edge = Exchange::new(Role::Edge, Role::Router);
        let mut router = Exchange::new(Role::Router, Role::Edge);
        let now = Instant::now();
        let live = LinkTime::from_nanos(u64::MAX);
        assert!(edge.ready(wanted, now).is_none());
        assert_eq!(client.try_recv(), None);
        assert_eq!(peer.try_recv(), None);
        edge.step(&[wanted].into(), |_| false, client, live, now);
        assert!(router.receive(&peer.recv().await.unwrap(), now));
        router.step(
            &Default::default(),
            |key| key == wanted && present,
            peer,
            live,
            now,
        );
        assert!(edge.receive(&client.recv().await.unwrap(), now));
        assert_eq!(edge.ready(wanted, now).unwrap().present, present);
    }

    #[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
    async fn ipv6_tls_exchanges_only_with_the_pinned_neighbor() {
        pulsebeam_runtime::time::timeout(Duration::from_secs(5), async {
            let mut ca_params = CertificateParams::default();
            ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let ca_key = KeyPair::generate().unwrap();
            let ca_pem = ca_params.self_signed(&ca_key).unwrap().pem().into_bytes();
            let ca = transport::Certificate::from_pem(&ca_pem);
            let issuer = Issuer::from_params(&ca_params, ca_key);
            let issue = |usage| {
                let mut params = CertificateParams::new(vec!["neighbor.test".to_owned()]).unwrap();
                params.extended_key_usages.push(usage);
                let key = KeyPair::generate().unwrap();
                let cert = params.signed_by(&key, &issuer).unwrap();
                (
                    transport::Identity::from_pem(cert.pem(), key.serialize_pem()),
                    Box::<[u8]>::from(cert.der().as_ref()),
                    cert.pem(),
                    key.serialize_pem(),
                )
            };
            let (server_identity, server_der, ..) = issue(ExtendedKeyUsagePurpose::ServerAuth);
            let (_, wrong_server_der, ..) = issue(ExtendedKeyUsagePurpose::ServerAuth);
            let (_, client_der, cert, key) = issue(ExtendedKeyUsagePurpose::ClientAuth);
            let (other_identity, ..) = issue(ExtendedKeyUsagePurpose::ClientAuth);
            let dir = tempfile::tempdir().unwrap();
            let files = OwnershipTls {
                listen: "[::1]:9000".parse().unwrap(),
                endpoint: "[::1]:9001".parse().unwrap(),
                peer_name: "neighbor.test".into(),
                certificate_pem: dir.path().join("client.pem"),
                private_key_pem: dir.path().join("client.key"),
                peer_ca_pem: dir.path().join("ca.pem"),
                peer_certificate_der: dir.path().join("server.der"),
            };
            std::fs::write(&files.certificate_pem, cert).unwrap();
            std::fs::write(&files.private_key_pem, key).unwrap();
            std::fs::write(&files.peer_ca_pem, &ca_pem).unwrap();
            std::fs::write(&files.peer_certificate_der, &server_der).unwrap();
            assert!(
                OwnershipChannel::load(OwnershipTls {
                    peer_name: "other.test".into(),
                    ..files.clone()
                })
                .is_err()
            );
            let OwnershipChannel {
                config,
                identity: client_identity,
                ca_pem,
                peer_leaf: server_der,
            } = OwnershipChannel::load(files).unwrap();
            drop(dir);
            assert_eq!(config.peer_name, "neighbor.test");
            let source = (NodeId::new(), NonZeroU64::MIN);
            let destination = (NodeId::new(), NonZeroU64::MIN);
            let source = (source, Role::Edge);
            let destination = (destination, Role::Router);
            let region = ("test-region", "test-region");
            let realm = [1; 32];
            let client_binding =
                Binding::with_regions(region, Some(&realm), source, destination).unwrap();
            let listener = NeighborListener::bind(
                "[::]:0".parse().unwrap(),
                server_identity.clone(),
                ca.clone(),
                Handshake::Exact(
                    Binding::with_regions(region, Some(&realm), destination, source).unwrap(),
                ),
            )
            .await
            .unwrap();
            let std::net::SocketAddr::V6(bound) = listener.listener.local_addr().unwrap() else {
                panic!("expected IPv6 listener");
            };
            let remote = SocketAddrV6::new(std::net::Ipv6Addr::LOCALHOST, bound.port(), 0, 0);
            // A separate IPv4 bind on the same port is possible only if the
            // wildcard control socket does not also claim mapped IPv4.
            let _separate_v4 = tcp::bind(([127, 0, 0, 1], bound.port()).into())
                .await
                .expect("regional control wildcard must use IPV6_V6ONLY");
            let origin = Instant::now();
            let shutdown = CancellationToken::new();
            let (sessions, mut accepted) = mpsc::channel(1);
            let held_slot = sessions.clone().try_reserve_owned().unwrap();
            let task =
                task::spawn(listener.serve(client_der.clone(), origin, sessions, shutdown.clone()));
            let dial = |name: &str, identity, server_leaf| {
                NeighborDialer::new(
                    remote,
                    name.to_owned(),
                    DialTrust {
                        ca_pem: ca_pem.clone(),
                        server_leaf,
                    },
                    identity,
                    Handshake::Exact(client_binding.clone()),
                )
                .unwrap()
            };
            let (sessions, mut connected) = mpsc::channel(1);
            assert!(
                NeighborDialer::new(
                    "[::ffff:127.0.0.1]:1".parse().unwrap(),
                    "neighbor.test".to_owned(),
                    DialTrust {
                        ca_pem: ca_pem.clone(),
                        server_leaf: server_der.clone()
                    },
                    client_identity.clone(),
                    Handshake::Exact(client_binding.clone()),
                )
                .is_err()
            );
            assert!(
                dial("wrong.test", client_identity.clone(), server_der.clone())
                    .run(origin, &sessions, shutdown.clone())
                    .await
                    .is_err()
            );
            assert!(
                dial("neighbor.test", client_identity.clone(), wrong_server_der)
                    .run(origin, &sessions, shutdown.clone())
                    .await
                    .is_err()
            );
            let denied = dial("neighbor.test", other_identity, server_der.clone())
                .run(origin, &sessions, shutdown.clone())
                .await
                .unwrap_err();
            assert_eq!(
                denied.downcast_ref::<Status>().unwrap().code(),
                tonic::Code::PermissionDenied
            );
            let rotated = NonZeroU64::new(2).unwrap();
            for binding in [
                Binding::with_regions(
                    region,
                    Some(&realm),
                    (((source.0).0, rotated), source.1),
                    destination,
                )
                .unwrap(),
                Binding::with_regions(
                    region,
                    Some(&realm),
                    source,
                    (((destination.0).0, rotated), destination.1),
                )
                .unwrap(),
                Binding::with_regions(
                    (region.0, "wrong-region"),
                    Some(&realm),
                    source,
                    destination,
                )
                .unwrap(),
                Binding::with_regions(region, Some(&realm), (source.0, Role::Gateway), destination)
                    .unwrap(),
                Binding::with_regions(region, Some(&[2; 32]), source, destination).unwrap(),
                Binding::new(region.0, source, destination).unwrap(),
            ] {
                let mut stale = dial("neighbor.test", client_identity.clone(), server_der.clone());
                stale.handshake = Handshake::Exact(binding);
                let denied = stale
                    .run(origin, &sessions, shutdown.clone())
                    .await
                    .unwrap_err();
                assert_eq!(
                    denied.downcast_ref::<Status>().unwrap().code(),
                    tonic::Code::FailedPrecondition
                );
            }
            assert!(matches!(
                accepted.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            assert!(matches!(
                connected.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));

            let dialer = dial("neighbor.test", client_identity.clone(), server_der.clone());
            let full = dialer
                .run(origin, &sessions, shutdown.clone())
                .await
                .unwrap_err();
            assert_eq!(
                full.downcast_ref::<Status>().unwrap().code(),
                tonic::Code::Unavailable
            );
            assert!(matches!(
                accepted.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            assert!(matches!(
                connected.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            drop(held_slot);
            let dial_shutdown = CancellationToken::new();
            let connection = task::spawn({
                let dialer = dialer.clone();
                let sessions = sessions.clone();
                let shutdown = dial_shutdown.clone();
                async move { dialer.run(origin, &sessions, shutdown).await }
            });
            let mut peer = accepted.recv().await.unwrap();
            let mut client = connected.recv().await.unwrap();
            assert!(peer.is_ready());
            let live = LinkTime::from_nanos(u64::MAX);
            assert!(
                client
                    .try_send(Box::from([0]), LinkTime::from_nanos(0))
                    .is_ok()
            );
            assert!(client.try_send(Box::from([1]), live).is_ok());
            assert_eq!(peer.recv().await.unwrap().as_ref(), [1]);
            let large = vec![2; REGIONAL_FRAME_BYTES].into_boxed_slice();
            assert!(peer.try_send(large.clone(), live).is_ok());
            assert_eq!(client.recv().await.unwrap(), large);
            let duplicate = dialer
                .run(origin, &sessions, shutdown.clone())
                .await
                .unwrap_err();
            assert_eq!(
                duplicate.downcast_ref::<Status>().unwrap().code(),
                tonic::Code::ResourceExhausted
            );
            let wanted = Declaration {
                project: ProjectId::new(),
                room: RoomId::new("reconnect").unwrap(),
                kind: Kind::Queryable,
            };
            finalize_interest(&mut client, &mut peer, wanted, true).await;
            for marker in 64..80 {
                assert_eq!(client.try_send(Box::from([marker]), live), Ok(()));
            }
            assert_eq!(
                client.try_send(Box::from([80]), live),
                Err(SendErrorKind::Full)
            );
            dial_shutdown.cancel();
            connection.await.unwrap().unwrap();
            assert!(client.is_closed());
            assert_eq!(
                client.try_send(Box::from([81]), live),
                Err(SendErrorKind::Closed)
            );
            assert_eq!(peer.recv().await, None);
            assert!(peer.is_closed());

            let replacement = task::spawn({
                let shutdown = shutdown.child_token();
                async move {
                    dialer
                        .reconnect(origin, Sessions::Exact(sessions), shutdown)
                        .await;
                }
            });
            let mut next_peer = accepted.recv().await.unwrap();
            let mut next_client = connected.recv().await.unwrap();
            assert!(next_client.try_send(Box::from([3]), live).is_ok());
            assert_eq!(next_peer.recv().await.unwrap().as_ref(), [3]);
            finalize_interest(&mut next_client, &mut next_peer, wanted, false).await;
            assert!(client.is_closed() && peer.is_closed());
            shutdown.cancel();
            replacement.await.unwrap();
            task.await.unwrap().unwrap();

            let scope = boot::Scope {
                epoch: [9; 16],
                roster: realm,
                initiator: (source.0).0,
                responder: (destination.0).0,
            };
            let dial_boot = boot::Boot {
                generation: NonZeroU64::new(5).unwrap(),
                boot_id: [5; 32],
            };
            let listen_boot = boot::Boot {
                generation: NonZeroU64::new(7).unwrap(),
                boot_id: [7; 32],
            };
            let listener = NeighborListener::bind(
                "[::1]:0".parse().unwrap(),
                server_identity,
                ca,
                Handshake::Boot(BootMode {
                    scope,
                    local: listen_boot,
                }),
            )
            .await
            .unwrap();
            let std::net::SocketAddr::V6(remote) = listener.listener.local_addr().unwrap() else {
                panic!("expected IPv6 listener");
            };
            let stop = CancellationToken::new();
            let (sessions, mut accepted) = mpsc::channel(1);
            let listener_task = task::spawn(listener.serve_sessions(
                client_der,
                origin,
                Sessions::Boot(sessions),
                stop.clone(),
            ));
            let dial = |handshake| {
                NeighborDialer::new(
                    remote,
                    "neighbor.test".into(),
                    DialTrust {
                        ca_pem: ca_pem.clone(),
                        server_leaf: server_der.clone(),
                    },
                    client_identity.clone(),
                    handshake,
                )
                .unwrap()
            };
            let (sessions, mut connected) = mpsc::channel(1);
            let sessions = Sessions::Boot(sessions);
            for wrong in [
                Handshake::Exact(client_binding),
                Handshake::Boot(BootMode {
                    scope: boot::Scope {
                        epoch: [8; 16],
                        ..scope
                    },
                    local: dial_boot,
                }),
            ] {
                assert!(
                    dial(wrong)
                        .run_sessions(origin, &sessions, stop.clone())
                        .await
                        .is_err()
                );
                assert!(matches!(
                    accepted.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty)
                ));
                assert!(matches!(
                    connected.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty)
                ));
            }
            let dialer = dial(Handshake::Boot(BootMode {
                scope,
                local: dial_boot,
            }));
            let connect = || {
                let dialer = dialer.clone();
                let sessions = sessions.clone();
                let dial_stop = stop.child_token();
                task::spawn(async move { dialer.run_sessions(origin, &sessions, dial_stop).await })
            };
            let dial_task = connect();
            let mut on_listener = accepted.recv().await.unwrap();
            let mut on_dialer = connected.recv().await.unwrap();
            assert_eq!(on_listener.peer.node, scope.initiator);
            assert_eq!(on_listener.peer.generation, dial_boot.generation);
            assert_eq!(on_listener.boot_id, dial_boot.boot_id);
            assert_eq!(on_dialer.peer.node, scope.responder);
            assert_eq!(on_dialer.peer.generation, listen_boot.generation);
            assert_eq!(on_dialer.boot_id, listen_boot.boot_id);
            assert_eq!(on_dialer.session, on_listener.session);
            assert!(on_dialer.control.try_send(Box::from([4]), live).is_ok());
            assert_eq!(on_listener.control.recv().await.unwrap().as_ref(), [4]);
            drop(on_listener.control);
            dial_task.await.unwrap().unwrap();
            assert!(on_dialer.control.is_closed());
            assert_eq!(on_dialer.control.recv().await, None);

            let replacement = connect();
            let mut next_on_listener = accepted.recv().await.unwrap();
            let next_on_dialer = connected.recv().await.unwrap();
            assert_eq!(next_on_listener.peer, on_listener.peer);
            assert_eq!(next_on_listener.boot_id, on_listener.boot_id);
            assert_eq!(next_on_dialer.peer, on_dialer.peer);
            assert_eq!(next_on_dialer.boot_id, on_dialer.boot_id);
            assert_eq!(next_on_listener.session, next_on_dialer.session);
            assert_ne!(next_on_dialer.session, on_dialer.session);
            assert_eq!(
                on_dialer.control.try_send(Box::from([5]), live),
                Err(SendErrorKind::Closed)
            );
            assert_eq!(
                next_on_dialer.control.try_send(Box::from([6]), live),
                Ok(())
            );
            assert_eq!(next_on_listener.control.recv().await.unwrap().as_ref(), [6]);
            stop.cancel();
            replacement.await.unwrap().unwrap();
            listener_task.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }
}
