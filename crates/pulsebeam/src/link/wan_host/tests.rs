use std::num::NonZeroU64;

use pulsebeam_core::fabric::{FabricPacket, Header, Profile};
use pulsebeam_link::{Destination as LinkDestination, LinkControl, NodeRouteKey};
use pulsebeam_runtime::{sync::oneshot, time::Duration};

use super::*;
use crate::{
    entity::{ConnectionId, TrackKind},
    id::ShardId,
    route::{NodeRouteAddress, RouteId, fabric::local::Emission},
};

impl Commands {
    pub(crate) fn check_lease(&self) -> Result<oneshot::Receiver<bool>, pulsebeam_link::BindError> {
        let (check, receipt) = oneshot::channel();
        self.try_send(Command::CheckLease(check))?;
        Ok(receipt)
    }
}

async fn ready_pair() -> anyhow::Result<(WanHost, WanHost, LinkControl<ShardFrame>)> {
    ready_pair_with_windows(2).await
}

async fn ready_pair_with_windows(
    active_windows: usize,
) -> anyhow::Result<(WanHost, WanHost, LinkControl<ShardFrame>)> {
    let origin = Instant::now();
    let mut control = LinkControl::new(move || {
        LinkTime::from_nanos(
            u64::try_from(Instant::now().saturating_duration_since(origin).as_nanos())
                .unwrap_or(u64::MAX),
        )
    })
    .map_err(|error| anyhow::anyhow!("create link controller: {error:?}"))?;
    let reserve_error = |error| anyhow::anyhow!("reserve network ID: {error:?}");
    let left_id = control.reserve_network_id().map_err(reserve_error)?;
    let right_id = control.reserve_network_id().map_err(reserve_error)?;
    let identity_error = |error| anyhow::anyhow!("generate WAN identity: {error:?}");
    let left_secret = wan::LocalIdentity::generate().map_err(identity_error)?;
    let right_secret = wan::LocalIdentity::generate().map_err(identity_error)?;
    let bind_error = |error| anyhow::anyhow!("bind WAN test socket: {error:?}");
    let loopback = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0));
    let left_socket = bind_socket(loopback).await.map_err(bind_error)?;
    let right_socket = bind_socket(loopback).await.map_err(bind_error)?;
    let left_addr = left_socket.local_addr();
    let right_addr = right_socket.local_addr();
    fn config(
        id: NetworkId,
        role: wan::Role,
        local: &wan::LocalIdentity,
        peer: wan::Fingerprint,
        address: SocketAddr,
        active_windows: usize,
    ) -> anyhow::Result<wan::Config<'_>> {
        Ok(wan::Config {
            binding: Binding {
                epoch: NonZeroU64::new(id.epoch())
                    .ok_or_else(|| anyhow::anyhow!("zero WAN association epoch"))?,
                generation: NonZeroU64::MIN,
                peer: address,
            },
            role,
            local,
            peer,
            limits: wan::Limits {
                active_windows,
                epoch_windows: 4,
            },
        })
    }
    let host_error = |error| anyhow::anyhow!("WAN host setup: {error:?}");
    let (mut left, left_lane) = WanHost::new(
        left_socket,
        left_id,
        config(
            left_id,
            wan::Role::Client,
            &left_secret,
            right_secret.fingerprint(),
            right_addr,
            active_windows,
        )?,
        origin,
    )
    .map_err(host_error)?;
    let (mut right, right_lane) = WanHost::new(
        right_socket,
        right_id,
        config(
            right_id,
            wan::Role::Server,
            &right_secret,
            left_secret.fingerprint(),
            left_addr,
            active_windows,
        )?,
        origin,
    )
    .map_err(host_error)?;
    for _ in 0..128 {
        let now = Instant::now();
        left.poll(now).map_err(host_error)?;
        right.poll(now).map_err(host_error)?;
        if left.lease.is_some() && right.lease.is_some() {
            assert!(left_lane.is_ready() && right_lane.is_ready());
            return Ok((left, right, control));
        }
        pulsebeam_runtime::select! {
            ready = left.socket.readable() => ready?,
            ready = right.socket.readable() => ready?,
            () = pulsebeam_runtime::time::sleep(Duration::from_millis(1)) => {},
        }
    }
    anyhow::bail!("WAN socket pair did not qualify")
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn protected_send_receipts_charge_only_live_windows_on_the_hop() {
    let (mut host, _remote, mut control) = ready_pair_with_windows(4).await.unwrap();
    let (commands, inbox, media) = command_channel(host.id);
    host.commands = Some(inbox);
    host.egress.inbox = Some(media);
    let now = Instant::now();
    let expires = now + Duration::from_millis(500);
    let extension = expires + Duration::from_millis(500);
    let window = |label| {
        Window::new(
            Profile::H264,
            (1 << 32) | 0x18000,
            0,
            NonZeroU32::new(label).unwrap(),
            0,
        )
        .unwrap()
    };
    let mut install = |host: &mut WanHost,
                       label,
                       rate,
                       at: Instant,
                       deadline: Instant,
                       repeat: Option<&WanTx>| {
        let window = window(label);
        let cutoff = repeat.map_or_else(
            || control.reserve_wan_binding(host.id).unwrap(),
            WanTx::cutoff,
        );
        let live = cutoff.is_live();
        let mut pending = commands
            .install_send(
                cutoff.clone(),
                window,
                window,
                WindowSpec {
                    authority: NonZeroU64::MIN,
                    direction: Direction::Send,
                    start: window.start(),
                    ssrc: window.ssrc(),
                    purpose: Purpose::Live,
                    expires: deadline.into_std(),
                },
                SendPolicy::Protected {
                    wire_bps: NonZeroU64::new(rate).unwrap(),
                },
                None,
            )
            .unwrap();
        host.poll(at).unwrap();
        let std::task::Poll::Ready(result) = pending.poll() else {
            panic!("host must resolve the install receipt");
        };
        assert_eq!(
            cutoff.is_live(),
            if repeat.is_some() {
                live
            } else {
                result.is_some()
            }
        );
        result
    };
    let first_rate = 550_000;
    assert!(install(&mut host, 100, 1, now, expires, None).is_none());
    host.egress.protected_egress_bps = NonZeroU64::new(1_000_000);
    let first = install(&mut host, 101, first_rate, now, expires, None).unwrap();
    let second = install(&mut host, 102, 450_000, now, expires, None).unwrap();
    assert!(install(&mut host, 103, 1, now, expires, None).is_none());

    // Debit at the funding boundary: socket pacing is independent of this
    // bucket. The wire-size witness checks that the exact-fit protected UDP
    // payload is 1232 bytes before the additional 48 on the IPv6 path.
    let udp = wan::MAX_DATAGRAM_BYTES;
    let first_id = first.cutoff().id();
    let second_id = second.cutoff().id();
    let quote = |host: &WanHost, at, bytes| {
        host.protection_funding(at, first_id, window(101), extension, bytes)
    };
    assert!(
        host.protection_funding(now, second_id, window(101), expires, udp)
            .is_none()
    );
    assert!(
        host.protection_funding(now, first_id, window(101), now, udp)
            .is_none()
    );
    assert!(
        host.protection_funding(now, first_id, window(101), expires, udp + 1)
            .is_none()
    );
    for _ in 0..egress::PACKETS_PER_FLOW {
        assert!(
            quote(&host, now, udp).is_some(),
            "checking funding does not spend it"
        );
        host.egress.commit_funding(quote(&host, now, udp).unwrap());
    }
    assert!(
        quote(&host, now, udp).is_none(),
        "first refusal at exact exhaustion"
    );
    assert!(quote(&host, now, 1).is_none());
    let sibling = host
        .protection_funding(now, second_id, window(102), expires, udp)
        .unwrap();
    host.egress.commit_funding(sibling);
    assert!(quote(&host, now, udp).is_none());

    assert!(install(&mut host, 101, first_rate, now, expires, Some(&first)).is_none());
    assert!(install(&mut host, 101, first_rate, now, expires, None).is_none());
    assert!(install(&mut host, 103, 1, now, expires, None).is_none());
    assert!(first.renew(now, extension));
    assert!(first.renew(now, extension));
    assert!(
        quote(&host, now, 1).is_none(),
        "control must not mint or refund credit"
    );

    let refill_ns = 1280_u64 * 8_000_000_000;
    let first_ns = refill_ns.div_ceil(first_rate);
    assert!(quote(&host, now + Duration::from_nanos(first_ns - 1), udp).is_none());
    assert!(quote(&host, now + Duration::from_nanos(first_ns), udp).is_some());

    second.cutoff().fence();
    assert!(
        host.protection_funding(now, second_id, window(102), expires, udp)
            .is_none()
    );
    assert!(install(&mut host, 104, 450_001, now, expires, None).is_none());
    assert!(install(&mut host, 105, 450_001, expires, extension, None).is_none());
    assert!(install(&mut host, 106, 450_000, expires, extension, None).is_some());
    assert!(
        host.protection_funding(
            extension,
            first_id,
            window(101),
            extension + Duration::from_secs(1),
            udp
        )
        .is_none()
    );
    assert!(
        install(
            &mut host,
            101,
            first_rate,
            extension,
            extension + Duration::from_millis(500),
            None,
        )
        .is_none(),
        "an expired window label cannot be used to issue another burst"
    );
    assert!(
        install(
            &mut host,
            107,
            1_000_000,
            extension,
            extension + Duration::from_millis(500),
            None,
        )
        .is_some()
    );
    assert!(!first.is_live());
    assert!(!first.renew(extension, extension + Duration::from_millis(500)));
    assert!(
        install(
            &mut host,
            101,
            first_rate,
            extension,
            extension + Duration::from_millis(500),
            Some(&first)
        )
        .is_none()
    );
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn warm_receive_relays_authenticated_media_without_installing_a_shard_route() {
    use pulsebeam_core::fabric::{Extension, ExtensionKind};

    let (mut left, mut right, mut control) = ready_pair().await.unwrap();
    let (mut onward, mut terminal, mut onward_control) = ready_pair().await.unwrap();
    let (outbound, outbound_commands, outbound_media) = command_channel(onward.id);
    onward.commands = Some(outbound_commands);
    onward.egress.inbox = Some(outbound_media);
    onward.egress.protected_egress_bps = NonZeroU64::new(1_000_000);
    let (terminal_commands, inbox, _terminal_media) = command_channel(terminal.id);
    terminal.commands = Some(inbox);
    let (commands, inbox, _media) = command_channel(right.id);
    right.commands = Some(inbox);
    let mut now = Instant::now();
    let expires = now + Duration::from_secs(2);
    let ssrc = NonZeroU32::new(0x0506_0708).unwrap();
    let start = (1 << 32) | 0x18000;
    let dd = ExtensionKind::DependencyDescriptor;
    let window = Window::new(Profile::H264, start, 1, ssrc, dd.bit()).unwrap();
    let authority = NonZeroU64::MIN;
    let stage =
        |commands: &Commands, control: &mut LinkControl<ShardFrame>, window: Window, rtx| {
            let mut fabric = crate::fabric::Control::new();
            let mut spawned = fabric.capture_publication_actor();
            let publication =
                ConnectionId::new().fixture_publication(TrackKind::Video, "protected");
            let emission = Emission::new(Profile::H264, &[dd]).unwrap();
            let owner = crate::fabric::Import::new(&fabric, publication, emission, authority, None)
                .unwrap();
            let actor =
                pulsebeam_runtime::rt::ManagedService::without_socket(spawned.try_recv().unwrap());
            let input = LiveInput {
                ingress: pulsebeam_link::FabricIngress {
                    association: commands.peer(),
                    key: NodeRouteKey::from_bytes(window.ssrc().get().to_be_bytes()),
                    purpose: pulsebeam_link::FabricPurpose::Live,
                },
                publication,
                emission,
                incarnation: authority,
                window,
                sequence_anchor: start,
            };
            let cutoff = control.reserve_wan_binding(commands.peer()).unwrap();
            let deadline = wan::LiveDeadline::new(expires.into_std());
            let activity = ReceiveActivity::new(true);
            let (report, receipt) = oneshot::channel();
            commands
                .try_send(ReceiveCommand::Live {
                    publication: commands.import(owner.clone()),
                    deadline: deadline.clone(),
                    timing: None,
                    activity: Some(activity.clone()),
                    rtx,
                    target: LiveTarget::Transit(Box::new(input), cutoff.clone()),
                    report,
                })
                .unwrap();
            (
                receipt, activity, actor, owner, input, cutoff, deadline, fabric,
            )
        };
    let (mut active, warm, mut actor, owner, input, inbound, lease, fabric) =
        stage(&commands, &mut control, window, None);
    assert!(matches!(
        active.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    right.poll(now).unwrap();
    assert_eq!(active.try_recv().unwrap().unwrap(), window);
    assert_eq!(warm.last_observed(), None);
    let (mut duplicate, _, _actor, _owner, _, rejected, _, _) =
        stage(&commands, &mut control, window, None);
    right.poll(now).unwrap();
    assert!(duplicate.try_recv().unwrap().is_err());
    assert!(!rejected.is_live());
    assert!(inbound.is_live());

    let spec = WindowSpec {
        authority,
        direction: Direction::Send,
        start,
        ssrc,
        purpose: Purpose::Live,
        expires: expires.into_std(),
    };
    let downstream_label = ssrc.saturating_add(1);
    let alias = downstream_label.saturating_add(1);
    let downstream = Window::new(
        Profile::H264,
        start,
        window.forms(),
        downstream_label,
        dd.bit(),
    )
    .unwrap();
    let (mut receipt, downstream_receive, _sink, _terminal_owner, _, _, _, _) = stage(
        &terminal_commands,
        &mut onward_control,
        downstream,
        Some(alias),
    );
    terminal.poll(now).unwrap();
    assert_eq!(receipt.try_recv().unwrap().unwrap(), downstream);
    assert_eq!(downstream_receive.last_observed(), None);
    let cutoff = onward_control.reserve_wan_binding(onward.id).unwrap();
    let mut pending = outbound
        .install_send(
            cutoff,
            downstream,
            SendAck {
                rtx: Some(alias),
                ..downstream.into()
            },
            WindowSpec {
                ssrc: downstream_label,
                ..spec
            },
            SendPolicy::Protected {
                wire_bps: NonZeroU64::new(1_000_000).unwrap(),
            },
            Some(SendParent::transit(commands.upstream(
                input,
                inbound.clone(),
                lease.clone(),
            ))),
        )
        .unwrap();
    onward.poll(now).unwrap();
    let std::task::Poll::Ready(Some(output)) = pending.poll() else {
        panic!("warm transit reservation required")
    };
    let local = owner.independent(None).unwrap();
    let viewer = ConnectionId::new();
    let (sink, mut playback) = fabric.subscriber(viewer, None).unwrap();
    let viewing = fabric
        .try_install(
            &local.publisher().source(),
            &sink,
            crate::route::fabric::subscriber::Subscriber::new(viewer, input.publication),
        )
        .unwrap();
    let (result, mut installed) = oneshot::channel();
    owner.publisher().source().export(output.clone(), result);
    crate::fabric::turn(&mut actor);
    assert!(installed.try_recv().unwrap());

    let sender = left
        .driver
        .stage(now.into_std(), left.binding(), spec, window)
        .unwrap();
    left.driver
        .activate(now.into_std(), sender, window, spec, None)
        .unwrap();
    let position = start + 2;
    let packet = |bytes| {
        FabricPacket::new(
            Header {
                profile: Profile::H264,
                marker: true,
                sequence: u32::try_from(position & u64::from(u32::MAX)).unwrap(),
                timestamp: 9000,
            },
            &[Extension {
                kind: dd,
                value: &[0xc0, 0, 0],
            }],
            vec![0x65; bytes].into(),
        )
        .unwrap()
    };
    assert!(!output.try_send(now, expires, position, packet(1195)));
    let packet = packet(1194);
    let protected_len = Window::protected_len(&packet).unwrap();
    assert_eq!(protected_len + size_of::<u16>(), wan::MAX_DATAGRAM_BYTES);
    assert!(
        onward
            .protection_funding(
                now,
                output.cutoff().id(),
                downstream,
                expires,
                protected_len
            )
            .is_some()
    );
    assert_eq!(downstream_receive.last_observed(), None);
    let prepared = left.prepare(now, sender, position, &packet).unwrap();
    assert!(matches!(
        submit_paced(&mut left, &mut now, prepared).await,
        Submission::Accepted { .. }
    ));
    pulsebeam_runtime::time::timeout(Duration::from_secs(1), right.socket.readable())
        .await
        .unwrap()
        .unwrap();
    right.poll(now).unwrap();
    assert_eq!(warm.last_observed(), Some(now));
    crate::fabric::turn(&mut actor);
    assert!(viewing.is_live());
    assert!(playback.try_receive().is_none());
    drop(local);
    assert!(!viewing.is_live());
    assert!(output.is_live());
    let parent = ParentSend {
        cutoff: output.cutoff(),
        window: downstream,
    };
    assert!(onward.egress.emitted(now, &parent, position).is_none());
    let primary = terminal.receives[&downstream_label].window;
    pulsebeam_runtime::time::timeout(Duration::from_millis(500), async {
        // Drop B's actual primary before C can authenticate it.
        loop {
            let at = Instant::now();
            onward.poll(at).unwrap();
            if let Ok(batch) = terminal.socket.try_recv_batch()
                && batch.iter().any(|datagram| {
                    datagram.payload.len() == protected_len
                        && datagram.payload.get(8..12)
                            == Some(downstream_label.get().to_be_bytes().as_slice())
                })
            {
                break;
            }
            pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(!downstream_receive.observed());
        assert!(
            terminal
                .driver
                .send_nack(
                    Instant::now().into_std(),
                    primary,
                    (0x8002, 0),
                    &mut |destination, bytes| send(&mut terminal.socket, destination, bytes, false)
                )
                .unwrap()
        );
        loop {
            let at = Instant::now();
            onward.poll(at).unwrap();
            terminal.poll(at).unwrap();
            if downstream_receive.observed() {
                break;
            }
            pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();

    now = Instant::now();
    assert_eq!(
        terminal.receives[&downstream_label]
            .repair
            .as_ref()
            .unwrap()
            .bounds,
        Some((position, position))
    );
    let send_pli = |host: &mut WanHost, at: Instant| {
        assert!(
            host.driver
                .send_pli(at.into_std(), primary, &mut |destination, bytes| send(
                    &mut host.socket,
                    destination,
                    bytes,
                    false
                ))
                .unwrap()
        );
    };
    send_pli(&mut terminal, now);
    let receive_pli = async |onward: &mut WanHost, right: &mut WanHost| {
        pulsebeam_runtime::time::timeout(Duration::from_secs(1), async {
            onward.socket.readable().await.unwrap();
            onward.poll(now).unwrap();
            assert!(right.commands.as_mut().unwrap().readable().await);
        })
        .await
        .unwrap();
    };
    receive_pli(&mut onward, &mut right).await;
    right.poll(now).unwrap();
    assert_eq!(right.receives[&ssrc].last_pli, Some(now));

    let sent = onward.egress.emitted(now, &parent, position).unwrap();
    let deadline = sent.origin.expires;
    assert_eq!(sent.origin.position, position);
    assert!(sent.packet.as_ref().unwrap().same_content(&packet));
    assert!(
        onward
            .egress
            .emitted(now, &parent, position - (1 << 32))
            .is_none()
    );
    let other = ParentSend {
        cutoff: onward_control.reserve_wan_binding(onward.id).unwrap(),
        window: downstream,
    };
    assert!(onward.egress.emitted(now, &other, position).is_none());
    onward
        .egress
        .evict_payload(downstream_label, other.cutoff.id(), position);
    assert!(
        onward
            .egress
            .emitted(now, &parent, position)
            .unwrap()
            .packet
            .is_some()
    );
    onward
        .egress
        .evict_payload(downstream_label, parent.cutoff.id(), position);
    let evicted = onward.egress.emitted(now, &parent, position).unwrap();
    assert!(evicted.packet.is_none());
    assert_eq!(evicted.origin.position, position);
    assert_eq!(evicted.origin.expires, deadline);
    assert!(onward.egress.emitted(now, &parent, position - 1).is_none());
    assert!(onward.egress.emitted(deadline, &parent, position).is_none());

    let renewed = expires + Duration::from_secs(1);
    assert!(lease.renew(now.into_std(), renewed.into_std()));
    assert!(output.renew(now, renewed));
    assert_eq!(output.expires(), renewed);
    send_pli(&mut terminal, now);
    receive_pli(&mut onward, &mut right).await;
    right.poll(now + Duration::from_millis(1)).unwrap();
    assert_eq!(right.receives[&ssrc].last_pli, Some(now));

    let later = now + crate::track::KEYFRAME_DEBOUNCE;
    send_pli(&mut terminal, now);
    receive_pli(&mut onward, &mut right).await;
    output.cutoff().fence();
    right.poll(later).unwrap();
    assert_eq!(right.receives[&ssrc].last_pli, Some(now));
    inbound.fence();
    assert!(onward.egress.emitted(now, &parent, position).is_none());
    assert!(!output.is_live());
    right.poll(expires).unwrap();
    assert!(right.receives.is_empty());
}

async fn submit_paced(
    host: &mut WanHost,
    now: &mut Instant,
    mut prepared: wan::Prepared,
) -> Submission {
    loop {
        match host.submit(*now, prepared) {
            Submission::Deferred {
                prepared: deferred,
                deadline: Some(deadline),
            } => {
                pulsebeam_runtime::time::sleep_until(Instant::from_std(deadline)).await;
                *now = Instant::now();
                prepared = deferred;
            }
            result => return result,
        }
    }
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn protected_boundary_datagrams_reach_only_exactly_acknowledged_shard_windows() {
    let (mut left, mut right, mut control) = ready_pair().await.unwrap();
    let ssrc = NonZeroU32::new(0x0506_0708).unwrap();
    let start = (1 << 32) | 0x18000;
    let window = Window::new(Profile::H264, start, 0, ssrc, 0).unwrap();
    let address = NodeRouteAddress::new(RouteId::new(ShardId::new(0), 1), 1);
    let (port, mut rx) = control.create_port().unwrap();
    let (_, tx) = control
        .bind_send(LinkDestination {
            port,
            tag: delivery_tag(address),
        })
        .unwrap();
    let cutoff = tx.cutoff().unwrap();
    let child = LiveNetworkChild {
        destination: address,
        input: crate::route::fabric::LiveInput {
            ingress: pulsebeam_link::FabricIngress {
                association: right.id,
                key: NodeRouteKey::from_bytes(ssrc.get().to_be_bytes()),
                purpose: pulsebeam_link::FabricPurpose::Live,
            },
            publication: ConnectionId::from_bytes([7; 16])
                .fixture_publication(TrackKind::Video, "wan"),
            incarnation: NonZeroU64::MIN,
            sequence_anchor: 0,
            emission: Emission::new(Profile::H264, &[]).unwrap(),
            window,
        },
    };
    let mut now = Instant::now();
    let expires = now.checked_add(Duration::from_secs(2)).unwrap();
    let (installed, receipt) = oneshot::channel();
    let (report, mut active) = oneshot::channel();
    let sibling = LiveNetworkChild {
        destination: NodeRouteAddress::new(RouteId::new(ShardId::new(1), 1), 1),
        ..child
    };
    let (other_port, mut other) = control.create_port().unwrap();
    let (_, other_tx) = control
        .bind_send(LinkDestination {
            port: other_port,
            tag: delivery_tag(sibling.destination),
        })
        .unwrap();
    let (ready, other_receipt) = oneshot::channel();
    ready.send(Some(sibling)).unwrap();
    let activity = ReceiveActivity::default();
    let (commands, inbox, _media) = command_channel(right.id);
    right.commands = Some(inbox);
    let mut fabric = crate::fabric::Control::new();
    let mut spawned = fabric.capture_publication_actor();
    let owner = crate::fabric::Import::new(
        &fabric,
        child.input.publication,
        child.input.emission,
        child.input.incarnation,
        None,
    )
    .unwrap();
    let mut actor =
        pulsebeam_runtime::rt::ManagedService::without_socket(spawned.try_recv().unwrap());
    let connection = ConnectionId::new();
    let (sink, _subscriber) = fabric.subscriber(connection, None).unwrap();
    let subscribe = || {
        fabric
            .try_install(
                &owner.publisher().source(),
                &sink,
                crate::route::fabric::subscriber::Subscriber::new(
                    connection,
                    child.input.publication,
                ),
            )
            .unwrap()
    };
    let viewer = subscribe();
    right.install(
        now,
        ReceiveCommand::Live {
            publication: commands.import(owner.clone()),
            deadline: wan::LiveDeadline::new(expires.into_std()),
            timing: None,
            activity: Some(activity.clone()),
            rtx: None,
            target: LiveTarget::Local(vec![
                ChildInstall {
                    child: sibling,
                    tx: other_tx.clone(),
                    receipt: other_receipt,
                },
                ChildInstall {
                    child,
                    tx: tx.clone(),
                    receipt,
                },
            ]),
            report,
        },
    );
    let spec = WindowSpec {
        authority: child.input.incarnation,
        direction: Direction::Send,
        start,
        ssrc,
        purpose: Purpose::Live,
        expires: expires.into_std(),
    };
    let sender = left
        .driver
        .stage(now.into_std(), left.binding(), spec, window)
        .unwrap();
    let packet = |sequence, len| {
        FabricPacket::new(
            Header {
                profile: Profile::H264,
                marker: true,
                sequence,
                timestamp: 9000,
            },
            &[],
            vec![0x65; len].into(),
        )
    };
    assert!(
        left.prepare(now, sender, start, &packet(0x18000, 1187).unwrap())
            .is_err()
    );
    left.driver
        .activate(now.into_std(), sender, window, spec, None)
        .unwrap();
    let early = left
        .prepare(now, sender, start, &packet(0x18000, 1187).unwrap())
        .unwrap();
    assert!(matches!(
        submit_paced(&mut left, &mut now, early).await,
        Submission::Accepted { bytes: 1215 }
    ));
    pulsebeam_runtime::time::timeout(Duration::from_secs(1), right.socket.readable())
        .await
        .unwrap()
        .unwrap();
    right.poll(now).unwrap();
    assert_eq!(rx.try_recv_batch(&mut Vec::new(), 2), 0);
    assert!(!activity.observed());
    assert!(matches!(
        active.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    installed.send(Some(child)).unwrap();
    right.poll(now).unwrap();
    assert_eq!(active.try_recv().unwrap().unwrap(), window);
    crate::fabric::turn(&mut actor);
    assert!(viewer.is_live());
    viewer.revoke();
    right.poll(now).unwrap();
    assert_eq!(right.receives[&ssrc].last_pli, None);
    let replacement = subscribe();
    crate::fabric::turn(&mut actor);
    right.poll(now).unwrap();
    assert_eq!(right.receives[&ssrc].last_pli, Some(now));
    for (delta, sequence, payload, sealed_len) in
        [(1, 0x18001, 1203, 1231), (2, 0x18002, 1204, 1232)]
    {
        let position = start | delta;
        let original = packet(sequence, payload).unwrap();
        assert_eq!(Window::protected_len(&original), Ok(sealed_len));
        assert!(sealed_len + 40 + 8 <= 1280);
        let prepared = left.prepare(now, sender, position, &original).unwrap();
        assert_eq!(prepared.wire_len(), sealed_len);
        let submitted = left.socket.counters().submitted_bytes;
        let received = right.socket.counters().received_bytes;
        assert!(
            matches!(submit_paced(&mut left, &mut now, prepared).await, Submission::Accepted { bytes } if bytes == sealed_len)
        );
        pulsebeam_runtime::time::timeout(Duration::from_secs(1), right.socket.readable())
            .await
            .unwrap()
            .unwrap();
        right.poll(now).unwrap();
        let mut frames = Vec::new();
        assert_eq!(rx.try_recv_batch(&mut frames, 2), 1);
        let frame = frames.pop().unwrap();
        assert_eq!(frame.tag, delivery_tag(address));
        if delta == 1 {
            assert_eq!(other.try_recv_batch(&mut frames, 2), 1);
            let copy = frames.pop().unwrap();
            assert_eq!(copy.tag, delivery_tag(sibling.destination));
            assert_eq!(copy.received_at, frame.received_at);
            assert!(frame.received_at.wall.is_some());
            let (ShardFrame::FabricWanImage(first), ShardFrame::FabricWanImage(second)) =
                (&frame.packet, &copy.packet)
            else {
                panic!("expected a single authenticated image on both destinations")
            };
            assert!(std::ptr::eq(first.image.payload(), second.image.payload()));
            assert_ne!(
                first.parent().unwrap().cutoff.id(),
                second.parent().unwrap().cutoff.id()
            );
            let full = (0..4096)
                .find_map(|_| {
                    other_tx
                        .try_send(copy.packet.clone(), LinkTime::from_nanos(u64::MAX))
                        .err()
                })
                .unwrap();
            assert_eq!(full.kind, pulsebeam_link::SendErrorKind::Full);
        } else {
            other_tx.cutoff().unwrap().fence();
            assert_eq!(other.try_recv_batch(&mut frames, 2), 0);
            assert!(other.drop_counts().stale > 0);
        }
        let expected = u64::try_from(sealed_len).unwrap();
        assert_eq!(left.socket.counters().submitted_bytes - submitted, expected);
        assert_eq!(right.socket.counters().received_bytes - received, expected);

        assert!(matches!(frame.packet, ShardFrame::FabricWanImage(image)
            if image.position == position
                && image.parent().is_some_and(|p| p.ingress == child.input.ingress && p.window == window && p.cutoff.id() == cutoff.id())
                && image.image.same_content(&original)
                && image.image.wan_received_bytes().is_some_and(|bytes| usize::from(bytes.get()) == sealed_len)));
    }
    assert!(activity.observed());
    let oversize = packet(0x18003, 1205).unwrap();
    assert_eq!(
        Window::protected_len(&oversize),
        Err(pulsebeam_core::fabric::WireError::Oversize)
    );
    assert!(left.prepare(now, sender, start + 3, &oversize).is_err());
    assert_eq!(
        right.socket.local_addr().ip(),
        std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
    );
    assert_eq!(wan::MAX_DATAGRAM_BYTES + 40 + 8, 1280);
    let position = start + 2;
    let repair_ssrc = NonZeroU32::new(0x0506_0710).unwrap();
    let repair_window = window.repair_window(position, repair_ssrc).unwrap();
    let repair = MediaRepairChild {
        parent: child,
        window: repair_window,
        position,
        expires,
    };
    let (_, tx) = control
        .bind_send(LinkDestination {
            port,
            tag: delivery_tag(address),
        })
        .unwrap();
    let repair_cutoff = tx.cutoff().unwrap();
    let (installed, receipt) = oneshot::channel();
    let (report, mut active) = oneshot::channel();
    right.install(
        now,
        ReceiveCommand::MediaRepair {
            install: Box::new(ChildInstall {
                child: repair,
                tx,
                receipt,
            }),
            report,
        },
    );
    right.poll(now).unwrap();
    assert!(matches!(
        active.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    let repair_spec = WindowSpec {
        start: repair_window.start(),
        ssrc: repair_ssrc,
        purpose: Purpose::Repair { position },
        ..spec
    };
    let repair_send = left
        .driver
        .stage(now.into_std(), left.binding(), repair_spec, repair_window)
        .unwrap();
    let original = packet(0x18002, 1188).unwrap();
    assert!(left.prepare(now, repair_send, position, &original).is_err());
    installed.send(Some(repair)).unwrap();
    right.poll(now).unwrap();
    assert_eq!(active.try_recv().unwrap().unwrap(), repair_window);
    left.driver
        .activate(
            now.into_std(),
            repair_send,
            repair_window,
            repair_spec,
            None,
        )
        .unwrap();
    assert!(
        left.prepare(
            now,
            repair_send,
            position - 1,
            &packet(0x18001, 1188).unwrap()
        )
        .is_err()
    );
    let prepared = left.prepare(now, repair_send, position, &original).unwrap();
    assert!(matches!(
        submit_paced(&mut left, &mut now, prepared).await,
        Submission::Accepted { bytes: 1216 }
    ));
    pulsebeam_runtime::time::timeout(Duration::from_secs(1), right.socket.readable())
        .await
        .unwrap()
        .unwrap();
    right.poll(now).unwrap();
    let mut frames = Vec::new();
    assert_eq!(rx.try_recv_batch(&mut frames, 2), 1);
    assert!(matches!(frames.pop().unwrap().packet,
        ShardFrame::FabricWanImage(image)
        if image.position == position
            && image.parent().is_some_and(|p| p.ingress == repair.ingress() && p.window == window && p.cutoff.id() == cutoff.id() && p.expires == repair.expires)
        && image.image.same_content(&original)));
    left.driver.retire(repair_send);
    repair_cutoff.fence();
    right.poll(now).unwrap();

    let next_start = start + pulsebeam_core::fabric::wan::WINDOW_SPAN;
    let next_ssrc = NonZeroU32::new(0x0506_0709).unwrap();
    let next_window = Window::new(Profile::H264, next_start, 0, next_ssrc, 0).unwrap();
    let next_child = LiveNetworkChild {
        destination: child.destination,
        input: crate::route::fabric::LiveInput {
            ingress: pulsebeam_link::FabricIngress {
                key: NodeRouteKey::from_bytes(next_ssrc.get().to_be_bytes()),
                ..child.input.ingress
            },
            window: next_window,
            ..child.input
        },
    };
    let (_, tx) = control
        .bind_send(LinkDestination {
            port,
            tag: delivery_tag(address),
        })
        .unwrap();
    let next_cutoff = tx.cutoff().unwrap();
    let (installed, receipt) = oneshot::channel();
    let (report, mut active) = oneshot::channel();
    right.install(
        now,
        ReceiveCommand::Live {
            publication: commands.import(owner.clone()),
            deadline: wan::LiveDeadline::new(expires.into_std()),
            timing: None,
            activity: None,
            rtx: None,
            target: LiveTarget::Local(vec![ChildInstall {
                child: next_child,
                tx,
                receipt,
            }]),
            report,
        },
    );
    let next_spec = WindowSpec {
        start: next_start,
        ssrc: next_ssrc,
        ..spec
    };
    let next = left
        .driver
        .stage(now.into_std(), left.binding(), next_spec, next_window)
        .unwrap();
    assert!(
        left.prepare(now, next, next_start, &packet(0x20000, 16).unwrap())
            .is_err()
    );
    installed.send(Some(next_child)).unwrap();
    right.poll(now).unwrap();
    assert_eq!(active.try_recv().unwrap().unwrap(), next_window);
    left.driver
        .activate(now.into_std(), next, next_window, next_spec, None)
        .unwrap();
    let positions = [
        (sender, window, next_start - 1, 0x1ffff),
        (next, next_window, next_start, 0x20000),
        (sender, window, next_start - 129, 0x1ff7f),
    ];
    for (route, _, position, sequence) in positions {
        let frame = left
            .prepare(now, route, position, &packet(sequence, 16).unwrap())
            .unwrap();
        assert!(matches!(
            submit_paced(&mut left, &mut now, frame).await,
            Submission::Accepted { .. }
        ));
    }
    let mut frames = Vec::new();
    pulsebeam_runtime::time::timeout(Duration::from_secs(1), async {
        while frames.len() < positions.len() {
            right.socket.readable().await.unwrap();
            right.poll(now).unwrap();
            rx.try_recv_batch(&mut frames, positions.len());
        }
    })
    .await
    .unwrap();
    for ((_, wanted, position, _), frame) in positions.into_iter().zip(frames) {
        assert!(matches!(frame.packet, ShardFrame::FabricWanImage(image)
            if image.parent().is_some_and(|p| p.window == wanted) && image.position == position));
    }
    assert!(replacement.request_refresh());
    right.poll(now).unwrap();
    assert_eq!(right.receives[&next_ssrc].last_pli, Some(now));
    let queued_old = left
        .prepare(now, sender, start + 4, &packet(0x18004, 16).unwrap())
        .unwrap();
    assert!(matches!(
        submit_paced(&mut left, &mut now, queued_old).await,
        Submission::Accepted { .. }
    ));
    pulsebeam_runtime::time::timeout(Duration::from_secs(1), right.socket.readable())
        .await
        .unwrap()
        .unwrap();
    right.poll(now).unwrap();
    cutoff.fence();
    assert_eq!(rx.try_recv_batch(&mut Vec::new(), 2), 0);
    assert!(next_cutoff.is_live());
    drop(right);
    assert!(!next_cutoff.is_live());
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn vp9_transit_at_full_budget_fences_queued_media_on_parent_replacement() {
    use pulsebeam_core::fabric::{Extension, ExtensionKind};
    let (mut left, mut right, mut control) = ready_pair().await.unwrap();
    let (mut onward, _terminal, mut output) = ready_pair().await.unwrap();
    let (outbound, commands, media) = command_channel(onward.id);
    onward.commands = Some(commands);
    onward.egress.inbox = Some(media);
    let (inbound, commands, _input_media) = command_channel(right.id);
    right.commands = Some(commands);
    let start = 0x18000;
    let dd = ExtensionKind::DependencyDescriptor;
    let address = NodeRouteAddress::new(RouteId::new(ShardId::new(0), 1), 1);
    let (port, mut rx) = control.create_port().unwrap();
    let mut fabric = crate::fabric::Control::new();
    let mut spawned = fabric.capture_publication_actor();
    let publication = ConnectionId::new().fixture_publication(TrackKind::Video, "wan");
    let emission = Emission::new(Profile::Vp9, &[dd]).unwrap();
    let owner =
        crate::fabric::Import::new(&fabric, publication, emission, NonZeroU64::MIN, None).unwrap();
    let mut actor =
        pulsebeam_runtime::rt::ManagedService::without_socket(spawned.try_recv().unwrap());
    let mut now = Instant::now();
    let expires = now + Duration::from_secs(2);
    let mut held: Option<crate::fabric::SharedPacket> = None;
    for generation in [1, 2] {
        let ssrc = NonZeroU32::new(0x0506_0708 + generation).unwrap();
        let window = Window::new(Profile::Vp9, start, 1, ssrc, dd.bit()).unwrap();
        let (_, tx) = control
            .bind_send(LinkDestination {
                port,
                tag: delivery_tag(address),
            })
            .unwrap();
        let parent = tx.cutoff().unwrap();
        let child = LiveNetworkChild {
            destination: address,
            input: crate::route::fabric::LiveInput {
                ingress: pulsebeam_link::FabricIngress {
                    association: right.id,
                    key: NodeRouteKey::from_bytes(ssrc.get().to_be_bytes()),
                    purpose: pulsebeam_link::FabricPurpose::Live,
                },
                publication,
                incarnation: NonZeroU64::MIN,
                sequence_anchor: start,
                emission,
                window,
            },
        };
        let (installed, receipt) = oneshot::channel();
        let (report, mut active) = oneshot::channel();
        right.install(
            now,
            ReceiveCommand::Live {
                publication: inbound.import(owner.clone()),
                deadline: wan::LiveDeadline::new(expires.into_std()),
                timing: None,
                activity: None,
                rtx: None,
                target: LiveTarget::Local(vec![ChildInstall { child, tx, receipt }]),
                report,
            },
        );
        installed.send(Some(child)).unwrap();
        right.poll(now).unwrap();
        assert_eq!(active.try_recv().unwrap().unwrap(), window);
        let spec = WindowSpec {
            authority: child.input.incarnation,
            direction: Direction::Send,
            start,
            ssrc,
            purpose: Purpose::Live,
            expires: expires.into_std(),
        };
        let sender = left
            .driver
            .stage(now.into_std(), left.binding(), spec, window)
            .unwrap();
        left.driver
            .activate(now.into_std(), sender, window, spec, None)
            .unwrap();
        let downstream =
            Window::new(Profile::Vp9, start, 1, ssrc.saturating_add(10), dd.bit()).unwrap();
        let cutoff = output.reserve_wan_binding(onward.id).unwrap();
        let mut pending = outbound
            .install_send(
                cutoff.clone(),
                downstream,
                SendAck {
                    rtx: Some(ssrc.saturating_add(20)),
                    ..downstream.into()
                },
                WindowSpec {
                    ssrc: downstream.ssrc(),
                    ..spec
                },
                SendPolicy::Fixed,
                Some(SendParent::transit(inbound.upstream(
                    child.input,
                    parent.clone(),
                    wan::LiveDeadline::new(expires.into_std()),
                ))),
            )
            .unwrap();
        onward.poll(now).unwrap();
        let std::task::Poll::Ready(Some(writer)) = pending.poll() else {
            panic!("transit writer not ready")
        };
        let (result, mut receipt) = oneshot::channel();
        owner.publisher().source().export(writer.clone(), result);
        crate::fabric::turn(&mut actor);
        assert!(receipt.try_recv().unwrap());
        let mut unrelated = owner.sample(cutoff.id());
        crate::fabric::turn(&mut actor);
        assert_eq!(unrelated.try_recv().unwrap(), None);
        let mut current = owner.sample(parent.id());
        crate::fabric::turn(&mut actor);
        assert_eq!(
            current.try_recv().unwrap(),
            Some(crate::route::fabric::target_demand::Projection::Whole)
        );
        if let Some(stale) = &held {
            assert!(!writer.accepts_live(now, stale.as_ref()));
        }
        let position = start + u64::from(generation);
        let packet = FabricPacket::new(
            Header {
                profile: Profile::Vp9,
                marker: true,
                sequence: u32::try_from(position).unwrap(),
                timestamp: generation * 9000,
            },
            &[Extension {
                kind: dd,
                value: &[0xc0, 0, 0],
            }],
            vec![1; 1194].into(),
        )
        .unwrap();
        assert_eq!(Window::protected_len(&packet), Ok(1230));
        let prepared = left.prepare(now, sender, position, &packet).unwrap();
        assert!(matches!(
            submit_paced(&mut left, &mut now, prepared).await,
            Submission::Accepted { bytes: 1230 }
        ));
        pulsebeam_runtime::time::timeout(Duration::from_secs(1), right.socket.readable())
            .await
            .unwrap()
            .unwrap();
        right.poll(now).unwrap();
        let mut frames = Vec::new();
        assert_eq!(rx.try_recv_batch(&mut frames, 2), 1);
        let ShardFrame::FabricWanImage(image) = frames.pop().unwrap().packet else {
            panic!("media expected")
        };
        assert_eq!(image.position, position);
        assert!(image.image.same_content(&packet));
        assert_eq!(
            image
                .image
                .wan_received_bytes()
                .map(std::num::NonZeroU16::get),
            Some(1230)
        );
        crate::fabric::turn(&mut actor);
        pulsebeam_runtime::time::timeout(Duration::from_secs(1), onward.egress.readable())
            .await
            .unwrap();

        // Hold the first copy at B's writer until its A-to-B ticket is revoked.
        let submitted = onward.socket.counters().submitted_bytes;
        if generation == 1 {
            parent.fence();
            held = Some(image);
            assert!(!writer.is_live());
            let mut retired = owner.sample(parent.id());
            crate::fabric::turn(&mut actor);
            assert_eq!(retired.try_recv().unwrap(), None);
        }
        onward.drain_media(now);
        let sent = onward.socket.counters().submitted_bytes - submitted;
        let route = ParentSend {
            cutoff,
            window: downstream,
        };
        let emitted = onward.egress.emitted(now, &route, position);
        if generation == 1 {
            assert_eq!(sent, 0);
            assert!(emitted.is_none());
        } else {
            assert_eq!(sent, 1230);
            assert!(
                emitted
                    .unwrap()
                    .packet
                    .as_ref()
                    .unwrap()
                    .same_content(&packet)
            );
        }
    }
}
