use std::{net::Ipv4Addr, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use pulsebeam_agent_lite::ClientAttempt;
use pulsebeam_proto::{
    native_lite::{
        Create, Direction, DirectionCapabilities, DirectionalCapabilities, ExtensionForm,
    },
    state::{self as wire, control_intent::Action, control_result::Outcome, datagram},
};
use pulsebeam_rtc::{
    ConnectionEntropy, NetworkInput, Output, RtcConnection, TransmitTarget, UdpRtpControlStream,
};
use pulsebeam_runtime::{
    rand::RngCore,
    time::{Instant, sleep, timeout},
};

use super::{ROOM, config};

pub(super) async fn witness(endpoint: &str, certificate: &[u8]) -> Result<()> {
    let mut socket = pulsebeam_udp::bind(pulsebeam_udp::BindOptions::new(
        (Ipv4Addr::LOCALHOST, 0).into(),
    ))
    .await?
    .activate()?;
    let mut seed = [0; 32];
    pulsebeam_runtime::rand::os_rng().fill_bytes(&mut seed);
    let attempt = ClientAttempt::prepare(
        vec![socket.local_addr()],
        Default::default(),
        ConnectionEntropy::new(seed),
    )?;
    let mut rtp = crate::control::rtp::capabilities();
    rtp.codecs.retain(|codec| {
        codec
            .format
            .as_ref()
            .is_some_and(|f| f.mime_type == "audio/opus")
    });
    for codec in &mut rtp.codecs {
        codec.feedback = vec!["ack ccfb".into()];
    }
    rtp.header_extensions
        .retain(|uri| uri == pulsebeam_rtc::MID_EXTENSION);
    let directional = DirectionCapabilities {
        rtp: rtp.clone(),
        extension_forms: vec![ExtensionForm::OneByte],
        byte_record: None,
    };
    let create = Create {
        room: ROOM.into(),
        association: serde_json::from_value(serde_json::to_value(attempt.offer())?)?,
        capabilities: DirectionalCapabilities {
            client_to_edge: directional.clone(),
            edge_to_client: directional,
        },
        successor_receipt: None,
    };
    let token = config(endpoint, "lite-control-witness")?.session.token;
    let http = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_der(certificate)?)
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let body = serde_json::to_vec(&create)?;
    let key = uuid::Uuid::new_v4().to_string();
    let post = || {
        http.post(format!("{endpoint}/api/v1/native/lite"))
            .bearer_auth(&token)
            .header("Idempotency-Key", &key)
            .header("Content-Type", "application/json")
            .body(body.clone())
    };
    let first = post().send().await?;
    ensure!(
        first.status() == reqwest::StatusCode::CREATED,
        "Lite admission: {} {}",
        first.status(),
        first.text().await?
    );
    let location = first.headers()["Location"].to_str()?.to_owned();
    let image = first.bytes().await?;
    let replay = post().send().await?;
    ensure!(
        replay.status() == reqwest::StatusCode::CREATED && replay.headers()["Location"] == location
    );
    ensure!(
        replay.bytes().await? == image,
        "idempotent Lite replay changed the image"
    );
    let answer: pulsebeam_proto::native_lite::Bootstrap = serde_json::from_slice(&image)?;
    answer.validate()?;
    ensure!(answer.participant_id == "lite-control-witness" && answer.room_id == ROOM);
    let profile = answer
        .profiles
        .for_direction(Direction::ClientToEdge)
        .next()
        .ok_or_else(|| anyhow!("no agreed publish profile"))?;
    let envelope = crate::control::rtp::transport_capabilities(&rtp)?;
    let (mut rtc, mut control) = attempt.connect(
        answer.association,
        answer.control,
        envelope.clone(),
        Instant::now().into(),
    )?;

    let cold = wire::ControlIntent {
        resource: 7,
        revision: 1,
        action: Some(Action::Publication(wire::ControlPublication {
            name: "voice".into(),
            profile_id: profile.id,
            settings: Some(wire::ResourceSettings {
                enabled: Some(true),
                receive: None,
            }),
            binding_id: None,
        })),
    };
    let instance = wire::LiteRtpInstance {
        mid: "voice".into(),
        primary: 42,
        repair: None,
        cname: "witness".into(),
    };
    let codec = envelope
        .codecs
        .first()
        .context("no offered Opus codec")?
        .parameters
        .clone();
    rtc.update_rtp(pulsebeam_rtc::RtpConfigurationPatch {
        outbound: vec![pulsebeam_rtc::RtpBinding {
            mid: instance.mid.clone(),
            kind: pulsebeam_rtc::MediaKind::Audio,
            codec: pulsebeam_rtc::RtpCodec {
                payload_type: profile.payload_type,
                repair_payload_type: None,
                parameters: codec,
            },
            encodings: vec![pulsebeam_rtc::RtpEncoding {
                primary: instance.primary,
                repair: None,
                rid: None,
                active: true,
            }],
            rtcp: pulsebeam_rtc::RtcpParameters {
                cname: instance.cname.clone(),
                reduced_size: profile.rtcp_mode == wire::RtcpMode::ReducedSize,
            },
            extensions: vec![pulsebeam_rtc::RtpExtensionMapping {
                id: answer.control.mid_extension_id,
                uri: pulsebeam_rtc::MID_EXTENSION.into(),
            }],
            extmap_allow_mixed: Some(false),
        }],
        ..Default::default()
    })?;
    let encode_cold = |intent| {
        datagram::encode_lite_media_intent(
            &wire::LiteMediaIntent {
                intent: Some(intent),
                instance: Some(instance.clone()),
            },
            datagram::MAX_CONTROL_BYTES,
        )
        .map_err(|error| anyhow!("encode Lite media intent: {error:?}"))
    };
    let live = exchange(
        &mut socket,
        &mut rtc,
        &mut control,
        7,
        1,
        encode_cold(cold.clone())?,
    )
    .await?;
    ensure!(
        matches!(live.outcome, Some(Outcome::Live(ref live)) if live.binding_id == 7 && live.publication_id.starts_with("pub_")),
        "cold intent did not install: {live:?}"
    );
    let retire = wire::ControlIntent {
        resource: 7,
        revision: 2,
        action: Some(Action::Retire(wire::control_intent::Retire {})),
    };
    let retired = exchange(
        &mut socket,
        &mut rtc,
        &mut control,
        7,
        2,
        datagram::encode_intent(&retire, datagram::MAX_CONTROL_BYTES)
            .map_err(|error| anyhow!("encode Lite retirement: {error:?}"))?,
    )
    .await?;
    ensure!(
        matches!(retired.outcome, Some(Outcome::Retired(_))) && retired.version > live.version,
        "missing exact authoritative cutoff: {retired:?}"
    );
    let gone = exchange(
        &mut socket,
        &mut rtc,
        &mut control,
        7,
        3,
        encode_cold(wire::ControlIntent {
            revision: 3,
            ..cold
        })?,
    )
    .await?;
    ensure!(
        matches!(gone.outcome, Some(Outcome::Failure(ref failure)) if failure.code() == wire::FailureCode::ResourceGone)
    );

    let response = http
        .delete(format!("{endpoint}{location}"))
        .bearer_auth(token)
        .send()
        .await?;
    ensure!(response.status() == reqwest::StatusCode::NO_CONTENT);
    Ok(())
}

async fn exchange(
    socket: &mut pulsebeam_udp::UdpSocket,
    rtc: &mut RtcConnection,
    control: &mut UdpRtpControlStream,
    resource: u64,
    revision: u64,
    bytes: Vec<u8>,
) -> Result<wire::ControlResult> {
    let bytes = bytes.into();
    timeout(Duration::from_secs(4), async {
        let mut retry = Instant::now();
        loop {
            let now = Instant::now();
            if now >= retry
                && control
                    .write_payload(rtc, now.into(), &bytes, usize::MAX)
                    .is_ok()
            {
                retry = now.checked_add(Duration::from_millis(25)).unwrap_or(now);
            }
            for _ in 0..32 {
                match rtc.poll(now.into()) {
                    Output::Transmit(tx) => {
                        let TransmitTarget::Udp { local, remote, ecn } = tx.target else {
                            anyhow::bail!("ICE-TCP output on Lite");
                        };
                        let report = socket.try_send_one(
                            remote,
                            &tx.payload,
                            Some(local.ip()),
                            ecn == Some(pulsebeam_rtc::EcnCodepoint::Ect0),
                        );
                        ensure!(report.accepted == 1, "Lite UDP send failed");
                    }
                    Output::Event(event) => {
                        if let Some(payload) = control.receive_payload(&event)
                            && let Ok(result) =
                                datagram::decode_result(payload, datagram::MAX_CONTROL_BYTES)
                            && (result.resource, result.revision) == (resource, revision)
                        {
                            return Ok(result);
                        }
                    }
                    Output::Idle { .. } => break,
                    other => anyhow::bail!("unexpected Lite RTC output {other:?}"),
                }
            }
            if let Ok(batch) = socket.try_recv_batch() {
                for datagram in batch.iter() {
                    rtc.receive(
                        now.into(),
                        now.into(),
                        NetworkInput::Udp {
                            local: datagram.destination,
                            remote: datagram.source,
                            ecn: None,
                            payload: datagram.payload.to_vec().into(),
                        },
                    )?;
                }
            }
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .with_context(|| format!("timed out awaiting Lite resource {resource} revision {revision}"))?
}
