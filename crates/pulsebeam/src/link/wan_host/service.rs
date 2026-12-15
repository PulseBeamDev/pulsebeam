use pulsebeam_runtime::rt::{self, DataExecutor, ManagedService};
use std::{
    future::Future,
    num::NonZeroU64,
    pin::Pin,
    task::{Context, Poll},
};

use pulsebeam_link::{LinkError, NetworkPeer, PeerControl};
use pulsebeam_runtime::sync::CancellationToken;

use super::*;

pub(crate) const MAX_EPOCH_WINDOWS: usize = 4096;

const LIMITS: wan::Limits = wan::Limits {
    active_windows: 128,
    epoch_windows: MAX_EPOCH_WINDOWS,
};

/// One fixed-address, nonfragmenting socket, reused only by fresh WAN
/// associations. Closing a session drops its key epoch and shard destinations.
pub(crate) struct Service {
    socket: pulsebeam_udp::BoundUdpSocket,
    opens: pulsebeam_queue::Receiver<Open>,
    origin: Instant,
    protected_egress_bps: Option<NonZeroU64>,
}

#[derive(Clone)]
pub(crate) struct Provisioner {
    opens: pulsebeam_queue::Sender<Open>,
    publications: crate::fabric::Control,
}

// The association waits on socket readiness, control and repair deadlines
// together. Its suspended future must stay on the activating reactor.
struct Pinned<F>(Pin<Box<F>>);

impl<F: Future<Output = io::Result<()>> + 'static> rt::Service for Pinned<F> {
    const KIND: rt::ServiceKind = rt::ServiceKind::Pinned;

    fn poll_service(
        &mut self,
        _: &mut rt::ManagedIo,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        self.0.as_mut().poll(cx)
    }
}

struct Open {
    id: NetworkId,
    driver: wan::Driver<FabricWanCodec, Window>,
    commands: pulsebeam_queue::Receiver<Command>,
    media: egress::MediaInbox,
}

impl Service {
    pub(crate) async fn launch(
        executor: &mut DataExecutor,
        id: usize,
        control: &crate::fabric::Control,
        address: SocketAddr,
        origin: Instant,
        protected_egress_bps: Option<NonZeroU64>,
        shutdown: CancellationToken,
    ) -> io::Result<Provisioner> {
        let worker = id
            .checked_rem(executor.worker_count())
            .ok_or_else(|| io::Error::other("missing Link worker"))?;
        let (host, port) = Self::bind(
            address,
            origin,
            protected_egress_bps,
            control.on_worker(worker),
        )
        .await?;
        executor
            .spawn_on(id, worker, move || {
                let task = host.activate(shutdown)?;
                Ok(ManagedService::without_socket(Pinned(Box::pin(task))))
            })
            .await?;
        Ok(port)
    }

    pub(crate) async fn bind(
        address: SocketAddr,
        origin: Instant,
        protected_egress_bps: Option<NonZeroU64>,
        publications: crate::fabric::Control,
    ) -> io::Result<(Self, Provisioner)> {
        if address.ip().is_unspecified() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Fabric WAN requires a concrete local address",
            ));
        }
        let socket = bind_socket(address).await?;
        let (sender, opens) = pulsebeam_queue::bounded(NonZeroUsize::MIN);
        Ok((
            Self {
                socket,
                opens,
                origin,
                protected_egress_bps,
            },
            Provisioner {
                opens: sender,
                publications,
            },
        ))
    }

    #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.socket.local_addr()
    }

    pub(crate) fn activate(
        self,
        shutdown: CancellationToken,
    ) -> io::Result<impl Future<Output = io::Result<()>>> {
        let Self {
            socket,
            mut opens,
            origin,
            protected_egress_bps,
        } = self;
        let mut socket = socket.activate()?;
        Ok(async move {
            loop {
                let request = pulsebeam_runtime::select! {
                    _ = shutdown.cancelled() => return Ok(()),
                    request = opens.recv() => request,
                };
                let Some(Open {
                    id,
                    driver,
                    commands,
                    media,
                }) = request
                else {
                    return Ok(());
                };
                let mut host = WanHost::attach(socket, id, origin, driver, LIMITS.active_windows);
                host.commands = Some(commands);
                host.egress.inbox = Some(media);
                host.egress.protected_egress_bps = protected_egress_bps;
                let endpoint = host.binding().peer;
                tracing::debug!(epoch = id.epoch(), %endpoint, "Fabric WAN association opened");
                let result = host.drive(&shutdown).await;
                socket = host.socket;
                match result {
                    Ok(()) => {}
                    Err(Error::Io(error)) => return Err(error),
                    Err(error) => {
                        tracing::debug!(epoch = id.epoch(), %endpoint, ?error, "Fabric WAN association closed");
                    }
                }
            }
        })
    }
}

impl Provisioner {
    pub(crate) fn open(
        &self,
        peer: NetworkPeer,
        id: NetworkId,
        generation: NonZeroU64,
        origin: Instant,
    ) -> Result<(Commands, PeerControl), LinkError> {
        let (driver, lane) = wan::Driver::with_pinned_peer(
            peer,
            id,
            generation,
            LIMITS,
            FabricWanCodec,
            Instant::now().into_std(),
            origin.into_std(),
        )
        .map_err(|_| LinkError::Security)?;
        Ok((self.install(id, driver)?, lane))
    }

    pub(crate) fn open_media(
        &self,
        peer: NetworkPeer,
        id: NetworkId,
        generation: NonZeroU64,
    ) -> Result<Commands, LinkError> {
        let driver = wan::Driver::media_only(
            peer,
            id,
            generation,
            LIMITS,
            FabricWanCodec,
            Instant::now().into_std(),
        )
        .map_err(|_| LinkError::Security)?;
        self.install(id, driver)
    }

    fn install(
        &self,
        id: NetworkId,
        driver: wan::Driver<FabricWanCodec, Window>,
    ) -> Result<Commands, LinkError> {
        let (port, commands, media) = command_channel(id, self.publications.clone());
        self.opens
            .try_send(Open {
                id,
                driver,
                commands,
                media,
            })
            .map_err(|error| match error {
                pulsebeam_queue::TrySendError::Full(_) => LinkError::Capacity,
                pulsebeam_queue::TrySendError::Closed(_) => LinkError::Closed,
            })?;
        Ok(port)
    }
}
