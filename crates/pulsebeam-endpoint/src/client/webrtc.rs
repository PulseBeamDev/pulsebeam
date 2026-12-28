use pulsebeam_core::identity::{ParticipantId, RoomId, TrackId};
pub mod channel;
pub(in crate::client) use channel::ResourceChannel;
pub mod negotiation;
pub mod rtp;
use pulsebeam_rtc::DataChannelConfig;

use crate::client::media::ChannelId;

pub fn web_resource_config() -> Option<DataChannelConfig> {
    use pulsebeam_core::rtp_wire::resource::SCTP_RESOURCE_CHANNEL;

    Some(DataChannelConfig {
        id: ChannelId::from_value(SCTP_RESOURCE_CHANNEL),
        framing: pulsebeam_rtc::DataChannelFraming::Resource(pulsebeam_rtc::SctpResourceRtp::new(
            pulsebeam_rtc::ResourceSender::Client,
            pulsebeam_proto::state::datagram::MAX_CONTROL_BYTES,
        )?),
    })
}

use pulsebeam_rtc::MediaKind;

#[derive(Clone)]
pub struct MediaTracks<T> {
    audio: Option<T>,
    video: Option<T>,
}

impl<T> Default for MediaTracks<T> {
    fn default() -> Self {
        Self {
            audio: None,
            video: None,
        }
    }
}

impl<T> MediaTracks<T> {
    pub fn get(&self, kind: MediaKind) -> Option<&T> {
        match kind {
            MediaKind::Audio => self.audio.as_ref(),
            MediaKind::Video => self.video.as_ref(),
            MediaKind::Data | MediaKind::Control => None,
        }
    }

    pub fn insert(&mut self, kind: MediaKind, track: T) -> Result<(), InvalidQuery> {
        let slot = match kind {
            MediaKind::Audio => &mut self.audio,
            MediaKind::Video => &mut self.video,
            MediaKind::Data | MediaKind::Control => return Err(InvalidQuery),
        };
        if slot.is_some() {
            return Err(InvalidQuery);
        }
        *slot = Some(track);
        Ok(())
    }

    pub fn iter(&self) -> impl Iterator<Item = (MediaKind, &T)> {
        [MediaKind::Audio, MediaKind::Video]
            .into_iter()
            .filter_map(|kind| self.get(kind).map(|track| (kind, track)))
    }
}

#[derive(Clone, Copy)]
pub struct SourceAddress {
    pub room: RoomId,
    pub participant: ParticipantId,
    pub track: TrackId,
}

#[derive(Clone)]
pub enum Selection {
    Whip(MediaTracks<TrackId>),
    Whep(MediaTracks<SourceAddress>),
}

impl std::fmt::Debug for Selection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Whip(_) => "Whip([redacted])",
            Self::Whep(_) => "Whep([redacted])",
        })
    }
}

pub fn codec_format(
    codec: pulsebeam_rtc::CodecInfo,
) -> Option<pulsebeam_proto::state::CodecFormat> {
    use pulsebeam_proto::state::{
        CodecFormat, H264Parameters, OpusParameters, Vp8Parameters, Vp9Parameters,
        codec_format::Codec,
    };
    use pulsebeam_rtc::CodecProfile;
    let codec = match codec.profile {
        CodecProfile::Opus if codec.clock_rate == 48_000 && codec.channels == Some(2) => {
            Codec::Opus(OpusParameters::default())
        }
        CodecProfile::Vp8 if codec.clock_rate == 90_000 && codec.channels.is_none() => {
            Codec::Vp8(Vp8Parameters {})
        }
        CodecProfile::Vp9 { profile_id: 0 }
            if codec.clock_rate == 90_000 && codec.channels.is_none() =>
        {
            Codec::Vp9(Vp9Parameters {
                profile_id: Some(0),
            })
        }
        CodecProfile::H264 {
            profile_level_id,
            packetization_mode: 1,
            level_asymmetry_allowed,
        } if codec.clock_rate == 90_000 => Codec::H264(H264Parameters {
            profile_level_id,
            level_asymmetry_allowed: Some(level_asymmetry_allowed),
        }),
        _ => return None,
    };
    Some(CodecFormat::from(codec))
}

pub fn offered_format(
    codec: pulsebeam_rtc::CodecInfo,
    fmtp: std::collections::BTreeMap<String, String>,
) -> Option<pulsebeam_proto::state::CodecFormat> {
    let mut format = codec_format(codec)?;
    format.parameters = fmtp
        .into_iter()
        .map(|(name, value)| pulsebeam_proto::state::CodecParameter { name, value })
        .collect();
    pulsebeam_proto::state::validation::validate_format(&format).ok()?;
    format.known_codec()?;
    Some(format)
}

pub fn codec_compatible(
    source: &pulsebeam_proto::state::CodecFormat,
    receiving: &pulsebeam_proto::state::CodecFormat,
) -> bool {
    use pulsebeam_proto::state::codec_format::Codec;
    let Some(receiving) = receiving.known_codec() else {
        return false;
    };
    match (source.known_codec(), receiving) {
        (Some(Codec::Opus(_)), Codec::Opus(_)) | (Some(Codec::Vp8(_)), Codec::Vp8(_)) => true,
        (Some(Codec::Vp9(source)), Codec::Vp9(receiver)) => {
            source.profile_id.unwrap_or(0) == receiver.profile_id.unwrap_or(0)
        }
        (Some(Codec::H264(source)), Codec::H264(receiver)) => {
            source.profile_level_id.unwrap_or(0x42e01f)
                == receiver.profile_level_id.unwrap_or(0x42e01f)
        }
        _ => false,
    }
}

#[derive(Debug)]
pub struct InvalidQuery;

const MAX_QUERY_PARAMETERS: usize = 3;
const MAX_QUERY_BYTES: usize = 1024;

fn parameters(
    query: Option<&str>,
) -> Result<impl Iterator<Item = Result<(String, String), InvalidQuery>>, InvalidQuery> {
    let query = query.ok_or(InvalidQuery)?;
    if query.is_empty() || query.len() > MAX_QUERY_BYTES {
        return Err(InvalidQuery);
    }
    Ok(query.split('&').enumerate().map(|(index, parameter)| {
        if index >= MAX_QUERY_PARAMETERS {
            return Err(InvalidQuery);
        }
        let (key, value) = parameter.split_once('=').ok_or(InvalidQuery)?;
        Ok((decode(key)?, decode(value)?))
    }))
}

fn decode(value: &str) -> Result<String, InvalidQuery> {
    let mut decoded = Vec::with_capacity(value.len());
    let mut bytes = value.bytes();
    let hex = |byte: u8| {
        char::from(byte)
            .to_digit(16)
            .and_then(|digit| u8::try_from(digit).ok())
    };
    while let Some(byte) = bytes.next() {
        decoded.push(match byte {
            b'%' => {
                let high = bytes.next().and_then(hex).ok_or(InvalidQuery)?;
                let low = bytes.next().and_then(hex).ok_or(InvalidQuery)?;
                high << 4 | low
            }
            b'+' => b' ',
            _ => byte,
        });
    }
    String::from_utf8(decoded).map_err(|_| InvalidQuery)
}

fn media_kind(value: &str) -> Result<MediaKind, InvalidQuery> {
    match value {
        "audio" => Ok(MediaKind::Audio),
        "video" => Ok(MediaKind::Video),
        _ => Err(InvalidQuery),
    }
}

pub fn whip_query(query: Option<&str>) -> Result<(RoomId, MediaTracks<TrackId>), InvalidQuery> {
    let mut room = None;
    let mut tracks = MediaTracks::default();
    for parameter in parameters(query)? {
        let (key, value) = parameter?;
        match key.as_str() {
            "room" if room.is_none() => room = Some(RoomId::new(&value).map_err(|_| InvalidQuery)?),
            "track" => {
                let (kind, track) = value.split_once('.').ok_or(InvalidQuery)?;
                tracks.insert(
                    media_kind(kind)?,
                    TrackId::new(track).map_err(|_| InvalidQuery)?,
                )?;
            }
            _ => return Err(InvalidQuery),
        }
    }
    Ok((room.ok_or(InvalidQuery)?, tracks))
}

pub fn whep_query(query: Option<&str>) -> Result<MediaTracks<SourceAddress>, InvalidQuery> {
    let mut tracks = MediaTracks::default();
    for parameter in parameters(query)? {
        let (key, value) = parameter?;
        if key != "track" {
            return Err(InvalidQuery);
        }
        let mut components = value.split('.');
        let [Some(room), Some(participant), Some(kind), Some(track), None] =
            std::array::from_fn(|_| components.next())
        else {
            return Err(InvalidQuery);
        };
        tracks.insert(
            media_kind(kind)?,
            SourceAddress {
                room: RoomId::new(room).map_err(|_| InvalidQuery)?,
                participant: ParticipantId::new(participant).map_err(|_| InvalidQuery)?,
                track: TrackId::new(track).map_err(|_| InvalidQuery)?,
            },
        )?;
    }
    Ok(tracks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors_are_bounded_exact_and_decoded_once() {
        let (room, tracks) =
            whip_query(Some("room=Stage&track=video%2ECamera&track=audio.mic")).unwrap();
        assert_eq!(room.as_str(), "Stage");
        assert_eq!(tracks.get(MediaKind::Video).unwrap().as_str(), "Camera");
        assert_eq!(tracks.get(MediaKind::Audio).unwrap().as_str(), "mic");
        let tracks = whep_query(Some(
            "track=Stage.alice.video.Camera&track=Studio.bob.audio.mic",
        ))
        .unwrap();
        let video = tracks.get(MediaKind::Video).unwrap();
        assert_eq!(video.room.as_str(), "Stage");
        assert_eq!(video.participant.as_str(), "alice");
        assert_eq!(video.track.as_str(), "Camera");
        for query in [
            "room=Stage",
            "track=Stage.alice.video",
            "track=project.Stage.alice.video.Camera",
            "track=Stage.alice.video.Camera&track=Stage.bob.video.Other",
            "track=Stage.alice.video.%2543amera",
            "track=Stage.alice.video.Cam+Era",
            "track=Stage.alice.video.Camera&something=else",
        ] {
            assert!(whep_query(Some(query)).is_err(), "{query}");
        }
        for query in [
            "track=video.Camera",
            "room=Stage&track=video.Camera&track=video.Other",
            "room=Stage&track=screen.Camera",
            "room=Stage&track=video.Camera&track=audio.mic&unknown=1",
        ] {
            assert!(whip_query(Some(query)).is_err(), "{query}");
        }
        assert!(whip_query(Some(&"a".repeat(MAX_QUERY_BYTES + 1))).is_err());
    }
}
