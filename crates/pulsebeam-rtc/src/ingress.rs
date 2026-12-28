#![allow(
    clippy::disallowed_types,
    reason = "MediaPacket's reviewed immutable Bytes and Arc contract is constructed at ingress"
)]
#![allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    reason = "all indexes derive from bounded negotiated facts and mapper arithmetic deliberately uses RTP wrapping"
)]

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::Bound,
    sync::Arc,
    time::Instant,
};

use bytes::Bytes;

use crate::{
    AuthenticatedRtp, EcnCodepoint, EncodingInfo, EncodingRetireReason, EncodingStats, Event,
    PacketFeedbackKind, RtpHeader, RtpPacket as ReceivedRtp, RtpReceiveCodec, SenderReport,
    negotiation::IngressMediaFacts,
    packet::RtpPacket,
    receive_feedback::ReceiveFeedback,
    receive_stream::ReceiveStream,
    rtcp::{self, FeedbackBatch, LifecycleFact, RepairRequest},
    rtp::RtpObserver,
    transport::PathEpoch,
};

mod control;
mod events;
mod runtime;

const MAX_RECORDS: usize = 256;
// Both ingress terminal identities and the transport's pre-unprotect fence retain the SSRC.
pub(crate) const SSRC_GUARD_BYTES: usize = std::mem::size_of::<[u32; 2]>();

pub(crate) struct IngressOwner {
    media: BTreeMap<u64, IngressMediaFacts>,
    media_by_mid: BTreeMap<(Box<str>, u64), bool>,
    active: BTreeSet<u64>,
    next_media: Option<u64>,
    encodings_by_media: BTreeMap<u64, BTreeSet<u32>>,
    strict: bool,
    receiver_ssrc: u32,
    receiver_cname: [u8; 32],
    receiver_compound_queued: bool,
    receive_feedback: ReceiveFeedback,
    control_cursor: Option<u32>,
    encodings: BTreeMap<u32, Encoding>,
    terminal_ssrcs: BTreeSet<u32>,
    media_by_ssrc: BTreeMap<u32, u64>,
    declared_primary: BTreeMap<u32, u64>,
    encoding_by_rid: BTreeMap<u64, BTreeMap<Box<str>, u32>>,
    repair_by_ssrc: BTreeMap<u32, u32>,
    mid_extension_id: Option<u8>,
    mid_candidates: BTreeMap<u64, u8>,
    events: VecDeque<QueuedEvent>,
    feedback: VecDeque<control::Feedback>,
    repair: VecDeque<RepairRequest>,
    keyframes: VecDeque<rtcp::KeyframeRequest>,
    max_bytes: usize,
    max_runtime_bytes: usize,
    runtime_bytes: usize,
    guard_bytes: usize,
    runtime_reservations: BTreeMap<u32, usize>,
    queued_media_bytes: usize,
    dropped: u64,
}

pub(crate) struct IngressUpdate {
    new_media: BTreeMap<u64, IngressMediaFacts>,
    removed: BTreeSet<u64>,
    active: BTreeMap<u64, bool>,
    remap: BTreeMap<u32, u64>,
    identities: BTreeSet<u32>,
    next_media: Option<u64>,
    runtime: BTreeMap<u32, Option<usize>>,
    runtime_bytes: usize,
    guard_bytes: usize,
    event_reservation: Option<events::Reservation>,
}

struct QueuedEvent {
    event: Event,
    retained_bytes: usize,
    owned_bytes: usize,
}

struct Encoding {
    media: u64,
    ssrc: Option<u32>,
    repair_ssrc: Option<u32>,
    rid: Option<Box<str>>,
    retired: bool,
    payload_type: u8,
    receiver: ReceiveStream,
    last_fir: Option<(Instant, u8)>,
}

impl IngressOwner {
    pub(crate) fn new(
        media: Box<[IngressMediaFacts]>,
        max_bytes: usize,
        max_runtime_bytes: usize,
        receiver_ssrc: u32,
        receiver_cname: [u8; 32],
        mut receive_feedback: ReceiveFeedback,
    ) -> Result<Self, crate::AcceptError> {
        let media: BTreeMap<_, _> = media
            .into_vec()
            .into_iter()
            .enumerate()
            .map(|(key, facts)| (key as u64, facts))
            .collect();
        let (runtime_reservations, runtime_bytes, guard_bytes) =
            runtime::bootstrap(&media, max_runtime_bytes)?;
        let feedback_bytes = receive_feedback
            .reserve(max_runtime_bytes.saturating_sub(runtime_bytes))
            .ok_or(crate::AcceptError::SessionLimitExceeded)?;
        let runtime_bytes = runtime_bytes
            .checked_add(feedback_bytes)
            .ok_or(crate::AcceptError::SessionLimitExceeded)?;
        let active = media.keys().copied().collect();
        let next_media = media
            .last_key_value()
            .map_or(Some(0), |(&key, _)| key.checked_add(1));
        let media_by_mid = media
            .iter()
            .map(|(&key, facts)| ((facts.mid.clone(), key), true))
            .collect();
        let mut owner = Self {
            media,
            active,
            next_media,
            encodings_by_media: BTreeMap::new(),
            media_by_mid,
            strict: false,
            receiver_ssrc,
            receiver_cname,
            receiver_compound_queued: false,
            receive_feedback,
            control_cursor: None,
            encodings: BTreeMap::new(),
            terminal_ssrcs: BTreeSet::new(),
            media_by_ssrc: BTreeMap::new(),
            declared_primary: BTreeMap::new(),
            encoding_by_rid: BTreeMap::new(),
            repair_by_ssrc: BTreeMap::new(),
            mid_extension_id: None,
            mid_candidates: BTreeMap::new(),
            events: VecDeque::new(),
            feedback: VecDeque::new(),
            repair: VecDeque::new(),
            keyframes: VecDeque::new(),
            max_bytes,
            max_runtime_bytes,
            runtime_bytes,
            guard_bytes,
            runtime_reservations,
            queued_media_bytes: 0,
            dropped: 0,
        };
        let events = owner
            .prepare_events(owner.runtime_bytes, owner.runtime_reservations.len(), 0)
            .ok_or(crate::AcceptError::SessionLimitExceeded)?;
        owner.runtime_bytes = events.commit(&mut owner.events);
        for key in 0..owner.media.len() {
            owner.index_media(key as u64);
        }
        owner.mid_extension_id = owner.mid_candidates.first_key_value().map(|(_, id)| *id);
        Ok(owner)
    }

    pub(crate) fn set_feedback_profile(
        &mut self,
        profile: PacketFeedbackKind,
    ) -> Result<(), crate::RtpConfigurationError> {
        let base = self
            .runtime_bytes
            .checked_sub(self.receive_feedback.storage_bytes())
            .ok_or(crate::RtpConfigurationError::ConnectionState)?;
        let available = self
            .max_runtime_bytes
            .checked_sub(base)
            .ok_or(crate::RtpConfigurationError::Capacity)?;
        let bytes = self
            .receive_feedback
            .set_profile(profile, available)
            .ok_or(crate::RtpConfigurationError::Capacity)?;
        self.runtime_bytes = base + bytes;
        Ok(())
    }

    pub(crate) fn stage_configuration(
        &self,
        desired: &[(crate::rtp_config::PhysicalBinding, bool)],
        removed: &[u32],
        scope: impl Into<crate::rtp_config::ConfigurationScope>,
    ) -> Result<IngressUpdate, crate::RtpConfigurationError> {
        use crate::{RtpConfigurationError as Error, rtp_config::ConfigurationScope};
        let scope = scope.into();
        let mut update = IngressUpdate {
            new_media: BTreeMap::new(),
            removed: BTreeSet::new(),
            active: if scope == ConfigurationScope::Bootstrap {
                self.media.keys().map(|&key| (key, false)).collect()
            } else {
                BTreeMap::new()
            },
            remap: BTreeMap::new(),
            identities: BTreeSet::new(),
            next_media: self.next_media,
            runtime: BTreeMap::new(),
            runtime_bytes: self.runtime_bytes,
            guard_bytes: self.guard_bytes,
            event_reservation: None,
        };
        for (physical, active) in desired.iter().filter(|(physical, _)| !physical.outbound) {
            let encoding = physical.encoding();
            let identities: Vec<_> = std::iter::once(encoding.primary)
                .chain(encoding.repair)
                .collect();
            if identities
                .iter()
                .any(|ssrc| self.terminal_ssrcs.contains(ssrc))
            {
                return Err(Error::Collision);
            }
            update.identities.extend(identities.iter().copied());
            let owners: BTreeSet<_> = identities
                .iter()
                .filter_map(|ssrc| self.media_by_ssrc.get(ssrc).copied())
                .collect();
            if owners.len() > 1 {
                return Err(Error::Collision);
            }
            let mut facts = physical.ingress_facts();
            let bootstrap: BTreeSet<_> = self
                .media_by_mid
                .range((facts.mid.clone(), 0)..=(facts.mid.clone(), u64::MAX))
                .filter_map(|((_, key), bootstrap)| bootstrap.then_some(*key))
                .collect();
            // Typed adoption can narrow a bootstrap extmap but cannot signal a
            // different extension form or replace established SDP attributes.
            if let Some(previous) = owners
                .first()
                .or_else(|| bootstrap.first())
                .and_then(|key| self.media.get(key))
                .filter(|previous| previous.mid == facts.mid && previous.kind == facts.kind)
            {
                if !facts.payloads.iter().all(|codec| {
                    previous.payload(codec.payload_type).is_some_and(|old| {
                        old.channels == codec.channels
                            && old.clock_rate == codec.clock_rate
                            && old.profile == codec.profile
                            && old.feedback.permits(codec.feedback)
                    })
                }) || previous.rtcp_reduced_size != facts.rtcp_reduced_size
                    || physical
                        .binding
                        .extmap_allow_mixed
                        .is_some_and(|mixed| mixed != previous.allow_mixed_extensions)
                {
                    return Err(Error::Collision);
                }
                facts.allow_mixed_extensions = previous.allow_mixed_extensions;
                for extension in &mut facts.extensions {
                    if let Some(known) = previous
                        .extensions
                        .iter()
                        .find(|known| known.id == extension.id && known.uri == extension.uri)
                    {
                        extension.attributes.clone_from(&known.attributes);
                    }
                }
            }
            if let Some(&owner) = owners.first() {
                let old = self.media.get(&owner).ok_or(Error::ConnectionState)?;
                let known_repair = self
                    .encodings
                    .get(&encoding.primary)
                    .and_then(|source| source.repair_ssrc)
                    .or_else(|| {
                        old.ssrc_repairs
                            .iter()
                            .find(|(_, primary)| *primary == encoding.primary)
                            .map(|(repair, _)| *repair)
                    });
                if self.repair_by_ssrc.contains_key(&encoding.primary)
                    || old
                        .ssrc_repairs
                        .iter()
                        .any(|(repair, _)| *repair == encoding.primary)
                    || known_repair.is_some() && known_repair != encoding.repair
                    || self
                        .encodings
                        .get(&encoding.primary)
                        .and_then(|source| source.rid.as_deref())
                        .is_some_and(|rid| Some(rid) != encoding.rid.as_deref())
                    || encoding.repair.is_some_and(|repair| {
                        self.encodings.contains_key(&repair)
                            || old.ssrcs.contains(&repair)
                                && !old.ssrc_repairs.iter().any(|(known, _)| *known == repair)
                            || self
                                .repair_by_ssrc
                                .get(&repair)
                                .is_some_and(|primary| *primary != encoding.primary)
                            || old.ssrc_repairs.iter().any(|(known, primary)| {
                                *known == repair && *primary != encoding.primary
                            })
                    })
                {
                    return Err(Error::Collision);
                }
                if *old == facts && !bootstrap.contains(&owner) {
                    update.active.insert(owner, *active);
                    continue;
                }
                if self.strict && !bootstrap.contains(&owner)
                    || old.mid != facts.mid
                    || old.kind != facts.kind
                    || old.rtcp_cname.is_some() && old.rtcp_cname != facts.rtcp_cname
                    || !facts.repairs.iter().all(|p| old.repairs.contains(p))
                    || !facts.extensions.iter().all(|p| old.extensions.contains(p))
                {
                    return Err(Error::Collision);
                }
            }
            for owner in bootstrap {
                update.active.remove(&owner);
                update.removed.insert(owner);
            }
            let key = update.next_media.ok_or(Error::Capacity)?;
            update.next_media = key.checked_add(1);
            if let Some(observed) = self.encodings.get(&encoding.primary) {
                if !owners.contains(&observed.media) {
                    return Err(Error::Collision);
                }
                update.remap.insert(encoding.primary, key);
            }
            update.new_media.insert(key, facts);
            update.active.insert(key, *active);
        }
        for primary in removed {
            let key = self.declared_primary.get(primary).ok_or(Error::Invalid)?;
            if update.active.contains_key(key) {
                return Err(Error::Invalid);
            }
            update.removed.insert(*key);
        }
        if scope == ConfigurationScope::Complete
            || !self.strict && scope != ConfigurationScope::Bootstrap
        {
            update.removed.extend(
                self.media
                    .keys()
                    .filter(|key| !update.active.contains_key(key))
                    .copied(),
            );
        }
        self.stage_runtime(&mut update)?;
        Ok(update)
    }

    pub(crate) fn retiring_ssrcs(&self, update: &IngressUpdate) -> BTreeSet<u32> {
        let mut retired = BTreeSet::new();
        for key in &update.removed {
            let Some(facts) = self.media.get(key) else {
                continue;
            };
            if let Some(owned) = self.encodings_by_media.get(key) {
                for primary in owned {
                    if update.remap.contains_key(primary) {
                        continue;
                    }
                    if let Some(encoding) = self
                        .encodings
                        .get(primary)
                        .filter(|encoding| encoding.media == *key)
                    {
                        retired.insert(*primary);
                        retired.extend(encoding.repair_ssrc.or_else(|| {
                            facts
                                .ssrc_repairs
                                .iter()
                                .find(|(_, source)| source == primary)
                                .map(|(repair, _)| *repair)
                        }));
                    }
                }
            }
            retired.extend(
                facts
                    .ssrcs
                    .iter()
                    .copied()
                    .chain(facts.ssrc_repairs.iter().map(|(repair, _)| *repair))
                    .filter(|ssrc| !update.identities.contains(ssrc)),
            );
        }
        retired
    }

    pub(crate) fn commit_configuration(&mut self, update: IngressUpdate) -> Vec<u32> {
        if let Some(events) = update.event_reservation {
            let total = events.commit(&mut self.events);
            debug_assert_eq!(total, update.runtime_bytes);
        }
        for &key in update.removed.iter().chain(update.active.keys()) {
            self.unindex_media(key);
        }
        self.media_by_mid.extend(
            update
                .new_media
                .iter()
                .map(|(&key, facts)| ((facts.mid.clone(), key), false)),
        );
        self.media.extend(update.new_media);
        for (ssrc, media) in update.remap {
            if let Some(encoding) = self.encodings.get_mut(&ssrc) {
                let old = encoding.media;
                encoding.media = media;
                encoding.receiver.set_nack(
                    self.media[&media]
                        .payload(encoding.payload_type)
                        .is_some_and(|codec| codec.feedback.nack),
                );
                if let Some(owned) = self.encodings_by_media.get_mut(&old) {
                    owned.remove(&ssrc);
                }
                self.encodings_by_media
                    .entry(media)
                    .or_default()
                    .insert(ssrc);
            }
        }
        let mut retired = BTreeSet::new();
        for key in update.removed {
            self.active.remove(&key);
            self.encoding_by_rid.remove(&key);
            if let Some(encodings) = self.encodings_by_media.remove(&key) {
                for ssrc in encodings {
                    if self
                        .encodings
                        .get(&ssrc)
                        .is_some_and(|encoding| encoding.media == key)
                        && let Ok(identities) = self.retire(ssrc)
                    {
                        retired.extend(identities.into_iter().flatten());
                    }
                }
            }
            if let Some(facts) = self.media.remove(&key) {
                self.media_by_mid.remove(&(facts.mid.clone(), key));
                for ssrc in facts
                    .ssrcs
                    .iter()
                    .copied()
                    .chain(facts.ssrc_repairs.iter().map(|(repair, _)| *repair))
                {
                    if !update.identities.contains(&ssrc) {
                        self.terminal_ssrcs.insert(ssrc);
                        retired.insert(ssrc);
                    }
                }
            }
        }
        for (key, active) in update.active {
            self.set_media_active(key, active);
        }
        for (ssrc, charge) in update.runtime {
            if let Some(charge) = charge {
                self.runtime_reservations.insert(ssrc, charge);
            } else {
                self.runtime_reservations.remove(&ssrc);
            }
        }
        self.runtime_bytes = update.runtime_bytes;
        self.guard_bytes = update.guard_bytes;
        self.next_media = update.next_media;
        self.strict = true;
        self.mid_extension_id = self.mid_candidates.first_key_value().map(|(_, id)| *id);
        retired.into_iter().collect()
    }

    pub(crate) fn set_encoding_active(
        &mut self,
        primary: u32,
        active: bool,
    ) -> Result<(), crate::RtpConfigurationError> {
        let key = *self
            .declared_primary
            .get(&primary)
            .ok_or(crate::RtpConfigurationError::ConnectionState)?;
        self.unindex_media(key);
        self.set_media_active(key, active);
        Ok(())
    }

    fn set_media_active(&mut self, key: u64, active: bool) {
        if active {
            self.active.insert(key);
        } else {
            self.active.remove(&key);
        }
        if let Some(owned) = self.encodings_by_media.get(&key) {
            for ssrc in owned {
                if let Some(encoding) = self.encodings.get_mut(ssrc) {
                    encoding.retired = !active;
                }
            }
        }
        self.index_media(key);
    }

    fn remove_media_owner(index: &mut BTreeMap<u32, u64>, ssrc: u32, media: u64) {
        if index.get(&ssrc) == Some(&media) {
            index.remove(&ssrc);
        }
    }

    fn unindex_media(&mut self, key: u64) {
        self.mid_candidates.remove(&key);
        if let Some(rids) = self.encoding_by_rid.get_mut(&key) {
            rids.clear();
        }
        if let Some(facts) = self.media.get(&key) {
            for ssrc in facts
                .ssrcs
                .iter()
                .copied()
                .chain(facts.ssrc_repairs.iter().map(|(repair, _)| *repair))
            {
                Self::remove_media_owner(&mut self.media_by_ssrc, ssrc, key);
                Self::remove_media_owner(&mut self.declared_primary, ssrc, key);
            }
        }
        if let Some(owned) = self.encodings_by_media.get(&key) {
            for ssrc in owned {
                if let Some(encoding) = self.encodings.get(ssrc) {
                    Self::remove_media_owner(&mut self.media_by_ssrc, *ssrc, key);
                    if let Some(repair) = encoding.repair_ssrc {
                        Self::remove_media_owner(&mut self.media_by_ssrc, repair, key);
                        if self.repair_by_ssrc.get(&repair) == Some(ssrc) {
                            self.repair_by_ssrc.remove(&repair);
                        }
                    }
                }
            }
        }
    }

    fn index_media(&mut self, key: u64) {
        let Some(facts) = self.media.get(&key) else {
            return;
        };
        self.encodings_by_media.entry(key).or_default();
        self.encoding_by_rid.entry(key).or_default();
        for ssrc in facts
            .ssrcs
            .iter()
            .copied()
            .chain(facts.ssrc_repairs.iter().map(|(repair, _)| *repair))
        {
            if !self.terminal_ssrcs.contains(&ssrc) {
                self.media_by_ssrc.insert(ssrc, key);
            }
        }
        for &primary in &facts.ssrcs {
            if !facts
                .ssrc_repairs
                .iter()
                .any(|(repair, _)| *repair == primary)
            {
                self.declared_primary.insert(primary, key);
            }
        }
        if self.active.contains(&key)
            && let Some(id) = facts
                .extensions
                .iter()
                .find_map(|ext| (ext.uri.as_ref() == crate::MID_EXTENSION).then_some(ext.id))
        {
            self.mid_candidates.insert(key, id);
        }
        if let Some(owned) = self.encodings_by_media.get(&key) {
            for &ssrc in owned {
                let Some(encoding) = self.encodings.get(&ssrc) else {
                    continue;
                };
                if let Some(rid) = &encoding.rid {
                    self.encoding_by_rid
                        .entry(key)
                        .or_default()
                        .insert(rid.clone(), ssrc);
                }
                self.media_by_ssrc.insert(ssrc, key);
                if let Some(repair) = encoding.repair_ssrc {
                    self.media_by_ssrc.insert(repair, key);
                    self.repair_by_ssrc.insert(repair, ssrc);
                }
            }
        }
    }

    pub(crate) fn typed_receive_binding(
        &self,
        primary: u32,
    ) -> Option<crate::RtpReceiveBinding<'_>> {
        self.single_receive_binding(primary, *self.declared_primary.get(&primary)?, None)
    }

    pub(crate) fn sdp_receive_binding(&self, primary: u32) -> Option<crate::RtpReceiveBinding<'_>> {
        let encoding = self.encodings.get(&primary)?;
        let facts = self.media.get(&encoding.media)?;
        let bootstrap = self
            .media_by_mid
            .get(&(facts.mid.clone(), encoding.media))
            .copied()?;
        if !bootstrap || encoding.retired || encoding.ssrc != Some(primary) {
            return None;
        }
        self.single_receive_binding(primary, encoding.media, Some(encoding))
    }

    fn repair_binding(
        &self,
        facts: &IngressMediaFacts,
        primary: u32,
        payload: u8,
    ) -> (Option<u8>, Option<u32>) {
        let Some(&(repair, _)) = facts.repairs.iter().find(|&&(_, target)| target == payload)
        else {
            return (None, None);
        };
        let declared = facts.declared_repair_ssrc(primary);
        // A successor on the same MID does not inherit its predecessor's FID pair.
        if declared.is_none()
            && let [(_, owner)] = facts.ssrc_repairs.as_ref()
            && facts.ssrcs.len() == 2
            && facts.rids.len() <= 1
            && self.terminal_ssrcs.contains(owner)
        {
            return (None, None);
        }
        (Some(repair), declared)
    }

    fn single_receive_binding(
        &self,
        primary: u32,
        media: u64,
        discovered: Option<&Encoding>,
    ) -> Option<crate::RtpReceiveBinding<'_>> {
        let facts = self.media.get(&media)?;
        let codec = match discovered {
            Some(encoding) => facts.payload(encoding.payload_type)?,
            None => {
                let [codec] = facts.payloads.as_ref() else {
                    return None;
                };
                codec
            }
        };
        let rid = match facts.rids.as_ref() {
            [] => None,
            [rid] => Some(rid.as_ref()),
            _ => return None,
        };
        let mut declared_primaries = facts
            .ssrcs
            .iter()
            .copied()
            .filter(|ssrc| !facts.ssrc_repairs.iter().any(|(repair, _)| repair == ssrc));
        let primary_matches = match declared_primaries.next() {
            Some(ssrc) => {
                declared_primaries.next().is_none()
                    && (ssrc == primary
                        || (discovered.is_some() && self.terminal_ssrcs.contains(&ssrc)))
            }
            None => discovered.is_some(),
        };
        if !primary_matches
            || discovered
                .and_then(|encoding| encoding.rid.as_deref())
                .is_some_and(|observed| Some(observed) != rid)
            || self.terminal_ssrcs.contains(&primary)
        {
            return None;
        }
        let (repair_payload_type, declared_repair_ssrc) =
            self.repair_binding(facts, primary, codec.payload_type);
        Some(crate::RtpReceiveBinding {
            mid: &facts.mid,
            rid,
            primary_ssrc: primary,
            primary_codec: codec,
            repair_payload_type,
            declared_repair_ssrc,
            receive_extensions: &facts.extensions,
            allow_mixed_extensions: facts.allow_mixed_extensions,
        })
    }

    pub(crate) const fn control_ssrc(&self) -> u32 {
        self.receiver_ssrc
    }

    // Commit can temporarily unindex identities. Stable owners retain every
    // issued SSRC in the live index or the permanent terminal set.
    pub(crate) fn has_issued_ssrc(&self, ssrc: u32) -> bool {
        self.media_by_ssrc.contains_key(&ssrc) || self.terminal_ssrcs.contains(&ssrc)
    }

    #[cfg(test)]
    pub(crate) fn accept_rtp(
        &mut self,
        arrival: Instant,
        bytes: Vec<u8>,
        ecn: Option<EcnCodepoint>,
    ) {
        self.accept_rtp_observed(arrival, bytes, ecn, None, None);
    }

    pub(crate) fn accept_rtp_observed(
        &mut self,
        arrival: Instant,
        bytes: Vec<u8>,
        ecn: Option<EcnCodepoint>,
        protection: Option<crate::rtp::RtpProtection>,
        observer: Option<&mut RtpObserver<'_>>,
    ) {
        let backing_capacity = bytes.capacity();
        let bytes = Bytes::from(bytes);
        let Ok(packet) = RtpPacket::parse(&bytes) else {
            self.drop();
            return;
        };
        let Some((media, codec_index, rid)) = self.resolve(&packet) else {
            self.drop();
            return;
        };
        let facts = &self.media[&media];
        let primary_codec = &facts.payloads[codec_index];
        let primary_type = primary_codec.payload_type;
        let repair = (packet.payload_type() != primary_type).then(|| packet.ssrc());
        let Some(primary_ssrc) = self.primary_identity(media, packet.ssrc(), rid, repair.is_some())
        else {
            self.drop();
            return;
        };
        let (repair_payload_type, declared_repair_ssrc) = if repair.is_some() || observer.is_some()
        {
            self.repair_binding(facts, primary_ssrc, primary_type)
        } else {
            (None, None)
        };
        if repair.is_some() && repair_payload_type != Some(packet.payload_type()) {
            self.drop();
            return;
        }
        // Typed facts bind one primary SSRC to its RID. SDP RID lists do not.
        let rid = rid.or_else(
            || match (self.strict, facts.ssrcs.as_ref(), facts.rids.as_ref()) {
                (true, [ssrc], [rid]) if *ssrc == primary_ssrc => Some(rid.as_ref()),
                _ => None,
            },
        );
        let clock_rate = primary_codec.clock_rate;
        let state = self.encodings.get(&primary_ssrc);
        let discovery = state.is_none();
        // MID/RID may stop repeating after SSRC acknowledgment. Preserve the
        // authenticated association, but never hide an explicit RID conflict.
        if state.is_some_and(|state| {
            state.retired
                || state.media != media
                || state
                    .rid
                    .as_deref()
                    .zip(rid)
                    .is_some_and(|(known, signaled)| known != signaled)
                || state
                    .repair_ssrc
                    .zip(repair)
                    .is_some_and(|(known, repair)| known != repair)
        }) {
            self.drop();
            return;
        }
        let event_rid = state.and_then(|state| state.rid.as_deref()).or(rid);
        let form = crate::RtpExtensionForm::negotiated(
            facts.allow_mixed_extensions,
            &facts.mid,
            event_rid,
            facts.extensions.iter().map(|ext| ext.id),
        );
        if bytes.len() > self.max_bytes || !form.accepts(packet.extension_profile()) {
            self.drop();
            return;
        }
        let feedback = primary_codec.feedback;
        if feedback.congestion {
            let twcc = facts
                .extensions
                .iter()
                .find(|ext| crate::negotiation::TWCC_URIS.contains(&ext.uri.as_ref()))
                .and_then(|ext| packet.extensions().ok()?.find(|value| value.id() == ext.id))
                .and_then(|value| <[u8; 2]>::try_from(value.value()).ok())
                .map(u16::from_be_bytes);
            self.receive_feedback
                .observe(arrival, packet.ssrc(), packet.sequence(), twcc, ecn);
        }

        if let Some(observe) = observer {
            observe(AuthenticatedRtp {
                arrival,
                mid: &facts.mid,
                rid: event_rid,
                primary_ssrc,
                primary_codec,
                repair_payload_type,
                declared_repair_ssrc,
                is_repair: repair.is_some(),
                receive_extensions: &facts.extensions,
                allow_mixed_extensions: facts.allow_mixed_extensions,
                wire: &packet,
                protection,
            });
        }
        let mut payload = packet.payload_range();
        let sequence = if repair.is_some() {
            let Some((original, media)) = crate::packet::split_rtx(packet.payload()) else {
                self.drop();
                return;
            };
            payload.start = payload.end.saturating_sub(media.len());
            original
        } else {
            packet.sequence()
        };
        let Some(position) = state.map_or_else(
            || Some(u64::from(sequence)),
            |state| state.receiver.position(sequence),
        ) else {
            self.drop();
            return;
        };
        // An oversized slab need not escape with a small repaired packet.
        let compact = repair.is_some() && backing_capacity > self.max_bytes;
        let capacity = if compact {
            bytes.len()
        } else {
            backing_capacity
        };
        let retained_bytes = queued_backing_bytes(&packet, facts, capacity, payload.len());
        let Some(queued_total) = self
            .queued_media_bytes
            .checked_add(retained_bytes)
            .filter(|bytes| *bytes <= self.max_bytes)
        else {
            self.drop();
            return;
        };
        let copy = compact.then(|| Bytes::copy_from_slice(&bytes));
        let backing = copy.as_ref().unwrap_or(&bytes);
        let strings = self.media[&media]
            .mid
            .len()
            .checked_add(event_rid.map_or(0, str::len))
            .and_then(|bytes| {
                if discovery {
                    bytes
                        .checked_add(self.media[&media].mid.len())?
                        .checked_add(rid.map_or(0, str::len))
                } else {
                    Some(bytes)
                }
            });
        let Some(extensions) =
            strings.and_then(|strings| self.prepare_extensions(media, &packet, backing, strings))
        else {
            self.drop();
            return;
        };
        let Some(rtp) = QueuedEvent::new(
            Event::Rtp {
                mid: Arc::from(self.media[&media].mid.as_ref()),
                rid: event_rid.map(Arc::from),
                packet: ReceivedRtp {
                    position,
                    arrival,
                    header: RtpHeader {
                        sequence,
                        timestamp: packet.timestamp(),
                        ssrc: primary_ssrc,
                        payload_type: primary_type,
                        marker: packet.marker(),
                    },
                    payload: backing.slice(payload),
                    extensions,
                },
            },
            retained_bytes,
        ) else {
            self.drop();
            return;
        };
        let notice = if discovery {
            let Some(notice) = QueuedEvent::new(
                Event::EncodingDiscovered(EncodingInfo {
                    mid: Arc::from(self.media[&media].mid.as_ref()),
                    ssrc: primary_ssrc,
                    kind: self.media[&media].kind,
                    rid: rid.map(Arc::from),
                    payloads: facts
                        .payloads
                        .iter()
                        .map(RtpReceiveCodec::discovery_info)
                        .collect(),
                }),
                0,
            ) else {
                self.drop();
                return;
            };
            Some(notice)
        } else {
            None
        };
        let Some(owned_bytes) = rtp
            .owned_bytes
            .checked_add(notice.as_ref().map_or(0, |notice| notice.owned_bytes))
        else {
            self.drop();
            return;
        };
        let Some(reservation) =
            self.prepare_runtime(primary_ssrc, media, discovery, repair, owned_bytes)
        else {
            self.drop();
            return;
        };
        let mut new_encoding = discovery.then(|| Encoding {
            media,
            ssrc: Some(primary_ssrc),
            repair_ssrc: None,
            rid: None,
            retired: false,
            payload_type: primary_type,
            receiver: ReceiveStream::new(clock_rate, feedback.nack),
            last_fir: None,
        });
        let Some(state) = new_encoding
            .as_mut()
            .or_else(|| self.encodings.get_mut(&primary_ssrc))
        else {
            self.drop();
            return;
        };
        state
            .receiver
            .record(position, packet.timestamp(), arrival, repair.is_some());
        let learned_rid = state
            .rid
            .is_none()
            .then(|| rid.map(Box::<str>::from))
            .flatten();
        if repair.is_none()
            && state.payload_type != primary_type
            && state.receiver.is_highest(sequence)
        {
            state.payload_type = primary_type;
            state.receiver.set_nack(feedback.nack);
        }
        if let Some(rid) = &learned_rid {
            state.rid = Some(rid.clone());
        }
        if let Some(repair) = repair {
            state.repair_ssrc = Some(repair);
        }
        reservation.commit(self);
        if let Some(state) = new_encoding {
            self.encodings.insert(primary_ssrc, state);
            self.encodings_by_media
                .entry(media)
                .or_default()
                .insert(primary_ssrc);
            self.media_by_ssrc.insert(primary_ssrc, media);
        }
        if let Some(rid) = learned_rid {
            self.encoding_by_rid
                .entry(media)
                .or_default()
                .insert(rid, primary_ssrc);
        }
        if let Some(repair) = repair {
            self.repair_by_ssrc.insert(repair, primary_ssrc);
            self.media_by_ssrc.insert(repair, media);
        }
        if let Some(notice) = notice {
            self.push_event(notice);
        }
        self.queued_media_bytes = queued_total;
        self.push_event(rtp);
    }

    pub(crate) fn accept_rtcp(
        &mut self,
        arrival: Instant,
        bytes: Vec<u8>,
        path_epoch: PathEpoch,
        mode: Option<PacketFeedbackKind>,
        filter: impl FnOnce(&mut rtcp::ParsedRtcp),
    ) -> (Vec<rtcp::ReportReceipt>, Vec<u32>) {
        if bytes.len() > self.max_bytes {
            self.drop();
            return (Vec::new(), Vec::new());
        }
        let Ok(mut parsed) = rtcp::parse(&bytes, arrival, path_epoch, mode) else {
            self.drop();
            return (Vec::new(), Vec::new());
        };
        filter(&mut parsed);
        parsed.lifecycle.retain(|fact| {
            let ssrc = match *fact {
                LifecycleFact::SenderReport { ssrc, .. }
                | LifecycleFact::Cname { ssrc, .. }
                | LifecycleFact::Bye { ssrc } => ssrc,
            };
            self.control_media(ssrc).is_some_and(|media| {
                parsed.form == rtcp::PacketForm::Compound || media.rtcp_reduced_size
            })
        });
        let mut retired = Vec::new();
        for fact in &parsed.lifecycle {
            if let LifecycleFact::Bye { ssrc } = *fact
                && let Ok(identities) =
                    self.retire_with_reason(ssrc, EncodingRetireReason::RemoteBye)
            {
                retired.extend(identities.into_iter().flatten());
            }
        }
        let notices = parsed
            .lifecycle
            .iter()
            .filter(|fact| matches!(fact, LifecycleFact::SenderReport { .. }))
            .count();
        let Some(control) =
            self.prepare_control(parsed.feedback, parsed.repair, parsed.keyframes, notices)
        else {
            self.drop();
            return (Vec::new(), retired);
        };
        control.commit(self);
        for fact in parsed.lifecycle {
            if !matches!(fact, LifecycleFact::Bye { .. }) {
                self.apply_rtcp_fact(arrival, fact);
            }
        }
        (parsed.receipts, retired)
    }

    pub(crate) fn poll_feedback(&mut self) -> Option<FeedbackBatch> {
        let feedback = self.feedback.pop_front()?;
        self.runtime_bytes = self
            .runtime_bytes
            .saturating_sub(feedback.owned_bytes)
            .saturating_sub(control::release_empty(&mut self.feedback));
        Some(feedback.batch)
    }

    #[cfg(test)]
    pub(crate) fn test_runtime_bytes(&self) -> usize {
        assert_eq!(
            self.queued_media_bytes,
            self.events
                .iter()
                .map(|queued| queued.retained_bytes)
                .sum::<usize>()
        );
        let issued: BTreeSet<_> = self
            .media_by_ssrc
            .keys()
            .copied()
            .chain(self.terminal_ssrcs.iter().copied())
            .collect();
        assert_eq!(self.guard_bytes, issued.len() * SSRC_GUARD_BYTES);
        assert!(self.events.len() + self.runtime_reservations.len() <= self.events.capacity());
        for (ssrc, encoding) in &self.encodings {
            let facts = &self.media[&encoding.media];
            let repair = encoding
                .repair_ssrc
                .map_or(0, |repair| runtime::repair_owner_bytes(facts, repair));
            assert!(
                self.runtime_reservations[ssrc]
                    >= runtime::bytes(facts, self.strict).unwrap() + repair
            );
        }
        for (repair, primary) in &self.repair_by_ssrc {
            assert_eq!(self.encodings[primary].repair_ssrc, Some(*repair));
        }
        assert_eq!(
            self.runtime_bytes,
            self.test_media_bytes()
                + self.runtime_reservations.values().sum::<usize>()
                + self
                    .events
                    .iter()
                    .map(|queued| {
                        assert_eq!(
                            queued.owned_bytes,
                            events::owned_bytes(&queued.event).unwrap()
                        );
                        queued.owned_bytes
                    })
                    .sum::<usize>()
                + self.guard_bytes
                + self.event_backing_bytes()
                + self.control_backing_bytes()
                + self.receive_feedback.storage_bytes()
                + self
                    .feedback
                    .iter()
                    .map(|feedback| {
                        assert_eq!(
                            feedback.owned_bytes,
                            control::feedback_bytes(&feedback.batch).unwrap()
                        );
                        feedback.owned_bytes
                    })
                    .sum::<usize>()
        );
        self.runtime_bytes
    }

    #[cfg(test)]
    pub(crate) fn test_terminal_guard_bytes(&self) -> usize {
        self.terminal_ssrcs.len() * std::mem::size_of::<u32>()
    }

    #[cfg(test)]
    pub(crate) fn test_limit_runtime_to_current_usage(&mut self) -> usize {
        let bytes = self.test_runtime_bytes();
        self.max_runtime_bytes = bytes;
        bytes
    }

    #[cfg(test)]
    pub(crate) fn test_media_bytes(&self) -> usize {
        assert_eq!(self.encodings_by_media.len(), self.media.len());
        assert_eq!(self.encoding_by_rid.len(), self.media.len());
        for key in self.media.keys() {
            assert!(self.encodings_by_media.contains_key(key));
            assert!(self.encoding_by_rid.contains_key(key));
        }
        self.media
            .values()
            .try_fold(0usize, |total, facts| {
                total.checked_add(runtime::media_bytes(facts)?)
            })
            .unwrap()
    }

    #[cfg(all(test, feature = "interop"))]
    pub(crate) fn test_queue_feedback(&mut self, feedback: FeedbackBatch) -> Option<()> {
        self.prepare_control(vec![feedback], Vec::new(), Vec::new(), 0)?
            .commit(self);
        Some(())
    }

    pub(crate) fn poll_keyframes(&mut self) -> impl Iterator<Item = rtcp::KeyframeRequest> + '_ {
        std::iter::from_fn(move || self.poll_keyframe()).take(MAX_RECORDS)
    }

    fn poll_keyframe(&mut self) -> Option<rtcp::KeyframeRequest> {
        let request = self.keyframes.pop_front()?;
        self.runtime_bytes = self
            .runtime_bytes
            .saturating_sub(control::release_empty(&mut self.keyframes));
        Some(request)
    }

    pub(crate) fn poll_repair(&mut self) -> Option<RepairRequest> {
        let request = self.repair.pop_front()?;
        self.runtime_bytes = self
            .runtime_bytes
            .saturating_sub(control::release_empty(&mut self.repair));
        Some(request)
    }

    pub(crate) fn has_pending_output(&self) -> bool {
        !self.events.is_empty()
            || !self.feedback.is_empty()
            || !self.keyframes.is_empty()
            || !self.repair.is_empty()
    }

    pub(crate) fn poll_event(&mut self) -> Option<Event> {
        for _ in 0..MAX_RECORDS {
            let QueuedEvent {
                event,
                retained_bytes,
                owned_bytes,
            } = self.events.pop_front()?;
            self.queued_media_bytes = self.queued_media_bytes.saturating_sub(retained_bytes);
            self.runtime_bytes = self.runtime_bytes.saturating_sub(owned_bytes);
            self.release_idle_events();
            let source = match &event {
                Event::Rtp { packet, .. } => Some(packet.header.ssrc),
                Event::EncodingDiscovered(info) => Some(info.ssrc),
                Event::SenderReport(report) => Some(report.ssrc),
                _ => None,
            };
            if source.is_some_and(|ssrc| self.terminal_ssrcs.contains(&ssrc)) {
                continue;
            }
            if let Event::Rtp { packet, .. } = &event
                && !self
                    .encodings
                    .get(&packet.header.ssrc)
                    .and_then(|encoding| self.media.get(&encoding.media))
                    .is_some_and(|facts| {
                        facts
                            .payloads
                            .iter()
                            .any(|payload| payload.payload_type == packet.header.payload_type)
                    })
            {
                continue;
            }
            return Some(event);
        }
        None
    }

    pub(crate) fn retire(&mut self, ssrc: u32) -> Result<[Option<u32>; 2], crate::WriteError> {
        self.retire_with_reason(ssrc, EncodingRetireReason::Retired)
    }

    fn retire_with_reason(
        &mut self,
        ssrc: u32,
        reason: EncodingRetireReason,
    ) -> Result<[Option<u32>; 2], crate::WriteError> {
        let Some(encoding) = self.encodings.remove(&ssrc) else {
            return if self.terminal_ssrcs.contains(&ssrc) {
                Ok([Some(ssrc), None])
            } else {
                Err(crate::WriteError::UnknownEncoding)
            };
        };
        if let Some(encodings) = self.encodings_by_media.get_mut(&encoding.media) {
            encodings.remove(&ssrc);
        }
        let repair = encoding.repair_ssrc.or_else(|| {
            self.media[&encoding.media]
                .ssrc_repairs
                .iter()
                .find(|(_, primary)| *primary == ssrc)
                .map(|(repair, _)| *repair)
        });
        for identity in [Some(ssrc), repair].into_iter().flatten() {
            self.terminal_ssrcs.insert(identity);
            self.media_by_ssrc.remove(&identity);
            self.repair_by_ssrc.remove(&identity);
        }
        if let Some(rid) = encoding.rid
            && let Some(rids) = self.encoding_by_rid.get_mut(&encoding.media)
        {
            rids.remove(&rid);
        }
        self.release_runtime(ssrc);
        // Queued old packets remain charged until bounded polling drops them.
        // Admission and delivery are already fenced by terminal_ssrcs.
        self.push_event(QueuedEvent {
            event: Event::EncodingRetired { ssrc, reason },
            retained_bytes: 0,
            owned_bytes: 0,
        });
        Ok([Some(ssrc), repair])
    }

    fn compound_control(&self, packet: Vec<u8>) -> Option<Vec<u8>> {
        rtcp::compound(packet, self.receiver_ssrc, &self.receiver_cname)
    }

    fn control_media(&self, ssrc: u32) -> Option<&IngressMediaFacts> {
        self.media_by_ssrc
            .get(&ssrc)
            .filter(|key| self.active.contains(key))
            .and_then(|key| self.media.get(key))
    }

    fn encoding_control(&self, ssrc: u32, packet: Vec<u8>) -> Option<Vec<u8>> {
        if self.receiver_compound_queued
            && matches!(packet.get(1), Some(205 | 206))
            && self
                .control_media(ssrc)
                .is_some_and(|media| media.rtcp_reduced_size)
        {
            Some(packet)
        } else {
            self.compound_control(packet)
        }
    }

    pub(crate) fn control_queued(&mut self, packet: &[u8]) {
        self.receiver_compound_queued |= matches!(packet.get(1), Some(200 | 201));
    }

    pub(crate) fn repair_control(
        &self,
        ssrc: u32,
        position: u64,
    ) -> Result<Vec<u8>, crate::WriteError> {
        let packet = self
            .encodings
            .get(&ssrc)
            .filter(|encoding| {
                encoding.ssrc == Some(ssrc)
                    && !encoding.retired
                    && !self.terminal_ssrcs.contains(&ssrc)
            })
            .and_then(|encoding| {
                let facts = self.control_media(ssrc)?;
                let pt = encoding.payload_type;
                if !facts.payload(pt)?.feedback.nack
                    || !facts.repairs.iter().any(|&(_, primary)| primary == pt)
                    || facts
                        .declared_repair_ssrc(ssrc)
                        .or(encoding.repair_ssrc)
                        .is_none()
                {
                    return None;
                }
                encoding
                    .receiver
                    .replay_nack(self.receiver_ssrc, ssrc, position)
            })
            .ok_or(crate::WriteError::UnknownEncoding)?;
        self.encoding_control(ssrc, packet)
            .ok_or(crate::WriteError::WouldBlock)
    }

    pub(crate) fn request_full_intra(
        &mut self,
        at: Instant,
        ssrc: u32,
        send: impl FnOnce(&[u8]) -> Result<(), crate::WriteError>,
    ) -> Result<(), crate::WriteError> {
        use crate::WriteError;
        // A command belongs to one authenticated primary for its lifetime.
        // Pausing a sender does not reset its command number.
        let encoding = self
            .encodings
            .get(&ssrc)
            .filter(|encoding| {
                !encoding.retired
                    && self.active.contains(&encoding.media)
                    && self
                        .media
                        .get(&encoding.media)
                        .and_then(|media| media.payload(encoding.payload_type))
                        .is_some_and(|codec| codec.feedback.fir)
            })
            .ok_or(WriteError::UnknownEncoding)?;
        let sequence = match encoding.last_fir {
            None => 0,
            Some((last, sequence)) => {
                // No upstream RTT estimate is available on this receive leg.
                if at.saturating_duration_since(last) < std::time::Duration::from_secs(1) {
                    return Err(WriteError::WouldBlock);
                }
                sequence.wrapping_add(1)
            }
        };
        let fir = pulsebeam_core::rtcp::fir(self.receiver_ssrc, ssrc, sequence);
        let packet = self
            .encoding_control(ssrc, fir.to_vec())
            .ok_or(WriteError::WouldBlock)?;
        let encoding = self
            .encodings
            .get_mut(&ssrc)
            .ok_or(WriteError::UnknownEncoding)?;
        send(&packet)?;
        encoding.last_fir = Some((at, sequence));
        self.control_queued(&packet);
        Ok(())
    }

    pub(crate) fn keyframe_control(&self, ssrc: u32) -> Result<Vec<u8>, crate::WriteError> {
        let packet = self.keyframe_request(ssrc)?;
        self.encoding_control(ssrc, packet.to_vec())
            .ok_or(crate::WriteError::WouldBlock)
    }

    fn keyframe_request(&self, ssrc: u32) -> Result<[u8; 12], crate::WriteError> {
        if self.terminal_ssrcs.contains(&ssrc) {
            return Err(crate::WriteError::UnknownEncoding);
        }
        let permitted = match self.encodings.get(&ssrc) {
            Some(encoding) => {
                !encoding.retired
                    && self.active.contains(&encoding.media)
                    && self
                        .media
                        .get(&encoding.media)
                        .and_then(|media| media.payload(encoding.payload_type))
                        .is_some_and(|codec| codec.feedback.pli)
            }
            None => self.control_media(ssrc).is_some_and(|media| {
                !media.payloads.is_empty()
                    && media.payloads.iter().all(|codec| codec.feedback.pli)
                    && media.ssrcs.contains(&ssrc)
                    && !media.ssrc_repairs.iter().any(|(repair, _)| *repair == ssrc)
            }),
        };
        if !permitted {
            return Err(crate::WriteError::UnknownEncoding);
        }
        Ok(pulsebeam_core::rtcp::pli(self.receiver_ssrc, ssrc))
    }

    pub(crate) fn abort(&mut self) {
        self.events = VecDeque::new();
        self.feedback = VecDeque::new();
        self.receive_feedback.abort();
        self.repair = VecDeque::new();
        self.keyframes = VecDeque::new();
        self.queued_media_bytes = 0;
        self.encodings.clear();
        self.media.clear();
        self.media_by_mid.clear();
        self.active.clear();
        self.encodings_by_media.clear();
        self.media_by_ssrc.clear();
        self.declared_primary.clear();
        self.mid_candidates.clear();
        self.encoding_by_rid.clear();
        self.repair_by_ssrc.clear();
        self.terminal_ssrcs.clear();
        self.runtime_reservations.clear();
        self.runtime_bytes = 0;
        self.guard_bytes = 0;
        self.mid_extension_id = None;
    }

    pub(crate) fn stats(&self) -> Vec<EncodingStats> {
        self.encodings
            .values()
            .map(|encoding| EncodingStats {
                mid: self.media[&encoding.media].mid.clone().into(),
                ssrc: encoding.ssrc,
                kind: self.media[&encoding.media].kind,
                received_packets: encoding.receiver.received(),
                retired: encoding.retired,
            })
            .collect()
    }

    pub(crate) fn poll_control(&mut self, now: Instant) -> Option<Vec<u8>> {
        if let Some(packet) = self.receive_feedback.poll(now, self.receiver_ssrc) {
            return self.compound_control(packet);
        }
        for _ in 0..self.encodings.len().min(MAX_RECORDS) {
            let lower = self
                .control_cursor
                .map_or(Bound::Unbounded, Bound::Excluded);
            let key = self
                .encodings
                .range((lower, Bound::Unbounded))
                .next()
                .or_else(|| self.encodings.first_key_value())
                .map(|(&key, _)| key)?;
            self.control_cursor = Some(key);
            let encoding = self.encodings.get_mut(&key)?;
            if !encoding.retired
                && let Some(ssrc) = encoding.ssrc
                && let Some(packet) = encoding
                    .receiver
                    .poll_control(now, self.receiver_ssrc, ssrc)
            {
                return self.encoding_control(ssrc, packet);
            }
        }
        None
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.encodings
            .values()
            .filter(|encoding| !encoding.retired)
            .filter_map(|encoding| encoding.receiver.next_deadline())
            .chain(self.receive_feedback.deadline())
            .min()
    }

    pub(crate) const fn dropped(&self) -> u64 {
        self.dropped
    }

    fn resolve<'a>(&self, packet: &'a RtpPacket<'a>) -> Option<(u64, usize, Option<&'a str>)> {
        if self.terminal_ssrcs.contains(&packet.ssrc()) {
            return None;
        }
        let mid = packet
            .extensions()
            .ok()?
            .find(|value| Some(value.id()) == self.mid_extension_id);
        let by_mid = mid
            .map(|value| std::str::from_utf8(value.value()))
            .transpose()
            .ok()?;
        let by_ssrc = self.media_by_ssrc.get(&packet.ssrc()).copied();
        if self.strict && by_ssrc.is_none() {
            return None;
        }
        let resolve = |index: u64| {
            let media = &self.media[&index];
            if !self.active.contains(&index) || by_mid.is_some_and(|mid| media.mid.as_ref() != mid)
            {
                return None;
            }
            let primary_type = media
                .repairs
                .iter()
                .find(|(repair, _)| *repair == packet.payload_type())
                .map_or_else(|| packet.payload_type(), |(_, primary)| *primary);
            media
                .payloads
                .iter()
                .position(|payload| payload.payload_type == primary_type)
                .map(|codec_index| (index, codec_index))
        };
        let (index, codec_index) = if let Some(index) = by_ssrc {
            resolve(index)?
        } else {
            // Payload type alone cannot select among bundled media.
            if by_mid.is_none() && self.active.len() != 1 {
                return None;
            }
            let mut candidates = self.media.keys().copied().filter_map(resolve);
            let selected = candidates.next()?;
            if candidates.next().is_some() {
                return None;
            }
            selected
        };
        let facts = &self.media[&index];
        let repair = facts
            .repairs
            .iter()
            .any(|(pt, _)| *pt == packet.payload_type());
        let mut seen = [false; 256];
        let mut rid = None;
        for item in packet.extensions().ok()? {
            let mapping = facts.extensions.iter().find(|ext| ext.id == item.id())?;
            if std::mem::replace(seen.get_mut(usize::from(item.id()))?, true) {
                return None;
            }
            match mapping.uri.as_ref() {
                crate::RID_EXTENSION | crate::REPAIRED_RID_EXTENSION => {
                    if repair != (mapping.uri.as_ref() == crate::REPAIRED_RID_EXTENSION)
                        || item.value().is_empty()
                    {
                        return None;
                    }
                    rid = Some(std::str::from_utf8(item.value()).ok()?);
                }
                pulsebeam_core::rtp_wire::ABS_CAPTURE_TIME_URI
                    if !pulsebeam_core::rtp_wire::valid_absolute_capture_time(item.value()) =>
                {
                    return None;
                }
                _ => {}
            }
        }
        if (self.strict || !facts.rids.is_empty())
            && rid.is_some_and(|rid| !facts.rids.iter().any(|known| known.as_ref() == rid))
        {
            return None;
        }
        Some((index, codec_index, rid))
    }

    fn primary_identity(
        &self,
        media: u64,
        ssrc: u32,
        rid: Option<&str>,
        repair: bool,
    ) -> Option<u32> {
        let facts = self.media.get(&media)?;
        let fid = facts
            .ssrc_repairs
            .iter()
            .find_map(|&(rtx, primary)| (rtx == ssrc).then_some(primary));
        let learned = self.repair_by_ssrc.get(&ssrc).copied();
        let by_rid = rid.and_then(|rid| self.encoding_by_rid.get(&media)?.get(rid).copied());
        if !repair {
            // An SSRC discovered without a RID may only learn an unclaimed rank.
            return (fid.is_none()
                && learned.is_none()
                && by_rid.is_none_or(|owner| owner == ssrc))
            .then_some(ssrc);
        }
        let primary = fid.or(learned).or(by_rid)?;
        if ssrc == primary
            || self.encodings.contains_key(&ssrc)
            || self.declared_primary.contains_key(&ssrc)
            || facts
                .ssrc_repairs
                .iter()
                .any(|&(_, declared)| declared == ssrc)
            || facts
                .declared_repair_ssrc(primary)
                .is_some_and(|expected| expected != ssrc)
            || learned.is_some_and(|old| old != primary)
            || by_rid.is_some_and(|old| old != primary)
            || self.terminal_ssrcs.contains(&primary)
            || self
                .media_by_ssrc
                .get(&primary)
                .is_some_and(|owner| *owner != media)
        {
            return None;
        }
        Some(primary)
    }

    fn drop(&mut self) {
        self.dropped = self.dropped.saturating_add(1);
    }

    fn apply_rtcp_fact(&mut self, arrival: Instant, fact: LifecycleFact) {
        match fact {
            LifecycleFact::Cname { .. } | LifecycleFact::Bye { .. } => {}
            LifecycleFact::SenderReport {
                ssrc,
                ntp_seconds,
                ntp_fraction,
                rtp_timestamp,
            } => {
                if let Some(encoding) = self
                    .encodings
                    .get_mut(&ssrc)
                    .filter(|encoding| !encoding.retired)
                {
                    encoding
                        .receiver
                        .sender_report(ntp_seconds, ntp_fraction, arrival);
                }
                self.push_event(QueuedEvent {
                    event: Event::SenderReport(SenderReport {
                        arrival,
                        ssrc,
                        ntp_seconds,
                        ntp_fraction,
                        rtp_timestamp,
                    }),
                    retained_bytes: 0,
                    owned_bytes: 0,
                });
            }
        }
    }
}

fn queued_backing_bytes(
    packet: &RtpPacket<'_>,
    facts: &IngressMediaFacts,
    capacity: usize,
    payload_len: usize,
) -> usize {
    let retained = payload_len != 0
        || packet.extensions().ok().into_iter().flatten().any(|value| {
            !value.value().is_empty() && facts.extensions.iter().any(|ext| ext.id == value.id())
        });
    if retained { capacity } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RtpReceiveExtension;

    fn rid_ingress(now: Instant) -> IngressOwner {
        ingress_with_rids(now, "q")
    }

    fn ingress_with_rids(now: Instant, first: &str) -> IngressOwner {
        IngressOwner::new(
            Box::new([IngressMediaFacts {
                kind: crate::MediaKind::Video,
                rtcp_cname: None,
                rtcp_reduced_size: false,
                mid: "v".into(),
                payloads: Box::new([RtpReceiveCodec {
                    feedback: crate::RtpReceiveFeedback {
                        congestion: true,
                        nack: true,
                        pli: true,
                        fir: false,
                    },
                    payload_type: 96,
                    clock_rate: 90_000,
                    channels: None,
                    profile: Some(crate::CodecProfile::H264 {
                        profile_level_id: None,
                        packetization_mode: 1,
                        level_asymmetry_allowed: false,
                    }),
                }]),
                repairs: Box::new([(97, 96)]),
                ssrc_repairs: Box::new([]),
                ssrcs: Box::new([]),
                rids: Box::new([first.into(), "h".into()]),
                extensions: Box::new([
                    RtpReceiveExtension::without_attributes(1, crate::MID_EXTENSION),
                    RtpReceiveExtension::without_attributes(2, crate::RID_EXTENSION),
                    RtpReceiveExtension::without_attributes(3, crate::REPAIRED_RID_EXTENSION),
                ]),
                allow_mixed_extensions: false,
            }]),
            4096,
            crate::ConnectionLimits::DEFAULT_MAX_RECEIVE_RUNTIME_BYTES,
            99,
            [b'r'; 32],
            ReceiveFeedback::new(None, now),
        )
        .unwrap()
    }

    fn rid_packet(ssrc: u32, sequence: u16, rid: Option<u8>) -> Vec<u8> {
        let mut bytes = vec![if rid.is_some() { 0x90 } else { 0x80 }, 96];
        bytes.extend_from_slice(&sequence.to_be_bytes());
        bytes.extend_from_slice(&u32::from(sequence).to_be_bytes());
        bytes.extend_from_slice(&ssrc.to_be_bytes());
        if let Some(rid) = rid {
            bytes.extend_from_slice(&[0xbe, 0xde, 0, 1, 0x10, b'v', 0x20, rid]);
        }
        bytes.push(0x65);
        bytes
    }

    fn repair_packet(ssrc: u32, sequence: u16, original: u16, rid: u8) -> Vec<u8> {
        let mut bytes = rid_packet(ssrc, sequence, Some(rid));
        bytes[1] = 97;
        bytes[18] = 0x30;
        bytes.splice(20..20, original.to_be_bytes());
        bytes
    }

    fn metadata_bytes(ingress: &IngressOwner, wire: &[u8], rid: Option<&str>) -> usize {
        let packet = RtpPacket::parse(wire).unwrap();
        let (media, _, _) = ingress.resolve(&packet).unwrap();
        let uris: Vec<_> = packet
            .extensions()
            .unwrap()
            .filter_map(|value| {
                ingress.media[&media]
                    .extensions
                    .iter()
                    .find(|ext| ext.id == value.id())
                    .map(|ext| ext.uri.as_ref())
            })
            .collect();
        let mut native = Vec::<crate::RtpExtension>::new();
        native.try_reserve_exact(uris.len()).unwrap();
        ingress.media[&media].mid.len()
            + rid.map_or(0, str::len)
            + native.capacity() * std::mem::size_of::<crate::RtpExtension>()
            + uris.iter().map(|uri| uri.len()).sum::<usize>()
    }

    fn received_rids(ingress: &mut IngressOwner) -> Vec<(u32, Option<String>)> {
        std::iter::from_fn(|| ingress.poll_event())
            .filter_map(|event| match event {
                Event::Rtp { rid, packet, .. } => {
                    Some((packet.header.ssrc, rid.as_deref().map(str::to_owned)))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn negotiated_absolute_capture_time_requires_an_eight_or_sixteen_byte_value() {
        use pulsebeam_core::rtp_wire::{ABS_CAPTURE_TIME_URI, RtpExtensionForm, RtpHeader};

        let now = Instant::now();
        let mut ingress = rid_ingress(now);
        let media = ingress.media.values_mut().next().unwrap();
        let mut extensions = media.extensions.to_vec();
        extensions.push(RtpReceiveExtension::without_attributes(
            42,
            ABS_CAPTURE_TIME_URI,
        ));
        media.extensions = extensions.into_boxed_slice();
        let wire = |sequence, id, capture: &[u8]| {
            let mut bytes = Vec::with_capacity(64);
            assert!(
                RtpHeader {
                    sequence,
                    timestamp: u32::from(sequence),
                    ssrc: 71,
                    payload_type: 96,
                    marker: true,
                }
                .write_packet(
                    RtpExtensionForm::TwoByte,
                    [(1, &b"v"[..]), (2, &b"q"[..]), (id, capture)].into_iter(),
                    &[0x65],
                    false,
                    &mut bytes,
                )
            );
            bytes
        };

        for invalid in [
            wire(1, 42, &[0; 9]),
            wire(1, 43, &[0; 8]),
            wire(1, 1, b"v"),
            rid_packet(71, 1, Some(b'q')),
        ] {
            ingress.accept_rtp_observed(
                now,
                invalid,
                None,
                None,
                Some(&mut |_| panic!("invalid extension reached the wire observer")),
            );
            assert!(ingress.poll_event().is_none());
        }
        for (sequence, capture) in [(1, &[7; 8][..]), (2, &[8; 16][..])] {
            ingress.accept_rtp(now, wire(sequence, 42, capture), None);
            let packet = std::iter::from_fn(|| ingress.poll_event())
                .find_map(|event| {
                    if let Event::Rtp { packet, .. } = event {
                        Some(packet)
                    } else {
                        None
                    }
                })
                .unwrap();
            assert_eq!(packet.header.sequence, sequence);
            assert!(packet.extensions.iter().any(|extension| {
                extension.uri.as_ref() == ABS_CAPTURE_TIME_URI
                    && extension.value.as_ref() == capture
            }));
        }
    }

    #[test]
    fn independent_input_enforces_the_installed_fid_and_preserves_the_primary_cycle() {
        use crate::{IndependentVideoSource, VideoInputError, rtp::RtpProtection};
        use pulsebeam_core::media::independent::ingress::Transmission;

        let now = Instant::now();
        let mut ingress = rid_ingress(now);
        let media = ingress.media.values_mut().next().unwrap();
        media.ssrc_repairs = Box::new([(33, 11)]);
        let source = IndependentVideoSource::new(
            crate::RtpReceiveBinding {
                mid: "v",
                rid: Some("q"),
                primary_ssrc: 11,
                primary_codec: &media.payloads[0],
                repair_payload_type: Some(97),
                declared_repair_ssrc: Some(33),
                receive_extensions: &media.extensions,
                allow_mixed_extensions: false,
            },
            1280,
            720,
        )
        .unwrap();
        let binding = source.binding();
        let by_rid = crate::RtpReceiveBinding {
            declared_repair_ssrc: None,
            ..binding
        };
        for changed in [
            crate::RtpReceiveBinding {
                rid: None,
                ..by_rid
            },
            crate::RtpReceiveBinding {
                receive_extensions: &binding.receive_extensions[..2],
                ..by_rid
            },
            crate::RtpReceiveBinding {
                repair_payload_type: None,
                ..binding
            },
            crate::RtpReceiveBinding {
                declared_repair_ssrc: Some(11),
                ..binding
            },
            crate::RtpReceiveBinding {
                repair_payload_type: Some(96),
                ..binding
            },
        ] {
            assert!(IndependentVideoSource::new(changed, 1280, 720).is_none());
        }
        let resolved = IndependentVideoSource::new(by_rid, 1280, 720).unwrap();
        let other = IndependentVideoSource::new(
            crate::RtpReceiveBinding {
                declared_repair_ssrc: Some(34),
                ..binding
            },
            1280,
            720,
        )
        .unwrap();
        let padding = |mut bytes: Vec<u8>| {
            bytes[0] |= 0x20;
            bytes.truncate(20);
            bytes.extend_from_slice(&[0, 2]);
            bytes
        };
        let mut empty = rid_packet(11, 4, Some(b'q'));
        empty.pop();
        let mut short = repair_packet(33, 53, 0, b'q');
        short.truncate(22);
        let mut attempts = Vec::new();
        for (wire, index) in [
            (rid_packet(11, 65535, Some(b'q')), Some(65535)),
            (rid_packet(11, 1, Some(b'q')), Some(65537)),
            (repair_packet(33, 50, 0, b'q'), Some(0x2_0032)),
            (padding(repair_packet(33, 51, 0, b'q')), Some(51)),
            (padding(rid_packet(11, 2, Some(b'q'))), Some(65538)),
            (short, Some(53)),
            (empty, Some(65540)),
            (rid_packet(11, 5, Some(b'q')), None),
            (rid_packet(11, 6, Some(b'q')), Some(65543)),
        ] {
            let proof = index.map(|index| RtpProtection {
                bytes: wire.len() + 16,
                index,
                current_full_tag: true,
            });
            ingress.accept_rtp_observed(
                now,
                wire,
                None,
                proof,
                Some(&mut |rtp: AuthenticatedRtp<'_>| {
                    let primary = match rtp.wire_header().sequence {
                        65535 => Some(65535),
                        1 => Some(65537),
                        2 => Some(65538),
                        4 => Some(65540),
                        _ => None,
                    };
                    assert_eq!(rtp.authenticated_primary_index(), primary);
                    assert_eq!(
                        other.receive(&rtp, now).err(),
                        Some(VideoInputError::Binding)
                    );
                    assert_eq!(
                        resolved.receive(&rtp, now).err(),
                        Some(VideoInputError::Binding)
                    );
                    attempts.push(source.receive(&rtp, now).map(|input| {
                        input.map(|p| {
                            assert_eq!(
                                p.payload,
                                rtp.wire_payload()
                                    .get(if rtp.is_repair { 2.. } else { 0.. })
                                    .unwrap()
                            );
                            p.transmission
                        })
                    }));
                }),
            );
        }
        assert_eq!(
            attempts,
            [
                Ok(Some(Transmission::Primary(65535))),
                Ok(Some(Transmission::Primary(65537))),
                Ok(Some(Transmission::Repair(0))),
                Ok(None),
                Ok(Some(Transmission::Padding(65538))),
                Err(VideoInputError::Payload),
                Err(VideoInputError::Payload),
                Err(VideoInputError::Protection),
                Err(VideoInputError::Protection),
            ]
        );
    }

    #[test]
    fn independent_repair_follows_the_authenticated_rid_not_the_wire_sequence() {
        use crate::{IndependentVideoSource, VideoInputError, rtp::RtpProtection};
        use pulsebeam_core::media::independent::ingress::Transmission;

        let now = Instant::now();
        let mut ingress = rid_ingress(now);
        let mut source = None;
        let mut attempts = Vec::new();
        let mut acknowledged = repair_packet(33, 53, 1, b'q');
        acknowledged[0] = 0x80;
        acknowledged.drain(12..20);
        for wire in [
            repair_packet(33, 49, 0, b'q'), // no primary yet
            rid_packet(11, 65535, Some(b'q')),
            rid_packet(22, 7, Some(b'h')),
            repair_packet(33, 50, 0, b'q'),
            repair_packet(33, 51, 1, b'h'), // another rank
            repair_packet(34, 52, 1, b'q'), // replacement RTX
            acknowledged,
        ] {
            let index = u64::from(u16::from_be_bytes([wire[2], wire[3]]));
            let proof = RtpProtection {
                bytes: wire.len() + 16,
                index,
                current_full_tag: true,
            };
            ingress.accept_rtp_observed(
                now,
                wire,
                None,
                Some(proof),
                Some(&mut |packet: AuthenticatedRtp<'_>| {
                    let input = source.get_or_insert_with(|| {
                        IndependentVideoSource::new(packet.binding(), 1280, 720).unwrap()
                    });
                    let result = input.receive(&packet, now).map(|p| p.unwrap().transmission);
                    attempts.push((packet.primary_ssrc, result));
                }),
            );
        }
        assert_eq!(
            attempts,
            [
                (11, Ok(Transmission::Primary(65535))),
                (22, Err(VideoInputError::Binding)),
                (11, Ok(Transmission::Repair(0))),
                (11, Ok(Transmission::Repair(1))),
            ]
        );
    }

    #[test]
    fn resolved_wire_observer_sees_padding_and_primary_after_rtx_first() {
        let now = Instant::now();
        let mut ingress = rid_ingress(now);
        ingress.media.values_mut().next().unwrap().ssrc_repairs = Box::new([(33, 11)]);
        let padding = |mut bytes: Vec<u8>| {
            bytes[0] |= 0x20;
            bytes.truncate(20);
            bytes.extend_from_slice(&[0, 2]);
            bytes
        };
        let mut attempts = Vec::new();
        for bytes in [
            padding(repair_packet(33, 49, 77, b'q')),
            repair_packet(33, 50, 77, b'q'),
            rid_packet(11, 77, Some(b'q')),
            rid_packet(11, 100, Some(b'q')),
            padding(rid_packet(11, 101, Some(b'q'))),
            rid_packet(11, 102, Some(b'q')),
        ] {
            ingress.accept_rtp_observed(
                now,
                bytes,
                None,
                None,
                Some(&mut |rtp: AuthenticatedRtp<'_>| {
                    assert_eq!((rtp.mid, rtp.rid), ("v", Some("q")));
                    assert_eq!((rtp.primary_ssrc, rtp.primary_payload_type()), (11, 96));
                    assert_eq!(rtp.repair_payload_type, Some(97));
                    assert_eq!(rtp.declared_repair_ssrc, Some(33));
                    assert_eq!(rtp.primary_codec.clock_rate, 90_000);
                    assert!(matches!(
                        rtp.primary_codec.profile,
                        Some(crate::CodecProfile::H264 {
                            packetization_mode: 1,
                            ..
                        })
                    ));
                    assert_eq!(rtp.extension_profile(), Some(0xbede));
                    let header = rtp.wire_header();
                    attempts.push((
                        rtp.is_repair,
                        header.ssrc,
                        header.sequence,
                        rtp.padding_len(),
                        rtp.wire_payload().to_vec(),
                    ));
                }),
            );
        }
        assert_eq!(
            attempts,
            [
                (true, 33, 49, 2, vec![]),
                (true, 33, 50, 0, vec![0, 77, 0x65]),
                (false, 11, 77, 0, vec![0x65]),
                (false, 11, 100, 0, vec![0x65]),
                (false, 11, 101, 2, vec![]),
                (false, 11, 102, 0, vec![0x65]),
            ]
        );
        let sequences: Vec<_> = std::iter::from_fn(|| ingress.poll_event())
            .filter_map(|event| match event {
                Event::Rtp { packet, rid, .. } => {
                    assert_eq!(rid.as_deref(), Some("q"));
                    assert_eq!((packet.header.ssrc, packet.header.payload_type), (11, 96));
                    let forwarded = packet.forward_payload();
                    assert!(forwarded.extensions.is_empty());
                    Some((packet.position, forwarded.payload.to_vec()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            sequences,
            [
                (77, vec![0x65]),
                (100, vec![0x65]),
                (101, vec![]),
                (102, vec![0x65]),
            ]
        );
        ingress.accept_rtp(now, repair_packet(33, 51, 103, b'h'), None);
        assert!(received_rids(&mut ingress).is_empty());
        ingress.accept_rtp(now, rid_packet(11, 103, None), None);
        assert_eq!(received_rids(&mut ingress), [(11, Some("q".into()))]);
    }

    #[test]
    fn sdp_discovery_binds_the_observed_payload_and_checks_declared_constraints() {
        let now = Instant::now();
        let mut ingress = rid_ingress(now);
        let facts = ingress.media.get_mut(&0).unwrap();
        facts.rids = Box::new(["q".into()]);
        facts.rtcp_reduced_size = true;
        facts.ssrcs = Box::new([11, 12]);
        facts.ssrc_repairs = Box::new([(12, 11)]);
        let mut alternate = facts.payloads[0].clone();
        alternate.payload_type = 98;
        facts.payloads = Box::new([alternate, facts.payloads[0].clone()]);
        assert!(ingress.sdp_receive_binding(11).is_none());
        ingress.accept_rtp(now, rid_packet(11, 1, Some(b'q')), None);
        let binding = ingress.sdp_receive_binding(11).unwrap();
        assert_eq!(binding.primary_ssrc, 11);
        assert_eq!(binding.rid, Some("q"));
        assert_eq!(binding.primary_codec.payload_type, 96);
        assert!(ingress.typed_receive_binding(11).is_none());
        ingress.accept_rtp(now, rid_packet(22, 1, Some(b'h')), None);
        assert!(ingress.sdp_receive_binding(22).is_none());
        assert_eq!(
            ingress
                .sdp_receive_binding(11)
                .unwrap()
                .declared_repair_ssrc,
            Some(12)
        );
        let _ = received_rids(&mut ingress);
        let (_, retired) = ingress.accept_rtcp(
            now,
            vec![0x81, 203, 0, 1, 0, 0, 0, 11],
            PathEpoch::from_value(1),
            None,
            |_| {},
        );
        assert_eq!(retired, [11, 12]);
        assert!(ingress.sdp_receive_binding(11).is_none());
        let mut observed = None;
        ingress.accept_rtp_observed(
            now,
            rid_packet(33, 1, Some(b'q')),
            None,
            None,
            Some(&mut |packet| {
                observed = Some((
                    packet.primary_ssrc,
                    packet.repair_payload_type,
                    packet.declared_repair_ssrc,
                ));
            }),
        );
        let successor = ingress
            .sdp_receive_binding(33)
            .expect("fresh RID after BYE");
        assert_eq!(successor.declared_repair_ssrc, None);
        assert_eq!(successor.primary_ssrc, 33);
        assert_eq!(observed, Some((33, None, None)));
        assert_eq!(successor.repair_payload_type, None);
        assert_eq!(received_rids(&mut ingress), [(33, Some("q".into()))]);
        let mut observed_repair = false;
        ingress.accept_rtp_observed(
            now,
            repair_packet(44, 50, 2, b'q'),
            None,
            None,
            Some(&mut |_| observed_repair = true),
        );
        assert!(!observed_repair);
        assert!(ingress.encodings[&33].repair_ssrc.is_none());
        assert!(!ingress.repair_by_ssrc.contains_key(&44));
        assert!(received_rids(&mut ingress).is_empty());
        ingress.accept_rtp(now, rid_packet(33, 2, Some(b'q')), None);
        assert_eq!(received_rids(&mut ingress), [(33, Some("q".into()))]);
    }

    #[test]
    fn established_ssrc_retains_rid_when_sdes_headers_are_omitted() {
        let now = Instant::now();
        let mut ingress = rid_ingress(now);
        ingress.accept_rtp(now, rid_packet(11, 0, None), None);
        assert_eq!(received_rids(&mut ingress), [(11, None)]);
        ingress.accept_rtp(now, rid_packet(11, 1, Some(b'q')), None);
        ingress.accept_rtp(now, rid_packet(22, 100, Some(b'h')), None);
        assert_eq!(
            received_rids(&mut ingress),
            [(11, Some("q".into())), (22, Some("h".into()))]
        );
        // Acknowledged libwebrtc senders may stop repeating both MID and RID.
        ingress.accept_rtp(now, rid_packet(11, 2, None), None);
        ingress.accept_rtp(now, rid_packet(22, 101, None), None);
        assert_eq!(
            received_rids(&mut ingress),
            [(11, Some("q".into())), (22, Some("h".into()))]
        );
    }

    #[test]
    fn unselected_alternative_cannot_claim_the_primary_or_repair_binding() {
        let now = Instant::now();
        let mut ingress = rid_ingress(now);
        ingress.media.values_mut().next().unwrap().ssrc_repairs = Box::new([(33, 11)]);
        ingress.accept_rtp(now, repair_packet(33, 49, 1, b'f'), None);
        ingress.accept_rtp(now, rid_packet(11, 1, Some(b'f')), None);
        assert!(ingress.encodings.is_empty());
        ingress.accept_rtp(now, rid_packet(11, 1, Some(b'q')), None);
        ingress.accept_rtp(now, repair_packet(33, 50, 2, b'f'), None);
        assert!(ingress.repair_by_ssrc.is_empty());
        assert_eq!(received_rids(&mut ingress), [(11, Some("q".into()))]);
    }

    #[test]
    fn late_rid_discovery_cannot_displace_a_rank_or_redirect_its_repairs() {
        let now = Instant::now();
        for repair_first in [false, true] {
            let mut ingress = rid_ingress(now);
            ingress.accept_rtp(now, rid_packet(22, 100, None), None);
            let first = if repair_first {
                ingress.media.values_mut().next().unwrap().ssrc_repairs = Box::new([(33, 11)]);
                repair_packet(33, 49, 1, b'q')
            } else {
                rid_packet(11, 1, Some(b'q'))
            };
            ingress.accept_rtp(now, first, None);
            assert_eq!(
                received_rids(&mut ingress),
                [(22, None), (11, Some("q".into()))]
            );
            let mut observed = Vec::new();
            for wire in [
                rid_packet(22, 101, Some(b'q')),
                repair_packet(33, 50, 2, b'q'),
                rid_packet(22, 102, Some(b'h')),
                rid_packet(11, 3, None),
            ] {
                ingress.accept_rtp_observed(
                    now,
                    wire,
                    None,
                    None,
                    Some(&mut |packet: AuthenticatedRtp<'_>| {
                        observed.push((packet.primary_ssrc, packet.rid.map(str::to_owned)));
                    }),
                );
            }
            assert_eq!(
                observed,
                [
                    (11, Some("q".into())),
                    (22, Some("h".into())),
                    (11, Some("q".into()))
                ]
            );
            assert_eq!(received_rids(&mut ingress), observed);
        }
    }

    #[test]
    fn established_ssrc_rejects_conflicting_rid_without_rebinding() {
        let now = Instant::now();
        let mut ingress = rid_ingress(now);
        ingress.accept_rtp(now, rid_packet(11, 1, Some(b'q')), None);
        ingress.accept_rtp(now, rid_packet(22, 100, Some(b'h')), None);
        assert_eq!(
            received_rids(&mut ingress),
            [(11, Some("q".into())), (22, Some("h".into()))]
        );
        // Neither insertion order may let a RID override an established SSRC.
        ingress.accept_rtp(now, rid_packet(11, 2, Some(b'h')), None);
        ingress.accept_rtp(now, rid_packet(22, 101, Some(b'q')), None);
        assert!(received_rids(&mut ingress).is_empty());
        for ssrc in [11, 22] {
            ingress.accept_rtp(now, repair_packet(ssrc, 50, 3, b'q'), None);
            assert!(received_rids(&mut ingress).is_empty());
        }
        assert!(ingress.repair_by_ssrc.is_empty());
        assert!(ingress.encodings[&11].repair_ssrc.is_none());
        ingress.accept_rtp(now, rid_packet(11, 3, None), None);
        ingress.accept_rtp(now, rid_packet(22, 102, None), None);
        assert_eq!(
            received_rids(&mut ingress),
            [(11, Some("q".into())), (22, Some("h".into()))]
        );
        let full = ingress.test_runtime_bytes();
        ingress.max_runtime_bytes = full;
        ingress.accept_rtp(now, repair_packet(33, 50, 4, b'q'), None);
        assert!(received_rids(&mut ingress).is_empty());
        assert_eq!(ingress.test_runtime_bytes(), full);
        assert!(!ingress.media_by_ssrc.contains_key(&33));
        assert!(ingress.encodings[&11].repair_ssrc.is_none());
        let guard = SSRC_GUARD_BYTES;
        let repair_credit = guard + std::mem::size_of::<(u32, u64)>();
        let repair_metadata = metadata_bytes(&ingress, &repair_packet(33, 50, 4, b'q'), Some("q"));
        ingress.max_runtime_bytes = full + repair_credit + repair_metadata - 1;
        ingress.accept_rtp(now, repair_packet(33, 50, 4, b'q'), None);
        assert_eq!(ingress.test_runtime_bytes(), full);
        assert_eq!(ingress.stats()[0].received_packets, 2);
        assert!(ingress.encodings[&11].repair_ssrc.is_none());
        assert!(!ingress.media_by_ssrc.contains_key(&33));
        ingress.max_runtime_bytes += 1;
        ingress.accept_rtp(now, repair_packet(33, 49, 3, b'q'), None);
        assert_eq!(ingress.test_runtime_bytes(), full);
        assert!(ingress.encodings[&11].repair_ssrc.is_none());
        assert!(!ingress.media_by_ssrc.contains_key(&33));
        for (sequence, original) in [(50, 4), (51, 5)] {
            let mut repair = repair_packet(33, sequence, original, b'q');
            repair.reserve_exact(ingress.max_bytes);
            assert!(repair.capacity() > ingress.max_bytes);
            ingress.accept_rtp(now, repair, None);
            assert!(ingress.queued_media_bytes > 0);
            assert!(ingress.queued_media_bytes <= ingress.max_bytes);
            assert_eq!(received_rids(&mut ingress), [(11, Some("q".into()))]);
            assert_eq!(ingress.test_runtime_bytes(), full + repair_credit);
            assert_eq!(ingress.runtime_reservations.len(), 2);
        }
        ingress.accept_rtp(now, repair_packet(34, 52, 6, b'q'), None);
        assert!(received_rids(&mut ingress).is_empty());
        assert_eq!(ingress.test_runtime_bytes(), full + repair_credit);
        assert_eq!(ingress.retire(11).unwrap(), [Some(11), Some(33)]);
        assert_eq!(ingress.guard_bytes, 3 * guard);
        ingress.test_runtime_bytes();
        ingress.accept_rtp(now, rid_packet(22, 103, None), None);
        assert_eq!(received_rids(&mut ingress), [(22, Some("h".into()))]);
    }

    #[test]
    fn negotiated_reduced_size_feedback_does_not_replace_compound_reports() {
        use crate::{ConnectionConfig, ConnectionEntropy, LocalCandidate, SdpOffer};
        use std::time::Duration;

        const OFFER: &str = include_str!("../tests/fixtures/chrome-representative.sdp");
        const SOURCE: [u8; 4] = [0, 0xa9, 0x8a, 0xc7]; // Video SSRC 11111111 in the offer.
        const LOCAL: u32 = 0x1122_3344;
        let start = Instant::now();
        let config = ConnectionConfig {
            local_candidates: vec![LocalCandidate::Udp("192.0.2.2:5000".parse().unwrap())],
            ..ConnectionConfig::default()
        };
        let base = OFFER
            .split_once("m=application")
            .unwrap()
            .0
            .replace("BUNDLE audio video data", "BUNDLE audio video")
            .replace("a=sendonly", "a=sendrecv");
        for reduced_size in [false, true] {
            let offer = if reduced_size {
                base.replace("a=mid:video\n", "a=mid:video\na=rtcp-rsize\n")
            } else {
                base.clone()
            };
            let negotiated = crate::negotiation::negotiate(
                &config,
                &crate::ValidatedOffer::parse(SdpOffer::new(offer)).unwrap(),
                start,
                &mut crate::connection::EntropyConsumer::new(ConnectionEntropy::new([8; 32])),
            )
            .unwrap();
            assert_eq!(
                negotiated.answer.as_str().contains("a=rtcp-rsize\r\n"),
                reduced_size
            );
            let video = negotiated
                .facts
                .egress_senders()
                .into_vec()
                .into_iter()
                .find(|sender| sender.mid.as_ref() == "video")
                .unwrap();
            assert_eq!(video.rtcp.unwrap().reduced_size, reduced_size);
            let mut ingress = IngressOwner::new(
                negotiated.facts.ingress_media(),
                4096,
                crate::ConnectionLimits::DEFAULT_MAX_RECEIVE_RUNTIME_BYTES,
                LOCAL,
                [b'r'; 32],
                ReceiveFeedback::new(None, start), // Isolate periodic RR from congestion feedback.
            )
            .unwrap();
            let mut rtp = vec![0x80, 102, 0, 7, 0, 0, 0, 14];
            rtp.extend_from_slice(&SOURCE);
            rtp.push(0x65);
            ingress.accept_rtp(start, rtp, None);

            let mut compound = vec![0x80, 200, 0, 6];
            compound.extend_from_slice(&SOURCE);
            compound.extend_from_slice(&[
                0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, // NTP
                0, 0, 0, 14, 0, 0, 0, 1, 0, 0, 0, 1, // RTP clock and counts
                0x81, 202, 0, 3, // SDES
            ]);
            compound.extend_from_slice(&SOURCE);
            compound.extend_from_slice(b"\x01\x04peer\0\0");
            let mut nack = vec![0x81, 205, 0, 3];
            nack.extend_from_slice(&SOURCE);
            nack.extend_from_slice(&[0, 0, 0, 77, 0, 9, 0, 0]);
            let arrival = start + Duration::from_millis(250);
            let epoch = PathEpoch::from_value(1);
            if reduced_size {
                // Periodic SR+SDES still circulates; only the early feedback stands alone.
                ingress.accept_rtcp(arrival, compound, epoch, None, |_| {});
                ingress.accept_rtcp(arrival, nack, epoch, None, |_| {});
            } else {
                compound.extend_from_slice(&nack);
                ingress.accept_rtcp(arrival, compound, epoch, None, |_| {});
            }
            assert_eq!(
                ingress.poll_repair(),
                Some(RepairRequest {
                    media_ssrc: 77,
                    sequence: 9
                })
            );
            assert!(ingress.poll_repair().is_none());

            let pli = ingress
                .keyframe_control(u32::from_be_bytes(SOURCE))
                .unwrap();
            assert_eq!(pli[1], 201, "the first feedback must include compound RTCP");
            ingress.control_queued(&pli);
            let pli = ingress
                .keyframe_control(u32::from_be_bytes(SOURCE))
                .unwrap();
            assert_eq!(pli[1], if reduced_size { 206 } else { 201 });
            let source = u32::from_be_bytes(SOURCE);
            let replay = ingress.repair_control(source, 7).unwrap();
            assert_eq!(replay[1], if reduced_size { 205 } else { 201 });
            assert!(
                replay.ends_with(&pulsebeam_core::packet::GenericNack::encode(
                    LOCAL, source, 7, 0
                ))
            );
            for (ssrc, position) in [(22_222_222, 7), (source, 8), (source, 65_543)] {
                assert!(ingress.repair_control(ssrc, position).is_err());
            }

            let due = start + Duration::from_secs(1);
            let wire = ingress.poll_control(due).unwrap();
            let mut expected = vec![
                0x81, 201, 0, 7, 0x11, 0x22, 0x33, 0x44, // RR and local reporter
                0, 0xa9, 0x8a, 0xc7, // Report block names the remote RTP source
                0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0, // Loss, sequence, jitter
                0x56, 0x78, 0x9a, 0xbc, 0, 0, 0xc0, 0, // LSR and 750 ms DLSR
                0x81, 202, 0, 10, 0x11, 0x22, 0x33, 0x44, 1, 32, // Local SDES chunk
            ];
            expected.extend_from_slice(&[b'r'; 32]);
            expected.extend_from_slice(&[0, 0]);
            assert_eq!(wire, expected, "reduced-size negotiated: {reduced_size}");
            assert!(ingress.poll_control(due).is_none());
            ingress.retire(source).unwrap();
            assert!(ingress.repair_control(source, 7).is_err());
        }
    }

    #[test]
    fn queued_rtp_backing_is_charged_until_event_transfer_or_retirement_drain() {
        let now = Instant::now();
        let mut ingress = rid_ingress(now);
        ingress.accept_rtp(now, rid_packet(11, 1, Some(b'q')), None);
        assert!(matches!(
            ingress.poll_event(),
            Some(Event::EncodingDiscovered(_))
        ));
        assert!(matches!(ingress.poll_event(), Some(Event::Rtp { .. })));
        assert!(ingress.poll_event().is_none());
        let queue_backing = ingress.event_backing_bytes();
        assert!(
            queue_backing > 0,
            "live encoding reserves its retirement notice"
        );
        let base = ingress.test_runtime_bytes();

        let packet = |sequence| {
            let mut wire = Vec::with_capacity(128);
            wire.extend_from_slice(&rid_packet(11, sequence, Some(b'q')));
            wire
        };
        let wire = packet(2);
        let backing = wire.capacity();
        let range = RtpPacket::parse(&wire).unwrap().payload_range();
        let payload_ptr = wire[range].as_ptr();
        let metadata = metadata_bytes(&ingress, &wire, Some("q"));
        let exact_runtime = base + metadata;
        assert!(backing > wire.len());

        // A refusal on either ledger must leave the event and receiver state untouched.
        let dropped = ingress.dropped;
        for (media, runtime) in [(backing - 1, exact_runtime), (backing, exact_runtime - 1)] {
            ingress.max_bytes = media;
            ingress.max_runtime_bytes = runtime;
            ingress.accept_rtp(now, packet(2), None);
            assert!(ingress.poll_event().is_none());
            assert_eq!(ingress.queued_media_bytes, 0);
            assert_eq!(ingress.test_runtime_bytes(), base);
            assert_eq!(ingress.encodings[&11].receiver.received(), 1);
        }
        assert_eq!(ingress.dropped, dropped + 2);

        ingress.max_bytes = backing;
        ingress.max_runtime_bytes = exact_runtime;
        ingress.accept_rtp(now, wire, None);
        assert_eq!(ingress.queued_media_bytes, backing);
        assert_eq!(ingress.test_runtime_bytes(), exact_runtime);
        assert_eq!(ingress.event_backing_bytes(), queue_backing);
        let Some(Event::Rtp {
            mid,
            rid,
            packet: delivered,
        }) = ingress.poll_event()
        else {
            panic!("expected the RTP event at exact capacity");
        };
        assert_eq!(mid.as_ref(), "v");
        assert_eq!(rid.as_deref(), Some("q"));
        assert_eq!(delivered.header.sequence, 2);
        assert_eq!(delivered.payload.as_ref(), &[0x65]);
        assert_eq!(delivered.payload.as_ptr(), payload_ptr);
        assert_eq!(ingress.queued_media_bytes, 0);
        assert_eq!(ingress.test_runtime_bytes(), base);

        // Caller-owned backing is still alive when the owner admits another packet.
        ingress.accept_rtp(now, packet(3), None);
        assert_eq!(ingress.queued_media_bytes, backing);
        assert_eq!(ingress.test_runtime_bytes(), exact_runtime);
        assert_eq!(ingress.retire(11), Ok([Some(11), None]));
        assert_eq!(ingress.retire(11), Ok([Some(11), None]));
        assert_eq!(ingress.queued_media_bytes, backing);
        assert_eq!(ingress.event_backing_bytes(), queue_backing);
        assert!(matches!(
            ingress.poll_event(),
            Some(Event::EncodingRetired {
                ssrc: 11,
                reason: EncodingRetireReason::Retired
            })
        ));
        assert!(ingress.poll_event().is_none());
        assert_eq!(ingress.queued_media_bytes, 0);
        assert_eq!(ingress.event_backing_bytes(), 0);
        assert_eq!(
            ingress.test_runtime_bytes(),
            ingress.test_media_bytes() + ingress.guard_bytes
        );
        assert_eq!(delivered.payload.as_ref(), &[0x65]);
    }

    #[test]
    fn retirement_fences_queued_delivery_and_reclaims_receiver_without_rid_reassociation() {
        for remote_bye in [false, true] {
            let now = Instant::now();
            let mut ingress = rid_ingress(now);
            ingress.media.get_mut(&0).unwrap().rtcp_reduced_size = true;
            // Retained RTP backing (including normalized RTX) must not cap the queue.
            ingress.max_bytes = 16 * 1024;
            ingress.accept_rtp(now, rid_packet(11, 1, Some(b'q')), None);
            ingress.accept_rtp(now, repair_packet(12, 50, 2, b'q'), None);
            assert_eq!(ingress.repair_by_ssrc.get(&12), Some(&11));
            let mut report = vec![0x80, 200, 0, 6, 0, 0, 0, 11];
            report.resize(28, 0);
            ingress.accept_rtcp(now, report.clone(), PathEpoch::from_value(1), None, |_| {});
            assert!(
                ingress
                    .events
                    .iter()
                    .any(|queued| matches!(queued.event, Event::SenderReport(_)))
            );
            for sequence in 1..u16::try_from(MAX_RECORDS).unwrap() {
                ingress.accept_rtp(now, rid_packet(22, sequence, Some(b'h')), None);
            }
            assert_eq!(ingress.events.len(), MAX_RECORDS + 4);
            let queued = ingress.events.len();
            let promises = ingress.runtime_reservations.len();
            let required = ingress.events.capacity() + 1;
            let notices = required - queued - promises;
            report[4..8].copy_from_slice(&22u32.to_be_bytes());
            report[8..12].copy_from_slice(&14u32.to_be_bytes());
            report[12..16].copy_from_slice(&0x3456_7890u32.to_be_bytes());
            report[16..20].copy_from_slice(&1234u32.to_be_bytes());
            let mut batch = report.repeat(notices);
            let mut receipt = vec![0x81, 201, 0, 7, 0, 0, 0, 9, 0, 0, 0, 22];
            receipt.resize(32, 0);
            receipt[16..20].copy_from_slice(&17u32.to_be_bytes());
            batch.extend_from_slice(&receipt);
            assert!(ingress.queued_media_bytes + batch.len() < ingress.max_bytes);
            let before = ingress.test_runtime_bytes();
            let backing = crate::event_buffer::Reservation::prepare(
                &ingress.events,
                required,
                required * std::mem::size_of::<QueuedEvent>(),
            )
            .unwrap();
            let exact = before + backing.bytes() - ingress.event_backing_bytes();
            drop(backing);
            for admitted in [false, true] {
                ingress.max_runtime_bytes = exact - usize::from(!admitted);
                let (receipts, retired) =
                    ingress.accept_rtcp(now, batch.clone(), PathEpoch::from_value(1), None, |_| {});
                assert!(retired.is_empty());
                if admitted {
                    assert_eq!(
                        receipts,
                        [rtcp::ReportReceipt {
                            ssrc: 22,
                            highest_sequence: 17
                        }]
                    );
                } else {
                    assert!(receipts.is_empty());
                }
                assert_eq!(
                    ingress.events.len(),
                    queued + if admitted { notices } else { 0 }
                );
                assert_eq!(ingress.runtime_reservations.len(), promises);
                assert_eq!(
                    ingress.test_runtime_bytes(),
                    if admitted { exact } else { before }
                );
                let control = ingress
                    .encodings
                    .get_mut(&22)
                    .unwrap()
                    .receiver
                    .poll_control(
                        now + std::time::Duration::from_secs(1 + u64::from(admitted)),
                        99,
                        22,
                    )
                    .unwrap();
                let control = crate::packet::RtcpCompound::parse(&control)
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .receiver_report()
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    control.reports().next().unwrap().last_sender_report,
                    if admitted { (14 << 16) | 0x3456 } else { 0 }
                );
            }
            let charged = ingress.queued_media_bytes;
            let capacity = ingress.events.capacity();
            if remote_bye {
                let bye = vec![0x81, 203, 0, 1, 0, 0, 0, 11];
                let (_, retired) =
                    ingress.accept_rtcp(now, bye, PathEpoch::from_value(1), None, |_| {});
                assert_eq!(retired, [11, 12]);
            } else {
                assert_eq!(ingress.retire(11).unwrap(), [Some(11), Some(12)]);
            }
            assert!(ingress.terminal_ssrcs.contains(&11));
            assert!(ingress.terminal_ssrcs.contains(&12));
            assert!(!ingress.terminal_ssrcs.contains(&22));
            let due = now + std::time::Duration::from_secs(3);
            let wire = ingress.poll_control(due).unwrap();
            assert_eq!(&wire[..12], &[0x81, 201, 0, 7, 0, 0, 0, 99, 0, 0, 0, 22]);
            assert_eq!(&wire[24..32], &[0, 14, 0x34, 0x56, 0, 3, 0, 0]);
            assert!(
                ingress.poll_control(due).is_none(),
                "retired encoding has no report"
            );
            assert_eq!(ingress.stats().len(), 1);
            assert_eq!(ingress.stats()[0].ssrc, Some(22));
            assert_eq!(
                ingress.queued_media_bytes, charged,
                "unfinished queued packets remain charged"
            );
            assert_eq!(ingress.events.capacity(), capacity);
            ingress.test_runtime_bytes();
            let mut passage = Vec::new();
            let mut reports = 0;
            let mut retirement = None;
            while let Some(event) = ingress.poll_event() {
                match event {
                    Event::Rtp { packet, .. } => passage.push(packet.header.ssrc),
                    Event::EncodingDiscovered(info) => assert_ne!(info.ssrc, 11),
                    Event::SenderReport(report) => {
                        assert_eq!(report.ssrc, 22);
                        assert_eq!(report.arrival, now);
                        assert_eq!(report.ntp_seconds, 14);
                        assert_eq!(report.ntp_fraction, 0x3456_7890);
                        assert_eq!(report.rtp_timestamp, 1234);
                        reports += 1;
                    }
                    Event::EncodingRetired { ssrc, reason } => {
                        assert_eq!(ssrc, 11);
                        assert!(retirement.replace(reason).is_none());
                    }
                    _ => {}
                }
            }
            assert_eq!(
                retirement,
                Some(if remote_bye {
                    EncodingRetireReason::RemoteBye
                } else {
                    EncodingRetireReason::Retired
                })
            );
            assert_eq!(reports, notices);
            assert!(!passage.is_empty() && passage.iter().all(|ssrc| *ssrc == 22));
            assert_eq!(ingress.queued_media_bytes, 0);
            ingress.accept_rtp(now, rid_packet(33, 1, Some(b'q')), None);
            assert_eq!(received_rids(&mut ingress), [(33, Some("q".into()))]);
            for rid in [None, Some(b'q')] {
                ingress.accept_rtp(now, rid_packet(11, 2, rid), None);
                assert!(received_rids(&mut ingress).is_empty());
            }
            ingress.accept_rtp(now, repair_packet(12, 51, 2, b'q'), None);
            assert!(
                received_rids(&mut ingress).is_empty(),
                "retired RTX cannot repair the replacement"
            );
            // A different SSRC cannot steal the still-owned RID/receiver.
            ingress.accept_rtp(now, rid_packet(44, 2, Some(b'q')), None);
            assert!(received_rids(&mut ingress).is_empty());
            ingress.accept_rtp(now, rid_packet(22, 300, None), None);
            ingress.accept_rtp(now, rid_packet(33, 2, None), None);
            assert_eq!(
                received_rids(&mut ingress),
                [(22, Some("h".into())), (33, Some("q".into()))]
            );
            assert_eq!(ingress.stats().len(), 2);
            ingress.abort();
            assert_eq!(ingress.test_runtime_bytes(), 0);
            assert_eq!(ingress.events.capacity(), 0);
            assert_eq!(ingress.queued_media_bytes, 0);
        }
    }

    #[test]
    fn receive_runtime_bytes_cover_lazy_history_and_rid_until_terminal_retirement() {
        let now = Instant::now();
        let learned = "q".repeat(usize::from(u8::MAX));
        let mut ingress = ingress_with_rids(now, &learned);
        let charge = runtime::bytes(&ingress.media[&0], false).unwrap();
        let facts = ingress.test_media_bytes();
        assert_eq!(ingress.runtime_bytes, facts);
        let guard = SSRC_GUARD_BYTES;
        let total = facts
            .checked_add(charge)
            .unwrap()
            .checked_add(guard)
            .unwrap()
            .checked_add(3 * std::mem::size_of::<QueuedEvent>())
            .unwrap();
        let payload_metadata = std::mem::size_of::<crate::RtpPayloadInfo>();
        let initial_metadata = 2 * "v".len() + payload_metadata;
        ingress.max_runtime_bytes = total + initial_metadata;
        let mut oversized = rid_packet(11, 1, None);
        oversized.reserve_exact(ingress.max_bytes);
        assert!(oversized.len() < ingress.max_bytes);
        assert!(oversized.capacity() > ingress.max_bytes);
        ingress.accept_rtp(now, oversized, None);
        assert_eq!(ingress.test_runtime_bytes(), facts);
        assert!(ingress.poll_event().is_none());
        assert_eq!(ingress.queued_media_bytes, 0);
        ingress.max_runtime_bytes -= 1;
        ingress.accept_rtp(now, rid_packet(11, 1, None), None);
        assert_eq!(ingress.test_runtime_bytes(), facts);
        assert!(ingress.encodings.is_empty());
        ingress.max_runtime_bytes += 1;
        let mut first = rid_packet(11, 1, None);
        first.reserve_exact(100);
        let capacity = first.capacity();
        let pointer = first.as_ptr();
        ingress.accept_rtp(now, first, None);
        assert_eq!(ingress.test_runtime_bytes(), total + initial_metadata);
        assert_eq!(ingress.queued_media_bytes, capacity);
        assert!(matches!(
            ingress.poll_event(),
            Some(Event::EncodingDiscovered(_))
        ));
        assert_eq!(ingress.test_runtime_bytes(), total + "v".len());
        let Some(Event::Rtp { packet: held, .. }) = ingress.poll_event() else {
            panic!("expected admitted RTP");
        };
        assert_eq!(held.header.ssrc, 11);
        assert_eq!(held.payload.as_ptr(), pointer.wrapping_add(12));
        assert_eq!(ingress.test_runtime_bytes(), total);
        assert_eq!(ingress.queued_media_bytes, 0);
        for (sequence, with_mid) in [(2, false), (3, true)] {
            let mut empty = rid_packet(11, sequence, None);
            empty.truncate(12);
            if with_mid {
                empty[0] = 0x90;
                empty.extend_from_slice(&[0xbe, 0xde, 0, 1, 0x10, b'v', 0, 0]);
                empty.reserve_exact(100);
            } else {
                empty.reserve_exact(ingress.max_bytes);
            }
            let retained = if with_mid { empty.capacity() } else { 0 };
            let metadata = metadata_bytes(&ingress, &empty, None);
            ingress.max_runtime_bytes = total + metadata;
            ingress.accept_rtp(now, empty, None);
            assert_eq!(ingress.test_runtime_bytes(), total + metadata);
            assert_eq!(ingress.queued_media_bytes, retained);
            let Some(Event::Rtp { packet, .. }) = ingress.poll_event() else {
                panic!("expected empty RTP");
            };
            assert!(packet.payload.is_empty());
            assert_eq!(packet.extensions.len(), usize::from(with_mid));
            assert_eq!(ingress.test_runtime_bytes(), total);
            assert_eq!(ingress.queued_media_bytes, 0);
        }
        assert_eq!(ingress.encodings_by_media[&0].len(), 1);
        assert!(ingress.encoding_by_rid[&0].is_empty());
        // Receiver RID/loss backing is prepaid; queued copies have their own lifetime.
        let mut late = rid_packet(11, 20_000, None);
        late.truncate(12);
        late[0] = 0x90;
        late.extend_from_slice(&[0x10, 0, 0, 65, 1, 1, b'v', 2, u8::MAX]);
        late.extend_from_slice(learned.as_bytes());
        late.push(0x65);
        let late_metadata = metadata_bytes(&ingress, &late, Some(&learned));
        ingress.max_runtime_bytes = total + late_metadata - 1;
        ingress.accept_rtp(now, late.clone(), None);
        assert_eq!(ingress.test_runtime_bytes(), total);
        assert_eq!(ingress.stats()[0].received_packets, 3);
        assert!(ingress.encodings[&11].rid.is_none());
        assert!(ingress.encoding_by_rid[&0].is_empty());
        ingress.max_runtime_bytes += 1;
        let mut duplicate = late.clone();
        duplicate[2..4].copy_from_slice(&3u16.to_be_bytes());
        ingress.accept_rtp(now, duplicate, None);
        assert_eq!(ingress.test_runtime_bytes(), total);
        assert!(ingress.encodings[&11].rid.is_none());
        ingress.accept_rtp(now, late, None);
        assert_eq!(ingress.test_runtime_bytes(), total + late_metadata);
        let receiver_rid = ingress.encodings[&11].rid.as_ref().unwrap();
        let (indexed_rid, indexed_ssrc) = ingress.encoding_by_rid[&0].first_key_value().unwrap();
        assert_eq!(receiver_rid.as_ref(), learned);
        assert_eq!(indexed_rid.as_ref(), learned);
        assert_eq!(*indexed_ssrc, 11);
        assert_ne!(receiver_rid.as_ptr(), indexed_rid.as_ptr());
        ingress.accept_rtp(now, rid_packet(22, 1, Some(b'h')), None);
        assert_eq!(ingress.runtime_reservations.len(), 1);
        assert_eq!(ingress.stats()[0].received_packets, 4);
        let queued = ingress.queued_media_bytes;
        ingress.retire(11).unwrap();
        let retired = facts + guard + ingress.event_backing_bytes() + late_metadata;
        assert_eq!(ingress.test_runtime_bytes(), retired);
        assert!(ingress.encodings_by_media[&0].is_empty());
        assert!(ingress.encoding_by_rid[&0].is_empty());
        assert_eq!(ingress.test_media_bytes(), facts);
        assert_eq!(ingress.queued_media_bytes, queued);
        ingress.accept_rtp(now, rid_packet(22, 1, Some(b'h')), None);
        assert_eq!(ingress.test_runtime_bytes(), retired);
        assert!(received_rids(&mut ingress).is_empty());
        assert_eq!(ingress.events.capacity(), 0);
        assert_eq!(ingress.test_runtime_bytes(), facts + guard);
        let next = rid_packet(22, 1, Some(b'h'));
        let next_metadata =
            metadata_bytes(&ingress, &next, Some("h")) + "v".len() + "h".len() + payload_metadata;
        let next_total = total + guard + next_metadata;
        ingress.max_runtime_bytes = next_total - 1;
        ingress.accept_rtp(now, next.clone(), None);
        assert_eq!(ingress.test_runtime_bytes(), facts + guard);
        assert!(ingress.encodings.is_empty());
        ingress.max_runtime_bytes += 1;
        ingress.accept_rtp(now, next, None);
        assert_eq!(ingress.test_runtime_bytes(), next_total);
        assert_eq!(received_rids(&mut ingress), [(22, Some("h".into()))]);
        ingress.accept_rtp(now, rid_packet(11, 20_001, None), None);
        assert!(received_rids(&mut ingress).is_empty());
        assert_eq!(ingress.test_runtime_bytes(), total + guard);
        ingress.max_runtime_bytes = crate::ConnectionLimits::DEFAULT_MAX_RECEIVE_RUNTIME_BYTES;
        for ssrc in 1000..1033 {
            ingress.accept_rtp(now, rid_packet(ssrc, 1, None), None);
            assert!(
                matches!(ingress.poll_event(), Some(Event::EncodingDiscovered(info)) if info.ssrc == ssrc)
            );
            assert!(
                matches!(ingress.poll_event(), Some(Event::Rtp { packet, .. }) if packet.header.ssrc == ssrc && packet.payload.as_ref() == [0x65])
            );
        }
        assert_eq!(ingress.encodings.len(), 34);
        assert_eq!(ingress.runtime_reservations.len(), 34);
        assert_eq!(ingress.encodings_by_media[&0].len(), 34);
        let before = ingress.test_runtime_bytes();
        let guards = ingress.guard_bytes;
        let continuing = rid_packet(22, 2, None);
        ingress.max_runtime_bytes = before + metadata_bytes(&ingress, &continuing, Some("h"));
        ingress.accept_rtp(now, rid_packet(1033, 1, None), None);
        assert!(ingress.poll_event().is_none());
        assert_eq!(ingress.test_runtime_bytes(), before);
        assert_eq!(ingress.guard_bytes, guards);
        assert!(!ingress.has_issued_ssrc(1033));
        assert_eq!(ingress.encodings.len(), 34);
        ingress.accept_rtp(now, continuing, None);
        assert_eq!(received_rids(&mut ingress), [(22, Some("h".into()))]);
        assert_eq!(ingress.stats()[0].received_packets, 2);
        assert_eq!(ingress.test_runtime_bytes(), before);
        ingress.max_runtime_bytes = crate::ConnectionLimits::DEFAULT_MAX_RECEIVE_RUNTIME_BYTES;
        ingress.accept_rtp(now, rid_packet(1033, 1, None), None);
        assert!(
            matches!(ingress.poll_event(), Some(Event::EncodingDiscovered(info)) if info.ssrc == 1033)
        );
        assert_eq!(received_rids(&mut ingress), [(1033, None)]);
        assert_eq!(ingress.encodings.len(), 35);
        let guards = ingress.guard_bytes;
        ingress.retire(1033).unwrap();
        assert!(matches!(
            ingress.poll_event(),
            Some(Event::EncodingRetired { ssrc: 1033, .. })
        ));
        assert_eq!(ingress.guard_bytes, guards);
        assert!(ingress.has_issued_ssrc(1033));
        assert_eq!(ingress.encodings.len(), 34);
        assert_eq!(ingress.runtime_reservations.len(), 34);
        ingress.accept_rtp(now, rid_packet(1033, 2, None), None);
        assert!(ingress.poll_event().is_none());
        ingress.test_runtime_bytes();
        ingress.accept_rtp(now, rid_packet(22, 3, None), None);
        assert!(ingress.queued_media_bytes > 0);
        ingress.abort();
        assert_eq!(ingress.queued_media_bytes, 0);
        assert_eq!(held.payload.as_ref(), &[0x65]);
        assert_eq!(ingress.test_runtime_bytes(), 0);
        assert_eq!(ingress.test_media_bytes(), 0);
        assert!(ingress.runtime_reservations.is_empty());

        let mut plain_facts = rid_ingress(now).media[&0].clone();
        plain_facts.rtcp_reduced_size = true;
        plain_facts.payloads[0].feedback.nack = false;
        let smaller = runtime::bytes(&plain_facts, false).unwrap();
        let plain_storage = runtime::media_bytes(&plain_facts).unwrap();
        assert!(smaller.checked_mul(2).unwrap() < charge);
        let mut plain = IngressOwner::new(
            Box::new([plain_facts]),
            4096,
            plain_storage.checked_add(charge).unwrap(),
            99,
            [b'r'; 32],
            ReceiveFeedback::new(None, now),
        )
        .unwrap();
        plain.accept_rtp(now, rid_packet(11, 1, Some(b'q')), None);
        plain.accept_rtp(now, rid_packet(22, 1, Some(b'h')), None);
        assert_eq!(
            plain.runtime_bytes,
            plain_storage
                .checked_add(smaller.checked_mul(2).unwrap())
                .unwrap()
                .checked_add(2 * guard)
                .unwrap()
                .checked_add(plain.event_backing_bytes())
                .unwrap()
                .checked_add(
                    plain
                        .events
                        .iter()
                        .map(|queued| queued.owned_bytes)
                        .sum::<usize>()
                )
                .unwrap()
        );
        assert_eq!(received_rids(&mut plain).len(), 2);
        let twcc = vec![
            0x8f, 205, 0, 5, 0, 0, 0, 9, 0, 0, 0, 11, 0, 1, 0, 2, 0, 0, 0, 1, 0, 1, 0, 1,
        ];
        let rfc8888 = vec![
            0x8b, 205, 0, 5, 0, 0, 0, 9, 0, 0, 0, 11, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1,
        ];
        let nack = [0x81, 205, 0, 3, 0, 0, 0, 9, 0, 0, 0, 11, 0, 7, 0, 0];
        let pli = [0x81, 206, 0, 2, 0, 0, 0, 9, 0, 0, 0, 11];
        let mut compound = Vec::new();
        for (index, (mode, feedback)) in [
            (PacketFeedbackKind::TransportWide, &twcc),
            (PacketFeedbackKind::Rfc8888, &rfc8888),
        ]
        .into_iter()
        .enumerate()
        {
            let at = now + std::time::Duration::from_secs(u64::try_from(index).unwrap() * 2);
            let seconds = 12 + u32::try_from(index).unwrap();
            compound = vec![0x80, 200, 0, 6];
            for value in [22, seconds, 0x3456_7890, 1234, 1, 1] {
                compound.extend_from_slice(&value.to_be_bytes());
            }
            let mut rr = vec![0x81, 201, 0, 7, 0, 0, 0, 9, 0, 0, 0, 11];
            rr.resize(32, 0);
            rr[16..20].copy_from_slice(&17u32.to_be_bytes());
            compound.extend_from_slice(&rr);
            compound.extend_from_slice(feedback);
            compound.extend_from_slice(&nack);
            compound.extend_from_slice(&pli);
            compound.extend_from_slice(feedback);
            let parsed = rtcp::parse(&compound, at, PathEpoch::from_value(1), mode).unwrap();
            let mut expected = parsed.feedback.clone();
            let mut owned = expected
                .iter()
                .map(|batch| control::feedback_bytes(batch).unwrap())
                .sum::<usize>();
            let mut slots = VecDeque::<control::Feedback>::new();
            slots.try_reserve_exact(expected.len()).unwrap();
            let mut feedback_slots = slots.capacity() * std::mem::size_of::<control::Feedback>();
            let repair_slots = VecDeque::<RepairRequest>::with_capacity(1).capacity()
                * std::mem::size_of::<RepairRequest>();
            let keyframe_slots = VecDeque::<rtcp::KeyframeRequest>::with_capacity(1).capacity()
                * std::mem::size_of::<rtcp::KeyframeRequest>();
            let base = plain.test_runtime_bytes();
            let exact = base + owned + feedback_slots + repair_slots + keyframe_slots;
            plain.max_runtime_bytes = exact;
            let staged = plain
                .prepare_control(parsed.feedback, parsed.repair, parsed.keyframes, 1)
                .unwrap();
            drop(staged);
            assert_eq!(plain.test_runtime_bytes(), base);
            assert_eq!(plain.control_backing_bytes(), 0);
            for admitted in [false, true] {
                plain.max_runtime_bytes = exact - usize::from(!admitted);
                let (receipts, retired) = plain.accept_rtcp(
                    at,
                    compound.clone(),
                    PathEpoch::from_value(1),
                    Some(mode),
                    |_| {},
                );
                assert!(retired.is_empty());
                let tick = if admitted { 2 } else { 1 };
                let report = plain
                    .encodings
                    .get_mut(&22)
                    .unwrap()
                    .receiver
                    .poll_control(at + std::time::Duration::from_secs(tick), 99, 22)
                    .unwrap();
                let report = crate::packet::RtcpCompound::parse(&report)
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .receiver_report()
                    .unwrap()
                    .unwrap();
                let previous = if index == 0 { 0 } else { 0x000c_3456 };
                assert_eq!(
                    report.reports().next().unwrap().last_sender_report,
                    if admitted {
                        (seconds << 16) | 0x3456
                    } else {
                        previous
                    }
                );
                if admitted {
                    assert_eq!(
                        receipts,
                        [rtcp::ReportReceipt {
                            ssrc: 11,
                            highest_sequence: 17
                        }]
                    );
                    assert_eq!(plain.test_runtime_bytes(), exact);
                } else {
                    assert!(receipts.is_empty());
                    assert!(
                        plain.events.is_empty()
                            && plain.feedback.is_empty()
                            && plain.repair.is_empty()
                            && plain.keyframes.is_empty()
                    );
                    assert_eq!(plain.test_runtime_bytes(), base);
                }
            }
            if index == 0 {
                let feedback_at = at + std::time::Duration::from_secs(2);
                let dropped = plain.dropped();
                plain.accept_rtcp(
                    feedback_at,
                    feedback.clone(),
                    PathEpoch::from_value(1),
                    Some(mode),
                    |_| {},
                );
                assert_eq!(plain.dropped(), dropped + 1);
                assert_eq!(plain.test_runtime_bytes(), exact);
                let extra = control::feedback_bytes(&expected[0]).unwrap();
                plain.max_runtime_bytes = exact + extra + feedback_slots;
                plain.accept_rtcp(
                    feedback_at,
                    feedback.clone(),
                    PathEpoch::from_value(1),
                    Some(mode),
                    |_| {},
                );
                owned += extra;
                let mut batch = expected[0].clone();
                batch.received_at = feedback_at;
                expected.push(batch);
                feedback_slots *= 2;
                assert_eq!(plain.test_runtime_bytes(), plain.max_runtime_bytes);
                assert_eq!(plain.feedback.capacity(), 4);
            } else {
                plain.retire(11).unwrap();
            }
            let before = plain.test_runtime_bytes();
            let keyframe = plain.poll_keyframe().unwrap();
            assert_eq!(keyframe.media_ssrc, 11);
            assert_eq!(keyframe.fir, None);
            assert_eq!(plain.test_runtime_bytes(), before - keyframe_slots);
            let before = plain.test_runtime_bytes();
            assert_eq!(
                plain.poll_repair(),
                Some(RepairRequest {
                    media_ssrc: 11,
                    sequence: 7
                })
            );
            assert_eq!(plain.test_runtime_bytes(), before - repair_slots);
            let before = plain.test_runtime_bytes();
            let count = expected.len();
            for (index, batch) in expected.into_iter().enumerate() {
                let owned = control::feedback_bytes(&batch).unwrap();
                let previous = plain.test_runtime_bytes();
                assert_eq!(plain.poll_feedback(), Some(batch));
                assert_eq!(
                    plain.test_runtime_bytes(),
                    previous
                        - owned
                        - if index + 1 == count {
                            feedback_slots
                        } else {
                            0
                        }
                );
            }
            assert_eq!(plain.test_runtime_bytes(), before - owned - feedback_slots);
            assert_eq!(plain.control_backing_bytes(), 0);
            while plain.poll_event().is_some() {}
        }
        let control_at = now + std::time::Duration::from_secs(4);
        let base = plain.test_runtime_bytes();
        plain.max_runtime_bytes = crate::ConnectionLimits::DEFAULT_MAX_RECEIVE_RUNTIME_BYTES;
        let mut backlog = twcc.clone();
        backlog.extend_from_slice(&nack);
        backlog.extend_from_slice(&pli);
        for _ in 0..257 {
            let dropped = plain.dropped();
            let (receipts, retired) = plain.accept_rtcp(
                control_at,
                backlog.clone(),
                PathEpoch::from_value(1),
                Some(PacketFeedbackKind::TransportWide),
                |_| {},
            );
            assert!(receipts.is_empty() && retired.is_empty());
            assert_eq!(plain.dropped(), dropped);
            plain.test_runtime_bytes();
        }
        assert_eq!(plain.feedback.len(), 257);
        assert_eq!(plain.repair.len(), 257);
        assert_eq!(plain.keyframes.len(), 257);
        let queued = plain.test_runtime_bytes();
        compound[8..12].copy_from_slice(&14u32.to_be_bytes());
        let parsed = rtcp::parse(
            &compound,
            control_at,
            PathEpoch::from_value(1),
            PacketFeedbackKind::Rfc8888,
        )
        .unwrap();
        assert!(plain.feedback.capacity() >= plain.feedback.len() + parsed.feedback.len());
        assert!(plain.repair.capacity() >= plain.repair.len() + parsed.repair.len());
        assert!(plain.keyframes.capacity() >= plain.keyframes.len() + parsed.keyframes.len());
        let extra = parsed
            .feedback
            .iter()
            .map(|batch| control::feedback_bytes(batch).unwrap())
            .sum::<usize>();
        let exact = queued + extra;
        for admitted in [false, true] {
            plain.max_runtime_bytes = exact - usize::from(!admitted);
            let (receipts, retired) = plain.accept_rtcp(
                control_at,
                compound.clone(),
                PathEpoch::from_value(1),
                Some(PacketFeedbackKind::Rfc8888),
                |_| {},
            );
            assert!(retired.is_empty());
            if admitted {
                assert_eq!(
                    receipts,
                    [rtcp::ReportReceipt {
                        ssrc: 11,
                        highest_sequence: 17
                    }]
                );
            } else {
                assert!(receipts.is_empty());
            }
            let added = usize::from(admitted);
            assert_eq!(plain.feedback.len(), 257 + added * 2);
            assert_eq!(plain.repair.len(), 257 + added);
            assert_eq!(plain.keyframes.len(), 257 + added);
            assert_eq!(plain.events.len(), added);
            assert_eq!(
                plain.test_runtime_bytes(),
                if admitted { exact } else { queued }
            );
            let report = plain
                .encodings
                .get_mut(&22)
                .unwrap()
                .receiver
                .poll_control(
                    control_at + std::time::Duration::from_secs(1 + u64::from(admitted)),
                    99,
                    22,
                )
                .unwrap();
            let report = crate::packet::RtcpCompound::parse(&report)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .receiver_report()
                .unwrap()
                .unwrap();
            assert_eq!(
                report.reports().next().unwrap().last_sender_report,
                ((if admitted { 14 } else { 13 }) << 16) | 0x3456
            );
        }
        while plain.poll_repair().is_some() {}
        while plain.poll_feedback().is_some() {}
        while plain.poll_event().is_some() {}
        let retained = plain.test_runtime_bytes();
        let requests: Vec<_> = plain.poll_keyframes().collect();
        assert_eq!(requests.len(), 256);
        assert!(
            requests
                .iter()
                .all(|request| request.media_ssrc == 11 && request.fir.is_none())
        );
        assert_eq!(plain.keyframes.len(), 2);
        assert!(plain.has_pending_output());
        assert_eq!(plain.test_runtime_bytes(), retained);
        assert_eq!(plain.poll_keyframes().count(), 2);
        assert!(!plain.has_pending_output());
        assert_eq!(plain.control_backing_bytes(), 0);
        assert_eq!(plain.test_runtime_bytes(), base);
        let full = plain.test_limit_runtime_to_current_usage();
        let mut compressed = twcc;
        compressed[14..16].copy_from_slice(&8192u16.to_be_bytes());
        compressed[20..24].copy_from_slice(&[0x1f, 0xff, 0, 1]);
        compressed.extend_from_slice(&[0x81, 203, 0, 1, 0, 0, 0, 22]);
        let (receipts, retired) = plain.accept_rtcp(
            control_at,
            compressed,
            PathEpoch::from_value(1),
            Some(PacketFeedbackKind::TransportWide),
            |_| {},
        );
        assert!(receipts.is_empty());
        assert_eq!(retired, [22]);
        assert!(plain.feedback.is_empty());
        assert!(plain.test_runtime_bytes() < full);
        plain.max_runtime_bytes = crate::ConnectionLimits::DEFAULT_MAX_RECEIVE_RUNTIME_BYTES;
        assert_eq!(plain.control_backing_bytes(), 0);
        while plain.poll_event().is_some() {}
        assert!(!plain.has_pending_output());
        plain.max_bytes = crate::ConnectionLimits::DEFAULT_MAX_QUEUED_MEDIA_BYTES;
        plain.accept_rtp(control_at, rid_packet(33, 1, Some(b'q')), None);
        assert_eq!(received_rids(&mut plain), [(33, Some("q".into()))]);
        for sequence in 2..=258 {
            plain.accept_rtp(control_at, rid_packet(33, sequence, Some(b'q')), None);
        }
        assert_eq!(plain.events.len(), 257);
        plain.accept_rtp(control_at, rid_packet(44, 1, Some(b'h')), None);
        assert_eq!(plain.events.len(), 259);
        assert!(plain.encodings.contains_key(&44));
        let full = plain.test_limit_runtime_to_current_usage();
        let next = rid_packet(33, 259, Some(b'q'));
        let metadata = metadata_bytes(&plain, &next, Some("q"));
        let received = plain.encodings[&33].receiver.received();
        plain.accept_rtp(control_at, next.clone(), None);
        assert_eq!(plain.events.len(), 259);
        assert_eq!(plain.test_runtime_bytes(), full);
        assert_eq!(plain.encodings[&33].receiver.received(), received);
        plain.max_runtime_bytes += metadata;
        plain.accept_rtp(control_at, next, None);
        assert_eq!(plain.events.len(), 260);
        assert_eq!(plain.test_runtime_bytes(), full + metadata);
        assert_eq!(plain.encodings[&33].receiver.received(), received + 1);
        plain.retire(33).unwrap();
        assert_eq!(plain.events.len(), 261);
        assert!(
            plain.poll_event().is_none(),
            "stale discard work stays bounded"
        );
        assert_eq!(plain.events.len(), 5);
        assert!(
            plain.has_pending_output(),
            "remaining events need immediate service"
        );
        assert_eq!(received_rids(&mut plain), [(44, Some("h".into()))]);
        assert_eq!(plain.queued_media_bytes, 0);
        plain.retire(44).unwrap();
        assert!(matches!(
            plain.poll_event(),
            Some(Event::EncodingRetired { ssrc: 44, .. })
        ));
        assert_eq!(plain.events.capacity(), 0);
        plain.accept_rtcp(
            control_at,
            compound,
            PathEpoch::from_value(1),
            Some(PacketFeedbackKind::Rfc8888),
            |_| {},
        );
        assert!(plain.control_backing_bytes() > 0);
        plain.abort();
        assert_eq!(plain.control_backing_bytes(), 0);
        assert_eq!(plain.events.capacity(), 0);
        assert_eq!(plain.test_runtime_bytes(), 0);
    }

    #[test]
    fn fir_has_one_sequence_per_live_primary_and_commits_only_on_acceptance() {
        use crate::WriteError;
        use std::time::Duration;
        let start = Instant::now();
        let mut ingress = rid_ingress(start);
        let reject = |_: &[u8]| panic!("unexpected FIR");
        ingress.accept_rtp(start, rid_packet(11, 1, Some(b'q')), None);
        assert_eq!(
            ingress.request_full_intra(start, 11, reject),
            Err(WriteError::UnknownEncoding)
        );
        let feedback = &mut ingress.media.get_mut(&0).unwrap().payloads[0].feedback;
        feedback.fir = true;
        feedback.pli = false;
        assert_eq!(
            ingress.keyframe_request(11),
            Err(WriteError::UnknownEncoding)
        );
        assert_eq!(
            ingress.request_full_intra(start, 12, reject),
            Err(WriteError::UnknownEncoding)
        );
        ingress.accept_rtp(start, rid_packet(12, 1, Some(b'h')), None);
        let check = |ssrc: u8, sequence| {
            move |packet: &[u8]| {
                assert!(packet.ends_with(&[
                    0x84, 206, 0, 4, 0, 0, 0, 99, 0, 0, 0, 0, 0, 0, 0, ssrc, sequence, 0, 0, 0
                ]));
                Ok(())
            }
        };
        assert_eq!(
            ingress.request_full_intra(start, 11, |_| Err(WriteError::WouldBlock)),
            Err(WriteError::WouldBlock)
        );
        assert!(!ingress.receiver_compound_queued);
        for i in 0..=256u64 {
            let at = start + Duration::from_secs(i);
            ingress
                .request_full_intra(at, 11, check(11, i as u8))
                .unwrap();
            assert_eq!(
                ingress.request_full_intra(at + Duration::from_millis(999), 11, reject),
                Err(WriteError::WouldBlock)
            );
            if i == 1 {
                ingress.request_full_intra(at, 12, check(12, 0)).unwrap();
            }
        }
        ingress.retire(11).unwrap();
        assert_eq!(
            ingress.request_full_intra(start + Duration::from_secs(300), 11, reject),
            Err(WriteError::UnknownEncoding)
        );
    }

    #[test]
    fn offered_primary_can_bootstrap_a_keyframe_without_discovering_an_encoding() {
        let facts = IngressMediaFacts {
            kind: crate::MediaKind::Video,
            rtcp_cname: None,
            rtcp_reduced_size: false,
            mid: "video".into(),
            payloads: Box::new([RtpReceiveCodec {
                feedback: crate::RtpReceiveFeedback {
                    congestion: true,
                    nack: true,
                    pli: true,
                    fir: false,
                },
                payload_type: 96,
                clock_rate: 90_000,
                channels: None,
                profile: Some(crate::CodecProfile::H264 {
                    profile_level_id: None,
                    packetization_mode: 1,
                    level_asymmetry_allowed: false,
                }),
            }]),
            repairs: Box::new([(97, 96)]),
            ssrc_repairs: Box::new([(12, 11), (12, 11)]),
            ssrcs: Box::new([11, 12]),
            rids: Box::new([]),
            extensions: Box::new([]),
            allow_mixed_extensions: false,
        };
        let now = Instant::now();
        let mut feedback = ReceiveFeedback::new(Some(PacketFeedbackKind::Rfc8888), now);
        let feedback_bytes = feedback.reserve(usize::MAX).unwrap();
        let required = runtime::media_bytes(&facts)
            .unwrap()
            .checked_add(runtime::bytes(&facts, false).unwrap())
            .unwrap()
            .checked_add(2 * SSRC_GUARD_BYTES)
            .unwrap()
            .checked_add(std::mem::size_of::<QueuedEvent>())
            .unwrap()
            .checked_add(feedback_bytes)
            .unwrap();
        assert!(matches!(
            IngressOwner::new(
                Box::new([facts.clone()]),
                4096,
                required.checked_sub(1).unwrap(),
                99,
                [b'r'; 32],
                ReceiveFeedback::new(Some(PacketFeedbackKind::Rfc8888), now),
            ),
            Err(crate::AcceptError::SessionLimitExceeded)
        ));
        let mut ingress =
            IngressOwner::new(Box::new([facts]), 4096, required, 99, [b'r'; 32], feedback).unwrap();
        ingress.media.get_mut(&0).unwrap().payloads[0].feedback.pli = false;
        assert_eq!(
            ingress.keyframe_request(11),
            Err(crate::WriteError::UnknownEncoding)
        );
        ingress.media.get_mut(&0).unwrap().payloads[0].feedback.pli = true;
        let request = ingress.keyframe_request(11).unwrap();
        assert_eq!(&request[..4], &[0x81, 206, 0, 2]);
        assert_eq!(&request[4..8], &99_u32.to_be_bytes());
        assert_eq!(&request[8..], &11_u32.to_be_bytes());
        for ssrc in [0, 12, 13] {
            assert_eq!(
                ingress.keyframe_request(ssrc).unwrap_err(),
                crate::WriteError::UnknownEncoding
            );
        }
        assert!(ingress.poll_event().is_none());
        assert!(
            ingress.stats().is_empty(),
            "signaling is not authenticated encoding discovery"
        );
        let packet = vec![0x80, 97, 0, 50, 0, 0, 0, 0, 0, 0, 0, 12, 0, 1, 0x65];
        ingress.accept_rtp(now, packet.clone(), None);
        assert!(ingress.stats().is_empty());
        assert_eq!(ingress.test_runtime_bytes(), required);
        let reported_at = now + std::time::Duration::from_millis(50);
        let report = ingress.poll_control(reported_at).unwrap();
        assert_eq!(&report[..4], &[0x80, 201, 0, 1]);
        let parsed = rtcp::parse(
            &report,
            reported_at,
            PathEpoch::from_value(1),
            PacketFeedbackKind::Rfc8888,
        )
        .unwrap();
        let rtcp::FeedbackReport::Rfc8888 { reports, .. } = &parsed.feedback[0].report else {
            panic!("physical receipt without accepting an encoding");
        };
        assert!(
            matches!(&parsed.lifecycle[0], LifecycleFact::Cname { ssrc: 99, cname }
            if cname.as_bytes() == ingress.receiver_cname)
        );
        assert_eq!(reports[0].ssrc, 12);
        assert_eq!(reports[0].begin_sequence, 50);
        assert!(matches!(
            reports[0].statuses[0],
            rtcp::Rfc8888Status::Received { .. }
        ));
        assert_eq!(ingress.test_runtime_bytes(), required);
        let metadata = 2 * "video".len() + std::mem::size_of::<crate::RtpPayloadInfo>();
        ingress.max_runtime_bytes = required + 2 * std::mem::size_of::<QueuedEvent>() + metadata;
        let capacity = ingress.events.capacity();
        let staged = ingress.prepare_events(ingress.runtime_bytes, 1, 2).unwrap();
        drop(staged);
        assert_eq!(ingress.events.capacity(), capacity);
        assert_eq!(ingress.test_runtime_bytes(), required);
        ingress.accept_rtp(reported_at, packet, None);
        assert!(matches!(
            ingress.poll_event(),
            Some(Event::EncodingDiscovered { .. })
        ));
        assert_eq!(ingress.encodings[&11].repair_ssrc, Some(12));
        assert_eq!(ingress.repair_by_ssrc.get(&12), Some(&11));
        ingress.test_runtime_bytes();
        ingress.retire(11).unwrap();
        assert_eq!(
            ingress.keyframe_request(11).unwrap_err(),
            crate::WriteError::UnknownEncoding
        );
        assert_eq!(ingress.receive_feedback.storage_bytes(), feedback_bytes);
        ingress.abort();
        assert_eq!(ingress.receive_feedback.storage_bytes(), 0);
        assert_eq!(ingress.test_runtime_bytes(), 0);
    }
}
