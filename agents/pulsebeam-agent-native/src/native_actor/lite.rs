use std::{
    collections::BTreeSet,
    num::NonZeroU64,
    pin::Pin,
    time::{SystemTime, UNIX_EPOCH},
};

use agent_core::{
    ConnectionId, FailureClass, Generation, LiteAssociation, LiteBootstrap, LiteEffect, LiteEvent,
    TopicMode,
    lite_control::{BindingChange, LiteControl, SuccessorProof, Update},
};
use pulsebeam_agent_lite::{
    ClientAttempt,
    bindings::{AdapterConfig, Bindings},
    byte_record, udp,
};
use pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES;
use pulsebeam_proto::{
    native_lite::{
        ByteRecordCapability, CCFB, Direction, DirectionCapabilities, DirectionalCapabilities,
        ExtensionForm,
    },
    state::{
        ControlResult, ResourceRefusal, RtcpMode, RtpCapabilities,
        validation::BYTE_RECORD_CLOCK_RATE,
    },
};
use pulsebeam_rtc::{ConnectionEntropy, Event};
use pulsebeam_runtime::rand::{Rng, RngCore};
use pulsebeam_udp::UdpSocket;

use super::{
    Actor, Agent, Config, Duration, Error, Future, Host, HostEvent, Instant, deadline, rtc,
};

impl Agent {
    /// Start the Linux Native Lite conformance actor.
    #[doc(hidden)]
    pub async fn spawn_lite_conformance(
        config: Config,
        trusted_root: Option<reqwest::Certificate>,
    ) -> Result<Self, Error> {
        let client = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .tls_certs_merge(trusted_root)
            .build()
            .map_err(|error| Error::Rtc(error.to_string()))?;
        let (agent, run) = Self::lite_parts(config, Host::new(Box::new(client)))?;
        tokio::spawn(run);
        Ok(agent)
    }

    fn lite_parts(
        config: Config,
        host: Host,
    ) -> Result<(Self, impl Future<Output = ()> + Send + 'static), Error> {
        let (agent, mut actor) = Self::parts_with_core(
            config,
            host,
            || Ok((rtc::ThreadedRuntime, ())),
            agent_core::Agent::new_lite,
        )?;
        actor.lite = Some(Executor::new());
        Ok((agent, actor.run()))
    }
}

impl<R, F, O> Actor<R, F, O>
where
    R: rtc::SessionRuntime,
    F: FnMut() -> Result<(R, O), Error>,
{
    pub(super) fn lite_effect(&mut self, effect: LiteEffect) {
        if let LiteEffect::Reconcile { generation } = effect {
            self.reconcile_lite(generation);
            return;
        }
        if let Some(event) = self
            .lite
            .as_mut()
            .and_then(|lite| lite.effect(effect, self.clock_origin))
        {
            self.accept(HostEvent::Lite(event));
        }
    }

    pub(super) fn progress_lite(&mut self) -> bool {
        let Some(executor) = &mut self.lite else {
            return false;
        };
        let (event, more) = executor.progress(self.clock_origin);
        match event {
            Some(CarrierEvent::Lifecycle(event)) => self.accept(HostEvent::Lite(event)),
            Some(CarrierEvent::Reconcile(generation)) => self.reconcile_lite(generation),
            Some(CarrierEvent::Resource(generation, result, ready)) => {
                self.core.external(|core| {
                    core.observe_lite_data_publication(
                        &executor.control,
                        generation,
                        result,
                        ready,
                    );
                });
                self.reconcile_lite(generation);
            }
            Some(CarrierEvent::Refused(generation, refusal)) => {
                self.core.external(|core| {
                    core.observe_lite_data_publication_refusal(
                        &executor.control,
                        generation,
                        refusal,
                    );
                });
            }
            None => (),
        }
        more
    }

    fn reconcile_lite(&mut self, generation: Generation) {
        let Some(executor) = &mut self.lite else {
            return;
        };
        let origin = self.clock_origin;
        if let Err(error) = self
            .core
            .external(|core| executor.reconcile(core, generation, origin))
        {
            let event = executor.lost(generation, FailureClass::Protocol, &error);
            self.accept(HostEvent::Lite(event));
        }
    }
}

struct Prepared {
    socket: UdpSocket,
    attempt: ClientAttempt,
    capabilities: DirectionalCapabilities,
}

type Preparation = Pin<Box<dyn Future<Output = Result<(Prepared, LiteAssociation), Error>> + Send>>;

pub(super) struct Executor {
    entropy: Rng,
    last_generation: Option<Generation>,
    preparing: Option<(Generation, Preparation)>,
    prepared: Option<(Generation, Prepared)>,
    // Core fences the predecessor before preparing a replacement. The HTTPS
    // predecessor can outlive this physical carrier for successor admission.
    carrier: Option<Carrier>,
    control: LiteControl,
}

struct Carrier {
    generation: Generation,
    connection: ConnectionId,
    socket: UdpSocket,
    bindings: Bindings,
    ready: bool,
    deadline: Option<Instant>,
    grant: Option<NonZeroU64>,
    ownership: Ownership,
    rooms: BTreeSet<String>,
}

enum CarrierEvent {
    Lifecycle(LiteEvent),
    Reconcile(Generation),
    Resource(Generation, ControlResult, bool),
    Refused(Generation, ResourceRefusal),
}

#[derive(Default)]
struct Ownership {
    pending: Option<OwnershipRequest>,
    refresh: Option<Instant>,
    expires: Option<Instant>,
}

enum OwnershipRequest {
    Current(NonZeroU64),
    Superseded,
}

impl Executor {
    pub(super) async fn wait(&mut self) -> Option<LiteEvent> {
        if let Some((generation, preparing)) = &mut self.preparing {
            let generation = *generation;
            let result = preparing.await;
            self.preparing = None;
            return Some(match result {
                Ok((prepared, association)) => {
                    let capabilities = Box::new(prepared.capabilities.clone());
                    self.prepared = Some((generation, prepared));
                    LiteEvent::Prepared {
                        generation,
                        capabilities,
                        association,
                        unix_now: unix_now(),
                    }
                }
                Err(error) => self.lost(generation, FailureClass::Transient, &error),
            });
        }
        let Some(carrier) = &self.carrier else {
            return std::future::pending().await;
        };
        let generation = carrier.generation;
        tokio::select! {
            _ = deadline(carrier.next_wake()) => None,
            result = carrier.socket.readable() => result.err().map(|error| {
                self.lost(generation, FailureClass::Transient, &error)
            }),
        }
    }

    fn new() -> Self {
        Self {
            entropy: pulsebeam_runtime::rand::os_rng(),
            last_generation: None,
            preparing: None,
            prepared: None,
            carrier: None,
            control: LiteControl::default(),
        }
    }

    fn effect(&mut self, effect: LiteEffect, origin: Instant) -> Option<LiteEvent> {
        match effect {
            LiteEffect::Prepare { generation } => {
                if self.last_generation.is_some_and(|last| generation <= last) {
                    return None;
                }
                self.last_generation = Some(generation);
                if self.carrier.is_some() || self.preparing.is_some() || self.prepared.is_some() {
                    return Some(self.lost(
                        generation,
                        FailureClass::Protocol,
                        &"unfenced Lite transport",
                    ));
                }
                let mut seed = [0; 32];
                self.entropy.fill_bytes(&mut seed);
                self.preparing =
                    Some((generation, Box::pin(prepare(ConnectionEntropy::new(seed)))));
            }
            LiteEffect::ApplyBootstrap {
                generation,
                bootstrap,
            } => {
                if self
                    .prepared
                    .as_ref()
                    .is_some_and(|(key, _)| *key == generation)
                    && let Some((_, prepared)) = self.prepared.take()
                {
                    match prepared.apply(generation, *bootstrap) {
                        Ok(carrier) => self.carrier = Some(carrier),
                        Err(error) => {
                            return Some(self.lost(generation, FailureClass::Protocol, &error));
                        }
                    }
                }
            }
            LiteEffect::Authorization {
                generation,
                revision,
            } => {
                if let Some(carrier) = self
                    .carrier
                    .as_mut()
                    .filter(|carrier| carrier.generation == generation && carrier.ready)
                    && let Err(error) = carrier.authorize(&mut self.control, revision, origin)
                {
                    return Some(self.lost(generation, FailureClass::Protocol, &error));
                }
            }
            LiteEffect::Reconcile { .. } => (),
            LiteEffect::Fence { generation } => self.fence(generation),
            LiteEffect::Close { generation } => {
                self.fence(generation);
                return Some(LiteEvent::Closed { generation });
            }
        }
        None
    }

    fn fence(&mut self, generation: Generation) {
        if self
            .preparing
            .as_ref()
            .is_some_and(|(key, _)| *key == generation)
        {
            self.preparing = None;
        }
        if self
            .prepared
            .as_ref()
            .is_some_and(|(key, _)| *key == generation)
        {
            self.prepared = None;
        }
        if let Some(carrier) = self
            .carrier
            .as_mut()
            .filter(|carrier| carrier.generation == generation)
        {
            // There is no attested credential + subject cache identity yet.
            // Clear visibility before detaching, even if the next grant is also revision 1.
            let _ = self
                .control
                .set_catalog_scope(generation.get(), None, Duration::ZERO);
            self.control.disconnect(generation.get());
            if let Err(error) = carrier.bindings.disconnect() {
                tracing::debug!(?generation, %error, "Lite carrier fenced after RTC teardown");
            }
            self.carrier = None;
        }
    }

    fn lost(
        &mut self,
        generation: Generation,
        class: FailureClass,
        error: &dyn std::fmt::Display,
    ) -> LiteEvent {
        tracing::debug!(?generation, ?class, %error, "Lite carrier lost");
        self.fence(generation);
        LiteEvent::Lost { generation, class }
    }

    fn reconcile(
        &mut self,
        agent: &mut agent_core::Agent,
        generation: Generation,
        origin: Instant,
    ) -> Result<(), Error> {
        let Some(carrier) = self
            .carrier
            .as_mut()
            .filter(|carrier| carrier.generation == generation && carrier.grant.is_some())
        else {
            return Ok(());
        };
        let snapshot = agent.snapshot();
        let (Some(room), Some(participant)) = (
            snapshot.room_id.as_deref(),
            snapshot.participant_id.as_deref(),
        ) else {
            return Ok(());
        };
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(origin);
        let rooms: BTreeSet<_> = agent
            .lite_catalog_rooms()
            .into_iter()
            .map(str::to_owned)
            .collect();
        for room in carrier.rooms.difference(&rooms) {
            self.control.close_catalog(room);
        }
        for room in rooms.difference(&carrier.rooms) {
            self.control
                .open_catalog(room, elapsed)
                .map_err(rtc_error)?;
        }
        carrier.rooms = rooms;
        let changes = agent
            .reconcile_lite(
                &mut self.control,
                generation.get(),
                room,
                participant,
                carrier.bindings.session().profiles.table(),
                elapsed,
            )
            .map_err(rtc_error)?;
        for change in changes {
            match change {
                BindingChange::Prepare(preparation) => {
                    carrier
                        .bindings
                        .apply(BindingChange::Prepare(preparation.clone()))
                        .map_err(rtc_error)?;
                    let config = match preparation.direction() {
                        Direction::ClientToEdge => {
                            let mut sequence = [0; 2];
                            self.entropy.fill_bytes(&mut sequence);
                            AdapterConfig::ByteSender(byte_record::SendConfig {
                                first_sequence: u16::from_be_bytes(sequence) & 0x7fff,
                                max_udp_bytes: MAX_UDP_PAYLOAD_BYTES.into(),
                            })
                        }
                        Direction::EdgeToClient => {
                            AdapterConfig::ByteReceiver(byte_record::ReceiveConfig {
                                // The admitted mode is supplied by Preparation.
                                mode: TopicMode::Lossy,
                                reorder_delay: Duration::from_millis(60),
                                reorder_distance: 128,
                                buffered_packets: 128,
                                buffered_bytes: 96 * 1024,
                                assembly_lifetime: Duration::from_secs(4),
                            })
                        }
                    };
                    let (prepared, instance) = carrier
                        .bindings
                        .prepare_allocated(
                            &preparation,
                            carrier.connection.as_str(),
                            || Some(self.entropy.next_u32()),
                            now.into_std(),
                            config,
                        )
                        .map_err(rtc_error)?
                        .into_parts();
                    self.control
                        .binding_prepared(&prepared, instance, elapsed)
                        .map_err(rtc_error)?;
                }
                change @ BindingChange::Retire { .. } => {
                    carrier.bindings.apply(change).map_err(rtc_error)?;
                }
            }
        }
        agent.retire_lite_data_publications(&self.control, generation);
        Ok(())
    }

    fn progress(&mut self, origin: Instant) -> (Option<CarrierEvent>, bool) {
        let Some(carrier) = &mut self.carrier else {
            return (None, false);
        };
        let generation = carrier.generation;
        match carrier.drive(&mut self.control, origin) {
            Ok(turn) => turn,
            Err(error) => {
                let class = if matches!(error, udp::Error::Bindings(_)) {
                    FailureClass::Protocol
                } else {
                    FailureClass::Transient
                };
                (
                    Some(CarrierEvent::Lifecycle(
                        self.lost(generation, class, &error),
                    )),
                    false,
                )
            }
        }
    }
}

async fn prepare(entropy: ConnectionEntropy) -> Result<(Prepared, LiteAssociation), Error> {
    let (socket, candidates) = udp::bind_host().await.map_err(rtc_error)?;
    let (attempt, association) =
        ClientAttempt::prepare(candidates, Default::default(), entropy).map_err(rtc_error)?;
    let direction = DirectionCapabilities {
        rtp: RtpCapabilities {
            header_extensions: vec![pulsebeam_rtc::MID_EXTENSION.into()],
            rtcp_modes: vec![RtcpMode::ReducedSize.into()],
            ..Default::default()
        },
        extension_forms: vec![ExtensionForm::OneByte],
        byte_record: Some(ByteRecordCapability {
            clock_rate: BYTE_RECORD_CLOCK_RATE,
            feedback: vec![CCFB.into(), "nack".into()],
            rtx_supported: true,
        }),
    };
    Ok((
        Prepared {
            socket,
            attempt,
            capabilities: DirectionalCapabilities {
                client_to_edge: direction.clone(),
                edge_to_client: direction,
            },
        },
        association.into(),
    ))
}

fn rtc_error(error: impl std::fmt::Display) -> Error {
    Error::Rtc(error.to_string())
}

impl Prepared {
    fn apply(self, generation: Generation, bootstrap: LiteBootstrap) -> Result<Carrier, Error> {
        let key =
            NonZeroU64::new(generation.get()).ok_or_else(|| rtc_error("zero Lite generation"))?;
        let connection = bootstrap.connection_id.clone();
        let now = Instant::now();
        let session = self
            .attempt
            .establish(
                bootstrap.try_into().map_err(rtc_error)?,
                &self.capabilities,
                now.into_std(),
            )
            .map_err(rtc_error)?;
        Ok(Carrier {
            generation,
            connection,
            socket: self.socket,
            bindings: Bindings::new(key, Box::new(session)),
            ready: false,
            deadline: Some(now),
            grant: None,
            ownership: Ownership::default(),
            rooms: BTreeSet::new(),
        })
    }
}

impl Carrier {
    fn authorize(
        &mut self,
        control: &mut LiteControl,
        grant: Option<NonZeroU64>,
        origin: Instant,
    ) -> Result<(), pulsebeam_agent_lite::bindings::Error> {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(origin);
        let generation = self.generation.get();
        if !control.is_connected(generation) {
            self.bindings.attach_control(control, None, elapsed)?;
        }
        if self.grant != grant {
            // Scope is initially empty and cleared on every fence or PATCH.
            // The revision enables fresh queries only within this grant lifetime.
            control.set_catalog_scope(generation, grant, elapsed)?;
            self.grant = grant;
            self.ownership.invalidate(now, grant.is_some());
        }
        Ok(())
    }

    fn next_wake(&self) -> Option<Instant> {
        [
            self.deadline,
            self.ownership.refresh,
            self.ownership.expires,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn successor(&self, grant_revision: NonZeroU64, proof: Option<SuccessorProof>) -> LiteEvent {
        LiteEvent::Successor {
            generation: self.generation,
            connection: self.connection.clone(),
            grant_revision,
            proof,
        }
    }

    fn drive(
        &mut self,
        control: &mut LiteControl,
        origin: Instant,
    ) -> Result<(Option<CarrierEvent>, bool), udp::Error> {
        let now = Instant::now();
        if let Some(grant) = self.grant {
            if self.ownership.expires.is_some_and(|due| due <= now) {
                self.ownership.expires = None;
                self.ownership.refresh = Some(now);
                return Ok((
                    Some(CarrierEvent::Lifecycle(self.successor(grant, None))),
                    true,
                ));
            }
            if self.ownership.refresh.is_some_and(|due| due <= now) {
                self.ownership.refresh = None;
                if self.ownership.pending.is_none() {
                    control
                        .request_ownership(
                            self.generation.get(),
                            now.saturating_duration_since(origin),
                        )
                        .map_err(pulsebeam_agent_lite::bindings::Error::from)?;
                    self.ownership.pending = Some(OwnershipRequest::Current(grant));
                }
            }
        }
        enum Observed {
            Connected,
            Ownership(Option<SuccessorProof>),
            Reconcile,
            Resource(ControlResult, bool),
            Refused(ResourceRefusal),
        }
        match udp::drive(
            &mut self.socket,
            &mut self.bindings,
            control,
            now.into_std(),
            origin.into_std(),
            |bindings, _, event, update| match (event, update) {
                (Event::Connected, _) if !self.ready => Some(Observed::Connected),
                (_, Some(Update::Ownership(proof))) => Some(Observed::Ownership(proof)),
                (_, Some(Update::Catalog { .. })) => Some(Observed::Reconcile),
                (_, Some(Update::Resource(result))) => {
                    let ready = bindings.live(result.resource).is_some();
                    Some(Observed::Resource(result, ready))
                }
                (_, Some(Update::ResourceRefused(refusal))) => Some(Observed::Refused(refusal)),
                _ => None,
            },
        )? {
            udp::Turn::Observed(Observed::Connected) => {
                self.bindings.check_control_ready()?;
                self.ready = true;
                Ok((
                    Some(CarrierEvent::Lifecycle(LiteEvent::Ready {
                        generation: self.generation,
                        connection: self.connection.clone(),
                    })),
                    true,
                ))
            }
            udp::Turn::Observed(Observed::Ownership(proof)) => {
                let result = self.ownership.observe(self.grant, proof, now);
                Ok((
                    result.map(|(grant, proof)| {
                        CarrierEvent::Lifecycle(self.successor(grant, proof))
                    }),
                    true,
                ))
            }
            udp::Turn::Observed(Observed::Reconcile) => {
                Ok((Some(CarrierEvent::Reconcile(self.generation)), true))
            }
            udp::Turn::Observed(Observed::Resource(result, ready)) => Ok((
                Some(CarrierEvent::Resource(self.generation, result, ready)),
                true,
            )),
            udp::Turn::Observed(Observed::Refused(refusal)) => {
                Ok((Some(CarrierEvent::Refused(self.generation, refusal)), true))
            }
            udp::Turn::Yield => Ok((None, true)),
            udp::Turn::Idle(next) => {
                self.deadline = next.map(Instant::from_std);
                Ok((None, false))
            }
            udp::Turn::Closed(reason) => Err(udp::Error::Socket(std::io::Error::other(format!(
                "Lite RTC closed: {reason:?}"
            )))),
        }
    }
}

impl Ownership {
    fn invalidate(&mut self, now: Instant, granted: bool) {
        // LiteControl keeps its request serial across PATCH. Let it settle the
        // outstanding ID, but never deliver that result to the new grant (even
        // if PATCH rejection restored the old grant number).
        if self.pending.is_some() {
            self.pending = Some(OwnershipRequest::Superseded);
        }
        self.expires = None;
        self.refresh = granted.then_some(now);
    }

    fn observe(
        &mut self,
        grant: Option<NonZeroU64>,
        proof: Option<SuccessorProof>,
        now: Instant,
    ) -> Option<(NonZeroU64, Option<SuccessorProof>)> {
        match self.pending.take()? {
            OwnershipRequest::Current(issued) if grant == Some(issued) => {
                let observed = proof.and_then(|proof| {
                    let lifetime = Duration::from_secs(proof.expires_at_unix_seconds())
                        .checked_sub(wall_time())?;
                    (!lifetime.is_zero()).then_some(())?;
                    Some((proof, now.checked_add(lifetime)?))
                });
                self.expires = observed.as_ref().map(|(_, expires)| *expires);
                // Short-lived results need no second refresh before expiry.
                self.refresh = self
                    .expires
                    .and_then(|expires| expires.checked_sub(Duration::from_secs(30)))
                    .filter(|refresh| *refresh > now);
                Some((issued, observed.map(|(proof, _)| proof)))
            }
            _ => {
                self.refresh = grant.map(|_| now);
                None
            }
        }
    }
}

fn unix_now() -> u64 {
    wall_time().as_secs()
}

fn wall_time() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
