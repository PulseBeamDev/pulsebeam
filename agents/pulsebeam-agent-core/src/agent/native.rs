//! Lower effective SDK demand to directional RTP profiles and control intents.
//! The installed carrier still supplies each exact RTP instance and lifetime.

use std::collections::{BTreeMap, BTreeSet};

use pulsebeam_proto::{
    native::{Direction, OpaqueClock, OpaqueService, PayloadFormat, ProfileTable},
    state::{self as wire, track::Kind, validation},
};

use super::{Agent, Session, Transport, native_lifecycle::DataPublication};
use crate::{
    DataDelivery, Generation, MediaKind, MediaSlot, TrackOwner, TrackSelector,
    resource_control::{BindingChange, Error, ResourceControl, TrackIntent, refusal_failure},
};

/// Logical demand is not a physical resource ID. Retargeting a slot to a
/// different source requires retiring the previous resource and preparing a
/// fresh RTP instance.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum NativeResource {
    MediaPublication(MediaSlot),
    DataPublication(String),
    AudioSubscription(String),
    VideoSubscription(u32),
    DataSubscription(TrackSelector),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NativeTarget {
    pub resource: NativeResource,
    pub receive_mode: Option<DataDelivery>,
    owner: Option<TrackOwner>,
    target: TrackIntent,
    profile_id: u32,
    settings: wire::ResourceSettings,
    opaque: Option<wire::OpaqueOptions>,
}

#[derive(Default)]
struct NativePlan {
    targets: Vec<NativeTarget>,
    unsupported: BTreeMap<NativeResource, TrackIntent>,
}

impl NativeTarget {
    pub(crate) fn owner(&self) -> Option<TrackOwner> {
        self.owner
    }

    pub fn direction(&self) -> Direction {
        self.target.direction()
    }

    pub(crate) fn addresses(&self, intent: &TrackIntent) -> bool {
        self.owner.is_none() && self.target == *intent
    }

    pub fn profile_id(&self) -> u32 {
        self.profile_id
    }

    /// Only settings may change on a live binding. A released and re-created
    /// owned publication or a new source must use a new resource and instance.
    pub fn keeps_binding(&self, next: &Self) -> bool {
        self.resource == next.resource
            && self.owner == next.owner
            && self.receive_mode == next.receive_mode
            && self.target == next.target
            && self.profile_id == next.profile_id
            && self.opaque == next.opaque
    }

    pub(crate) fn publication_label(&self) -> Option<(wire::TrackKind, &str)> {
        let TrackIntent::Publish(name) = &self.target else {
            return None;
        };
        let kind = match &self.resource {
            NativeResource::MediaPublication(slot) => match slot.kind() {
                MediaKind::Audio => wire::TrackKind::Audio,
                MediaKind::Video => wire::TrackKind::Video,
            },
            NativeResource::DataPublication(_) => wire::TrackKind::Data,
            _ => return None,
        };
        Some((kind, name))
    }

    /// A settings edit names the installed binding; a cold target carries no
    /// binding ID and is sent with the carrier's newly prepared RTP instance.
    pub fn intent(
        &self,
        resource: u64,
        revision: u64,
        binding_id: Option<u64>,
    ) -> wire::ControlIntent {
        let action = self.target.clone().lower(
            self.profile_id,
            Some(self.settings),
            binding_id,
            self.opaque,
        );
        wire::ControlIntent {
            resource,
            revision,
            action: Some(action),
        }
    }
}

impl Agent {
    /// Project a matched control result after the host has installed or fenced
    /// its exact local binding. This state is observational, not send authority.
    pub fn observe_native_resource(
        &mut self,
        control: &ResourceControl,
        generation: Generation,
        result: wire::ControlResult,
        ready: bool,
    ) {
        if !control.is_connected(generation.get()) || self.snapshot.generation != Some(generation) {
            return;
        }
        let Some(outcome) = result.outcome else {
            return;
        };
        if matches!(outcome, wire::control_result::Outcome::Live(_)) && !ready {
            return;
        }
        self.request_reconciliation();
        self.record_native_data_publication(
            control,
            generation,
            DataPublication {
                resource: result.resource,
                revision: result.revision,
                version: Some(result.version),
                outcome,
            },
        );
    }

    pub fn observe_native_data_publication_refusal(
        &mut self,
        control: &ResourceControl,
        generation: Generation,
        refusal: wire::ResourceRefusal,
    ) {
        self.record_native_data_publication(
            control,
            generation,
            DataPublication {
                resource: refusal.resource,
                revision: refusal.revision,
                version: None,
                outcome: wire::control_result::Outcome::Failure(refusal_failure(&refusal)),
            },
        );
    }

    fn record_native_data_publication(
        &mut self,
        control: &ResourceControl,
        generation: Generation,
        observed: DataPublication,
    ) {
        let Some((NativeResource::DataPublication(track), owner)) =
            control.owned_target(generation.get(), observed.resource)
        else {
            return;
        };
        if self.resources.data_publication_owner(track) != Some(owner) {
            return;
        }
        let Some(Session::Native(native)) = self
            .active
            .as_mut()
            .filter(|active| active.generation == generation && !active.signaling_terminal)
        else {
            return;
        };
        if native.data_publications.get(&owner).is_some_and(|entry| {
            (entry.resource, entry.revision, entry.version)
                >= (observed.resource, observed.revision, observed.version)
        }) {
            return;
        }
        native.data_publications.insert(owner, observed);
        self.bump_snapshot();
    }

    pub fn retire_native_data_publications(
        &mut self,
        control: &ResourceControl,
        generation: Generation,
    ) {
        let Some(Session::Native(native)) = self
            .active
            .as_mut()
            .filter(|active| active.generation == generation)
        else {
            return;
        };
        let before = native.data_publications.len();
        native.data_publications.retain(|owner, entry| {
            matches!(control.owned_target(generation.get(), entry.resource),
                Some((NativeResource::DataPublication(track), current)) if current == *owner && self.resources.data_publication_owner(track) == Some(*owner))
        });
        if native.data_publications.len() != before {
            self.bump_snapshot();
        }
    }

    fn native_lookups(&self) -> Vec<wire::LogicalSourceAddress> {
        if !self.desired.connected {
            return Vec::new();
        }
        let mut names = BTreeSet::new();
        for selector in &self.desired.audio.selected {
            names.insert((selector.clone(), wire::TrackKind::Audio));
        }
        for selector in self
            .desired
            .video
            .iter()
            .filter_map(|video| video.selector.as_ref())
        {
            names.insert((selector.clone(), wire::TrackKind::Video));
        }
        for selector in self
            .desired
            .source_demand(&self.resources, core::iter::empty())
            .into_keys()
        {
            names.insert((selector, wire::TrackKind::Data));
        }
        names
            .into_iter()
            .map(|(selector, kind)| selector.address(kind))
            .collect()
    }

    /// Project the same effective demand used by the owned-resource API. The
    /// caller supplies the current verified connection identity and profiles.
    /// No result from this projection constitutes admission or cutoff.
    pub fn reconcile_native(
        &self,
        control: &mut ResourceControl,
        generation: u64,
        room: &str,
        participant: &str,
        profiles: &ProfileTable,
        now: std::time::Duration,
    ) -> Result<Vec<BindingChange>, Error> {
        if self.transport == Transport::Native {
            let Some(Session::Native(installed)) = self.active.as_ref() else {
                return Ok(Vec::new());
            };
            let active = &installed.scope;
            if active.signaling_terminal
                || active.generation.get() != generation
                || active.room_id.as_deref() != Some(room)
                || active.participant_id != participant
                || installed.grant.is_none()
                || installed.grant != control.catalog_scope()
            {
                return Ok(Vec::new());
            }
        }
        if !control.is_connected(generation) {
            return Err(Error::Generation);
        }
        // A bare publication ID may need a profile from the joined room.
        // Literal addresses and pins with supplied formats do not depend on enumeration.
        if self.desired.connected
            && self
                .desired
                .audio
                .pinned
                .iter()
                .chain(
                    self.desired
                        .video
                        .iter()
                        .filter(|video| video.selector.is_none())
                        .map(|video| &video.publication_id),
                )
                .any(|id| {
                    !self
                        .desired
                        .rtp_sources
                        .iter()
                        .any(|source| source.publication_id == *id)
                })
        {
            control.open_catalog(room, now)?;
        }
        control.reconcile_lookups(self.native_lookups(), now)?;
        let plan = self.native_targets(room, participant, profiles, control);
        control.reconcile_targets(generation, plan.targets, plan.unsupported, now)
    }

    fn native_targets(
        &self,
        room: &str,
        participant: &str,
        profiles: &ProfileTable,
        control: &ResourceControl,
    ) -> NativePlan {
        let mut plan = NativePlan::default();
        if !self.desired.connected || self.snapshot.desired_room.as_deref() != Some(room) {
            return plan;
        }
        let receive_profile = |source: &wire::CodecFormat| {
            let select = |matches: fn(&wire::CodecFormat, &wire::CodecFormat) -> bool| {
                profiles
                    .for_direction(Direction::EdgeToClient)
                    .find(|p| matches!(&p.format, PayloadFormat::Media { codec } if matches(source, codec)))
                    .map(|p| p.id)
            };
            select(validation::formats_equivalent)
                .or_else(|| select(validation::rtp_receiver_compatible))
        };
        let targets = &mut plan.targets;
        for desired in &self.desired.publications {
            let requirement = self.resources.publication_video_codec(&desired.track_id);
            let mut candidates = profiles.for_direction(Direction::ClientToEdge).filter(|p| {
                let PayloadFormat::Media { codec } = &p.format else {
                    return false;
                };
                match desired.kind {
                    MediaKind::Audio => matches!(
                        codec.known_codec(),
                        Some(wire::codec_format::Codec::Opus(_))
                    ),
                    MediaKind::Video => {
                        codec.mime_type.starts_with("video/")
                            && requirement.is_none_or(|video| video.matches(codec))
                    }
                }
            });
            // A raw publication has no encoder to choose for it. Never infer
            // its payload syntax from the order of the negotiated profiles.
            let (Some(selected), None) = (candidates.next(), candidates.next()) else {
                continue;
            };
            let id = selected.id;
            targets.push(publication(
                NativeResource::MediaPublication(desired.media_slot()),
                &desired.track_id,
                id,
                desired.active,
                None,
                self.resources
                    .media_publication_owner(desired.kind, &desired.track_id),
            ));
        }
        for (label, clock, options) in self.desired.data_publishers() {
            let key = NativeResource::DataPublication(label.clone());
            if let Some(id) = opaque_profile(profiles, Direction::ClientToEdge, clock, options) {
                targets.push(publication(
                    key,
                    label,
                    id,
                    true,
                    Some(options),
                    self.resources.data_publication_owner(label),
                ));
            } else {
                plan.unsupported
                    .insert(key, TrackIntent::Publish(label.clone()));
            }
        }

        let pinned = |id: &str, kind| {
            if let Some(track) = catalog_track(control, room, |track| track.publication_id == id)
                && let Some(codec) = media_format(track, kind)
            {
                return Some((track.room_id.clone(), receive_profile(codec)?));
            }
            let source = self
                .desired
                .rtp_sources
                .iter()
                .find(|source| source.publication_id == id)?;
            let codec = source.format();
            let prefix = match kind {
                MediaKind::Audio => "audio/",
                MediaKind::Video => "video/",
            };
            codec.mime_type.starts_with(prefix).then_some(())?;
            Some((source.room.clone(), receive_profile(&codec)?))
        };
        let selected = |selector: &TrackSelector, kind| {
            let wire_kind = match kind {
                MediaKind::Audio => wire::TrackKind::Audio,
                MediaKind::Video => wire::TrackKind::Video,
            };
            let track = control.sources.resolved(&selector.address(wire_kind))?;
            let codec = media_format(track, kind)?;
            Some((
                track.publication_id.clone(),
                track.room_id.clone(),
                receive_profile(codec)?,
            ))
        };
        let mut audio = BTreeMap::new();
        for id in &self.desired.audio.pinned {
            if let Some((room, profile)) = pinned(id, MediaKind::Audio) {
                audio.insert(id.clone(), (room, profile));
            }
        }
        for selector in &self.desired.audio.selected {
            if let Some((id, room, profile)) = selected(selector, MediaKind::Audio) {
                audio.insert(id, (room, profile));
            }
        }
        for (id, (room, profile)) in audio {
            targets.push(subscription(
                NativeResource::AudioSubscription(id.clone()),
                id,
                room,
                profile,
                super::webrtc::audio_options(),
                None,
            ));
        }
        for video in &self.desired.video {
            let resolved = if let Some(selector) = &video.selector {
                selected(selector, MediaKind::Video)
            } else {
                pinned(&video.publication_id, MediaKind::Video)
                    .map(|(room, profile)| (video.publication_id.clone(), room, profile))
            };
            if let Some((id, room, profile)) = resolved {
                targets.push(subscription(
                    NativeResource::VideoSubscription(video.slot),
                    id,
                    room,
                    profile,
                    Some(super::webrtc::video_receive(video)),
                    None,
                ));
            }
        }
        for (selector, demand) in self
            .desired
            .source_demand(&self.resources, core::iter::empty())
        {
            let Some(track) = control
                .sources
                .resolved(&selector.address(wire::TrackKind::Data))
            else {
                continue;
            };
            let Some(Kind::Data(data)) = &track.kind else {
                continue;
            };
            let mode = demand.mode(data);
            if (!demand.wants_packets() && mode.is_none())
                || (track.room_id == room && track.participant_id == participant)
            {
                continue;
            }
            let key = NativeResource::DataSubscription(selector);
            let options = wire::OpaqueOptions {
                require_descriptor: data.require_descriptor,
                require_capture_time: data.require_capture_time,
                ..Default::default()
            };
            let receive = demand.target(mode);
            if let Ok(clock) = data.clock_rate.try_into()
                && (receive.is_none() || data.require_descriptor)
                && let Some(id) = opaque_profile(profiles, Direction::EdgeToClient, clock, options)
            {
                targets.push(subscription(
                    key,
                    track.publication_id.clone(),
                    track.room_id.clone(),
                    id,
                    receive,
                    mode,
                ));
            } else {
                plan.unsupported.insert(
                    key,
                    TrackIntent::Subscribe {
                        room: track.room_id.clone(),
                        publication_id: track.publication_id.clone(),
                    },
                );
            }
        }
        plan
    }
}

fn opaque_profile(
    profiles: &ProfileTable,
    direction: Direction,
    clock: OpaqueClock,
    options: wire::OpaqueOptions,
) -> Option<u32> {
    profiles
        .for_direction(direction)
        .find(|profile| {
            matches!(profile.format, PayloadFormat::Opaque { clock_rate } if clock_rate == clock)
                && options
                    .admit(
                        clock,
                        &profile.header_extensions,
                        &profile.feedback,
                        OpaqueService::LowDelay,
                    )
                    .is_ok()
        })
        .map(|profile| profile.id)
}

fn media_format(track: &wire::Track, kind: MediaKind) -> Option<&wire::CodecFormat> {
    match (kind, &track.kind) {
        (MediaKind::Audio, Some(Kind::Audio(track))) => track.format.as_ref(),
        (MediaKind::Video, Some(Kind::Video(track))) => track.format.as_ref(),
        _ => None,
    }
}

fn catalog_track<'a>(
    control: &'a ResourceControl,
    room: &str,
    matches: impl Fn(&wire::Track) -> bool,
) -> Option<&'a wire::Track> {
    let snapshot = control.catalog(room)?;
    // Read one exact row, never use an incomplete cut as evidence of absence.
    [snapshot.collecting, snapshot.completed]
        .into_iter()
        .flatten()
        .flat_map(|cut| &cut.records)
        .find_map(|row| match &row.value {
            Some(wire::control_catalog_record::Value::Track(track))
                if track.room_id == room && matches(track) =>
            {
                Some(track)
            }
            _ => None,
        })
}

fn publication(
    resource: NativeResource,
    name: &str,
    profile_id: u32,
    enabled: bool,
    opaque: Option<wire::OpaqueOptions>,
    owner: Option<TrackOwner>,
) -> NativeTarget {
    NativeTarget {
        resource,
        receive_mode: None,
        owner,
        target: TrackIntent::Publish(name.into()),
        profile_id,
        settings: wire::ResourceSettings {
            enabled: Some(enabled),
            receive: None,
        },
        opaque,
    }
}

fn subscription(
    resource: NativeResource,
    publication_id: String,
    room: String,
    profile_id: u32,
    receive: Option<wire::resource_settings::Receive>,
    receive_mode: Option<DataDelivery>,
) -> NativeTarget {
    NativeTarget {
        resource,
        receive_mode,
        owner: None,
        target: TrackIntent::Subscribe {
            room,
            publication_id,
        },
        profile_id,
        settings: wire::ResourceSettings {
            enabled: Some(true),
            receive,
        },
        opaque: None,
    }
}

#[cfg(test)]
mod tests;
