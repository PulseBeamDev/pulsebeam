#![allow(
    clippy::disallowed_types,
    reason = "bounded fixture-only capture shared with native encoder callbacks, never SFU shard state"
)]

use crate::SimulationWorld;
use pulsebeam_webrtc_sys::{
    EncodedPicture, RawVideoFrame, SdpVideoFormat, SessionRuntime, StockVideoEncoding,
    VideoCodecFormat, VideoEncoderFactoryHandle, VideoFrame,
};
use std::sync::{Arc, Mutex};

type FixtureResult<T> = Result<T, Box<dyn std::error::Error>>;

/// Application-owned access unit produced by the pinned stock encoder. The
/// temporal fields are copied from its callback, not assigned from a cadence.
#[derive(Clone, Debug)]
pub struct NativeH264AccessUnit {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub rtp_timestamp: u32,
    pub keyframe: bool,
    pub temporal_index: Option<u8>,
    pub base_layer_sync: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct NativeH264FixtureEncoding {
    pub width: u16,
    pub height: u16,
    pub bitrate_kbps: u32,
}

const LEGACY_ENCODING: NativeH264FixtureEncoding = NativeH264FixtureEncoding {
    width: 320,
    height: 180,
    bitrate_kbps: 500,
};

fn capture_h264(image: EncodedPicture<'_>) -> NativeH264AccessUnit {
    NativeH264AccessUnit {
        data: image.data.to_vec(),
        width: image.width,
        height: image.height,
        rtp_timestamp: image.rtp_timestamp,
        keyframe: image.keyframe,
        temporal_index: image.h264_temporal_index,
        base_layer_sync: image.h264_base_layer_sync,
    }
}

/// Generate an elementary-stream fixture without an extra peer, alternate
/// encoder or threaded SDK environment. Release the product in this scope on
/// the world's thread. Returned values have no native ownership.
pub fn stock_h264_fixture(
    world: &SimulationWorld,
    temporal_layers: u8,
    frames: u32,
) -> FixtureResult<Vec<NativeH264AccessUnit>> {
    encode_fixture(
        world,
        temporal_layers,
        frames,
        false,
        LEGACY_ENCODING,
        1_000,
    )
}

/// Explicit test input configuration, not a product encoding profile. Actual
/// access-unit bytes, not this encoder request, establish the supplied load.
pub fn stock_h264_fixture_for_encoding(
    world: &SimulationWorld,
    encoding: NativeH264FixtureEncoding,
    temporal_layers: u8,
    frames: u32,
) -> FixtureResult<Vec<NativeH264AccessUnit>> {
    encode_fixture(
        world,
        temporal_layers,
        frames,
        false,
        encoding,
        encoding.bitrate_kbps,
    )
}

/// Two independent solid-picture IDRs, constructed once for still/update inputs.
pub fn stock_h264_solid_fixture(
    world: &SimulationWorld,
) -> FixtureResult<Vec<NativeH264AccessUnit>> {
    encode_fixture(world, 1, 2, true, LEGACY_ENCODING, 1_000)
}

fn encode_fixture(
    world: &SimulationWorld,
    temporal_layers: u8,
    frames: u32,
    solid: bool,
    encoding: NativeH264FixtureEncoding,
    max_bitrate_kbps: u32,
) -> FixtureResult<Vec<NativeH264AccessUnit>> {
    let format = VideoCodecFormat::new("H264")
        .with_parameter("packetization-mode", "1")
        .with_parameter("profile-level-id", "42e01f");
    encode_video(
        world,
        &format,
        StockVideoEncoding {
            width: encoding.width,
            height: encoding.height,
            bitrate_kbps: encoding.bitrate_kbps,
            max_bitrate_kbps,
            temporal_layers,
        },
        frames,
        solid,
        capture_h264,
    )
}

/// One fragmented 720p keyframe from pinned libaom, without a peer or worker thread.
pub fn stock_av1_keyframe(world: &SimulationWorld) -> FixtureResult<Vec<u8>> {
    let encoding = StockVideoEncoding {
        width: 1280,
        height: 720,
        bitrate_kbps: 1_000,
        max_bitrate_kbps: 1_000,
        temporal_layers: 1,
    };
    encode_video(
        world,
        &VideoCodecFormat::new("AV1"),
        encoding,
        1,
        false,
        |image| image.keyframe.then(|| image.data.to_vec()),
    )?
    .into_iter()
    .flatten()
    .next()
    .ok_or_else(|| std::io::Error::other("stock AV1 produced no keyframe").into())
}

fn encode_video<T: Send + 'static>(
    world: &SimulationWorld,
    format: &VideoCodecFormat,
    fields: StockVideoEncoding,
    frames: u32,
    solid: bool,
    map: fn(EncodedPicture<'_>) -> T,
) -> FixtureResult<Vec<T>> {
    if !(1..=120).contains(&frames) {
        return Err(std::io::Error::other("stock encoder needs 1..=120 frames").into());
    }
    let runtime = world.controlled.runtime()?;
    let environment_factory = runtime.environment_factory()?;
    let environment = runtime.create_environment(&environment_factory)?;
    let factory = VideoEncoderFactoryHandle::builtin()?;
    let output = Arc::new(Mutex::new(Vec::new()));
    let capture = output.clone();
    let mut encoder = factory.create_encoder(
        &environment,
        &SdpVideoFormat::from(format),
        fields,
        move |image| {
            capture.lock().unwrap().push(map(image));
        },
    )?;
    let width = usize::from(fields.width);
    let height = usize::from(fields.height);
    for index in 0..frames {
        let mut pixels = vec![96; width * height * 3 / 2];
        for y in 0..height {
            for x in 0..width {
                pixels[y * width + x] = if format.name == "AV1" {
                    let tile = ((x / 8) * 173) ^ ((y / 8) * 91) ^ ((x / 64) * (y / 64) * 17);
                    32 + (tile % 192) as u8
                } else if (solid && index == 0)
                    || (!solid && (x / 32 + y / 30 + usize::try_from(index / 8)?) % 2 == 0)
                {
                    48
                } else {
                    176
                };
            }
        }
        let legacy = VideoFrame::i420(
            u32::from(fields.width),
            u32::from(fields.height),
            pixels,
            i64::from(index) * 33_333,
            index * 3_000,
        )?;
        let frame = RawVideoFrame::from_legacy(&legacy)?;
        check(
            encoder.encode(&frame, index == 0 || solid),
            "encode stock picture",
        )?;
        world.pump();
    }
    check(encoder.release(), "release encoder")?;
    let units = std::mem::take(&mut *output.lock().unwrap());
    if units.is_empty() {
        return Err(std::io::Error::other("stock encoder produced no access units").into());
    }
    Ok(units)
}

fn check(status: i32, operation: &str) -> FixtureResult<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("{operation}: native status {status}")).into())
    }
}
