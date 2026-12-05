use super::{
    ClientTls, DatagramAdmission, Result, SocketAddr, prepare_agent_opus_publisher, sim_quic_agent,
};
use crate::tests::common::{client::create_http_client, native::NativeHost};
use anyhow::{Context, ensure};
use futures::future::try_join_all;
use pulsebeam::sim_metrics::routing_counter;
use pulsebeam_agent_core::{
    AgentCommand, AgentConfig, AudioSubscription, DesiredState, ffi::PublicationExecution,
};
use pulsebeam_agent_native::{
    Agent as RuntimeAgent, Config, Host, MediaStreamUpdate, OutputFrame, ReceiveMode,
    ffi::{Agent, AudioSubscription as RtcSubscription, RemoteMediaReceiver},
};
use pulsebeam_agent_quic::executor::{
    host::{Agent as QuicAgent, OpusSendError},
    rtp::Receive,
};
use std::{net::IpAddr, sync::Arc};

const LIVE: usize = 4;
const INSTALL: &str = "fabric_reader_install";
const QUIC: &str = "fabric_quic_reader_probe";
const RTC: &str = "fabric_rtc_reader_probe";

async fn quic_reader(
    address: SocketAddr,
    edge: SocketAddr,
    roots: ClientTls,
    token: &str,
    publication: &str,
) -> Result<QuicAgent> {
    let mut agent = sim_quic_agent(address, edge, roots, token)?.with_raw_rtp();
    agent.command(AgentCommand::ReplaceDesired(DesiredState {
        revision: 1,
        rtp_sources: vec![super::stage_rtp_source(publication, "audio/opus")],
        audio: AudioSubscription {
            pinned: vec![publication.to_owned()],
            ..Default::default()
        },
        ..Default::default()
    }))?;
    agent.command(AgentCommand::Join("stage".into()))?;
    while !agent.opus_receiver_ready(publication) {
        turn(&mut agent).await?;
    }
    Ok(agent)
}

async fn turn(agent: &mut QuicAgent) -> Result<()> {
    agent
        .turn()
        .await
        .map_err(|error| anyhow::anyhow!("QUIC agent: {error:?}"))?;
    Ok(())
}

struct RtcReader {
    _agent: Arc<Agent>,
    _subscription: Arc<RtcSubscription>,
    encoded: Arc<RemoteMediaReceiver>,
}

async fn rtc_reader(
    address: SocketAddr,
    host: IpAddr,
    token: String,
    publisher: &str,
    publication: &str,
) -> Result<RtcReader> {
    let host = NativeHost::bind(host)?;
    let config = Config::new(AgentConfig {
        endpoint: format!("http://{address}"),
        token,
        retry: Default::default(),
        log_level: Default::default(),
    });
    let (runtime, actor) =
        RuntimeAgent::managed_with_services(config, Host::new(create_http_client()), move || {
            host.runtime()
        })?;
    tokio::task::spawn_local(actor);
    let agent = Agent::from_runtime(runtime);
    let subscription = agent
        .room("stage".into())?
        .participant(publisher.into())?
        .audio("voice".into())?
        .subscribe()?;
    let updates = subscription.updates()?;
    agent.join("stage".into())?;
    loop {
        let state = updates.next().await?.context("RTC subscription state")?;
        ensure!(
            state.error.is_none() && state.execution_error.is_none(),
            "RTC subscription: {state:?}"
        );
        if state.execution == PublicationExecution::Installed {
            ensure!(state.source_track_id.as_deref() == Some(publication));
            break;
        }
    }
    let encoded = subscription.observe(ReceiveMode::Encoded).await?;
    Ok(RtcReader {
        _agent: agent,
        _subscription: subscription,
        encoded,
    })
}

pub(super) async fn exercise(
    address: SocketAddr,
    edge: SocketAddr,
    roots: ClientTls,
    host: IpAddr,
    token: impl Fn(&str) -> Result<String>,
) -> Result<()> {
    let (mut publisher, live) =
        prepare_agent_opus_publisher(address, edge, roots.clone(), &token("live")?).await?;
    let (mut dormant_publisher, dormant) =
        prepare_agent_opus_publisher(address, edge, roots.clone(), &token("dormant")?).await?;
    let opus = crate::tests::native_runtime::stock_opus_fixture()
        .first()
        .context("stock Opus")?;
    let mut rtc = Vec::new();
    let mut quic = Vec::new();
    let installed_before = routing_counter(INSTALL);
    for (window, installed) in [8, 24].into_iter().enumerate() {
        let install = async {
            for index in quic.len()..installed {
                let (publisher, publication) = if index < LIVE {
                    ("live", &live)
                } else {
                    ("dormant", &dormant)
                };
                let quic_token = token(&format!("quic-{index}"))?;
                let (native, web) = futures::try_join!(
                    quic_reader(address, edge, roots.clone(), &quic_token, publication),
                    rtc_reader(
                        address,
                        host,
                        token(&format!("rtc-{index}"))?,
                        publisher,
                        publication
                    ),
                )?;
                quic.push(native);
                rtc.push(web);
            }
            Ok::<_, anyhow::Error>(())
        };
        pulsebeam_runtime::select! {
            result = pulsebeam_runtime::time::timeout(super::Duration::from_secs(4), install) =>
                result.with_context(|| format!("timed out installing {installed} readers per transport; {} pairs ready", quic.len()))??,
            result = async { loop { turn(&mut publisher).await?; } } => return result,
            result = async { loop { turn(&mut dormant_publisher).await?; } } => return result,
        }
        let before = [
            routing_counter(INSTALL),
            routing_counter(QUIC),
            routing_counter(RTC),
        ];
        ensure!(
            before[0] - installed_before == (2 * installed) as u64,
            "expected {installed} installed bindings per transport: {before:?}"
        );
        let timestamp = opus.timestamp + 960 * u32::try_from(window)?;
        loop {
            match publisher.send_opus("voice", timestamp, true, &opus.payload) {
                Ok(()) => break,
                Err(OpusSendError::Datagram(
                    DatagramAdmission::Full | DatagramAdmission::ControlTurn,
                )) => turn(&mut publisher).await?,
                Err(error) => anyhow::bail!("Opus send: {error:?}"),
            }
        }
        let read = async {
            let native = try_join_all(quic[..LIVE].iter_mut().map(|agent| async {
                loop {
                    if let Some(event) = agent.next_rtp() {
                        let Receive::Packet(packet) = event else {
                            anyhow::bail!("QUIC RTP: {event:?}");
                        };
                        ensure!(packet.publication_id == live && packet.payload() == opus.payload);
                        return Ok(());
                    }
                    turn(agent).await?;
                }
            }));
            let web = try_join_all(rtc[..LIVE].iter().map(|reader| async {
                loop {
                    match reader.encoded.next().await {
                        MediaStreamUpdate::Track { .. } => (),
                        MediaStreamUpdate::Frame { frame } => {
                            ensure!(matches!(frame.frame, OutputFrame::Opus { payload, .. } if payload == opus.payload));
                            return Ok(());
                        }
                        update => anyhow::bail!("RTC Opus: {update:?}"),
                    }
                }
            }));
            futures::try_join!(native, web)?;
            Ok::<_, anyhow::Error>(())
        };
        pulsebeam_runtime::select! {
            result = pulsebeam_runtime::time::timeout(super::Duration::from_secs(1), read) =>
                result.with_context(|| format!("{installed} bindings installed but four readers per transport did not deliver"))??,
            result = async { loop { turn(&mut publisher).await?; } } => return result,
        }
        let work = [
            routing_counter(INSTALL) - before[0],
            routing_counter(QUIC) - before[1],
            routing_counter(RTC) - before[2],
        ];
        ensure!(
            work == [0, LIVE as u64, LIVE as u64],
            "{installed} installed per transport: [installs, QUIC probes, RTC probes] = {work:?}"
        );
        println!(
            "sparse readers: {installed} installed, {LIVE} delivered per transport, work={work:?}"
        );
    }
    Ok(())
}
