use std::num::NonZeroU64;

use pulsebeam_core::fabric::{FabricPacket, Header, Profile};
use pulsebeam_link::{LinkControl, NodeRouteKey};
use pulsebeam_runtime::{sync::oneshot, time::Duration};

use super::*;
use crate::{
    entity::{ConnectionId, TrackKind},
    fabric::Emission,
};

impl Commands {
    pub(crate) fn check_lease(&self) -> Result<oneshot::Receiver<bool>, pulsebeam_link::BindError> {
        let (check, receipt) = oneshot::channel();
        self.try_send(Command::CheckLease(check))?;
        Ok(receipt)
    }
}

async fn ready_pair() -> anyhow::Result<(WanHost, WanHost, LinkControl)> {
    ready_pair_with_bindings(2).await
}

async fn ready_pair_with_bindings(
    active_bindings: usize,
) -> anyhow::Result<(WanHost, WanHost, LinkControl)> {
    let origin = Instant::now();
    let mut control =
        LinkControl::new().map_err(|error| anyhow::anyhow!("create link controller: {error:?}"))?;
    let reserve_error = |error| anyhow::anyhow!("reserve network ID: {error:?}");
    let left_id = control.reserve_network_id().map_err(reserve_error)?;
    let right_id = control.reserve_network_id().map_err(reserve_error)?;
    let identity_error = |error| anyhow::anyhow!("generate WAN identity: {error:?}");
    let left_secret = wan::LocalIdentity::generate().map_err(identity_error)?;
    let right_secret = wan::LocalIdentity::generate().map_err(identity_error)?;
    let bind_error = |error| anyhow::anyhow!("bind WAN test socket: {error:?}");
    let loopback = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0));
    let left_socket = bind_socket(loopback)
        .await?
        .activate()
        .map_err(bind_error)?;
    let right_socket = bind_socket(loopback)
        .await?
        .activate()
        .map_err(bind_error)?;
    let left_addr = left_socket.local_addr();
    let right_addr = right_socket.local_addr();
    let host_error = |error| anyhow::anyhow!("WAN host setup: {error:?}");
    let build = |socket: UdpSocket, id, role, credential, expected_peer, endpoint| {
        assert_eq!(
            socket
                .nonfragmenting_max_datagram_bytes()
                .map(|cap| usize::from(cap.get())),
            Some(wan::MAX_DATAGRAM_BYTES)
        );
        assert!(!socket.local_addr().ip().is_unspecified());
        let (driver, lane) = wan::Driver::with_pinned_peer(
            pulsebeam_link::NetworkPeer {
                endpoint,
                role,
                credential,
                expected_peer,
            },
            id,
            NonZeroU64::MIN,
            wan::Limits {
                packet_budget: pulsebeam_core::fabric::canonical::Budget::MAX,
                active_bindings,
                epoch_bindings: 4.max(active_bindings * 2),
            },
            origin.into_std(),
            origin.into_std(),
        )
        .map_err(|error| host_error(Error::from(error)))?;
        Ok::<_, anyhow::Error>((WanHost::attach(socket, id, origin, driver), lane))
    };
    let left_pin = left_secret.fingerprint();
    let right_pin = right_secret.fingerprint();
    let (mut left, left_lane) = build(
        left_socket,
        left_id,
        wan::Role::Client,
        left_secret,
        right_pin,
        right_addr,
    )?;
    let (mut right, right_lane) = build(
        right_socket,
        right_id,
        wan::Role::Server,
        right_secret,
        left_pin,
        left_addr,
    )?;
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
async fn protected_send_receipts_charge_only_live_bindings_on_the_hop() {
    let (mut host, _remote, mut control) = ready_pair_with_bindings(4).await.unwrap();
    let (commands, inbox, media) = command_channel(
        host.id,
        host.driver.packet_budget(),
        crate::fabric::Control::new(),
    );
    host.commands = Some(inbox);
    host.egress.inbox = Some(media);
    let now = Instant::now();
    let expires = now + Duration::from_millis(500);
    let extension = expires + Duration::from_millis(500);
    let media_binding =
        |label| MediaBinding::new(Profile::H264, 0, NonZeroU32::new(label).unwrap(), 0).unwrap();
    let mut install = |host: &mut WanHost,
                       label,
                       rate,
                       at: Instant,
                       deadline: Instant,
                       repeat: Option<&WanTx>| {
        let media_binding = media_binding(label);
        let cutoff = repeat.map_or_else(
            || control.reserve_wan_binding(host.id).unwrap(),
            WanTx::cutoff,
        );
        let live = cutoff.is_live();
        let mut pending = commands
            .install_send(
                cutoff.clone(),
                media_binding,
                media_binding,
                BindingSpec {
                    authority: NonZeroU64::MIN,
                    direction: Direction::Send,
                    ssrc: media_binding.ssrc(),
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
        host.protection_funding(at, first_id, media_binding(101), extension, bytes)
    };
    assert!(
        host.protection_funding(now, second_id, media_binding(101), expires, udp)
            .is_none()
    );
    assert!(
        host.protection_funding(now, first_id, media_binding(101), now, udp)
            .is_none()
    );
    assert!(
        host.protection_funding(now, first_id, media_binding(101), expires, udp + 1)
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
        .protection_funding(now, second_id, media_binding(102), expires, udp)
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
        host.protection_funding(now, second_id, media_binding(102), expires, udp)
            .is_none()
    );
    assert!(install(&mut host, 104, 450_001, now, expires, None).is_none());
    assert!(install(&mut host, 105, 450_001, expires, extension, None).is_none());
    assert!(install(&mut host, 106, 450_000, expires, extension, None).is_some());
    assert!(
        host.protection_funding(
            extension,
            first_id,
            media_binding(101),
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
        "an expired binding label cannot be used to issue another burst"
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
async fn warm_receive_relays_authenticated_media_without_a_local_subscriber() {
    use pulsebeam_core::fabric::{Extension, ExtensionKind};

    for fenced in [false, true] {
        let (mut left, mut right, mut control) = ready_pair().await.unwrap();
        let (mut onward, mut terminal, mut onward_control) = ready_pair().await.unwrap();
        let (outbound, outbound_commands, outbound_media) = command_channel(
            onward.id,
            onward.driver.packet_budget(),
            crate::fabric::Control::new(),
        );
        onward.commands = Some(outbound_commands);
        onward.egress.inbox = Some(outbound_media);
        onward.egress.protected_egress_bps = NonZeroU64::new(1_000_000);
        let (terminal_commands, inbox, _terminal_media) = command_channel(
            terminal.id,
            terminal.driver.packet_budget(),
            crate::fabric::Control::new(),
        );
        terminal.commands = Some(inbox);
        let (commands, inbox, _media) = command_channel(
            right.id,
            right.driver.packet_budget(),
            crate::fabric::Control::new(),
        );
        right.commands = Some(inbox);
        let mut now = Instant::now();
        let expires = now + Duration::from_secs(2);
        let ssrc = NonZeroU32::new(0x0506_0708).unwrap();
        let start = (1 << 32) | 0x18000;
        let dd = ExtensionKind::DependencyDescriptor;
        let media_binding = MediaBinding::new(Profile::H264, 1, ssrc, dd.bit()).unwrap();
        let authority = NonZeroU64::MIN;
        let stage = |commands: &Commands,
                     control: &mut LinkControl,
                     media_binding: MediaBinding,
                     rtx| {
            let mut fabric = crate::fabric::Control::new();
            let mut spawned = fabric.capture_publication_actor();
            let publication = crate::entity::fixture_publication(
                ConnectionId::new(),
                TrackKind::Video,
                "protected",
            );
            let emission = Emission::new(Profile::H264, &[dd]).unwrap();
            let owner = crate::fabric::Import::new(&fabric, publication, emission, authority, None)
                .unwrap();
            let actor =
                pulsebeam_runtime::rt::ManagedService::without_socket(spawned.try_recv().unwrap());
            let input = LiveInput {
                ingress: pulsebeam_link::FabricIngress {
                    association: commands.peer(),
                    key: NodeRouteKey::from_bytes(media_binding.ssrc().get().to_be_bytes()),
                },
                publication,
                emission,
                incarnation: authority,
                media_binding,
                sequence_anchor: start,
            };
            let cutoff = control.reserve_wan_binding(commands.peer()).unwrap();
            let deadline = wan::LiveDeadline::new(expires.into_std());
            let activity = ReceiveActivity::new(true);
            let (report, receipt) = oneshot::channel();
            commands
                .try_send(ReceiveCommand {
                    publication: commands.import(owner.clone()),
                    deadline: deadline.clone(),
                    timing: None,
                    activity: Some(activity.clone()),
                    rtx,
                    input,
                    cutoff: cutoff.clone(),
                    report,
                })
                .unwrap();
            (
                receipt, activity, actor, owner, input, cutoff, deadline, fabric,
            )
        };
        let repair_ssrc = ssrc.saturating_add(3);
        let (mut active, warm, mut actor, owner, input, inbound, lease, fabric) =
            stage(&commands, &mut control, media_binding, Some(repair_ssrc));
        assert!(matches!(
            active.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        right.poll(now).unwrap();
        assert_eq!(active.try_recv().unwrap().unwrap(), media_binding);
        assert_eq!(warm.last_observed(), None);
        let (mut duplicate, _, _actor, _owner, _, rejected, _, _) =
            stage(&commands, &mut control, media_binding, None);
        right.poll(now).unwrap();
        assert!(duplicate.try_recv().unwrap().is_err());
        assert!(!rejected.is_live());
        assert!(inbound.is_live());

        let spec = BindingSpec {
            authority,
            direction: Direction::Send,
            ssrc,
            purpose: Purpose::Live,
            expires: expires.into_std(),
        };
        let downstream_label = ssrc.saturating_add(1);
        let alias = downstream_label.saturating_add(1);
        let downstream = MediaBinding::new(
            Profile::H264,
            media_binding.forms(),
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
                BindingSpec {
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
                crate::fabric::subscriber::Subscriber::new(viewer, input.publication),
            )
            .unwrap();
        let (result, mut installed) = oneshot::channel();
        owner.publisher().source().export(output.clone(), result);
        crate::fabric::turn(&mut actor);
        assert!(installed.try_recv().unwrap());

        let sender = left
            .driver
            .stage(now.into_std(), left.binding(), spec, media_binding, None)
            .unwrap();
        left.driver
            .activate(
                now.into_std(),
                sender,
                media_binding,
                spec,
                Some(repair_ssrc),
            )
            .unwrap();
        let position = start + 2;
        let packet = |bytes| {
            FabricPacket::new(
                Header {
                    profile: Profile::H264,
                    marker: true,
                    position: pulsebeam_core::fabric::canonical::Position::new(position).unwrap(),
                    timestamp: 9000,
                },
                &[Extension {
                    kind: dd,
                    value: &[0xc0, 0, 0],
                }],
                vec![0x65; bytes].into(),
            )
            .unwrap()
            .with_target_count(1)
            .unwrap()
        };
        assert!(!output.try_send(now, expires, position, packet(1187)));
        let packet = packet(1186);
        let protected_len = MediaBinding::protected_len(&packet).unwrap();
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
        let prepared = left.prepare(now, sender, &packet).unwrap();
        let Submission::Accepted {
            index: Some(upstream_index),
            ..
        } = submit_paced(&mut left, &mut now, prepared).await
        else {
            panic!("expected upstream primary")
        };
        pulsebeam_runtime::time::timeout(Duration::from_secs(1), right.socket.readable())
            .await
            .unwrap()
            .unwrap();
        right.poll(now).unwrap();
        assert!(warm.last_observed().is_some_and(|arrival| arrival >= now));
        crate::fabric::turn(&mut actor);
        assert!(viewing.is_live());
        assert!(playback.try_receive().is_none());
        drop(local);
        assert!(!viewing.is_live());
        assert!(output.is_live());
        let parent = ParentSend {
            cutoff: output.cutoff(),
            media_binding: downstream,
        };
        assert!(
            onward
                .egress
                .emitted_original(now, &parent, position)
                .is_none()
        );
        let primary = terminal.receives[&downstream_label].media_binding;
        let lost = pulsebeam_runtime::time::timeout(Duration::from_millis(500), async {
            // Drop B's actual primary before C can authenticate it.
            let lost = loop {
                let at = Instant::now();
                onward.poll(at).unwrap();
                if let Ok(batch) = terminal.socket.try_recv_batch()
                    && let Some(datagram) = batch.iter().find(|datagram| {
                        datagram.payload.len() == protected_len
                            && datagram.payload.get(8..12)
                                == Some(downstream_label.get().to_be_bytes().as_slice())
                    })
                {
                    break u16::from_be_bytes([datagram.payload[2], datagram.payload[3]]);
                }
                pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
            };
            let hop = u64::from(lost);
            assert!(!downstream_receive.observed());
            let other = ParentSend {
                cutoff: onward_control.reserve_wan_binding(onward.id).unwrap(),
                media_binding: downstream,
            };
            assert!(onward.egress.emitted(now, &other, hop).is_none());
            onward
                .egress
                .evict_payload(downstream_label, other.cutoff.id(), hop);
            let sent = onward.egress.emitted(now, &parent, hop).unwrap();
            assert!(sent.packet.same_content(&packet));
            assert!(onward.egress.emitted(sent.expires, &parent, hop).is_none());
            assert!(
                terminal
                    .driver
                    .send_nack(
                        Instant::now().into_std(),
                        primary,
                        (lost, 0),
                        &mut |destination, bytes| send(
                            &mut terminal.socket,
                            destination,
                            bytes,
                            false
                        )
                    )
                    .unwrap()
            );
            loop {
                let at = Instant::now();
                onward.poll(at).unwrap();
                terminal.poll(at).unwrap();
                if downstream_receive.observed() {
                    break lost;
                }
                pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();

        now = Instant::now();
        assert!(
            terminal.receives[&downstream_label]
                .repair
                .as_ref()
                .unwrap()
                .originals
                .is_empty(),
            "an RTX is not a primary observation"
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

        assert!(
            onward
                .egress
                .emitted(now, &parent, u64::from(lost))
                .is_none(),
            "the first RTX consumes the cached original"
        );
        assert!(
            onward
                .egress
                .emitted(now, &parent, position - (1 << 32))
                .is_none()
        );
        assert!(onward.egress.emitted(now, &parent, position - 1).is_none());

        // Duplicate misses include a neighbor that was never submitted.
        for _ in 0..2 {
            assert!(
                terminal
                    .driver
                    .send_nack(
                        now.into_std(),
                        primary,
                        (lost.wrapping_sub(1), 1),
                        &mut |destination, bytes| send(
                            &mut terminal.socket,
                            destination,
                            bytes,
                            false
                        )
                    )
                    .unwrap()
            );
            pulsebeam_runtime::time::timeout(Duration::from_secs(1), onward.socket.readable())
                .await
                .unwrap()
                .unwrap();
            onward.poll(now).unwrap();
        }
        assert!(right.commands.as_mut().unwrap().try_recv().is_err());
        let repair = right
            .receives
            .get_mut(&ssrc)
            .unwrap()
            .repair
            .as_mut()
            .unwrap();
        assert_eq!(repair.waiters.len(), 0);
        assert_eq!(repair.poll(now.into_std()), None);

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
        let turn = if fenced {
            output.cutoff().fence();
            let repair = right
                .receives
                .get_mut(&ssrc)
                .unwrap()
                .repair
                .as_mut()
                .unwrap();
            assert_eq!(repair.poll(later.into_std()), None);
            assert_eq!(repair.schedule.next_deadline(), None);
            assert!(!repair.waiters.authorized(later, upstream_index));
            later
        } else {
            now + Duration::from_millis(1)
        };
        right.poll(turn).unwrap();
        let arrival = turn + Duration::from_micros(10);
        right.deliver(
            wan::Received {
                route: right.receives[&ssrc].media_binding,
                expires: expires.into_std(),
                hop_position: upstream_index,
                repaired: true,
                packet: packet.clone(),
            },
            arrival,
            turn,
        );
        assert!(right.commands.as_mut().unwrap().try_recv().is_err());
        output.cutoff().fence();
        let repair = right
            .receives
            .get_mut(&ssrc)
            .unwrap()
            .repair
            .as_mut()
            .unwrap();
        assert_eq!(repair.waiters.len(), 0);
        assert_eq!(repair.schedule.next_deadline(), None);
        right.poll(later.max(arrival)).unwrap();
        assert_eq!(right.receives[&ssrc].last_pli, Some(now));
        inbound.fence();
        assert!(
            onward
                .egress
                .emitted_original(now, &parent, position)
                .is_none()
        );
        assert!(!output.is_live());
        right.poll(expires).unwrap();
        assert!(right.receives.is_empty());
    }
}

#[test]
fn only_primary_hop_gaps_schedule_recovery() {
    let now = Instant::now().into_std();
    let expires = now + Duration::from_secs(1);
    let mut repair = ReceiveRepair::new(NonZeroU32::MIN, Duration::ZERO);
    repair.observe(now, 800, 100, expires);
    repair.observe(now, 801, 102, expires);
    assert_eq!(repair.poll(now), None);
    assert!(!repair.recovered(801, 101));
    assert!(repair.recovered(900, 200));
    repair.observe(now, 803, 101, expires);
    assert_eq!(repair.poll(now), Some((802, 0)));
    assert!(repair.recovered(802, 103));
    assert_eq!(repair.poll(now + Duration::from_millis(61)), None);
    for hop in 804..1200 {
        repair.observe(now, hop, hop + 1000, expires);
    }
    assert_eq!(repair.originals.len(), NackSchedule::WINDOW);
    assert!(!repair.originals.contains_key(&800));
}

async fn submit_paced(
    host: &mut WanHost,
    now: &mut Instant,
    mut prepared: wan::Prepared,
) -> Submission {
    loop {
        match host.submit(*now, prepared, 0) {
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
async fn protected_boundary_datagrams_reach_only_activated_bindings() {
    let (mut left, mut right, mut control) = ready_pair().await.unwrap();
    let ssrc = NonZeroU32::new(0x0506_0708).unwrap();
    let start = (1 << 32) | 0x18000;
    let media_binding = MediaBinding::new(Profile::H264, 0, ssrc, 0).unwrap();

    let cutoff = control.reserve_wan_binding(right.id).unwrap();
    let input = crate::fabric::LiveInput {
        ingress: pulsebeam_link::FabricIngress {
            association: right.id,
            key: NodeRouteKey::from_bytes(ssrc.get().to_be_bytes()),
        },
        publication: crate::entity::fixture_publication(
            ConnectionId::from_bytes([7; 16]),
            TrackKind::Video,
            "wan",
        ),
        incarnation: NonZeroU64::MIN,
        sequence_anchor: 0,
        emission: Emission::new(Profile::H264, &[]).unwrap(),
        media_binding,
    };
    let mut now = Instant::now();
    let expires = now.checked_add(Duration::from_secs(2)).unwrap();

    let (report, mut active) = oneshot::channel();

    let activity = ReceiveActivity::default();
    let (commands, inbox, _media) = command_channel(
        right.id,
        right.driver.packet_budget(),
        crate::fabric::Control::new(),
    );
    right.commands = Some(inbox);
    let mut fabric = crate::fabric::Control::new();
    let mut spawned = fabric.capture_publication_actor();
    let owner = crate::fabric::Import::new(
        &fabric,
        input.publication,
        input.emission,
        input.incarnation,
        None,
    )
    .unwrap();
    let mut actor = spawned.try_recv().unwrap();
    let connection = ConnectionId::new();
    let (sink, _subscriber) = fabric.subscriber(connection, None).unwrap();
    let subscribe = || {
        fabric
            .try_install(
                &owner.publisher().source(),
                &sink,
                crate::fabric::subscriber::Subscriber::new(connection, input.publication),
            )
            .unwrap()
    };
    let viewer = subscribe();
    let install = ReceiveCommand {
        publication: commands.import(owner.clone()),
        deadline: wan::LiveDeadline::new(expires.into_std()),
        timing: None,
        activity: Some(activity.clone()),
        rtx: None,
        input,
        cutoff: cutoff.clone(),
        report,
    };
    let spec = BindingSpec {
        authority: input.incarnation,
        direction: Direction::Send,
        ssrc,
        purpose: Purpose::Live,
        expires: expires.into_std(),
    };
    let sender = left
        .driver
        .stage(now.into_std(), left.binding(), spec, media_binding, None)
        .unwrap();
    let packet = |sequence: u32, len| {
        FabricPacket::new(
            Header {
                profile: Profile::H264,
                marker: true,
                position: pulsebeam_core::fabric::canonical::Position::new(
                    (1 << 32) | u64::from(sequence),
                )
                .unwrap(),
                timestamp: 9000,
            },
            &[],
            vec![0x65; len].into(),
        )
    };
    assert!(
        left.prepare(now, sender, &packet(0x18000, 1187).unwrap())
            .is_err()
    );
    left.driver
        .activate(now.into_std(), sender, media_binding, spec, None)
        .unwrap();
    let early = left
        .prepare(now, sender, &packet(0x18000, 1187).unwrap())
        .unwrap();
    assert!(matches!(
        submit_paced(&mut left, &mut now, early).await,
        Submission::Accepted { bytes: 1227, .. }
    ));
    pulsebeam_runtime::time::timeout(Duration::from_secs(1), right.socket.readable())
        .await
        .unwrap()
        .unwrap();
    right.poll(now).unwrap();
    assert!(actor.try_import().is_none());
    assert!(!activity.observed());
    assert!(matches!(
        active.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    right.install(now, install);
    right.poll(now).unwrap();
    assert_eq!(active.try_recv().unwrap().unwrap(), media_binding);
    actor.apply_changes();
    assert!(viewer.is_live());
    viewer.revoke();
    right.poll(now).unwrap();
    assert_eq!(right.receives[&ssrc].last_pli, None);
    let replacement = subscribe();
    actor.apply_changes();
    right.poll(now).unwrap();
    assert_eq!(right.receives[&ssrc].last_pli, Some(now));
    for (delta, sequence, payload, sealed_len) in
        [(1, 0x18001, 1191, 1231), (2, 0x18002, 1192, 1232)]
    {
        let position = start | delta;
        let original = packet(sequence, payload).unwrap();
        assert_eq!(MediaBinding::protected_len(&original), Ok(sealed_len));
        assert!(sealed_len + 40 + 8 <= 1280);
        let prepared = left.prepare(now, sender, &original).unwrap();
        assert_eq!(prepared.wire_len(), sealed_len);
        let submitted = left.socket.counters().submitted_bytes;
        let received = right.socket.counters().received_bytes;
        assert!(
            matches!(submit_paced(&mut left, &mut now, prepared).await, Submission::Accepted { bytes, .. } if bytes == sealed_len)
        );
        pulsebeam_runtime::time::timeout(Duration::from_secs(1), right.socket.readable())
            .await
            .unwrap()
            .unwrap();
        right.poll(now).unwrap();
        let image = actor.try_import().unwrap();
        assert!(actor.try_import().is_none());
        assert!(cutoff.is_live());
        let expected = u64::try_from(sealed_len).unwrap();
        assert_eq!(left.socket.counters().submitted_bytes - submitted, expected);
        assert_eq!(right.socket.counters().received_bytes - received, expected);

        assert!(
            image.position == position
                && image.parent().is_some_and(|p| p.ingress == input.ingress
                    && p.media_binding == media_binding
                    && p.path.cutoff.id() == cutoff.id())
                && image.image.same_content(&original)
                && image
                    .image
                    .wan_received_bytes()
                    .is_some_and(|bytes| usize::from(bytes.get()) == sealed_len)
        );
    }
    assert!(activity.observed());
    let oversize = packet(0x18003, 1193).unwrap();
    assert_eq!(
        MediaBinding::protected_len(&oversize),
        Err(pulsebeam_core::fabric::WireError::Oversize)
    );
    assert!(left.prepare(now, sender, &oversize).is_err());
    assert_eq!(
        right.socket.local_addr().ip(),
        std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
    );
    assert_eq!(wan::MAX_DATAGRAM_BYTES + 40 + 8, 1280);
    // The only authenticated primary is the last segment of one GRO message.
    let original = packet(0x18003, 800).unwrap();
    let frame = left.prepare(now, sender, &original).unwrap();
    let stride = frame.wire_len();
    assert!(matches!(
        submit_paced(&mut left, &mut now, frame).await,
        Submission::Accepted { .. }
    ));
    right.socket.readable().await.unwrap();
    let mut burst = vec![0; stride * (pulsebeam_udp::MAX_GSO_SEGMENTS - 1)];
    let batch = right.socket.try_recv_batch().unwrap();
    let primary = batch.iter().find(|p| p.payload.len() == stride).unwrap();
    burst.extend_from_slice(primary.payload);
    let sent = left.socket.try_send_batch(&[pulsebeam_udp::SendDatagram {
        destination: right.socket.local_addr(),
        payload: &burst,
        gso_segment_size: NonZeroU16::new(u16::try_from(stride).unwrap()),
    }]);
    assert_eq!(sent.accepted, 1);
    right.socket.readable().await.unwrap();
    let before = right.socket.counters().received_datagrams;
    right.poll(now).unwrap();
    assert_eq!(
        right.socket.counters().received_datagrams - before,
        pulsebeam_udp::MAX_GSO_SEGMENTS as u64
    );
    assert!(actor.try_import().is_none());
    pulsebeam_runtime::time::timeout(Duration::ZERO, right.ready())
        .await
        .unwrap()
        .unwrap();
    right.poll(now).unwrap();
    let imported = actor.try_import().expect("lost GRO suffix");
    assert_eq!(imported.position, start + 3);
    assert!(imported.image.same_content(&original));
    assert!(actor.try_import().is_none());

    let next_start = (1u64 << 32) | 0x20000;
    let next_ssrc = NonZeroU32::new(0x0506_0709).unwrap();
    let next_binding = MediaBinding::new(Profile::H264, 0, next_ssrc, 0).unwrap();
    let next_input = crate::fabric::LiveInput {
        ingress: pulsebeam_link::FabricIngress {
            key: NodeRouteKey::from_bytes(next_ssrc.get().to_be_bytes()),
            ..input.ingress
        },
        media_binding: next_binding,
        ..input
    };
    let next_cutoff = control.reserve_wan_binding(right.id).unwrap();

    let (report, mut active) = oneshot::channel();
    right.install(
        now,
        ReceiveCommand {
            publication: commands.import(owner.clone()),
            deadline: wan::LiveDeadline::new(expires.into_std()),
            timing: None,
            activity: None,
            rtx: None,
            input: next_input,
            cutoff: next_cutoff.clone(),
            report,
        },
    );
    let next_spec = BindingSpec {
        ssrc: next_ssrc,
        ..spec
    };
    let next = left
        .driver
        .stage(
            now.into_std(),
            left.binding(),
            next_spec,
            next_binding,
            None,
        )
        .unwrap();
    assert!(
        left.prepare(now, next, &packet(0x20000, 16).unwrap())
            .is_err()
    );

    right.poll(now).unwrap();
    assert_eq!(active.try_recv().unwrap().unwrap(), next_binding);
    left.driver
        .activate(now.into_std(), next, next_binding, next_spec, None)
        .unwrap();
    let positions = [
        (sender, media_binding, next_start - 1, 0x1ffff),
        (next, next_binding, next_start, 0x20000),
        (sender, media_binding, next_start - 129, 0x1ff7f),
    ];
    for (route, _, _, sequence) in positions {
        let frame = left
            .prepare(now, route, &packet(sequence, 16).unwrap())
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
            frames.extend(std::iter::from_fn(|| actor.try_import()));
        }
    })
    .await
    .unwrap();
    for ((_, wanted, position, _), frame) in positions.into_iter().zip(frames) {
        assert_eq!(frame.parent().unwrap().media_binding, wanted);
        assert_eq!(frame.position, position);
    }
    // Overlap alone cannot redirect feedback away from a live parent.
    assert_eq!(right.receives[&next_ssrc].last_pli, None);
    let queued_old = left
        .prepare(now, sender, &packet(0x18004, 16).unwrap())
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
    let held = actor.try_import().unwrap();
    assert!(held.live(held.arrival));
    cutoff.fence();
    assert!(!held.live(held.arrival));
    assert!(next_cutoff.is_live());
    let frame = left
        .prepare(now, next, &packet(0x20001, 16).unwrap())
        .unwrap();
    assert!(matches!(
        submit_paced(&mut left, &mut now, frame).await,
        Submission::Accepted { .. }
    ));
    pulsebeam_runtime::time::timeout(Duration::from_secs(1), right.socket.readable())
        .await
        .unwrap()
        .unwrap();
    right.poll(now).unwrap();
    assert_eq!(actor.try_import().unwrap().position, next_start + 1);
    assert!(replacement.request_refresh());
    right.poll(now).unwrap();
    assert_eq!(right.receives[&next_ssrc].last_pli, Some(now));
    drop(right);
    assert!(!next_cutoff.is_live());
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn av1_transit_at_full_budget_fences_queued_media_on_parent_replacement() {
    use pulsebeam_core::fabric::{Extension, ExtensionKind};
    let (mut left, mut right, mut control) = ready_pair_with_bindings(4).await.unwrap();
    // The last two generations overlap, each with a primary and RTX SSRC.
    let (mut onward, _terminal, mut output) = ready_pair_with_bindings(4).await.unwrap();
    let (outbound, commands, media) = command_channel(
        onward.id,
        onward.driver.packet_budget(),
        crate::fabric::Control::new(),
    );
    onward.commands = Some(commands);
    onward.egress.inbox = Some(media);
    let (inbound, commands, _input_media) = command_channel(
        right.id,
        right.driver.packet_budget(),
        crate::fabric::Control::new(),
    );
    right.commands = Some(commands);
    let start = 0x18000;
    let dd = ExtensionKind::DependencyDescriptor;

    let mut fabric = crate::fabric::Control::new();
    let mut spawned = fabric.capture_publication_actor();
    let publication =
        crate::entity::fixture_publication(ConnectionId::new(), TrackKind::Video, "wan");
    let emission = Emission::new(Profile::Av1, &[dd])
        .unwrap()
        .with_required_av1_dd()
        .unwrap();
    let owner =
        crate::fabric::Import::new(&fabric, publication, emission, NonZeroU64::MIN, None).unwrap();
    let mut actor =
        pulsebeam_runtime::rt::ManagedService::without_socket(spawned.try_recv().unwrap());
    let mut now = Instant::now();
    let expires = now + Duration::from_secs(2);
    let connection = ConnectionId::new();
    let (sink, mut viewer) = fabric.subscriber(connection, None).unwrap();
    let _viewer = fabric
        .try_install(
            &owner.publisher().source(),
            &sink,
            crate::fabric::subscriber::Subscriber::new(connection, publication),
        )
        .unwrap();
    let mut held: Option<crate::fabric::SharedPacket> = None;
    for generation in 0..=3 {
        use crate::fabric::target_demand::{Projection, Update, VersionedUpdate};
        use pulsebeam_core::dd::evidence::{DecodeTarget, TargetSet};
        let ssrc = NonZeroU32::new(0x0506_0708 + generation).unwrap();
        let media_binding = MediaBinding::new(Profile::Av1, 1, ssrc, dd.bit()).unwrap();
        let parent = control.reserve_wan_binding(right.id).unwrap();
        let input = crate::fabric::LiveInput {
            ingress: pulsebeam_link::FabricIngress {
                association: right.id,
                key: NodeRouteKey::from_bytes(ssrc.get().to_be_bytes()),
            },
            publication,
            incarnation: NonZeroU64::MIN,
            sequence_anchor: start,
            emission,
            media_binding,
        };

        let (report, mut active) = oneshot::channel();
        right.install(
            now,
            ReceiveCommand {
                publication: inbound.import(owner.clone()),
                deadline: wan::LiveDeadline::new(expires.into_std()),
                timing: None,
                activity: None,
                rtx: None,
                input,
                cutoff: parent.clone(),
                report,
            },
        );

        right.poll(now).unwrap();
        assert_eq!(active.try_recv().unwrap().unwrap(), media_binding);
        let spec = BindingSpec {
            authority: input.incarnation,
            direction: Direction::Send,
            ssrc,
            purpose: Purpose::Live,
            expires: expires.into_std(),
        };
        let sender = left
            .driver
            .stage(now.into_std(), left.binding(), spec, media_binding, None)
            .unwrap();
        left.driver
            .activate(now.into_std(), sender, media_binding, spec, None)
            .unwrap();
        let downstream =
            MediaBinding::new(Profile::Av1, 1, ssrc.saturating_add(10), dd.bit()).unwrap();
        let cutoff = output.reserve_wan_binding(onward.id).unwrap();
        let mut pending = outbound
            .install_send(
                cutoff.clone(),
                downstream,
                SendAck {
                    rtx: Some(ssrc.saturating_add(20)),
                    ..downstream.into()
                },
                BindingSpec {
                    ssrc: downstream.ssrc(),
                    ..spec
                },
                SendPolicy::Fixed,
                Some(SendParent::transit(inbound.upstream(
                    input,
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
            Some(crate::fabric::target_demand::Projection::Whole)
        );
        if let Some(stale) = &held {
            assert!(!writer.accepts_live(now, stale.as_ref()));
        }
        // Target 2 is required in the RFC example. Neither the new relay nor
        // the rerouted relay has received this fragment's template.
        assert!(writer.update_demand(VersionedUpdate {
            generation: NonZeroU64::MIN,
            update: Update::Lease {
                projection: Projection::from_targets(TargetSet::single(
                    DecodeTarget::new(2).unwrap()
                )),
                expires: now + crate::fabric::target_demand::MAX_LEASE,
            },
        }));
        crate::fabric::turn(&mut actor);
        let position = start + u64::from(generation);
        let packet = FabricPacket::new(
            Header {
                profile: Profile::Av1,
                marker: false,
                position: pulsebeam_core::fabric::canonical::Position::new(position).unwrap(),
                timestamp: generation * 9000,
            },
            &[Extension {
                kind: dd,
                value: &[0, 0, 42, 0x22, 0x60],
            }],
            vec![1; 1182].into(),
        )
        .unwrap()
        .with_target_count(3)
        .unwrap();
        assert_eq!(MediaBinding::protected_len(&packet), Ok(1230));
        let prepared = left.prepare(now, sender, &packet).unwrap();
        assert!(matches!(
            submit_paced(&mut left, &mut now, prepared).await,
            Submission::Accepted { bytes: 1230, .. }
        ));
        pulsebeam_runtime::time::timeout(Duration::from_secs(1), right.socket.readable())
            .await
            .unwrap()
            .unwrap();
        right.poll(now).unwrap();
        crate::fabric::turn(&mut actor);
        let image = viewer.try_receive().unwrap().packet;
        assert_eq!(image.position, position);
        assert!(image.image.same_content(&packet));
        assert_eq!(
            image
                .image
                .wan_received_bytes()
                .map(std::num::NonZeroU16::get),
            Some(1230)
        );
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
        } else if generation == 3 {
            assert!(writer.update_demand(VersionedUpdate {
                generation: NonZeroU64::new(2).unwrap(),
                update: Update::Withdraw,
            }));
            crate::fabric::turn(&mut actor);
            assert!(writer.is_live());
            assert_eq!(writer.request(now), None);
        }
        onward.drain_media(now);
        let sent = onward.socket.counters().submitted_bytes - submitted;
        let route = ParentSend {
            cutoff,
            media_binding: downstream,
        };
        let emitted = onward.egress.emitted_original(now, &route, position);
        if generation == 1 || generation == 3 {
            assert_eq!(sent, 0);
            assert!(emitted.is_none());
        } else {
            assert_eq!(sent, 1230);
            assert!(emitted.unwrap().packet.same_content(&packet));
            if generation == 0 {
                parent.fence();
            }
        }
    }
}
