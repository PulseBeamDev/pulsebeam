use std::num::NonZeroU32;

use pulsebeam_core::fabric::{
    WireError,
    wan::{OmissionRun, Window},
};
use pulsebeam_link::{
    CodecError,
    wan::{self, Driver, Prepared, Purpose, Staged},
};

use super::OwnedPacket;

const WAN_RTP_TAG_BYTES: usize = 16;
const _: () = assert!(
    pulsebeam_core::fabric::MAX_WAN_RTP_BYTES + WAN_RTP_TAG_BYTES
        == pulsebeam_link::wan::MAX_DATAGRAM_BYTES
);

#[derive(Default)]
pub struct FabricWanCodec {
    rejected_opus: Option<fn(&OwnedPacket, &WireError)>,
}

impl FabricWanCodec {
    pub fn with_opus_observer(observer: fn(&OwnedPacket, &WireError)) -> Self {
        Self {
            rejected_opus: Some(observer),
        }
    }

    pub fn encode_projected(
        &self,
        window: Window,
        position: u64,
        packet: &OwnedPacket,
        omitted: OmissionRun,
        dst: &mut [u8],
    ) -> Result<usize, CodecError> {
        window
            .write_projected(position, packet, omitted, dst)
            .map_err(to_codec_error)
    }

    pub fn decode_live(
        &self,
        window: Window,
        plaintext: &[u8],
        projection_selected: bool,
    ) -> Result<(u64, (OwnedPacket, Option<OmissionRun>)), CodecError> {
        let (position, packet, omitted) = if projection_selected {
            window.decode_projected(plaintext)
        } else {
            window
                .decode(plaintext)
                .map(|(position, packet)| (position, packet, None))
        }
        .map_err(to_codec_error)?;
        Ok((position, (packet.into_owned(), omitted)))
    }
}

impl pulsebeam_link::wan::Codec<OwnedPacket> for FabricWanCodec {
    type Window = Window;

    fn route(&self, window: Window) -> (NonZeroU32, u64) {
        (window.ssrc(), window.start())
    }

    fn encode(
        &self,
        window: Window,
        position: u64,
        packet: &OwnedPacket,
        dst: &mut [u8],
    ) -> Result<usize, CodecError> {
        window.write(position, packet, dst).map_err(|error| {
            if let Some(observe) = self.rejected_opus
                && packet.header().profile == pulsebeam_core::fabric::Profile::Opus
            {
                observe(packet, &error);
            }
            to_codec_error(error)
        })
    }

    fn decode(&self, window: Window, plaintext: &[u8]) -> Result<(u64, OwnedPacket), CodecError> {
        self.decode_live(window, plaintext, false)
            .map(|(position, (packet, _))| (position, packet))
    }
}

pub fn prepare_projected(
    driver: &mut Driver<FabricWanCodec, Window>,
    now: pulsebeam_runtime::time::Instant,
    staged: Staged<Window>,
    position: u64,
    packet: &OwnedPacket,
    omitted: Option<OmissionRun>,
) -> Result<Prepared, wan::Error> {
    let Some(omitted) = omitted else {
        return driver.prepare(now.into_std(), staged, position, packet);
    };
    if staged.spec().purpose != Purpose::Live {
        return Err(wan::Error::Scope);
    }
    driver.prepare_with(now.into_std(), staged, position, |codec, staged, dst| {
        codec.encode_projected(staged.descriptor(), position, packet, omitted, dst)
    })
}

fn to_codec_error(error: WireError) -> CodecError {
    match error {
        WireError::HopExhausted => CodecError::Unsupported,
        WireError::Oversize | WireError::OutputTooSmall => CodecError::TooLarge,
        _ => CodecError::Malformed,
    }
}
