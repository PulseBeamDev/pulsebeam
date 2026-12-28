//! One opaque exchange against either production WebRTC host. Each endpoint
//! sends only after an explicit refresh from its live subscriber.
use std::{net::Ipv4Addr, num::NonZeroU16};

use super::{Client, JoinCheck, client};
use anyhow::{Result, ensure};
use pulsebeam_agent_core::{
    AgentCommand, AgentConfig, DesiredState, NativeResource, OpaquePublication, OpaqueSubscription,
    TrackSelector,
};
use pulsebeam_agent_native::{
    bindings::{ABS_CAPTURE_TIME_URI, Bindings, Feedback, RtpExtension, RtpPayload},
    native::{OpaqueClock, OpaqueRequirements},
    pump::Event,
    udp,
};
use pulsebeam_runtime::time::Instant;

const CAPTURE: [u8; 8] = 0xe8fe6f80_00000001u64.to_be_bytes();
const TIMESTAMP: u32 = 0x87654321;

// Each reply is sent only after receiving its predecessor. The admission
// clock advances within the exchange window, not by the client's 1800 ticks.
#[derive(Debug)]
pub struct AdmissionClock {
    start: Instant,
    first: Option<u32>,
    elapsed: u32,
}

impl AdmissionClock {
    pub fn start() -> Self {
        Self {
            start: Instant::now(),
            first: None,
            elapsed: 0,
        }
    }

    pub fn observe(&mut self, timestamp: u32) -> Result<()> {
        let ticks = timestamp.wrapping_sub(*self.first.get_or_insert(timestamp));
        let window = Instant::now()
            .duration_since(self.start)
            .as_nanos()
            .strict_mul(90_000);
        ensure!(
            ticks >= self.elapsed && u128::from(ticks) <= window.div_ceil(1_000_000_000),
            "opaque admission clock outside exchange: {} -> {ticks}",
            self.elapsed
        );
        self.elapsed = ticks;
        Ok(())
    }
}

#[derive(Debug)]
pub struct Exchange {
    source: NativeResource,
    sink: NativeResource,
    pending: bool,
    first_refresh: Option<Instant>,
    last_wait: Option<BindingWait>,
    requested: bool,
    sent: u8,
    clock: AdmissionClock,
}

#[derive(Debug)]
enum BindingWait {
    Publisher,
    Subscriber,
    Both,
}

impl Exchange {
    pub fn install(desired: &mut DesiredState, room: &str, peer: &str) -> Self {
        let label = "Radar".to_owned();
        let source = TrackSelector {
            room: room.into(),
            participant_id: peer.into(),
            track_id: "radar".into(),
        };
        desired.opaque_publications.push(OpaquePublication {
            label: label.clone(),
            clock: OpaqueClock::Khz90,
            requirements: OpaqueRequirements {
                portable_bytes: NonZeroU16::new(
                    pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES,
                ),
                capture_time: true,
                refreshable: true,
                ..Default::default()
            },
        });
        desired.opaque_subscriptions.push(OpaqueSubscription {
            source: source.clone(),
            decode_target: None,
        });
        Self {
            source: NativeResource::DataPublication(label),
            sink: NativeResource::DataSubscription(source),
            pending: false,
            first_refresh: None,
            last_wait: None,
            requested: false,
            sent: 0,
            clock: AdmissionClock::start(),
        }
    }

    pub fn since_first_refresh(&self) -> Option<std::time::Duration> {
        self.first_refresh
            .map(|at| Instant::now().duration_since(at))
    }

    pub fn complete(&self) -> bool {
        self.sent == 3
    }

    pub fn observe(&mut self, bindings: &Bindings, event: &Event) -> Result<bool> {
        if self.sent == 0
            && let Some(Feedback::Refresh(scope)) = bindings.feedback(event)
            && bindings
                .live_target(&self.source)
                .is_some_and(|(_, live)| live.scope == scope)
        {
            self.first_refresh.get_or_insert_with(Instant::now);
            self.pending = true;
        }
        if let Some(primary) = bindings.primary(event)
            && bindings
                .live_target(&self.sink)
                .is_some_and(|(_, live)| live.scope == primary.scope)
        {
            let packet = primary.packet;
            ensure!((1..=2).contains(&self.sent) && packet.header.marker);
            self.clock.observe(packet.header.timestamp)?;
            ensure!(packet.payload.as_ref() == [0xfe, self.sent, 0x80, 7]);
            ensure!(packet.extensions.iter().any(
                |ext| ext.uri.as_ref() == ABS_CAPTURE_TIME_URI && ext.value.as_ref() == CAPTURE
            ));
            self.pending = true;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn submit(&mut self, bindings: &mut Bindings, at: std::time::Instant) -> Result<()> {
        if !self.pending {
            return Ok(());
        }
        let tx = bindings.live_target(&self.source);
        let rx = bindings.live_target(&self.sink);
        self.last_wait = match (&tx, &rx) {
            (None, None) => Some(BindingWait::Both),
            (None, _) => Some(BindingWait::Publisher),
            (_, None) => Some(BindingWait::Subscriber),
            _ => None,
        };
        let (Some((_, tx)), Some((_, rx))) = (tx, rx) else {
            return Ok(());
        };
        let (tx, rx) = (tx.scope, rx.scope);
        if !self.requested {
            bindings.request_refresh(rx)?;
            self.requested = true;
        }
        let packet = RtpPayload {
            timestamp: TIMESTAMP.wrapping_add(u32::from(self.sent).wrapping_mul(1800)),
            marker: true,
            payload: vec![0xff, self.sent, 0x80, 7].into(),
            extensions: vec![RtpExtension {
                uri: ABS_CAPTURE_TIME_URI.into(),
                value: CAPTURE.to_vec().into(),
            }],
        };
        match bindings.sender(tx).submit(at, packet) {
            Ok(()) => {
                self.pending = false;
                self.sent = self.sent.saturating_add(1);
            }
            Err(err) if err.reason == pulsebeam_agent_native::bindings::WriteError::WouldBlock => {}
            Err(err) => return Err(err.reason.into()),
        }
        Ok(())
    }
}

pub async fn exchange(
    config: AgentConfig,
    certificate: &[u8],
    room: &str,
    peer: &str,
) -> Result<()> {
    let http = client(certificate)?;
    let mut native = Client::join(
        &http,
        config,
        room,
        Ipv4Addr::LOCALHOST.into(),
        JoinCheck::Ordinary,
    )
    .await?;
    let mut desired = DesiredState {
        connected: true,
        revision: 2,
        ..Default::default()
    };
    let mut opaque = Exchange::install(&mut desired, room, peer);
    native.command(AgentCommand::replace_desired(desired))?;
    native.lifecycle(&http, JoinCheck::Ordinary, false).await?;
    loop {
        let now = Instant::now();
        opaque.submit(native.bindings_mut()?, now.into())?;
        let turn = native.turn(now, |bindings, at, event, update| {
            if let Err(error) = opaque
                .observe(bindings, &event)
                .and_then(|_| opaque.submit(bindings, at))
            {
                return Some(Err(error));
            }
            update.map(Ok)
        })?;
        match turn {
            udp::Turn::Observed(update) => {
                native.observe(update?)?;
                native.lifecycle(&http, JoinCheck::Ordinary, false).await?;
            }
            udp::Turn::Closed(reason) => anyhow::bail!("Native RTC closed: {reason:?}"),
            udp::Turn::Blocked => native.carrier(native.active()?)?.socket.writable().await?,
            udp::Turn::Yield => pulsebeam_runtime::task::yield_now().await,
            udp::Turn::Idle(_) if opaque.complete() => break,
            udp::Turn::Idle(deadline) => {
                let socket = &native.carrier(native.active()?)?.socket;
                if let Some(at) = deadline {
                    pulsebeam_runtime::select! {
                        result=socket.readable()=>result?,
                        ()=pulsebeam_runtime::time::sleep_until(at.into())=>(),
                    }
                } else {
                    socket.readable().await?;
                }
            }
        }
    }
    native.leave(&http).await
}
