//! Lower effective SDK demand to directional RTP profiles and control intents.
//! The installed carrier still supplies each exact RTP instance and lifetime.

use std::collections::{BTreeMap, BTreeSet};

use pulsebeam_proto::{
    native_lite::{Direction, PayloadFormat, ProfileTable},
    state::{self as wire, control_intent::Action, track::Kind, validation::formats_equivalent},
};

use super::{Agent, Session, Transport, lite_lifecycle::DataPublication};
use crate::{
    Generation, MediaKind, MediaSlot, TopicMode, TrackOwner, TrackSelector, VideoCodecRequirement,
    lite_control::{BindingChange, Error, LiteControl},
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
    pub receive_mode: Option<TopicMode>,
    owner: Option<TrackOwner>,
    action: Declaration,
}

#[derive(Clone, Debug, PartialEq)]
enum Declaration {
    Publication(wire::ControlPublication),
    Subscription(wire::ControlSubscription),
}

impl LiteTarget {
    pub(crate) fn owner(&self) -> Option<TrackOwner> {
        self.owner
    }

    pub fn direction(&self) -> Direction {
        match self.action {
            Declaration::Publication(_) => Direction::ClientToEdge,
            Declaration::Subscription(_) => Direction::EdgeToClient,
        }
    }

    pub fn profile_id(&self) -> u32 {
        match &self.action {
            Declaration::Publication(intent) => intent.profile_id,
            Declaration::Subscription(intent) => intent.profile_id,
        }
    }

    /// Only settings may change on a live binding. A released and re-created
    /// owned publication or a new source must use a new resource and instance.
    pub fn keeps_binding(&self, next: &Self) -> bool {
        self.resource == next.resource
            && self.owner == next.owner
            && self.receive_mode == next.receive_mode
            && match (&self.action, &next.action) {
                (Declaration::Publication(a), Declaration::Publication(b)) => {
                    a.name == b.name
                        && a.profile_id == b.profile_id
                        && a.data_delivery == b.data_delivery
                }
                (Declaration::Subscription(a), Declaration::Subscription(b)) => {
                    a.room == b.room
                        && a.publication_id == b.publication_id
                        && a.profile_id == b.profile_id
                }
                _ => false,
            }
    }

    pub(crate) fn publication_label(&self) -> Option<(wire::TrackKind, &str)> {
        let Declaration::Publication(intent) = &self.action else {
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
        Some((kind, &intent.name))
    }

    pub(crate) fn accepts_publication(&self, publication: &str) -> bool {
        match &self.action {
            Declaration::Publication(_) => true,
            Declaration::Subscription(intent) => intent.publication_id == publication,
        }
    }

    /// A settings edit names the installed binding; a cold target carries no
    /// binding ID and is sent with the carrier's newly prepared RTP instance.
    pub fn intent(
        &self,
        resource: u64,
        revision: u64,
        binding_id: Option<u64>,
    ) -> wire::ControlIntent {
        let action = match self.action.clone() {
            Declaration::Publication(mut intent) => {
                intent.binding_id = binding_id;
                Action::Publication(intent)
            }
            Declaration::Subscription(mut intent) => {
                intent.binding_id = binding_id;
                Action::Subscription(intent)
            }
        };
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
        control: &LiteControl,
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
        control: &LiteControl,
        generation: Generation,
        refusal: wire::ResourceRefusal,
    ) {
        use wire::resource_refusal::Reason;
        let code = match refusal.reason() {
            Reason::Capacity => wire::FailureCode::CapacityExceeded,
            Reason::Stale | Reason::Changed => wire::FailureCode::InvalidConfiguration,
            Reason::Unspecified => return,
        };
        self.record_lite_data_publication(
            control,
            generation,
            DataPublication {
                resource: refusal.resource,
                revision: refusal.revision,
                version: None,
                outcome: wire::control_result::Outcome::Failure(wire::Failure {
                    code: code.into(),
                    ..wire::Failure::default()
                }),
            },
        );
    }

    fn record_lite_data_publication(
        &mut self,
        control: &LiteControl,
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

    pub fn retire_lite_data_publications(&mut self, control: &LiteControl, generation: Generation) {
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

    /// Catalog queries are demand, not readiness. The carrier can prepare a
    /// known pinned source while any of these rooms is still being paged.
    fn lite_catalog_rooms(&self) -> BTreeSet<&str> {
        if !self.desired.connected {
            return BTreeSet::new();
        }
        self.snapshot
            .desired_room
            .iter()
            .map(String::as_str)
            .chain(
                self.desired
                    .audio
                    .selected
                    .iter()
                    .map(|source| source.room.as_str()),
            )
            .chain(
                self.desired
                    .video
                    .iter()
                    .filter_map(|video| video.selector.as_ref())
                    .map(|source| source.room.as_str()),
            )
            .chain(
                self.desired
                    .rtp_sources
                    .iter()
                    .map(|source| source.room.as_str()),
            )
            .chain(
                self.desired
                    .topics
                    .subscribers
                    .iter()
                    .map(|source| source.room.as_str()),
            )
            .chain(
                self.resources
                    .inherited_data_demand()
                    .map(|source| source.room.as_str()),
            )
            .collect()
    }

    /// Project the same effective demand used by the owned-resource API. The
    /// caller supplies the current verified connection identity and profiles.
    /// No result from this projection constitutes admission or cutoff.
    pub fn reconcile_lite(
        &self,
        control: &mut LiteControl,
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
            if !control.is_connected(generation) {
                return Err(Error::Generation);
            }
            let rooms = self.lite_catalog_rooms();
            control.retain_catalog(|room| rooms.contains(room));
            for room in rooms {
                control.open_catalog(room, now)?;
            }
        }
        let targets = self.lite_targets(room, participant, profiles, control);
        control.reconcile_targets(generation, targets, now)
    }

    fn lite_targets(
        &self,
        room: &str,
        participant: &str,
        profiles: &ProfileTable,
        control: &LiteControl,
    ) -> Vec<LiteTarget> {
        if !self.desired.connected || self.snapshot.desired_room.as_deref() != Some(room) {
            return Vec::new();
        }
        let profile = |direction, matches: &dyn Fn(&PayloadFormat) -> bool| {
            profiles
                .for_direction(direction)
                .find(|p| matches(&p.format))
                .map(|p| p.id)
        };
        let byte_profile = |direction| {
            profile(direction, &|format| {
                matches!(format, PayloadFormat::ByteRecord { .. })
            })
        };
        let receive_profile = |codec: &wire::CodecFormat| {
            profile(
                Direction::EdgeToClient,
                &|format| matches!(format, PayloadFormat::Media { codec: other } if formats_equivalent(codec, other)),
            )
        };
        let mut targets = Vec::new();
        for desired in &self.desired.publications {
            let video = self
                .resources
                .publication_video_codec(&desired.track_id)
                .unwrap_or(VideoCodecRequirement::H264);
            let Some(id) = profile(Direction::ClientToEdge, &|format| {
                let PayloadFormat::Media { codec } = format else {
                    return false;
                };
                match desired.kind {
                    MediaKind::Audio => matches!(
                        codec.known_codec(),
                        Some(wire::codec_format::Codec::Opus(_))
                    ),
                    MediaKind::Video => video.matches(codec),
                }
            }) else {
                continue;
            };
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
        if let Some(id) = byte_profile(Direction::ClientToEdge) {
            for desired in &self.desired.topics.publishers {
                targets.push(publication(
                    LiteResource::DataPublication(desired.topic.clone()),
                    &desired.topic,
                    id,
                    true,
                    Some(desired.mode),
                    self.resources.data_publication_owner(&desired.topic),
                ));
            }
        }

        let rooms = self.lite_catalog_rooms();
        let pinned = |id: &str, kind| {
            // Known pins need not wait for a query. If discovery also knows the
            // publication, prefer the edge's admitted format over disclosed facts.
            for room in &rooms {
                if let Some(track) =
                    catalog_track(control, room, |track| track.publication_id == id)
                    && let Some(codec) = media_format(track, kind)
                {
                    return Some((track.room_id.clone(), receive_profile(codec)?));
                }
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
            let track = catalog_track(control, &selector.room, |track| {
                matches_selector(track, selector) && media_format(track, kind).is_some()
            })?;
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
        if let Some(id) = byte_profile(Direction::EdgeToClient) {
            for (selector, demand) in self.desired.topics.source_demand(&self.resources) {
                if let Some((track, mode)) = catalog_track(control, &selector.room, |track| {
                    matches_selector(track, &selector) && matches!(&track.kind, Some(Kind::Data(_)))
                })
                .and_then(|track| {
                    let Some(Kind::Data(data)) = &track.kind else {
                        return None;
                    };
                    (data.byte_record && !data.record_dd).then_some(())?;
                    let mode = TopicMode::from_delivery(data.delivery)?;
                    demand.accepts(mode).then_some((track, mode))
                }) && !(track.room_id == room && track.participant_id == participant)
                {
                    targets.push(subscription(
                        LiteResource::DataSubscription(selector),
                        track.publication_id.clone(),
                        track.room_id.clone(),
                        id,
                        None,
                        Some(mode),
                    ));
                }
            }
        }
        targets
    }
}

fn media_format(track: &wire::Track, kind: MediaKind) -> Option<&wire::CodecFormat> {
    match (kind, &track.kind) {
        (MediaKind::Audio, Some(Kind::Audio(track))) => track.format.as_ref(),
        (MediaKind::Video, Some(Kind::Video(track))) => track.format.as_ref(),
        _ => None,
    }
}

fn matches_selector(track: &wire::Track, selector: &TrackSelector) -> bool {
    track.room_id == selector.room
        && track.participant_id == selector.participant_id
        && track.track_id == selector.track_id
}

fn catalog_track<'a>(
    control: &'a LiteControl,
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
    mode: Option<TopicMode>,
    owner: Option<TrackOwner>,
) -> LiteTarget {
    LiteTarget {
        resource,
        receive_mode: None,
        owner,
        action: Declaration::Publication(wire::ControlPublication {
            name: name.into(),
            profile_id,
            settings: Some(wire::ResourceSettings {
                enabled: Some(enabled),
                receive: None,
            }),
            binding_id: None,
            data_delivery: mode.map(|mode| mode.delivery().into()),
        }),
    }
}

fn subscription(
    resource: LiteResource,
    publication_id: String,
    room: String,
    profile_id: u32,
    receive: Option<wire::resource_settings::Receive>,
    receive_mode: Option<TopicMode>,
) -> LiteTarget {
    LiteTarget {
        resource,
        receive_mode,
        owner: None,
        action: Declaration::Subscription(wire::ControlSubscription {
            room,
            publication_id,
            profile_id,
            settings: Some(wire::ResourceSettings {
                enabled: Some(true),
                receive,
            }),
            binding_id: None,
            data_delivery: None,
        }),
    }
}

#[cfg(test)]
mod tests;
