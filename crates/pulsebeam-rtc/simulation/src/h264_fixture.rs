#![allow(
    clippy::disallowed_types,
    reason = "bounded fixture capture shared between the test and native encoder callbacks"
)]

use crate::SimulationWorld;
use pulsebeam_webrtc_sys::{
    EncodedPicture, EncodedVideoCodec, SessionRuntime, StockVideoEncoding, VideoCodecFormat,
    VideoEncoderFactoryHandle, VideoFrame,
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

const H264_180P_500_KBPS: NativeH264FixtureEncoding = NativeH264FixtureEncoding {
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
        Pattern::Sequence,
        H264_180P_500_KBPS,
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
        Pattern::Sequence,
        encoding,
        encoding.bitrate_kbps,
    )
}

/// Two independent solid-picture IDRs, constructed once for still/update inputs.
pub fn stock_h264_solid_fixture(
    world: &SimulationWorld,
) -> FixtureResult<Vec<NativeH264AccessUnit>> {
    encode_fixture(
        world,
        1,
        2,
        Pattern::SolidEntries,
        H264_180P_500_KBPS,
        1_000,
    )
}

fn h264_format() -> VideoCodecFormat {
    VideoCodecFormat::new("H264")
        .with_parameter("packetization-mode", "1")
        .with_parameter("profile-level-id", "42e01f")
}

#[derive(Clone, Copy, PartialEq)]
enum Pattern {
    SolidEntries,
    Splice(u8),
    Periodic(u32),
    Sequence,
}

fn encode_fixture(
    world: &SimulationWorld,
    temporal_layers: u8,
    frames: u32,
    pattern: Pattern,
    encoding: NativeH264FixtureEncoding,
    max_bitrate_kbps: u32,
) -> FixtureResult<Vec<NativeH264AccessUnit>> {
    encode_video(
        world,
        &h264_format(),
        StockVideoEncoding {
            width: encoding.width,
            height: encoding.height,
            bitrate_kbps: encoding.bitrate_kbps,
            max_bitrate_kbps,
            temporal_layers,
        },
        frames,
        pattern,
        capture_h264,
    )
}

/// One fragmented 720p keyframe from pinned libaom, without a peer or worker thread.
pub fn stock_av1_keyframe(world: &SimulationWorld) -> FixtureResult<Vec<u8>> {
    let mut pictures = stock_720p(world, &VideoCodecFormat::new("AV1"), 1, Pattern::Sequence)?;
    match pictures.pop() {
        Some((true, data)) => Ok(data),
        _ => Err(std::io::Error::other("stock AV1 produced no keyframe").into()),
    }
}

/// One marked entry and its actual predicted successor from the same encoder.
pub fn stock_splice(
    world: &SimulationWorld,
    codec: EncodedVideoCodec,
    index: u8,
) -> FixtureResult<[Vec<u8>; 2]> {
    // Pre-roll the H.264 encoder so adjacent sources alternate idr_pic_id.
    let (format, prefix) = match codec {
        EncodedVideoCodec::H264 { .. } => (h264_format(), u32::from(index)),
        EncodedVideoCodec::Vp8 { .. } => (VideoCodecFormat::new("VP8"), 0),
        EncodedVideoCodec::Av1 => (VideoCodecFormat::new("AV1"), 0),
    };
    let mut pictures = stock_720p(world, &format, prefix + 2, Pattern::Splice(index))?;
    let delta = pictures.pop();
    match (pictures.pop(), delta) {
        (Some((true, entry)), Some((false, delta))) => Ok([entry, delta]),
        _ => Err(std::io::Error::other(format!("stock {codec:?} needs an entry and delta")).into()),
    }
}

pub struct StockPicture {
    pub timestamp: u32,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// One independent encoder for the 120 common-clock samples of Fabric Appendix E.
pub fn stock_periodic(
    world: &SimulationWorld,
    format: &VideoCodecFormat,
    width: u16,
    height: u16,
    period: u32,
) -> FixtureResult<Vec<StockPicture>> {
    assert!(period > 0 && width >= 40 && width.is_multiple_of(40));
    encode_video(
        world,
        format,
        StockVideoEncoding {
            width,
            height,
            bitrate_kbps: 1_000,
            max_bitrate_kbps: 1_000,
            temporal_layers: 1,
        },
        120,
        Pattern::Periodic(period),
        |image| StockPicture {
            timestamp: image.rtp_timestamp,
            keyframe: image.keyframe,
            data: image.data.to_vec(),
        },
    )
}

// Scale the same textured chart and seven-bit sample counter at each rank.
// Fill a tile row once, not once per pixel of every 720p input.
fn chart(luma: &mut [u8], width: usize, index: u32) {
    let tile = width / 40;
    for (y, band) in luma.chunks_mut(width * tile).enumerate() {
        let (first, rows) = band.split_at_mut(width);
        for (x, block) in first.chunks_exact_mut(tile).enumerate() {
            let value = if y < 2 && x < 14 {
                if index & (1 << (x / 2)) == 0 { 32 } else { 224 }
            } else {
                32 + (((x * 173) ^ (y * 91) ^ (x * y * 17)) % 192) as u8
            };
            block.fill(value);
        }
        for row in rows.chunks_exact_mut(width) {
            row.copy_from_slice(first);
        }
    }
}

fn stock_720p(
    world: &SimulationWorld,
    format: &VideoCodecFormat,
    frames: u32,
    pattern: Pattern,
) -> FixtureResult<Vec<(bool, Vec<u8>)>> {
    encode_video(
        world,
        format,
        StockVideoEncoding {
            width: 1280,
            height: 720,
            bitrate_kbps: 1_000,
            max_bitrate_kbps: 1_000,
            temporal_layers: 1,
        },
        frames,
        pattern,
        |image| (image.keyframe, image.data.to_vec()),
    )
}

fn encode_video<T: Send + 'static>(
    world: &SimulationWorld,
    format: &VideoCodecFormat,
    fields: StockVideoEncoding,
    frames: u32,
    pattern: Pattern,
    map: fn(EncodedPicture<'_>) -> T,
) -> FixtureResult<Vec<T>> {
    if !(1..=120).contains(&frames) {
        return Err(std::io::Error::other("stock encoder needs 1..=120 frames").into());
    }
    let runtime = world.controlled.runtime()?;
    let environment = runtime.create_environment()?;
    let factory = VideoEncoderFactoryHandle::builtin()?;
    let output = Arc::new(Mutex::new(Vec::new()));
    let capture = output.clone();
    let mut encoder = factory.create_encoder(&environment, format, fields, move |image| {
        capture.lock().unwrap().push(map(image));
    })?;
    let width = usize::from(fields.width);
    let height = usize::from(fields.height);
    let solid = pattern == Pattern::SolidEntries;
    for index in 0..frames {
        let mut pixels = vec![96; width * height * 3 / 2];
        if matches!(pattern, Pattern::Periodic(_)) {
            chart(&mut pixels[..width * height], width, index);
        } else {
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
        }
        let keyframe = match pattern {
            Pattern::Periodic(period) => index.is_multiple_of(period),
            Pattern::Sequence => index == 0,
            Pattern::SolidEntries => true,
            Pattern::Splice(_) => index + 1 < frames,
        };
        if let Pattern::Splice(source) = pattern {
            // Repeating an entry instead of decoding its successor must fail the pixel check.
            let stamp = 48 + 64 * (source % 3) + 32 * u8::from(!keyframe);
            for row in pixels.chunks_exact_mut(width).take(64) {
                row.iter_mut().take(64).for_each(|y| *y = stamp);
            }
        }
        let frame = VideoFrame::i420(
            u32::from(fields.width),
            u32::from(fields.height),
            pixels,
            i64::from(index) * 33_333,
            index * 3_000,
        )?;
        check(encoder.encode(&frame, keyframe)?, "encode stock picture")?;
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
