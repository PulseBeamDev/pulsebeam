use std::{
    collections::BTreeSet,
    num::{NonZeroU32, NonZeroU64},
};

use pulsebeam_core::fabric::{
    Profile,
    wan::{BINDING_BYTES, MediaBinding},
};
use serde::{Deserialize, Serialize};

use crate::entity::{ProjectId, ProjectRoomKey, PublicationId, PublicationKey, RoomId, TrackKind};

fn track_kind(profile: Profile) -> TrackKind {
    match profile {
        Profile::Opus => TrackKind::Audio,
        Profile::H264 | Profile::Av1 | Profile::Vp8 | Profile::Vp9 => TrackKind::Video,
        Profile::Opaque => TrackKind::Data,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::control) struct WanLiveRouteAck {
    pub room: ProjectRoomKey,
    pub publication: PublicationKey,
    pub incarnation: NonZeroU64,
    pub sequence_anchor: u64,
    pub offer_cut: Option<NonZeroU64>,
    pub media_binding: MediaBinding,
    pub rtx: NonZeroU32,
}

/// Wire form shared by WAN ownership exchanges and routed branch leases.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::control) struct WireWanLiveRouteAck {
    project: ProjectId,
    room: RoomId,
    publication: PublicationId,
    incarnation: NonZeroU64,
    sequence_anchor: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    offer_cut: Option<NonZeroU64>,
    extensions: u16,
    media_binding: [u8; BINDING_BYTES],
    rtx: NonZeroU32,
}

impl From<WanLiveRouteAck> for WireWanLiveRouteAck {
    fn from(ack: WanLiveRouteAck) -> Self {
        Self {
            project: ack.room.project,
            room: ack.room.room,
            publication: ack.publication.publication_id(),
            incarnation: ack.incarnation,
            sequence_anchor: ack.sequence_anchor,
            offer_cut: ack.offer_cut,
            extensions: ack.media_binding.emission(),
            media_binding: ack.media_binding.to_tuple(),
            rtx: ack.rtx,
        }
    }
}

impl WireWanLiveRouteAck {
    pub(in crate::control) fn decode(self) -> Option<WanLiveRouteAck> {
        let media_binding = MediaBinding::from_tuple(self.media_binding, self.extensions).ok()?;
        if media_binding.ssrc().get() > pulsebeam_link::wan::MAX_MEDIA_SSRC
            || self.rtx.get() > pulsebeam_link::wan::MAX_MEDIA_SSRC
            || self.rtx == media_binding.ssrc()
        {
            return None;
        }
        Some(WanLiveRouteAck {
            room: ProjectRoomKey {
                project: self.project,
                room: self.room,
            },
            publication: PublicationKey::new(track_kind(media_binding.profile()), self.publication),
            incarnation: self.incarnation,
            sequence_anchor: self.sequence_anchor,
            offer_cut: self.offer_cut,
            media_binding,
            rtx: self.rtx,
        })
    }
}

pub(in crate::control) fn decode_wan(
    offers: Box<[WireWanLiveRouteAck]>,
) -> Option<Box<[WanLiveRouteAck]>> {
    if offers.len() > super::LIMIT {
        return None;
    }
    let mut keys = BTreeSet::new();
    offers
        .into_iter()
        .map(|wire| {
            let ack = wire.decode()?;
            (keys.insert(ack.media_binding.ssrc()) && keys.insert(ack.rtx)).then_some(ack)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_alias_cannot_overlap_a_primary_or_another_alias() {
        let media_binding = |label| {
            MediaBinding::new(Profile::Opaque, 0, NonZeroU32::new(label).unwrap(), 0).unwrap()
        };
        let ack = WanLiveRouteAck {
            room: ProjectRoomKey {
                project: ProjectId::from_bytes([1; 16]),
                room: RoomId::new("fabric").unwrap(),
            },
            publication: crate::entity::fixture_publication(
                crate::entity::ConnectionId::from_bytes([7; 16]),
                TrackKind::Data,
                "data",
            ),
            incarnation: NonZeroU64::MIN,
            sequence_anchor: 0,
            offer_cut: None,
            media_binding: media_binding(1),
            rtx: NonZeroU32::new(2).unwrap(),
        };
        assert_eq!(WireWanLiveRouteAck::from(ack).decode(), Some(ack));
        let reserved = pulsebeam_link::wan::MAX_MEDIA_SSRC + 1;
        for (label, alias) in [(2, 3), (3, ack.rtx.get()), (reserved, 4), (3, reserved)] {
            let other = WanLiveRouteAck {
                media_binding: media_binding(label),
                rtx: NonZeroU32::new(alias).unwrap(),
                ..ack
            };
            assert!(decode_wan(Box::new([ack.into(), other.into()])).is_none());
        }
        assert!(
            WireWanLiveRouteAck::from(WanLiveRouteAck {
                rtx: ack.media_binding.ssrc(),
                ..ack
            })
            .decode()
            .is_none()
        );
    }

    #[test]
    fn wan_live_ack_pins_the_binding_separately_from_the_source_anchor() {
        use std::num::NonZeroU32;
        let ack = WanLiveRouteAck {
            room: ProjectRoomKey {
                project: ProjectId::from_bytes([
                    0, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 1,
                ]),
                room: RoomId::new("fabric").unwrap(),
            },
            publication: crate::entity::fixture_publication(
                crate::entity::ConnectionId::from_bytes([7; 16]),
                TrackKind::Video,
                "video",
            ),
            incarnation: NonZeroU64::MIN,
            sequence_anchor: 0x17fff,
            offer_cut: None,
            rtx: NonZeroU32::new(2).unwrap(),
            media_binding: MediaBinding::new(
                Profile::H264,
                3,
                NonZeroU32::new(0x05060708).unwrap(),
                1 << 2,
            )
            .unwrap(),
        };
        let json = serde_json::to_value(WireWanLiveRouteAck::from(ack)).unwrap();
        assert_eq!(
            json["media_binding"],
            serde_json::json!([102, 3, 5, 6, 7, 8])
        );
        assert_eq!(json["extensions"], 4);
        assert_eq!(json["sequence_anchor"], 0x17fff);
        let mut extra = json.clone();
        extra["label"] = serde_json::json!([5, 6, 7, 8]);
        assert!(serde_json::from_value::<WireWanLiveRouteAck>(extra).is_err());
        assert_eq!(
            decode_wan(Box::new([serde_json::from_value(json).unwrap()])).as_deref(),
            Some(&[ack][..])
        );
        assert!(decode_wan(Box::new([ack.into(), ack.into()])).is_none());
        let mut missing = serde_json::to_value(WireWanLiveRouteAck::from(ack)).unwrap();
        missing.as_object_mut().unwrap().remove("rtx");
        assert!(serde_json::from_value::<WireWanLiveRouteAck>(missing).is_err());
        for pt in [0, 2, 99, 108] {
            let mut invalid = WireWanLiveRouteAck::from(ack);
            invalid.media_binding[0] = pt;
            assert!(decode_wan(Box::new([invalid])).is_none());
        }
    }
}
