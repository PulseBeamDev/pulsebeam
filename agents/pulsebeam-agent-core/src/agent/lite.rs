//! Lower effective SDK demand to directional RTP profiles and control intents.
//! The installed carrier still supplies each exact RTP instance and lifetime.

use std::collections::{BTreeMap, BTreeSet};

use pulsebeam_proto::{
    native_lite::{Direction, OpaqueClock, OpaqueService, PayloadFormat, ProfileTable},
    state::{self as wire, track::Kind, validation::formats_equivalent},
};

use super::{Agent, Session, Transport, lite_lifecycle::DataPublication};
use crate::{
    DataDelivery, Generation, MediaKind, MediaSlot, TrackOwner, TrackSelector,
    resource_control::{BindingChange, Error, ResourceControl, TrackIntent, refusal_failure},
};

/// Logical demand is not a physical resource ID. Retargeting a slot to a
/// different source requires retiring the previous resource and preparing a
/// fresh RTP instance.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LiteResource {
    MediaPublication(MediaSlot),
    DataPublication(String),
    AudioSubscription(String),
    VideoSubscription(u32),
    DataSubscription(TrackSelector),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LiteTarget {
    pub resource: LiteResource,
    pub receive_mode: Option<DataDelivery>,
    owner: Option<TrackOwner>,
    target: TrackIntent,
    profile_id: u32,
    settings: wire::ResourceSettings,
    opaque: Option<wire::OpaqueOptions>,
}

#[derive(Default)]
struct LitePlan {
    targets: Vec<LiteTarget>,
    unsupported: BTreeMap<LiteResource, TrackIntent>,
}

impl LiteTarget {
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
            LiteResource::MediaPublication(slot) => match slot.kind() {
                MediaKind::Audio => wire::TrackKind::Audio,
                MediaKind::Video => wire::TrackKind::Video,
            },
            LiteResource::DataPublication(_) => wire::TrackKind::Data,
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
    pub fn observe_lite_resource(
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
        self.record_lite_data_publication(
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

    pub fn observe_lite_data_publication_refusal(
        &mut self,
        control: &ResourceControl,
        generation: Generation,
        refusal: wire::ResourceRefusal,
    ) {
        self.record_lite_data_publication(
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

    fn record_lite_data_publication(
        &mut self,
        control: &ResourceControl,
        generation: Generation,
        observed: DataPublication,
    ) {
        let Some((LiteResource::DataPublication(track), owner)) =
            control.owned_target(generation.get(), observed.resource)
        else {
            return;
        };
        if self.resources.data_publication_owner(track) != Some(owner) {
            return;
        }
        let Some(Session::Lite(lite)) = self
            .active
            .as_mut()
            .filter(|active| active.generation == generation && !active.signaling_terminal)
        else {
            return;
        };
        if lite.data_publications.get(&owner).is_some_and(|entry| {
            (entry.resource, entry.revision, entry.version)
                >= (observed.resource, observed.revision, observed.version)
        }) {
            return;
        }
        lite.data_publications.insert(owner, observed);
        self.bump_snapshot();
    }

    pub fn retire_lite_data_publications(
        &mut self,
        control: &ResourceControl,
        generation: Generation,
    ) {
        let Some(Session::Lite(lite)) = self
            .active
            .as_mut()
            .filter(|active| active.generation == generation)
        else {
            return;
        };
        let before = lite.data_publications.len();
        lite.data_publications.retain(|owner, entry| {
            matches!(control.owned_target(generation.get(), entry.resource),
                Some((LiteResource::DataPublication(track), current)) if current == *owner && self.resources.data_publication_owner(track) == Some(*owner))
        });
        if lite.data_publications.len() != before {
            self.bump_snapshot();
        }
    }

    fn lite_lookups(&self) -> Vec<wire::LogicalSourceAddress> {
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
            .topics
            .source_demand(&self.resources)
            .into_keys()
        {
            names.insert((selector, wire::TrackKind::Data));
        }
        for sub in &self.desired.opaque_subscriptions {
            names.insert((sub.source.clone(), wire::TrackKind::Data));
        }
        names
            .into_iter()
            .map(|(selector, kind)| selector.address(kind))
            .collect()
    }

    /// Project the same effective demand used by the owned-resource API. The
    /// caller supplies the current verified connection identity and profiles.
    /// No result from this projection constitutes admission or cutoff.
    pub fn reconcile_lite(
        &self,
        control: &mut ResourceControl,
        generation: u64,
        room: &str,
        participant: &str,
        profiles: &ProfileTable,
        now: std::time::Duration,
    ) -> Result<Vec<BindingChange>, Error> {
        if self.transport == Transport::Lite {
            let Some(Session::Lite(installed)) = self.active.as_ref() else {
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
        control.reconcile_lookups(self.lite_lookups(), now)?;
        let plan = self.lite_targets(room, participant, profiles, control);
        control.reconcile_targets(generation, plan.targets, plan.unsupported, now)
    }

    fn lite_targets(
        &self,
        room: &str,
        participant: &str,
        profiles: &ProfileTable,
        control: &ResourceControl,
    ) -> LitePlan {
        let mut plan = LitePlan::default();
        if !self.desired.connected || self.snapshot.desired_room.as_deref() != Some(room) {
            return plan;
        }
        let profile = |direction, matches: &dyn Fn(&PayloadFormat) -> bool| {
            profiles
                .for_direction(direction)
                .find(|p| matches(&p.format))
                .map(|p| p.id)
        };
        let receive_profile = |codec: &wire::CodecFormat| {
            profile(
                Direction::EdgeToClient,
                &|format| matches!(format, PayloadFormat::Media { codec: other } if formats_equivalent(codec, other)),
            )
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
                LiteResource::MediaPublication(desired.media_slot()),
                &desired.track_id,
                id,
                desired.active,
                None,
                self.resources
                    .media_publication_owner(desired.kind, &desired.track_id),
            ));
        }
        let topics = self.desired.topics.publishers.iter().map(|topic| {
            (
                &topic.topic,
                OpaqueClock::Khz90,
                wire::OpaqueOptions::topic(topic.mode.delivery()),
            )
        });
        let raw = self
            .desired
            .opaque_publications
            .iter()
            .map(|item| (&item.label, item.clock, item.requirements.into()));
        for (label, clock, options) in topics.chain(raw) {
            let key = LiteResource::DataPublication(label.clone());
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
                LiteResource::AudioSubscription(id.clone()),
                id,
                room,
                profile,
                super::native::audio_options(),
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
                    LiteResource::VideoSubscription(video.slot),
                    id,
                    room,
                    profile,
                    Some(super::native::video_receive(video)),
                    None,
                ));
            }
        }
        // Raw and message consumers of one source share the same installed leg.
        let mut readers: BTreeMap<_, _> = self
            .desired
            .topics
            .source_demand(&self.resources)
            .into_iter()
            .map(|(key, demand)| (key, (demand, None)))
            .collect();
        for sub in &self.desired.opaque_subscriptions {
            readers.entry(sub.source.clone()).or_default().1 = Some(sub);
        }
        for (selector, (demand, raw)) in readers {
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
            if (raw.is_none() && mode.is_none())
                || (track.room_id == room && track.participant_id == participant)
            {
                continue;
            }
            let key = LiteResource::DataSubscription(selector);
            let options = wire::OpaqueOptions {
                require_descriptor: data.require_descriptor,
                require_capture_time: data.require_capture_time,
                ..Default::default()
            };
            let target = raw.and_then(|sub| sub.decode_target);
            if let Ok(clock) = data.clock_rate.try_into()
                && (target.is_none() || data.require_descriptor)
                && let Some(id) = opaque_profile(profiles, Direction::EdgeToClient, clock, options)
            {
                let receive = target.map(|target| {
                    wire::resource_settings::Receive::Video(wire::VideoReceiveOptions {
                        decode_target: Some(target),
                        ..Default::default()
                    })
                });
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
    resource: LiteResource,
    name: &str,
    profile_id: u32,
    enabled: bool,
    opaque: Option<wire::OpaqueOptions>,
    owner: Option<TrackOwner>,
) -> LiteTarget {
    LiteTarget {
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
    resource: LiteResource,
    publication_id: String,
    room: String,
    profile_id: u32,
    receive: Option<wire::resource_settings::Receive>,
    receive_mode: Option<DataDelivery>,
) -> LiteTarget {
    LiteTarget {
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
