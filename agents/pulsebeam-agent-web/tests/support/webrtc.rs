//! Independent media and DATA source for the installed React receiver.
use super::support::TestResult;
use agent_core::{
    AgentConfig,
    ffi::{ErrorCode, PublicationExecution, VideoCodec, VideoPublishOptions},
};
use std::time::Duration;
use webrtc_peer::{
    Agent, Config, Encoding, Host, I420Frame, InputFrame, PcmFrame, VideoSourceConfig,
    observations::{self, WebRtcError},
};

fn image(width: u32, height: u32, timestamp_us: i64, [y, u, v]: [u8; 3]) -> TestResult<InputFrame> {
    let pixels = usize::try_from(width.checked_mul(height).ok_or("invalid dimensions")?)?;
    let data = [vec![y; pixels], vec![u; pixels / 4], vec![v; pixels / 4]].concat();
    Ok(InputFrame::I420 {
        frame: I420Frame {
            width,
            height,
            timestamp_us,
            data,
            rotation_degrees: 0,
        },
    })
}

fn record(sequence: i64) -> TestResult<Vec<u8>> {
    let stamp = sequence
        .checked_sub(9_007_199_254_740_993)
        .ok_or("invalid sequence")?;
    let mut bytes = vec![0, 255, 128];
    bytes.extend(stamp.to_le_bytes());
    let size = if sequence % 30 == 0 { 65_525 } else { 2048 };
    bytes
        .extend((0_u32..size).map(|i| (i ^ (i >> 8)).to_le_bytes()[0] ^ sequence.to_le_bytes()[0]));
    Ok(bytes)
}

pub(super) async fn exchange(
    endpoint: &str,
    token: String,
    room: &str,
    camera_mime: &str,
    receive: impl Future<Output = TestResult<[String; 3]>>,
) -> TestResult<()> {
    let config = Config::new(AgentConfig {
        endpoint: endpoint.into(),
        token,
        retry: Default::default(),
        log_level: Default::default(),
    });
    let host = Host::new(Box::new(reqwest::Client::new())).with_loopback_interfaces();
    let peer = observations::Agent::from_runtime(Agent::spawn(config, host).await?);
    let video = VideoSourceConfig {
        encodings: vec![Encoding {
            rid: None,
            scale_down_by: 1.0,
            max_bitrate_bps: None,
            max_framerate: None,
            temporal_layers: 1,
        }],
        dependency_descriptor: true,
    };
    let camera = peer.create_video_input(video.clone()).await?;
    let screen = peer.create_video_input(video).await?;
    let microphone = peer.create_audio_input().await?;
    let av1 = VideoPublishOptions {
        enabled: true,
        codec: Some(VideoCodec::Av1),
    };
    let camera_track = peer
        .video("camera".into())?
        .publish((camera_mime == "video/av1").then_some(av1))?;
    let screen_track = peer.video("screen".into())?.publish(Some(av1))?;
    let audio_track = peer.audio("microphone".into())?.publish(None)?;
    let _camera = camera.pipe_to(&camera_track)?;
    let _screen = screen.pipe_to(&screen_track)?;
    let _microphone = microphone.pipe_to(&audio_track)?;
    let data = peer.data("frame-events".into())?.publish(None)?;
    peer.join(room.into())?;
    let installed = async {
        loop {
            let admissions = [
                camera_track.state().admission,
                screen_track.state().admission,
                audio_track.state().admission,
            ];
            if data.state().execution == PublicationExecution::Installed
                && admissions.iter().all(|a| a.publication_id.is_some())
            {
                return admissions;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let admissions = tokio::time::timeout(Duration::from_secs(12), installed).await?;
    let audio = async {
        // One 1 kHz period at 48 kHz. Repeat ten times per 10 ms input block.
        let samples = [
            0, 1044, 2071, 3061, 4000, 4870, 5657, 6347, 6928, 7391, 7727, 7932, 8000, 7932, 7727,
            7391, 6928, 6347, 5657, 4870, 4000, 3061, 2071, 1044, 0, -1044, -2071, -3061, -4000,
            -4870, -5657, -6347, -6928, -7391, -7727, -7932, -8000, -7932, -7727, -7391, -6928,
            -6347, -5657, -4870, -4000, -3061, -2071, -1044,
        ]
        .repeat(10);
        let mut timestamp_us = microphone.capture_time_us().await?;
        loop {
            microphone
                .submit(InputFrame::Pcm {
                    frame: PcmFrame {
                        sample_rate_hz: 48_000,
                        channels: 1,
                        samples: samples.clone(),
                        timestamp_us,
                    },
                })
                .await?;
            timestamp_us = timestamp_us
                .checked_add(10_000)
                .ok_or("audio timestamp exhausted")?;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let frames = async {
        loop {
            camera
                .submit(image(
                    160,
                    96,
                    camera.capture_time_us().await?,
                    [180, 90, 180],
                )?)
                .await?;
            screen
                .submit(image(
                    192,
                    128,
                    screen.capture_time_us().await?,
                    [64, 128, 128],
                )?)
                .await?;
            tokio::time::sleep(Duration::from_millis(33)).await;
        }
    };
    let records = async {
        for sequence in 0_i64.. {
            let payload = record(sequence)?;
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    match data.send(payload.clone()).await {
                        Err(WebRtcError::Operation { info })
                            if info.code == ErrorCode::CapacityExceeded =>
                        {
                            tokio::time::sleep(Duration::from_millis(33)).await;
                        }
                        result => return result,
                    }
                }
            })
            .await??;
            if sequence % 30 != 0 {
                tokio::time::sleep(Duration::from_millis(33)).await;
            }
        }
        Err("DATA sequence exhausted".into())
    };
    let received: TestResult<[String; 3]> = tokio::select! {
        result = receive => result,
        result = audio => result,
        result = frames => result,
        result = records => result,
    };
    tokio::time::timeout(Duration::from_secs(5), peer.close()).await??;
    for (actual, expected) in received?.into_iter().zip(admissions) {
        assert_eq!(Some(actual), expected.publication_id);
    }
    Ok(())
}
