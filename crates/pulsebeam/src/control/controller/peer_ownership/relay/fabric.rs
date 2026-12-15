use std::{
    collections::BTreeSet,
    num::{NonZeroU32, NonZeroU64},
};

use pulsebeam_core::fabric::{
    Profile,
    wan::{WINDOW_TUPLE_BYTES, Window},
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
    pub window: Window,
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
    window: [u8; WINDOW_TUPLE_BYTES],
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
            extensions: ack.window.emission(),
            window: ack.window.to_tuple(),
            rtx: ack.rtx,
        }
    }
}

impl WireWanLiveRouteAck {
    pub(in crate::control) fn decode(self) -> Option<WanLiveRouteAck> {
        let window = Window::from_tuple(self.window, self.extensions).ok()?;
        if window.ssrc().get() > pulsebeam_link::wan::MAX_MEDIA_SSRC
            || self.rtx.get() > pulsebeam_link::wan::MAX_MEDIA_SSRC
            || self.rtx == window.ssrc()
        {
            return None;
        }
        Some(WanLiveRouteAck {
            room: ProjectRoomKey {
                project: self.project,
                room: self.room,
            },
            publication: PublicationKey::new(track_kind(window.profile()), self.publication),
            incarnation: self.incarnation,
            sequence_anchor: self.sequence_anchor,
            offer_cut: self.offer_cut,
            window,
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
            (keys.insert(ack.window.ssrc()) && keys.insert(ack.rtx)).then_some(ack)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_alias_cannot_overlap_a_primary_or_another_alias() {
        let window =
            |label| Window::new(Profile::Opaque, 0, 0, NonZeroU32::new(label).unwrap(), 0).unwrap();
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
            window: window(1),
            rtx: NonZeroU32::new(2).unwrap(),
        };
        assert_eq!(WireWanLiveRouteAck::from(ack).decode(), Some(ack));
        let reserved = pulsebeam_link::wan::MAX_MEDIA_SSRC + 1;
        for (label, alias) in [(2, 3), (3, ack.rtx.get()), (reserved, 4), (3, reserved)] {
            let other = WanLiveRouteAck {
                window: window(label),
                rtx: NonZeroU32::new(alias).unwrap(),
                ..ack
            };
            assert!(decode_wan(Box::new([ack.into(), other.into()])).is_none());
        }
        assert!(
            WireWanLiveRouteAck::from(WanLiveRouteAck {
                rtx: ack.window.ssrc(),
                ..ack
            })
            .decode()
            .is_none()
        );
    }

    #[test]
    fn wan_live_ack_pins_the_window_separately_from_the_source_anchor() {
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
            window: Window::new(
                Profile::H264,
                0x18000,
                3,
                NonZeroU32::new(0x05060708).unwrap(),
                1 << 2,
            )
            .unwrap(),
        };
        let json = serde_json::to_value(WireWanLiveRouteAck::from(ack)).unwrap();
        assert_eq!(
            json["window"],
            serde_json::json!([3, 2, 1, 2, 0, 0, 0, 0, 0, 1, 128, 0, 3, 5, 6, 7, 8])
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
        for revision in [0, 2] {
            let mut invalid = WireWanLiveRouteAck::from(ack);
            invalid.window[2] = revision;
            assert!(decode_wan(Box::new([invalid])).is_none());
        }
    }
}
