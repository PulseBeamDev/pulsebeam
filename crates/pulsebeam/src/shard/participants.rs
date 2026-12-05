use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::num::NonZeroU64;
use std::ops::{Deref, DerefMut};

use pulsebeam_proto::data_control::{
    publisher_observation::Record as PublisherRecord,
    subscriber_observation::Record as SubscriberRecord,
};
use pulsebeam_runtime::{
    rt::readiness::{Readiness, Work},
    time::Instant,
};
use slotmap::SlotMap;

use crate::{
    entity::{ConnectionId, ParticipantId},
    id::ShardId,
    participant::{
        Connection, ConnectionConfig,
        data_fabric::{ReceiverStage, SubscriberLease},
        media_authority::{MediaAuthority, MediaGrant},
    },
    route::NodeTransportAddress,
    shard::router::{FabricLocalBranch, FabricSourceHandle},
};

pub(crate) use crate::keys::ParticipantHandle;

#[derive(Clone, Copy)]
pub(super) struct RtcBinding {
    pub(super) connection: ConnectionId,
    pub(super) participant_id: ParticipantId,
    pub(super) ingress: NodeTransportAddress,
    #[cfg(test)]
    ingress_key: Option<pulsebeam_runtime::rt::Recipient>,
}

pub(crate) struct ParticipantMeta {
    #[cfg(test)]
    binding: RtcBinding,
    connection: Connection,
    pub(super) residence: Option<pulsebeam_runtime::rt::ResidentReservation>,
    #[cfg(test)]
    pub(super) queued_dirty: bool,
    pub(super) blocked_fabric_rtp: BTreeSet<FabricLocalBranch>,
}

impl Deref for ParticipantMeta {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        &self.connection
    }
}

impl DerefMut for ParticipantMeta {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.connection
    }
}

struct TransportEntry {
    address: NodeTransportAddress,
    owner: ParticipantHandle,
    live: bool,
}

/// A revoked transport remains resident until its exact owner settles.
#[derive(Default)]
struct ParticipantIndex {
    by_connection: HashMap<ConnectionId, ParticipantHandle>,
    transports: Vec<Option<TransportEntry>>,
}

impl ParticipantIndex {
    fn install(
        &mut self,
        connection: ConnectionId,
        transport: NodeTransportAddress,
        handle: ParticipantHandle,
    ) {
        let prior = self.by_connection.insert(connection, handle);
        debug_assert!(prior.is_none(), "a connection must be materialized once");
        self.install_transport(transport, handle);
    }

    fn remove(
        &mut self,
        connection: ConnectionId,
        transport: NodeTransportAddress,
        handle: ParticipantHandle,
    ) {
        if self.resolve_connection(connection) == Some(handle) {
            self.by_connection.remove(&connection);
        }
        if let Some(slot) = self.transports.get_mut(transport.route.index())
            && slot
                .as_ref()
                .is_some_and(|entry| entry.address == transport && entry.owner == handle)
        {
            *slot = None;
        }
    }

    fn resolve_connection(&self, connection_id: ConnectionId) -> Option<ParticipantHandle> {
        self.by_connection.get(&connection_id).copied()
    }

    fn transport(&self, address: NodeTransportAddress) -> Option<&TransportEntry> {
        self.transports
            .get(address.route.index())?
            .as_ref()
            .filter(|entry| entry.address == address)
    }

    fn resolve_transport(&self, address: NodeTransportAddress) -> Option<ParticipantHandle> {
        let entry = self.transport(address)?;
        entry.live.then_some(entry.owner)
    }

    fn install_transport(&mut self, address: NodeTransportAddress, handle: ParticipantHandle) {
        let index = address.route.index();
        if index >= self.transports.len() {
            self.transports
                .resize_with(index.saturating_add(1), || None);
        }
        let Some(slot) = self.transports.get_mut(index) else {
            debug_assert!(false, "transport slot must exist after resize");
            return;
        };
        debug_assert!(
            slot.is_none(),
            "the transport owner must settle before slot reuse"
        );
        *slot = Some(TransportEntry {
            address,
            owner: handle,
            live: true,
        });
    }

    fn revoke_transport(&mut self, address: NodeTransportAddress) {
        if let Some(Some(entry)) = self.transports.get_mut(address.route.index())
            && entry.address == address
        {
            entry.live = false;
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "the slot table boxes this enum; box QUIC state only once"
)]
enum ShardOwner {
    #[cfg(test)]
    Rtc(Box<ParticipantMeta>),
    RegisteredRtc(RegisteredRtcBinding),
    Quic(QuicOwner),
}

struct RegisteredRtcBinding {
    transport: RtcBinding,
    authority: Option<MediaAuthority>,
    data_receivers: BTreeMap<FabricLocalBranch, RegisteredDataReceiver>,
}

impl From<RtcBinding> for RegisteredRtcBinding {
    fn from(transport: RtcBinding) -> Self {
        Self {
            transport,
            authority: None,
            data_receivers: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct RegisteredDataReceiver {
    pub(super) stage: ReceiverStage,
    pub(super) reliable: Option<SubscriberLease>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct QuicGrant {
    pub(crate) revision: u64,
    pub(crate) expiry: pulsebeam_core::auth::AuthorizationExpiry,
}

/// Coalesced lifecycle changes, separate from media wakes. Multiple source
/// changes reconcile the bounded resource table once.
#[derive(Clone, Copy, Default)]
pub(super) enum QuicFabricChanges {
    #[default]
    Idle,
    Publication(crate::entity::PublicationKey),
    All,
}

impl QuicFabricChanges {
    pub(super) fn includes(self, publication: crate::entity::PublicationKey) -> bool {
        match self {
            Self::Idle => false,
            Self::Publication(changed) => changed == publication,
            Self::All => true,
        }
    }
}

struct QuicOwner {
    connection: ConnectionId,
    ingress: NodeTransportAddress,
    association: NonZeroU64,
    authorization: QuicAuthorization,
    fabric_changes: QuicFabricChanges,
    fabric_readiness: Readiness<FabricLocalBranch>,
    data_receivers: BTreeMap<FabricLocalBranch, SubscriberLease>,
    data_control: VecDeque<(SubscriberLease, SubscriberRecord)>,
    publisher_control: VecDeque<(FabricSourceHandle, PublisherRecord)>,
    publisher_refresh: VecDeque<(FabricSourceHandle, u32, pulsebeam_runtime::time::Instant)>,
}

struct QuicAuthorization {
    grant: QuicGrant,
    issuer: MediaGrant,
    authority: MediaAuthority,
}

impl QuicAuthorization {
    fn new(grant: QuicGrant) -> Self {
        let (issuer, authority) = MediaGrant::pair(Some(grant.expiry));
        Self {
            grant,
            issuer,
            authority,
        }
    }
}

impl ShardOwner {
    fn ingress(&self) -> NodeTransportAddress {
        match self {
            #[cfg(test)]
            Self::Rtc(meta) => meta.binding.ingress,
            Self::RegisteredRtc(binding) => binding.transport.ingress,
            Self::Quic(owner) => owner.ingress,
        }
    }
}

pub(crate) struct ParticipantRegistry {
    shard_id: ShardId,
    #[cfg(test)]
    pub(super) fixture_gso_segments: usize,
    /// Boxing keeps `SlotMap` growth from copying full participants on the
    /// shard's real-time media thread.
    participants: SlotMap<ParticipantHandle, Box<ShardOwner>>,
    index: ParticipantIndex,
    #[cfg(test)]
    ice_aliases: Option<crate::ice_aliases::IceAliases>,
    ready_quic: BTreeSet<NonZeroU64>,
}

impl ParticipantRegistry {
    pub fn len(&self) -> usize {
        self.participants.len()
    }

    pub fn new(shard_id: ShardId) -> Self {
        Self {
            shard_id,
            #[cfg(test)]
            fixture_gso_segments: 1,
            participants: SlotMap::with_key(),
            index: ParticipantIndex::default(),
            #[cfg(test)]
            ice_aliases: None,
            ready_quic: BTreeSet::new(),
        }
    }

    pub(super) fn reserve_rtc(
        &mut self,
        cfg: &ConnectionConfig,
        ingress: NodeTransportAddress,
    ) -> Option<crate::shard::events::ParticipantBinding> {
        if !self.can_install(cfg.connection_id, ingress) {
            return None;
        }
        let binding = RtcBinding {
            connection: cfg.connection_id,
            participant_id: cfg.participant_id,
            ingress,
            #[cfg(test)]
            ingress_key: None,
        };
        let handle = self
            .participants
            .insert(Box::new(ShardOwner::RegisteredRtc(binding.into())));
        self.index.install(binding.connection, ingress, handle);
        Some(crate::shard::events::ParticipantBinding {
            participant_id: binding.participant_id,
            connection_id: binding.connection,
            handle,
        })
    }

    #[cfg(test)]
    pub(super) fn insert_bound(
        &mut self,
        mut cfg: ConnectionConfig,
        ingress: NodeTransportAddress,
        ingress_key: Option<pulsebeam_runtime::rt::Recipient>,
    ) -> Option<ParticipantHandle> {
        let connection_id = cfg.connection_id;
        if !self.can_install(connection_id, ingress)
            || cfg.residence.as_ref().is_some_and(|reservation| {
                Some(reservation.worker()) != pulsebeam_runtime::rt::current_worker()
            })
        {
            return None;
        }
        let binding = RtcBinding {
            connection: connection_id,
            participant_id: cfg.participant_id,
            ingress,
            ingress_key,
        };
        let residence = cfg.residence.take();
        let connection = Connection::new(cfg, ingress, self.fixture_gso_segments);
        let handle =
            self.participants
                .insert(Box::new(ShardOwner::Rtc(Box::new(ParticipantMeta {
                    binding,
                    connection,
                    residence,
                    queued_dirty: false,
                    blocked_fabric_rtp: BTreeSet::new(),
                }))));
        self.index.install(connection_id, ingress, handle);
        tracing::info!(%connection_id, "participant added to shard");
        Some(handle)
    }

    pub(super) fn can_install(
        &self,
        connection: ConnectionId,
        ingress: NodeTransportAddress,
    ) -> bool {
        ingress.shard() == self.shard_id
            && self.resolve_connection(connection).is_none()
            && self
                .index
                .transports
                .get(ingress.route.index())
                .is_none_or(Option::is_none)
    }

    pub(super) fn insert_quic(
        &mut self,
        connection: ConnectionId,
        ingress: NodeTransportAddress,
        association: NonZeroU64,
        grant: QuicGrant,
    ) -> bool {
        if grant.revision == 0 || !self.can_install(connection, ingress) {
            return false;
        }
        let handle = self
            .participants
            .insert(Box::new(ShardOwner::Quic(QuicOwner {
                connection,
                ingress,
                association,
                authorization: QuicAuthorization::new(grant),
                fabric_changes: QuicFabricChanges::Idle,
                fabric_readiness: Readiness::default(),
                data_receivers: BTreeMap::new(),
                data_control: VecDeque::new(),
                publisher_control: VecDeque::new(),
                publisher_refresh: VecDeque::new(),
            })));
        self.index.install(connection, ingress, handle);
        true
    }

    pub(super) fn connection_id(&self, handle: ParticipantHandle) -> Option<ConnectionId> {
        match self.participants.get(handle)?.as_ref() {
            #[cfg(test)]
            ShardOwner::Rtc(owner) => Some(owner.binding.connection),
            ShardOwner::RegisteredRtc(binding) => Some(binding.transport.connection),
            ShardOwner::Quic(owner) => Some(owner.connection),
        }
    }

    pub(super) fn is_quic_owner(&self, handle: ParticipantHandle) -> bool {
        matches!(
            self.participants.get(handle).map(Box::as_ref),
            Some(ShardOwner::Quic(_))
        )
    }

    fn quic_owner_mut(&mut self, handle: ParticipantHandle) -> Option<&mut QuicOwner> {
        match self.participants.get_mut(handle).map(Box::as_mut)? {
            ShardOwner::Quic(owner) => Some(owner),
            _ => None,
        }
    }

    pub(super) fn register_quic_fabric_reader(
        &mut self,
        handle: ParticipantHandle,
        branch: FabricLocalBranch,
    ) {
        if let Some(owner) = self.quic_owner_mut(handle) {
            owner.fabric_readiness.register(branch);
        }
    }

    pub(super) fn retire_quic_fabric_reader(
        &mut self,
        handle: ParticipantHandle,
        branch: FabricLocalBranch,
    ) {
        if let Some(owner) = self.quic_owner_mut(handle) {
            owner.fabric_readiness.retire(branch);
        }
    }

    pub(super) fn schedule_quic_fabric_reader(
        &mut self,
        handle: ParticipantHandle,
        branch: FabricLocalBranch,
    ) -> bool {
        let Some(owner) = self.quic_owner_mut(handle) else {
            return false;
        };
        let association = owner.association;
        if owner.fabric_readiness.update(
            branch,
            Work {
                read: true,
                ..Work::default()
            },
        ) {
            self.ready_quic.insert(association);
        }
        true
    }

    pub(super) fn rearm_quic_fabric_reader(
        &mut self,
        handle: ParticipantHandle,
        branch: FabricLocalBranch,
    ) {
        if let Some(owner) = self.quic_owner_mut(handle) {
            owner.fabric_readiness.update(
                branch,
                Work {
                    read: true,
                    ..Work::default()
                },
            );
        }
    }

    pub(super) fn pop_quic_fabric_reader(
        &mut self,
        handle: ParticipantHandle,
        now: Instant,
    ) -> Option<FabricLocalBranch> {
        let (branch, _) = self.quic_owner_mut(handle)?.fabric_readiness.take(now)?;
        Some(branch)
    }

    pub(super) fn pop_ready_quic(&mut self) -> Option<NonZeroU64> {
        self.ready_quic.pop_first()
    }

    pub(super) fn quic_fabric_changed(
        &mut self,
        handle: ParticipantHandle,
        publication: crate::entity::PublicationKey,
    ) -> bool {
        let Some(ShardOwner::Quic(owner)) = self.participants.get_mut(handle).map(Box::as_mut)
        else {
            return false;
        };
        match owner.fabric_changes {
            QuicFabricChanges::Idle => {
                owner.fabric_changes = QuicFabricChanges::Publication(publication);
            }
            QuicFabricChanges::Publication(changed) if changed != publication => {
                owner.fabric_changes = QuicFabricChanges::All;
            }
            _ => {}
        }
        self.ready_quic.insert(owner.association);
        true
    }

    pub(super) fn take_quic_fabric_changes(
        &mut self,
        handle: ParticipantHandle,
    ) -> QuicFabricChanges {
        match self.participants.get_mut(handle).map(Box::as_mut) {
            Some(ShardOwner::Quic(owner)) => std::mem::take(&mut owner.fabric_changes),
            _ => QuicFabricChanges::Idle,
        }
    }

    pub(super) fn bind_quic_data_receiver(
        &mut self,
        handle: ParticipantHandle,
        lease: SubscriberLease,
    ) -> bool {
        let Some(ShardOwner::Quic(owner)) = self.participants.get_mut(handle).map(Box::as_mut)
        else {
            return false;
        };
        match owner.data_receivers.entry(lease.branch) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(lease);
                true
            }
            std::collections::btree_map::Entry::Occupied(_) => false,
        }
    }

    pub(super) fn unbind_quic_data_receiver(
        &mut self,
        handle: ParticipantHandle,
        branch: FabricLocalBranch,
    ) {
        if let Some(ShardOwner::Quic(owner)) = self.participants.get_mut(handle).map(Box::as_mut) {
            owner.data_receivers.remove(&branch);
            owner
                .data_control
                .retain(|(lease, _)| lease.branch != branch);
        }
    }

    pub(super) fn enqueue_quic_subscriber_control(
        &mut self,
        handle: ParticipantHandle,
        lease: SubscriberLease,
        record: SubscriberRecord,
    ) -> bool {
        const MAX_PENDING: usize = 64;
        let Some(ShardOwner::Quic(owner)) = self.participants.get_mut(handle).map(Box::as_mut)
        else {
            return false;
        };
        if owner.data_control.len() >= MAX_PENDING
            || owner.data_receivers.get(&lease.branch) != Some(&lease)
        {
            return false;
        }
        owner.data_control.push_back((lease, record));
        self.ready_quic.insert(owner.association);
        true
    }

    pub(super) fn pop_quic_subscriber_control(
        &mut self,
        handle: ParticipantHandle,
    ) -> Option<(SubscriberLease, SubscriberRecord)> {
        let ShardOwner::Quic(owner) = self.participants.get_mut(handle)?.as_mut() else {
            return None;
        };
        owner.data_control.pop_front()
    }

    pub(super) fn enqueue_quic_publisher_control(
        &mut self,
        handle: ParticipantHandle,
        source: FabricSourceHandle,
        record: PublisherRecord,
    ) -> bool {
        const MAX_PENDING: usize = 64;
        let Some(ShardOwner::Quic(owner)) = self.participants.get_mut(handle).map(Box::as_mut)
        else {
            return false;
        };
        if owner.publisher_control.len() >= MAX_PENDING {
            return false;
        }
        owner.publisher_control.push_back((source, record));
        self.ready_quic.insert(owner.association);
        true
    }

    pub(super) fn pop_quic_publisher_control(
        &mut self,
        handle: ParticipantHandle,
    ) -> Option<(FabricSourceHandle, PublisherRecord)> {
        let ShardOwner::Quic(owner) = self.participants.get_mut(handle)?.as_mut() else {
            return None;
        };
        owner.publisher_control.pop_front()
    }

    pub(super) fn enqueue_quic_publisher_refresh(
        &mut self,
        handle: ParticipantHandle,
        source: FabricSourceHandle,
        ssrc: u32,
        now: pulsebeam_runtime::time::Instant,
    ) -> bool {
        let Some(ShardOwner::Quic(owner)) = self.participants.get_mut(handle).map(Box::as_mut)
        else {
            return false;
        };
        let pending = &mut owner.publisher_refresh;
        pending.retain(|(key, _, at)| {
            *key != source && now.saturating_duration_since(*at) < crate::track::KEYFRAME_DEBOUNCE
        });
        if pending.len() >= 8 {
            return false;
        }
        pending.push_back((source, ssrc, now));
        self.ready_quic.insert(owner.association);
        true
    }

    pub(super) fn pop_quic_publisher_refresh(
        &mut self,
        handle: ParticipantHandle,
    ) -> Option<(FabricSourceHandle, u32, pulsebeam_runtime::time::Instant)> {
        let ShardOwner::Quic(owner) = self.participants.get_mut(handle)?.as_mut() else {
            return None;
        };
        owner.publisher_refresh.pop_front()
    }

    pub(super) fn quic_receiver_lease(
        &self,
        handle: ParticipantHandle,
        owned: u64,
    ) -> Option<SubscriberLease> {
        let ShardOwner::Quic(owner) = self.participants.get(handle)?.as_ref() else {
            return None;
        };
        owner
            .data_receivers
            .values()
            .find(|lease| lease.owned == owned)
            .copied()
    }

    pub(super) fn grant_rtc_data_io(
        &mut self,
        handle: ParticipantHandle,
        authority: MediaAuthority,
    ) {
        if let Some(ShardOwner::RegisteredRtc(owner)) =
            self.participants.get_mut(handle).map(Box::as_mut)
        {
            owner.authority = Some(authority);
        }
    }

    pub(super) fn install_rtc_data_receiver(
        &mut self,
        handle: ParticipantHandle,
        branch: FabricLocalBranch,
        route: RegisteredDataReceiver,
    ) -> bool {
        let Some(ShardOwner::RegisteredRtc(owner)) =
            self.participants.get_mut(handle).map(Box::as_mut)
        else {
            return false;
        };
        if owner
            .authority
            .as_ref()
            .is_none_or(|authority| !authority.authorizes_now())
        {
            return false;
        }
        owner.data_receivers.insert(branch, route);
        true
    }

    pub(super) fn rtc_data_receiver(
        &self,
        handle: ParticipantHandle,
        branch: FabricLocalBranch,
    ) -> Option<RegisteredDataReceiver> {
        let ShardOwner::RegisteredRtc(owner) = self.participants.get(handle)?.as_ref() else {
            return None;
        };
        if !owner.authority.as_ref()?.authorizes_now() {
            return None;
        }
        owner.data_receivers.get(&branch).copied()
    }

    pub(super) fn reliable_receiver(
        &self,
        handle: ParticipantHandle,
        branch: FabricLocalBranch,
        unix_now: Option<u64>,
    ) -> Option<SubscriberLease> {
        match self.participants.get(handle)?.as_ref() {
            #[cfg(test)]
            ShardOwner::Rtc(owner) => owner.reliable_subscriber_branch(branch),
            ShardOwner::Quic(owner)
                if self.quic_owner_authorized(handle, owner.association, unix_now?) =>
            {
                owner.data_receivers.get(&branch).copied()
            }
            ShardOwner::RegisteredRtc(_) => self.rtc_data_receiver(handle, branch)?.reliable,
            ShardOwner::Quic(_) => None,
        }
    }

    pub(super) fn current_quic_owner_authorized(
        &self,
        handle: ParticipantHandle,
        now: u64,
    ) -> bool {
        let Some(ShardOwner::Quic(owner)) = self.participants.get(handle).map(Box::as_ref) else {
            return false;
        };
        self.quic_owner_authorized(handle, owner.association, now)
    }

    pub(super) fn quic_owner_authorized(
        &self,
        handle: ParticipantHandle,
        association: NonZeroU64,
        now: u64,
    ) -> bool {
        matches!(self.participants.get(handle).map(Box::as_ref),
            Some(ShardOwner::Quic(owner)) if owner.association == association
                && self.resolve_transport(owner.ingress) == Some(handle)
                && owner.authorization.authority.authorizes(now))
    }

    pub(super) fn quic_output_authority(
        &self,
        handle: ParticipantHandle,
        association: NonZeroU64,
    ) -> Option<&MediaAuthority> {
        match self.participants.get(handle)?.as_ref() {
            ShardOwner::Quic(owner)
                if owner.association == association
                    && self.resolve_transport(owner.ingress) == Some(handle) =>
            {
                Some(&owner.authorization.authority)
            }
            _ => None,
        }
    }

    pub(super) fn quic_grant(
        &self,
        connection: ConnectionId,
        ingress: NodeTransportAddress,
        association: NonZeroU64,
        now: u64,
    ) -> Option<QuicGrant> {
        let handle = self.resolve_transport(ingress)?;
        let ShardOwner::Quic(owner) = self.participants.get(handle)?.as_ref() else {
            return None;
        };
        (owner.connection == connection
            && owner.association == association
            && owner.authorization.authority.authorizes(now))
        .then_some(owner.authorization.grant)
    }

    pub(super) fn update_quic_grant(
        &mut self,
        connection: ConnectionId,
        ingress: NodeTransportAddress,
        association: NonZeroU64,
        grant: QuicGrant,
    ) -> bool {
        let Some(handle) = self.resolve_quic(connection, ingress, association) else {
            return false;
        };
        if self.resolve_transport(ingress) != Some(handle) {
            return false;
        }
        let Some(ShardOwner::Quic(owner)) = self.participants.get_mut(handle).map(Box::as_mut)
        else {
            return false;
        };
        if owner.authorization.grant.revision.checked_add(1) != Some(grant.revision) {
            return false;
        }
        owner.authorization = QuicAuthorization::new(grant);
        true
    }

    pub(super) fn revoke_quic_transport(
        &mut self,
        connection: ConnectionId,
        ingress: NodeTransportAddress,
    ) -> Option<ParticipantHandle> {
        let handle = self.resolve_connection(connection)?;
        let ShardOwner::Quic(owner) = self.participants.get(handle)?.as_ref() else {
            return None;
        };
        if owner.ingress != ingress {
            return None;
        }
        owner.authorization.issuer.fence();
        self.index.revoke_transport(ingress);
        Some(handle)
    }

    pub(super) fn retire_quic(
        &mut self,
        connection: ConnectionId,
        ingress: NodeTransportAddress,
        association: NonZeroU64,
    ) {
        if let Some(handle) = self.resolve_quic(connection, ingress, association) {
            self.remove_quic_owner(handle, connection, ingress);
        }
    }

    pub(super) fn resolve_quic(
        &self,
        connection: ConnectionId,
        ingress: NodeTransportAddress,
        association: NonZeroU64,
    ) -> Option<ParticipantHandle> {
        let handle = self.resolve_connection(connection)?;
        matches!(self.participants.get(handle).map(Box::as_ref),
            Some(ShardOwner::Quic(owner)) if owner.ingress == ingress && owner.association == association)
            .then_some(handle)
    }

    fn remove_quic_owner(
        &mut self,
        handle: ParticipantHandle,
        connection: ConnectionId,
        ingress: NodeTransportAddress,
    ) {
        self.participants.remove(handle);
        self.index.remove(connection, ingress, handle);
    }

    pub(super) fn remove(
        &mut self,
        connection: ConnectionId,
        address: NodeTransportAddress,
    ) -> Option<RtcBinding> {
        let handle = self.resolve_connection(connection)?;
        let owner = self.participants.get(handle)?.as_ref();
        if owner.ingress() != address {
            return None;
        }
        if matches!(owner, ShardOwner::Quic(_)) {
            self.remove_quic_owner(handle, connection, address);
            return None;
        }
        self.remove_handle(handle)
    }

    fn remove_handle(&mut self, handle: ParticipantHandle) -> Option<RtcBinding> {
        let binding = *self.rtc_binding(handle)?;
        self.participants.remove(handle)?;
        self.index
            .remove(binding.connection, binding.ingress, handle);
        Some(binding)
    }

    pub(super) fn rtc_binding(&self, handle: ParticipantHandle) -> Option<&RtcBinding> {
        match self.participants.get(handle)?.as_ref() {
            #[cfg(test)]
            ShardOwner::Rtc(meta) => Some(&meta.binding),
            ShardOwner::RegisteredRtc(binding) => Some(&binding.transport),
            ShardOwner::Quic(_) => None,
        }
    }

    #[cfg(test)]
    pub(super) fn take_rtc_for_registration(
        &mut self,
        handle: ParticipantHandle,
    ) -> Option<Connection> {
        let owner = self.participants.get_mut(handle)?;
        let ShardOwner::Rtc(meta) = &**owner else {
            return None;
        };
        let binding = meta.binding;
        let ShardOwner::Rtc(meta) =
            std::mem::replace(&mut **owner, ShardOwner::RegisteredRtc(binding.into()))
        else {
            return None;
        };
        Some(meta.connection)
    }

    pub(super) fn resolve_rtc(
        &self,
        connection: ConnectionId,
        transport: NodeTransportAddress,
    ) -> Option<ParticipantHandle> {
        let handle = self.resolve_connection(connection)?;
        (self.rtc_binding(handle)?.ingress == transport).then_some(handle)
    }

    pub(super) fn holds_transport(
        &self,
        connection: ConnectionId,
        address: NodeTransportAddress,
    ) -> bool {
        self.index.transport(address).is_some()
            || self
                .resolve_connection(connection)
                .and_then(|handle| self.participants.get(handle))
                .is_some_and(|owner| owner.ingress() == address)
    }

    #[cfg(test)]
    pub(super) fn resolves_addressed_rtc(
        &self,
        target: crate::ice_aliases::Target,
        recipient: pulsebeam_runtime::rt::Recipient,
    ) -> bool {
        self.resolve_rtc(target.connection, target.address)
            .and_then(|handle| self.rtc_binding(handle)?.ingress_key)
            == Some(recipient)
    }

    pub fn resolve_connection(&self, connection_id: ConnectionId) -> Option<ParticipantHandle> {
        self.index.resolve_connection(connection_id)
    }

    pub fn resolve_mut(&mut self, key: ParticipantHandle) -> Option<&mut ParticipantMeta> {
        match self.participants.get_mut(key)?.as_mut() {
            #[cfg(test)]
            ShardOwner::Rtc(meta) => Some(meta.as_mut()),
            ShardOwner::RegisteredRtc(_) | ShardOwner::Quic(_) => None,
        }
    }

    pub fn resolve_transport(&self, address: NodeTransportAddress) -> Option<ParticipantHandle> {
        self.index.resolve_transport(address)
    }

    pub fn revoke_transport(&mut self, address: NodeTransportAddress) {
        self.index.revoke_transport(address);
    }

    #[cfg(test)]
    pub(super) fn set_ice_aliases(&mut self, aliases: crate::ice_aliases::IceAliases) {
        self.ice_aliases = Some(aliases);
    }

    #[cfg(test)]
    pub(super) fn accepts_tcp_bootstrap(
        &self,
        route: crate::ice_tcp::FlowRoute,
        packet: &[u8],
    ) -> bool {
        let Some(aliases) = &self.ice_aliases else {
            return route.connection.is_none();
        };
        aliases
            .resolve_addressed(0, 0, packet)
            .ok()
            .flatten()
            .is_some_and(|entry| {
                entry.target.address == route.address
                    && route.connection == Some(entry.target.connection)
                    && route.recipient == Some(entry.port.key())
                    && self.resolves_addressed_rtc(entry.target, entry.port.key())
            })
    }

    pub(super) fn authenticated_target(
        &self,
        key: ParticipantHandle,
    ) -> Option<crate::ice_aliases::Target> {
        let binding = self.rtc_binding(key)?;
        (self.resolve_transport(binding.ingress) == Some(key)).then_some(
            crate::ice_aliases::Target {
                address: binding.ingress,
                connection: binding.connection,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::*;

    fn value_size<K: slotmap::Key, V>(_: &SlotMap<K, V>) -> usize {
        std::mem::size_of::<V>()
    }

    /// The registry's element stride is a pointer, not a participant.
    ///
    /// `SlotMap` is a dense `Vec` indexed by the handle, so whatever it holds
    /// is what gets memcpied every time the map grows — on the shard's
    /// `SCHED_FIFO` thread, with media flowing. Storing the participant inline
    /// made that ~2.7MB in one go at 500 participants; a pointer makes it 8KB.
    ///
    /// This is a stride check rather than a style check: if `ParticipantMeta`
    /// ever shrinks to something a `Vec` can carry, the indirection can go and
    /// this assertion is the place to reconsider it.
    #[test]
    fn the_registry_holds_participants_behind_a_pointer() {
        let registry = ParticipantRegistry::new(ShardId::new(0));
        assert_eq!(
            value_size(&registry.participants),
            std::mem::size_of::<usize>(),
            "the participant registry must store a pointer per slot"
        );
        assert!(
            std::mem::size_of::<ParticipantMeta>() > 4096,
            "a participant is small enough to inline now; revisit the Box and this test"
        );
    }

    #[test]
    fn rtc_dispatch_and_retirement_use_exact_transport_and_connection() {
        use crate::control::{NegotiatedResources, controller::SignalingProtocol};
        use crate::entity::{ConnectionScope, ProjectRoomKey, RoomId};
        use crate::route::TransportRoute;

        let shard = ShardId::new(0);
        let room = ProjectRoomKey::fixture(RoomId::new("stage").unwrap());
        let participant = crate::entity::fixture_participant_id();
        let mut registry = ParticipantRegistry::new(shard);
        let aliases = crate::ice_aliases::IceAliases::new();
        let mut writer = crate::ice_aliases::IceAliasWriter::new(aliases.clone());
        registry.set_ice_aliases(aliases.clone());
        let mut install = |scope, index| {
            let connection_id = ConnectionId::new();
            let transport = NodeTransportAddress::new(TransportRoute::new(shard, index), 1);
            let candidate = crate::ice_aliases::Target {
                address: transport,
                connection: connection_id,
            };
            let alias = writer
                .reserve(candidate, pulsebeam_runtime::time::Instant::now())
                .unwrap();
            let handle = registry.insert_bound(
                ConnectionConfig {
                    residence: None,
                    scope,
                    participant_id: participant,
                    connection_id,
                    profile: SignalingProtocol::State,
                    authorization_expiry: None,
                    rtc: crate::control::application_only_test_connection(),
                    resources: NegotiatedResources::empty_for_test(),
                },
                transport,
                writer.ingress(candidate).map(|port| port.key()),
            );
            assert!(writer.activate(candidate));
            (connection_id, transport, handle.unwrap(), alias)
        };
        let roomless = ConnectionScope {
            project: room.project,
            room: None,
        };
        let (first, first_transport, first_handle, (token, epoch)) = install(roomless, 1);
        let (joined, joined_transport, joined_handle, _) = install(room.into(), 2);
        let (second, second_transport, second_handle, _) = install(roomless, 3);
        assert_eq!(registry.len(), 3);
        assert_eq!(registry.resolve_connection(first), Some(first_handle));
        assert_eq!(registry.resolve_connection(second), Some(second_handle));
        assert!(registry.remove(first, second_transport).is_none());

        let candidate = crate::ice_aliases::Target {
            address: first_transport,
            connection: first,
        };
        let first_stun = crate::ice_aliases::fixture_stun_request(pulsebeam_steer::IceUfrag::new(
            0, 0, token, epoch,
        ));
        let ingress = aliases
            .resolve_addressed(0, 0, &first_stun)
            .unwrap()
            .unwrap();
        assert!(registry.resolves_addressed_rtc(ingress.target, ingress.port.key()));
        let wrong = writer
            .ingress(crate::ice_aliases::Target {
                address: second_transport,
                connection: second,
            })
            .unwrap();
        assert!(!registry.resolves_addressed_rtc(ingress.target, wrong.key()));
        let (flow, _writer) = crate::ice_tcp::fixture(
            first_transport,
            "127.0.0.1:3478".parse().unwrap(),
            "127.0.0.1:5000".parse().unwrap(),
            1,
        );
        let route = crate::ice_tcp::FlowRoute {
            connection: Some(first),
            recipient: Some(ingress.port.key()),
            ..flow.route
        };
        assert!(registry.accepts_tcp_bootstrap(route, &first_stun));
        assert!(!registry.accepts_tcp_bootstrap(
            crate::ice_tcp::FlowRoute {
                connection: Some(second),
                ..route
            },
            &first_stun
        ));
        writer.withdraw(candidate);
        assert!(!registry.accepts_tcp_bootstrap(route, &first_stun));

        registry.revoke_transport(first_transport);
        assert!(registry.resolve_transport(first_transport).is_none());
        let binding = registry.remove(first, first_transport).unwrap();
        assert_eq!(binding.ingress, first_transport);
        assert!(registry.resolve_connection(first).is_none());
        assert_eq!(
            registry.resolve_transport(second_transport),
            Some(second_handle)
        );
        assert_eq!(registry.resolve_connection(joined), Some(joined_handle));
        assert_eq!(
            registry.resolve_transport(joined_transport),
            Some(joined_handle)
        );
    }

    #[test]
    fn quic_owner_uses_shared_indexes_and_requires_exact_retirement() {
        let shard = ShardId::new(0);
        let mut registry = ParticipantRegistry::new(shard);
        let connection = ConnectionId::from_bytes([1; 16]);
        let route = crate::route::TransportRoute::new(shard, 7);
        let address = NodeTransportAddress::new(route, 1);
        let serial = NonZeroU64::MIN;
        let grant = QuicGrant {
            revision: 1,
            expiry: pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(100),
        };
        assert!(registry.insert_quic(connection, address, serial, grant));
        let handle = registry.resolve_connection(connection).unwrap();
        assert_eq!(registry.resolve_transport(address), Some(handle));
        assert!(registry.resolve_mut(handle).is_none());
        assert!(!registry.insert_quic(connection, address, serial, grant));
        assert!(
            registry
                .quic_grant(connection, address, serial, 100)
                .is_none()
        );
        let next = QuicGrant {
            revision: 2,
            expiry: pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(200),
        };
        assert!(!registry.update_quic_grant(
            connection,
            address,
            serial,
            QuicGrant {
                revision: 3,
                ..next
            },
        ));
        assert!(!registry.update_quic_grant(
            connection,
            address,
            NonZeroU64::new(2).unwrap(),
            next
        ));
        assert!(
            registry
                .quic_grant(connection, address, serial, 100)
                .is_none()
        );
        assert!(registry.update_quic_grant(connection, address, serial, next));
        assert!(!registry.update_quic_grant(connection, address, serial, grant));
        assert_eq!(
            registry
                .quic_grant(connection, address, serial, 100)
                .unwrap()
                .revision,
            2
        );
        registry.retire_quic(connection, address, NonZeroU64::new(2).unwrap());
        assert_eq!(registry.resolve_connection(connection), Some(handle));
        registry.retire_quic(connection, address, serial);
        assert_eq!(registry.resolve_connection(connection), None);
        assert_eq!(registry.resolve_transport(address), None);
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn stale_transport_retirement_cannot_remove_a_replacement_handle() {
        let shard = ShardId::new(0);
        let route = crate::route::TransportRoute::new(shard, 7);
        let old_address = NodeTransportAddress::new(route, 1);
        let replacement_address = NodeTransportAddress::new(route, 2);
        let mut handles = SlotMap::<ParticipantHandle, ()>::with_key();
        let old_handle = handles.insert(());
        let replacement_handle = handles.insert(());
        let mut index = ParticipantIndex::default();

        index.install_transport(old_address, old_handle);
        assert_eq!(index.resolve_transport(old_address), Some(old_handle));
        assert_eq!(index.resolve_transport(replacement_address), None);

        index.revoke_transport(old_address);
        assert_eq!(index.resolve_transport(old_address), None);
        assert!(index.transport(old_address).is_some());
        index.remove(ConnectionId::from_bytes([1; 16]), old_address, old_handle);
        index.install_transport(replacement_address, replacement_handle);
        index.revoke_transport(old_address);

        assert_eq!(index.resolve_transport(old_address), None);
        assert_eq!(
            index.resolve_transport(replacement_address),
            Some(replacement_handle)
        );
    }
}
