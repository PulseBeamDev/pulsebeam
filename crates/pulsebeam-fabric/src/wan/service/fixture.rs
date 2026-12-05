//! Manual stepping for application integration tests. This uses the same socket owner as `Service::run`.

use std::num::NonZeroU64;

use pulsebeam_link::{BindingId, PeerControl};

use super::{egress::Funding, *};

pub struct SocketFixture<D: Delivery>(WanHost<D>);

impl<D: Delivery> SocketFixture<D> {
    pub fn new(
        socket: UdpSocket,
        id: NetworkId,
        config: wan::Config<'_>,
        origin: Instant,
    ) -> Result<(Self, PeerControl), Error> {
        if socket
            .nonfragmenting_max_datagram_bytes()
            .map(|cap| usize::from(cap.get()))
            != Some(wan::MAX_DATAGRAM_BYTES)
            || socket.local_addr().ip().is_unspecified()
            || config.binding.epoch.get() != id.epoch()
        {
            return Err(Error::Binding);
        }
        let pending_capacity = config.limits.active_windows;
        let (driver, control) =
            wan::Driver::with_control(config, FabricWanCodec::default(), origin.into_std())?;
        Ok((
            Self(WanHost::attach(
                socket,
                id,
                origin,
                driver,
                pending_capacity,
                None,
            )),
            control,
        ))
    }

    pub fn take_pending(service: Service<D>) -> Option<Self> {
        service.take_pending().map(Self)
    }

    pub fn id(&self) -> NetworkId {
        self.0.id
    }

    pub fn socket(&self) -> &UdpSocket {
        &self.0.socket
    }

    pub fn poll(&mut self, now: Instant) -> Result<(), Error> {
        self.0.poll(now)
    }

    pub fn enable_commands(&mut self) -> Commands<D> {
        let (port, commands, media) = command_channel(self.0.id, None);
        self.0.commands = Some(commands);
        self.0.egress.inbox = Some(media);
        port
    }

    pub fn set_protected_egress_bps(&mut self, bps: Option<NonZeroU64>) {
        self.0.egress.protected_egress_bps = bps;
    }

    pub fn protection_funding(
        &self,
        now: Instant,
        binding: BindingId,
        window: Window,
        deadline: Instant,
        protected_udp_bytes: usize,
    ) -> Option<Funding> {
        self.0.egress.protection_funding(
            now,
            self.0.origin,
            binding,
            window,
            deadline,
            protected_udp_bytes,
        )
    }

    pub fn commit_funding(&mut self, funding: Funding) {
        self.0.egress.commit_funding(funding);
    }

    pub fn install(&mut self, now: Instant, command: ReceiveCommand<D>) {
        self.0.install(now, command);
    }

    pub fn stage_repair_receive(
        &mut self,
        now: Instant,
        parent: LiveNetworkChild<D::Address>,
        child: RepairChild<D::Address>,
        tx: LinkTx<D::Frame>,
    ) -> Result<(), Error> {
        self.0
            .stage_repair_receive(now, parent, child, tx)
            .map(drop)
    }

    pub fn live_receives(&self) -> usize {
        self.0.receives.len()
    }

    pub fn has_warm_receive(&self, ssrc: NonZeroU32) -> bool {
        self.0.warm.contains_key(&ssrc)
    }

    pub fn select_projection(
        &mut self,
        now: Instant,
        window: Window,
        incarnation: NonZeroU64,
    ) -> bool {
        self.0.select_projection(now, window, incarnation)
    }

    pub fn stage_send(
        &mut self,
        now: Instant,
        window: Window,
        spec: WindowSpec,
    ) -> Result<Staged<Window>, Error> {
        if spec.direction != Direction::Send {
            return Err(Error::Binding);
        }
        self.0
            .driver
            .stage(now.into_std(), self.0.binding(), spec, window)
            .map_err(Error::from)
    }

    pub fn activate_send(
        &mut self,
        now: Instant,
        staged: Staged<Window>,
        ack: Window,
        spec: WindowSpec,
    ) -> Result<(), Error> {
        if spec.direction != Direction::Send {
            return Err(Error::Binding);
        }
        self.0
            .driver
            .activate(now.into_std(), staged, ack, spec)
            .map_err(Error::from)
    }

    pub fn submit(&mut self, now: Instant, prepared: wan::Prepared) -> wan::Submission {
        let result = socket::submit(
            &mut self.0.driver,
            &mut self.0.socket,
            now.into_std(),
            prepared,
            0,
        );
        self.0.sync_lease(now);
        result
    }

    pub fn prepare(
        &mut self,
        now: Instant,
        staged: Staged<Window>,
        position: u64,
        packet: &OwnedPacket,
    ) -> Result<wan::Prepared, Error> {
        self.0
            .driver
            .prepare(now.into_std(), staged, position, packet)
            .map_err(Error::from)
    }

    pub fn prepare_projected(
        &mut self,
        now: Instant,
        staged: Staged<Window>,
        position: u64,
        packet: &OwnedPacket,
        omitted: Option<OmissionRun>,
    ) -> Result<wan::Prepared, Error> {
        if omitted.is_some() && staged.spec().purpose != Purpose::Live {
            return Err(Error::Binding);
        }
        super::super::codec::prepare_projected(
            &mut self.0.driver,
            now,
            staged,
            position,
            packet,
            omitted,
        )
        .map_err(Error::from)
    }

    pub fn retire(&mut self, window: Staged<Window>) {
        self.0.driver.retire(window);
    }
}
