use std::num::NonZeroU64;

use pulsebeam_link::{LinkError, NetworkPeer, PeerControl};
use pulsebeam_runtime::sync::CancellationToken;

use super::*;

pub const MAX_EPOCH_WINDOWS: usize = 4096;

const LIMITS: wan::Limits = wan::Limits {
    active_windows: 128,
    epoch_windows: MAX_EPOCH_WINDOWS,
};

/// One fixed-address, nonfragmenting socket, reused only by fresh WAN
/// associations. Closing a session drops its key epoch and shard destinations.
pub struct Service<D: Delivery> {
    hooks: SocketHooks,
    socket: UdpSocket,
    opens: pulsebeam_queue::Receiver<Open<D>>,
    origin: Instant,
    protected_egress_bps: Option<NonZeroU64>,
}

pub struct Provisioner<D: Delivery> {
    opens: pulsebeam_queue::Sender<Open<D>>,
    hooks: SocketHooks,
}

struct Open<D: Delivery> {
    id: NetworkId,
    driver: wan::Driver<FabricWanCodec, Window>,
    commands: pulsebeam_queue::Receiver<Command<D>>,
    media: egress::MediaInbox,
}

impl<D: Delivery> Service<D> {
    pub async fn bind(
        address: SocketAddr,
        origin: Instant,
        protected_egress_bps: Option<NonZeroU64>,
        hooks: SocketHooks,
    ) -> io::Result<(Self, Provisioner<D>)> {
        if address.ip().is_unspecified() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Fabric WAN requires a concrete local address",
            ));
        }
        let socket = socket::bind_socket(address).await?;
        let (sender, opens) = pulsebeam_queue::bounded(NonZeroUsize::MIN);
        Ok((
            Self {
                hooks,
                socket,
                opens,
                origin,
                protected_egress_bps,
            },
            Provisioner {
                opens: sender,
                hooks,
            },
        ))
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.socket.local_addr()
    }

    pub async fn run(self, shutdown: CancellationToken) -> io::Result<()> {
        let Self {
            hooks,
            mut socket,
            mut opens,
            origin,
            protected_egress_bps,
        } = self;
        loop {
            let request = pulsebeam_runtime::select! {
                _ = shutdown.cancelled() => return Ok(()),
                request = opens.recv() => request,
            };
            let Some(open) = request else {
                return Ok(());
            };
            let id = open.id;
            let mut host = open.attach(socket, origin, protected_egress_bps, hooks);
            let endpoint = host.binding().peer;
            tracing::debug!(epoch = id.epoch(), %endpoint, "Fabric WAN association opened");
            let result = host.drive(&shutdown).await;
            socket = host.socket;
            match result {
                Ok(()) => {}
                Err(Error::Io(error)) => return Err(error),
                Err(error) => {
                    if let Some(record) = hooks.routing_counter
                        && matches!(&error, Error::Link(error) if error.is_feedback_timeout())
                    {
                        record("wan_feedback_timeouts");
                    }
                    tracing::debug!(epoch = id.epoch(), %endpoint, ?error, "Fabric WAN association closed");
                }
            }
        }
    }
}

impl<D: Delivery> Provisioner<D> {
    pub fn open(
        &self,
        peer: NetworkPeer,
        id: NetworkId,
        generation: NonZeroU64,
        origin: Instant,
    ) -> Result<(Commands<D>, PeerControl), LinkError> {
        let (driver, lane) = wan::Driver::with_pinned_peer(
            peer,
            id,
            generation,
            LIMITS,
            self.hooks.codec(),
            Instant::now().into_std(),
            origin.into_std(),
        )
        .map_err(|_| LinkError::Security)?;
        Ok((self.install(id, driver)?, lane))
    }

    pub fn open_media(
        &self,
        peer: NetworkPeer,
        id: NetworkId,
        generation: NonZeroU64,
    ) -> Result<Commands<D>, LinkError> {
        let driver = wan::Driver::media_only(
            peer,
            id,
            generation,
            LIMITS,
            self.hooks.codec(),
            Instant::now().into_std(),
        )
        .map_err(|_| LinkError::Security)?;
        self.install(id, driver)
    }

    fn install(
        &self,
        id: NetworkId,
        driver: wan::Driver<FabricWanCodec, Window>,
    ) -> Result<Commands<D>, LinkError> {
        let (port, commands, media) = command_channel(id, self.hooks.routing_counter);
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

impl<D: Delivery> Clone for Provisioner<D> {
    fn clone(&self) -> Self {
        Self {
            opens: self.opens.clone(),
            hooks: self.hooks,
        }
    }
}

impl<D: Delivery> Open<D> {
    fn attach(
        self,
        socket: UdpSocket,
        origin: Instant,
        protected_egress_bps: Option<NonZeroU64>,
        hooks: SocketHooks,
    ) -> WanHost<D> {
        let Self {
            id,
            driver,
            commands,
            media,
        } = self;
        let mut host = WanHost::attach(
            socket,
            id,
            origin,
            driver,
            LIMITS.active_windows,
            hooks.observer,
        );
        host.commands = Some(commands);
        host.egress.inbox = Some(media);
        host.egress.protected_egress_bps = protected_egress_bps;
        host
    }
}

#[cfg(target_os = "linux")]
impl<D: Delivery> Service<D> {
    pub(super) fn take_pending(mut self) -> Option<WanHost<D>> {
        let open = self.opens.try_recv().ok()?;
        Some(open.attach(
            self.socket,
            self.origin,
            self.protected_egress_bps,
            self.hooks,
        ))
    }
}
