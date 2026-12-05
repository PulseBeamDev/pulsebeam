use pulsebeam_core::fabric::{ExtensionKind, FabricPacket, Header, Profile};

use super::*;
use crate::link::WanDelivery;
use crate::{
    control::{NegotiatedResources, controller::SignalingProtocol},
    entity::{ConnectionId, ParticipantId, ProjectRoomKey, RoomId, TrackKind},
    fabric_node::fabric_owner::{membership::ReceiverUpdate, worker_media::WorkerMediaInstall},
    route::RoutePartition,
    route::{TransportRoute, publication::PublicationSource},
};

#[test]
fn local_publication_acceptance_binds_the_exact_feedback_owner() {
    let mut sim = turmoil::Builder::new().build();
    sim.client("feedback", async {
        check_local_publication_feedback_owner().await;
        Ok(())
    });
    sim.run().unwrap();
}

async fn check_local_publication_feedback_owner() {
    use crate::fabric_node::fabric_owner::membership::ReceiverChange;
    use crate::fabric_node::fabric_owner::revision::revision_channel;
    use crate::fabric_node::{
        fabric_owner::{self, LocalFeedback},
        feedback::{FeedbackOriginId, FeedbackTarget},
        routing_port::SHARD_RECEIVER_UPDATE_BUDGET,
    };
    use crate::participant::{ParticipantEffect, reverse::ReversePacket};
    use pulsebeam_runtime::{
        rt::{DataExecutor, ExecutionConfig},
        sync::{CancellationToken, oneshot},
        time::{Duration, sleep, timeout},
    };

    let shard = RoutePartition::new(0);
    let executor = DataExecutor::new(
        ExecutionConfig::on_current_runtime(NonZeroUsize::new(2).unwrap(), NonZeroUsize::MIN),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let (mut writer, rx) = revision_channel(shard);
    let mut core = RoutingFixture::new(
        shard,
        8,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, Instant::now()),
        rx,
    );
    let clock = crate::clock::reference::ShardClock::fixture(
        Instant::now(),
        pulsebeam_clock::time::GlobalInstant::from_nanos(1_700_000_000_000_000),
    );
    let (_clock_tx, clock_rx) = pulsebeam_runtime::sync::watch::channel(clock.snapshot().clone());
    let (_admissions, residence, monitor) =
        crate::participant::lifetimes::channel(executor.runnable_registrar(), 0, None, clock_rx);
    let _lifetime = pulsebeam_runtime::task::spawn(monitor.run(CancellationToken::new()));
    core.enable_registered_rtc(residence);
    let (replacement, _, _) = participant(&mut core.execution, 2, "replacement");
    let publisher = ConnectionId::new();
    let transport = NodeTransportAddress::new(TransportRoute::new(shard, 1), 1);
    let mut peer = str0m::RtcConfig::new().build(std::time::Instant::now());
    let mut changes = peer.sdp_api();
    changes.add_media(
        str0m::media::MediaKind::Video,
        str0m::media::Direction::SendOnly,
        None,
        None,
        None,
    );
    let offer = changes.apply().unwrap().0.to_sdp_string();
    let (rtc, _, mut resources) =
        crate::control::Negotiator::new(vec![pulsebeam_rtc::LocalCandidate::Udp(
            "127.0.0.1:6000".parse().unwrap(),
        )])
        .create_answer(
            offer,
            crate::control::ufrag::test_credentials(),
            net::ReceiveTime::now(),
            None,
        )
        .unwrap();
    resources
        .name_whip_tracks(&rtc.session, &Default::default())
        .unwrap();
    let mid = resources.media_sections()[0].mid;
    let config = ConnectionConfig {
        residence: None,
        participant_id: ParticipantId::new("publisher").unwrap(),
        scope: ProjectRoomKey::fixture(RoomId::new("feedback").unwrap()).into(),
        connection_id: publisher,
        profile: SignalingProtocol::Whip,
        authorization_expiry: None,
        rtc,
        resources,
    };
    let who = core
        .execution
        .registry
        .reserve_rtc(&config, transport)
        .unwrap();
    let owner = who.handle;
    let path = core.execution.registered_rtc_path.as_deref_mut().unwrap();
    let mut publication = None;
    let (link, start, authority) = path
        .residence
        .register_fixture(
            who,
            transport,
            crate::socket_ingress::SocketAddress::prepare(NonZeroUsize::MIN).unwrap(),
            |_| {
                let mut connection = crate::participant::Connection::new(config, transport, 1);
                publication = connection.activate_sdp_sender_fixture(mid);
                let authority = connection.acquire_rtc_authority()?;
                Some((connection, authority))
            },
        )
        .unwrap();
    let resident = link.resident_id;
    let (mut join, started) = start.confirm().await;
    started.unwrap();
    path.owners.insert(
        owner,
        RegisteredRtc::new(who, transport, link, authority, None),
    );
    let publication = publication.unwrap();
    let effect = ParticipantEffect::TrackPublished {
        publication_id: publication,
    };

    assert!(
        !core
            .execution
            .apply_participant_effect(publisher, effect.clone())
    );
    assert!(core.execution.runtime.track_handle(publication).is_none());

    writer.stage_local_publication_install(
        2,
        PublicationSource {
            publication,
            publisher,
        },
    );
    let source = PublicationSource {
        publication,
        publisher,
    };
    let id = FeedbackOriginId {
        source,
        shard,
        serial: 1,
    };
    let target = FeedbackTarget::new(id);
    writer.stage_receiver_updates(
        2,
        (0..=SHARD_RECEIVER_UPDATE_BUDGET)
            .map(|_| ReceiverUpdate {
                source,
                receiver_changes: vec![ReceiverChange::Withdraw(replacement)],
                remote_demand_change: None,
            })
            .collect(),
    );
    let (fabric, mut fabric_resident) = fabric_owner::channel();
    let mut wrong = Vec::new();
    for (destination, id) in [
        (
            shard,
            FeedbackOriginId {
                source: PublicationSource {
                    publisher: replacement,
                    ..source
                },
                ..id
            },
        ),
        (
            shard,
            FeedbackOriginId {
                shard: RoutePartition::new(1),
                ..id
            },
        ),
        (RoutePartition::new(1), id),
    ] {
        let (applied, receipt) = oneshot::channel();
        assert!(
            fabric
                .send_feedback(
                    destination,
                    writer.staged_through(),
                    LocalFeedback::Install {
                        target: FeedbackTarget::new(id),
                        applied,
                    }
                )
                .await
        );
        wrong.push(receipt);
    }
    let (applied, mut installed) = oneshot::channel();
    assert!(
        fabric
            .send_feedback(
                shard,
                writer.staged_through(),
                LocalFeedback::Install {
                    target: target.clone(),
                    applied,
                }
            )
            .await
    );
    fabric_resident.drain(&mut core);
    assert!(matches!(
        wrong[0].try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    writer.publish().unwrap();
    assert_eq!(core.apply_updates(1), 0);
    fabric_resident.drain(&mut core);
    assert!(matches!(
        wrong[0].try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(core.apply_updates(1), 1);
    fabric_resident.drain(&mut core);
    let track = core.execution.runtime.track_handle(publication).unwrap();
    for mut receipt in wrong {
        assert!(matches!(
            receipt.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }
    assert!(matches!(
        installed.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    let sender = timeout(Duration::from_secs(1), installed)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sender.track(), track);
    assert_eq!(sender.target().id(), target.id());
    assert!(!core.execution.apply_participant_effect(replacement, effect));
    assert!(!core.execution.apply_participant_effect(
        replacement,
        ParticipantEffect::TrackUnpublished {
            publication_id: publication
        },
    ));
    assert_eq!(core.execution.runtime.source_origin(track), Some(owner));
    let packet = ReversePacket::keyframe(None, crate::media::KeyframeRequestKind::Pli);
    let fill = || (0..1024).take_while(|_| sender.try_send(packet)).count();
    let wait_for_capacity = || async {
        timeout(Duration::from_secs(1), async {
            while !sender.try_send(packet) {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
    };
    assert!((1..1024).contains(&fill()));
    // No shard poll delivers the queued traffic, either before or after the move.
    wait_for_capacity().await;
    executor
        .migration_handle()
        .unwrap()
        .move_service(resident, 1)
        .await
        .unwrap();
    assert!(fill() < 1024);
    wait_for_capacity().await;

    writer.stage_local_publication_end(
        3,
        PublicationSource {
            publication,
            publisher: replacement,
        },
    );
    writer.publish().unwrap();
    assert_eq!(core.apply_updates(1), 1);
    assert_eq!(
        core.execution.runtime.track_handle(publication),
        Some(track)
    );

    assert!(
        core.execution
            .registry
            .remove(publisher, transport)
            .is_some()
    );
    writer.stage_local_publication_end(
        4,
        PublicationSource {
            publication,
            publisher,
        },
    );
    writer.publish().unwrap();
    assert_eq!(core.apply_updates(1), 1);
    assert!(core.execution.runtime.track_handle(publication).is_none());
    assert!(!sender.try_send(packet));
    core.execution.registered_rtc_path.as_ref().unwrap().owners[owner]
        .link
        .stop();
    join.wait().await.unwrap();
}

#[test]
fn candidate_signaling_cannot_create_or_reopen_a_mirror() {
    use crate::fabric_node::fabric_owner::revision::revision_channel;
    use crate::fabric_node::updates::RevisionApplication;
    use crate::participant::ParticipantEffect;
    use crate::route::publication::{PublicationHolder, PublicationResidence};

    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let shard = RoutePartition::new(0);
    let mut execution = RoutingState::new(
        shard,
        8,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, Instant::now()),
    );
    let viewer = ConnectionId::new();
    let sibling = ConnectionId::new();
    let delayed = ConnectionId::new();
    let publisher = ConnectionId::new();
    let publication = publisher.fixture_publication(TrackKind::Audio, "candidate");
    let track = crate::control::native::fixture::audio_track(crate::track::TrackMeta {
        room: ProjectRoomKey::fixture(RoomId::new("fabric-candidate").unwrap()),
        id: publication,
        origin: ParticipantId::new("remote").unwrap(),
        connection_id: publisher,
        track_id: None,
    });
    let effect = ParticipantEffect::TrackCandidateAdded {
        track: Box::new(track),
    };
    let (mut writer, rx) = revision_channel(shard);
    let mut updates = RevisionApplication::new(shard, rx);
    let holder = PublicationHolder {
        shard,
        publication,
        publisher,
    };
    let residence = PublicationResidence::new(holder, 3);

    writer.stage_participant_effect(1, viewer, effect.clone());
    writer.stage_participant_effect(1, sibling, effect.clone());
    writer.publish().unwrap();
    assert_eq!(updates.apply(&mut execution, 1), 1);
    assert!(execution.runtime.track_handle(publication).is_none());

    writer.stage_participant_effect(
        2,
        viewer,
        ParticipantEffect::TrackCandidateRemoved {
            publication_id: publication,
            reason: crate::participant::effect::TrackRemoval::Withdrawn,
        },
    );
    writer.publish().unwrap();
    assert_eq!(updates.apply(&mut execution, 1), 1);
    participant_for_connection(&mut execution, 1, "viewer", viewer);
    execution.retry_participant_effects();
    assert!(execution.runtime.track_handle(publication).is_none());

    participant_for_connection(&mut execution, 2, "sibling", sibling);
    execution.retry_participant_effects();
    assert!(execution.runtime.track_handle(publication).is_none());

    writer.stage_publication_mirror(3, holder);
    writer.stage_participant_effect(3, delayed, effect.clone());
    writer.publish().unwrap();
    assert_eq!(updates.apply(&mut execution, 1), 1);
    assert!(execution.runtime.track_handle(publication).is_some());

    writer.stage_publication_cutoff(4, residence.clone());
    writer.publish().unwrap();
    assert_eq!(updates.apply(&mut execution, 1), 1);
    assert!(residence.is_drained());
    participant_for_connection(&mut execution, 3, "delayed", delayed);
    execution.retry_participant_effects();
    assert!(execution.runtime.track_handle(publication).is_none());

    writer.stage_participant_effect(5, delayed, effect);
    writer.publish().unwrap();
    assert_eq!(updates.apply(&mut execution, 1), 1);
    assert!(execution.runtime.track_handle(publication).is_none());

    writer.stage_publication_mirror(6, holder);
    writer.publish().unwrap();
    assert_eq!(updates.apply(&mut execution, 1), 1);
    let track = execution.runtime.track_handle(publication).unwrap();
    assert!(execution.runtime.source_origin(track).is_none());
    assert!(execution.runtime.receivers(track).is_empty());
}

#[test]
fn wan_child_receipt_requires_membership_or_transit_and_exact_window() {
    use crate::fabric_node::fabric_owner::revision::revision_channel;
    use crate::link::routing::{LiveNetworkChild, NetworkDataExpectation};
    use crate::route::LinkRouteAttempt;
    use crate::route::LinkRouteSpec;
    use pulsebeam_fabric::wan::NetworkPacket;
    use pulsebeam_link::{FabricIngress, LinkControl, LinkTime, NodeRouteKey};

    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let shard = RoutePartition::new(0);
    let now = Instant::now();
    let (mut writer, rx) = revision_channel(shard);
    let mut core = RoutingFixture::new(
        shard,
        8,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
        rx,
    );
    let _link = core.set_fixture_wan_receive();
    let (owner, mut owner_requests) = crate::fabric_node::fabric_owner::channel();
    let prepare = |after, child, lifetime| {
        let (result, receipt) = pulsebeam_runtime::sync::oneshot::channel();
        owner.prepare_live_child(after, child, lifetime, result);
        receipt
    };
    let (receiver, _, member) = participant(&mut core.execution, 1, "receiver");
    let publication = receiver.fixture_publication(TrackKind::Audio, "fabric-network");
    core.execution.runtime.install_track(publication, None);
    let target = LinkRouteSpec {
        attempt: LinkRouteAttempt { shard, serial: 1 },
        publication,
    };
    let mut route = writer.stage_link_route_install(1, target);
    writer.publish().unwrap();
    assert_eq!(core.apply_updates(1), 1);
    let installed = route.try_recv().unwrap();
    assert_eq!(installed.target, target);
    let destination = installed.address;
    let mut link = LinkControl::<WanDelivery>::new(|| LinkTime::from_nanos(0)).unwrap();
    let association = link.reserve_network_id().unwrap();
    let binding = link.reserve_wan_send(association).unwrap();
    let adjacent = link.reserve_wan_send(association).unwrap();
    let lifetime = || binding.clone();
    let window = pulsebeam_core::fabric::wan::Window::new(
        Profile::Opus,
        1 << 32,
        0,
        std::num::NonZeroU32::new(0x0100_0000).unwrap(),
        0,
    )
    .unwrap();
    let child = LiveNetworkChild {
        ingress: FabricIngress {
            association,
            key: NodeRouteKey::from_bytes(window.ssrc().get().to_be_bytes()),
            purpose: pulsebeam_link::FabricPurpose::Live,
        },
        destination,
        publication,
        incarnation: std::num::NonZeroU64::MIN,
        major: pulsebeam_core::fabric::MAJOR,
        revision: 0,
        sequence_anchor: 0,
        emission: Emission::new(Profile::Opus, &[]).unwrap(),
        window: Some(window),
    };
    let mut without_receiver = prepare(writer.published_through(), child, lifetime());
    owner_requests.drain(&mut core);
    assert_eq!(without_receiver.try_recv(), Ok(None));

    writer.stage_receiver_updates(
        3,
        vec![ReceiverUpdate::install(
            core.execution.runtime.fixture_source(publication),
            [receiver],
        )],
    );
    assert_eq!(writer.publish(), Some(3));
    let after = writer.published_through();
    let mut installed = prepare(after, child, lifetime());
    let repair_ingress = FabricIngress {
        purpose: pulsebeam_link::FabricPurpose::RepairOnly,
        ..child.ingress
    };
    let mut wrong_purpose = prepare(
        after,
        LiveNetworkChild {
            ingress: repair_ingress,
            ..child
        },
        lifetime(),
    );
    let mut conflicting = prepare(
        after,
        LiveNetworkChild {
            incarnation: std::num::NonZeroU64::new(2).unwrap(),
            ..child
        },
        lifetime(),
    );
    let mut wrong_media = owner
        .try_data_expectation(
            after,
            NetworkDataExpectation {
                parent: child,
                unit: pulsebeam_fabric::media::expectation::DataExpectation {
                    unit_seq: 1,
                    fragment_count: 1,
                },
                expires: now + std::time::Duration::from_secs(1),
            },
        )
        .unwrap();
    owner_requests.drain(&mut core);
    assert!(installed.try_recv().is_err());
    assert_eq!(
        wrong_media.try_recv(),
        Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Empty)
    );
    assert_eq!(core.apply_updates(1), 1);
    owner_requests.drain(&mut core);
    assert_eq!(installed.try_recv(), Ok(Some(child)));
    assert_eq!(wrong_purpose.try_recv(), Ok(None));
    assert_eq!(conflicting.try_recv(), Ok(None));
    assert_eq!(wrong_media.try_recv(), Ok(false));
    let mut payload = vec![0x65; 1188];
    payload[1187] = 0xa5;
    let packet = FabricPacket::new(
        Header {
            profile: Profile::Opus,
            marker: false,
            sequence: 0x7fff,
            timestamp: 0,
        },
        &[],
        payload.into_boxed_slice(),
    )
    .unwrap();
    let source = core
        .execution
        .runtime
        .network_fabric_source(destination)
        .unwrap();
    let branch = core
        .execution
        .runtime
        .remote_fabric_branch(source, member)
        .unwrap();
    let position = (1 << 32) | 0x7fff;
    let mut wire = [0; 1200];
    assert_eq!(window.write(position, &packet, &mut wire), Ok(wire.len()));
    let (decoded, ingress_packet) = window.decode(&wire).unwrap();
    assert_eq!(decoded, position);
    let ingress_packet = ingress_packet.into_owned();
    let image = || NetworkPacket {
        window,
        position: decoded,
        omitted: None,
        capture: None,
        packet: ingress_packet.clone(),
    };
    let wrong = NetworkPacket {
        window,
        position: 1,
        omitted: None,
        capture: None,
        ..image()
    };
    assert_eq!(
        core.execution
            .runtime
            .offer_live_network(destination, child.ingress, now, now, wrong),
        Err(pulsebeam_fabric::media::fanout::Rejection::Binding)
    );
    assert!(
        core.execution
            .runtime
            .offer_live_network(destination, child.ingress, now, now, image())
            .is_ok()
    );
    assert_eq!(
        core.execution
            .admit_fabric(branch, member, now, |_, sequence, view, _| {
                assert_eq!(sequence, position);
                assert_eq!(view.header(), packet.header());
                assert!(view.same_content(&packet.arrival_view(7).unwrap()));
                assert_eq!(view.remaining_hops(), packet.remaining_hops() - 1);
                Ok::<_, ()>(())
            }),
        Ok(Some(()))
    );
    assert_eq!(
        core.execution.runtime.fabric_sequence_anchor(source, now),
        Some(crate::route::publication::PublisherPosition {
            sequence: position,
            timing: None,
            ladder: None,
        })
    );
    assert_eq!(
        core.execution
            .runtime
            .offer_live_network(destination, repair_ingress, now, now, image()),
        Err(pulsebeam_fabric::media::fanout::Rejection::Binding)
    );
    let next_ssrc = std::num::NonZeroU32::new(0x0200_0000).unwrap();
    let next_start = window.start() + pulsebeam_core::fabric::wan::WINDOW_SPAN;
    let next_window =
        pulsebeam_core::fabric::wan::Window::new(Profile::Opus, next_start, 0, next_ssrc, 0)
            .unwrap();
    let next = LiveNetworkChild {
        ingress: FabricIngress {
            key: NodeRouteKey::from_bytes(next_ssrc.get().to_be_bytes()),
            ..child.ingress
        },
        window: Some(next_window),
        ..child
    };
    let next_image = |position, sequence| NetworkPacket {
        window: next_window,
        position,
        omitted: None,
        capture: None,
        packet: FabricPacket::new(
            Header {
                sequence,
                ..packet.header()
            },
            &[],
            Box::<[u8]>::from([2]),
        )
        .unwrap(),
    };
    let mut receipt = prepare(writer.published_through(), next, adjacent.clone());
    assert_eq!(
        core.execution.runtime.offer_live_network(
            destination,
            next.ingress,
            now,
            now,
            next_image(next_start, 0x8000)
        ),
        Err(pulsebeam_fabric::media::fanout::Rejection::Binding)
    );
    owner_requests.drain(&mut core);
    assert_eq!(receipt.try_recv(), Ok(Some(next)));
    assert!(
        core.execution
            .runtime
            .offer_live_network(
                destination,
                next.ingress,
                now,
                now,
                next_image(next_start, 0x8000)
            )
            .is_ok()
    );
    assert_eq!(
        core.execution.runtime.fabric_sequence_anchor(source, now),
        Some(crate::route::publication::PublisherPosition {
            sequence: next_start,
            timing: None,
            ladder: None,
        })
    );
    lifetime().fence();
    assert!(
        core.execution
            .runtime
            .offer_live_network(
                destination,
                next.ingress,
                now,
                now,
                next_image(next_start + 1, 0x8001)
            )
            .is_ok()
    );
    assert_eq!(
        core.execution
            .runtime
            .offer_live_network(destination, child.ingress, now, now, image()),
        Err(pulsebeam_fabric::media::fanout::Rejection::Binding)
    );

    let mut retired = writer.stage_link_route_cutoff(5, target.attempt);
    assert_eq!(writer.publish(), Some(5));
    let mut delayed = prepare(writer.published_through(), next, adjacent);
    owner_requests.drain(&mut core);
    assert!(delayed.try_recv().is_err());
    assert_eq!(core.apply_updates(1), 1);
    owner_requests.drain(&mut core);
    assert_eq!(delayed.try_recv(), Ok(None));
    assert_eq!(retired.try_recv(), Ok(target.attempt));

    let publisher = ConnectionId::new();
    let transit = LinkRouteSpec {
        attempt: LinkRouteAttempt { shard, serial: 2 },
        publication: publisher.fixture_publication(TrackKind::Audio, "transit-only"),
    };
    let source = crate::route::publication::PublicationSource {
        publication: transit.publication,
        publisher,
    };
    let mut transit_route = writer.stage_link_route_with_transit(6, transit, Some(source));
    let ungranted = LinkRouteSpec {
        attempt: LinkRouteAttempt { shard, serial: 3 },
        ..transit
    };
    let mut ungranted_route = writer.stage_link_route_install(6, ungranted);
    writer.publish().unwrap();
    assert_eq!(core.apply_updates(1), 1);
    let track = core
        .execution
        .runtime
        .track_handle(transit.publication)
        .unwrap();
    assert!(core.execution.runtime.source_origin(track).is_none());
    let destination = transit_route.try_recv().unwrap().address;
    assert!(
        core.execution
            .runtime
            .network_fabric_source(destination)
            .is_none()
    );
    assert!(core.execution.runtime.receivers(track).is_empty());

    let cutoff = link.reserve_wan_send(association).unwrap();
    let child = LiveNetworkChild {
        destination,
        publication: transit.publication,
        ..child
    };
    let mut rejected = prepare(
        writer.published_through(),
        LiveNetworkChild {
            destination: ungranted_route.try_recv().unwrap().address,
            ..child
        },
        cutoff.clone(),
    );
    let mut installed = prepare(writer.published_through(), child, cutoff.clone());
    owner_requests.drain(&mut core);
    assert_eq!(rejected.try_recv(), Ok(None));
    assert_eq!(installed.try_recv(), Ok(Some(child)));

    let stale = crate::route::publication::PublicationSource {
        publisher: ConnectionId::new(),
        ..source
    };
    let residence = |source: PublicationSource| {
        crate::route::publication::PublicationResidence::new(
            crate::route::publication::PublicationHolder {
                shard,
                publication: source.publication,
                publisher: source.publisher,
            },
            7,
        )
    };
    let mirror = residence(source);
    writer.stage_publication_mirror(7, mirror.holder);
    writer.publish().unwrap();
    assert_eq!(core.apply_updates(1), 1);

    let stale_residence = residence(stale);
    writer.stage_link_transit(8, transit.attempt, stale, false);
    writer.stage_link_transit(8, ungranted.attempt, source, false);
    writer.stage_publication_cutoff(8, stale_residence.clone());
    writer.publish().unwrap();
    assert_eq!(core.apply_updates(1), 1);
    assert_eq!(
        core.execution.runtime.track_handle(source.publication),
        Some(track)
    );
    assert!(
        core.execution
            .runtime
            .network_fabric_source(destination)
            .is_some()
    );

    assert!(!stale_residence.is_drained());
    assert!(cutoff.is_live());

    writer.stage_publication_cutoff(9, mirror.clone());
    writer.publish().unwrap();
    assert_eq!(core.apply_updates(1), 1);
    assert!(mirror.is_drained());
    assert_eq!(
        core.execution.runtime.track_handle(source.publication),
        Some(track)
    );
    assert!(cutoff.is_live());

    let mut retired = writer.stage_link_route_cutoff(10, transit.attempt);
    writer.publish().unwrap();
    assert_eq!(core.apply_updates(1), 1);
    assert_eq!(retired.try_recv(), Ok(transit.attempt));
    assert!(!cutoff.is_live());
    assert!(
        core.execution
            .runtime
            .track_handle(source.publication)
            .is_none()
    );
    assert!(
        core.execution
            .runtime
            .network_fabric_source(destination)
            .is_none()
    );
}

#[derive(Clone, Copy)]
struct FixtureRtpBinding {
    track: crate::keys::TrackHandle,
    source: FabricSourceHandle,
    branch: FabricLocalBranch,
}

pub(crate) struct FabricRtpFixture {
    core: RoutingFixture,
    publisher: ParticipantHandle,
    receiver: ParticipantHandle,
    emission: Emission,
    binding: Option<FixtureRtpBinding>,
    target: Option<pulsebeam_core::dd::evidence::DecodeTarget>,
}

impl FabricRtpFixture {
    pub(crate) fn new(
        publisher: ConnectionConfig,
        receiver: ConnectionConfig,
        profile: Profile,
        refresh_ssrc: Option<std::num::NonZeroU32>,
    ) -> Self {
        Self::with_selection(publisher, receiver, profile, refresh_ssrc, None)
    }

    pub(crate) fn with_selection(
        publisher: ConnectionConfig,
        receiver: ConnectionConfig,
        profile: Profile,
        refresh_ssrc: Option<std::num::NonZeroU32>,
        target: Option<pulsebeam_core::dd::evidence::DecodeTarget>,
    ) -> Self {
        let now = Instant::now();
        let shard = RoutePartition::new(0);
        let (_, updates) = crate::fabric_node::fabric_owner::revision::revision_channel(shard);
        let mut core = RoutingFixture::new(
            shard,
            8,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
            updates,
        );
        let execution = &mut core.execution;
        let publisher_id = publisher.connection_id;
        let receiver_id = receiver.connection_id;
        let address =
            |slot| NodeTransportAddress::new(TransportRoute::new(RoutePartition::new(0), slot), 1);
        assert!(execution.add_participant(address(1), publisher));
        assert!(execution.add_participant(address(2), receiver));
        let publisher = execution.registry.resolve_connection(publisher_id).unwrap();
        let receiver = execution.registry.resolve_connection(receiver_id).unwrap();
        let kind = match profile {
            Profile::Opus => TrackKind::Audio,
            Profile::Data => TrackKind::Data,
            Profile::H264 | Profile::Av1 | Profile::Vp8 | Profile::Vp9 => TrackKind::Video,
        };
        let publication_id = publisher_id.fixture_publication(kind, "fixture");
        let track = execution
            .runtime
            .install_track(publication_id, Some(publisher));
        execution.apply_receiver_update(&ReceiverUpdate::install(
            execution.runtime.fixture_source(publication_id),
            [receiver_id],
        ));
        let extensions = target.map(|_| ExtensionKind::DependencyDescriptor);
        let emission = Emission::new(profile, extensions.as_slice()).unwrap();
        let source = execution
            .install_fabric_source(track, publisher, emission, refresh_ssrc)
            .unwrap();
        let branch = match target {
            Some(target) => execution
                .install_fabric_filtered_branch(track, source, receiver, emission, target, now),
            None => execution.install_fabric_branch(track, source, receiver, emission),
        }
        .unwrap();
        Self {
            core,
            publisher,
            receiver,
            emission,
            binding: Some(FixtureRtpBinding {
                track,
                source,
                branch,
            }),
            target,
        }
    }

    pub(crate) fn with_quic_publisher(
        receiver: ConnectionConfig,
        binding: pulsebeam_proto::state::validation::QuicRtpBinding<'_>,
        emission: Emission,
        now: Instant,
    ) -> Self {
        use crate::fabric_node::fabric_owner::worker_media::RtpSourceEncoding;
        let shard = RoutePartition::new(0);
        let (_writer, updates) =
            crate::fabric_node::fabric_owner::revision::revision_channel(shard);
        let mut core = RoutingFixture::new(
            shard,
            8,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
            updates,
        );
        core.execution.global_clock = Some(crate::clock::reference::ShardClock::fixture(
            now,
            pulsebeam_clock::time::GlobalInstant::from_nanos(1_800_000_000_000_000_000),
        ));
        let (publisher_id, publisher, association) =
            register_quic_rtp_owner(&mut core.execution, 7);
        let receiver_id = receiver.connection_id;
        assert!(core.execution.add_participant(
            NodeTransportAddress::new(TransportRoute::new(shard, 1), 1),
            receiver,
        ));
        let receiver = core
            .execution
            .registry
            .resolve_connection(receiver_id)
            .unwrap();
        let publication = publisher_id.fixture_publication(TrackKind::Video, "quic-media");
        let (source, _) = core
            .install_quic_rtp_source(
                publisher,
                publication,
                association,
                true,
                RtpSourceEncoding {
                    primary: binding.ssrc().get().into(),
                    rid: None,
                    payload_type: binding.payload_type().into(),
                },
                emission,
            )
            .unwrap();
        core.execution
            .apply_receiver_update(&ReceiverUpdate::install(
                PublicationSource {
                    publication,
                    publisher: publisher_id,
                },
                [receiver_id],
            ));
        let track = core.execution.runtime.track_handle(publication).unwrap();
        let branch = core
            .execution
            .install_fabric_branch(track, source, receiver, emission)
            .unwrap();
        Self {
            core,
            publisher,
            receiver,
            emission,
            binding: Some(FixtureRtpBinding {
                track,
                source,
                branch,
            }),
            target: None,
        }
    }

    pub(crate) fn ingest_quic(
        &mut self,
        ingress: crate::rtp::fabric_ingress::QuicRtpIngress,
        packet: &pulsebeam_core::fabric::BorrowedPacket<'_>,
        now: Instant,
    ) {
        self.core.execution.ingest_quic_media_packet(
            self.binding().source,
            self.publisher,
            ingress,
            packet,
            now,
        );
    }

    pub(crate) fn add_quic_receiver(
        &mut self,
        emission: Emission,
    ) -> (FabricLocalBranch, ParticipantHandle) {
        let (connection, receiver, _) = register_quic_rtp_owner(&mut self.core.execution, 8);
        let publication = self
            .core
            .execution
            .runtime
            .publication_id(self.binding().track)
            .unwrap();
        self.core
            .execution
            .apply_receiver_update(&ReceiverUpdate::install(
                self.core.execution.runtime.fixture_source(publication),
                [connection],
            ));
        let branch = self
            .core
            .execution
            .install_quic_rtp_branch(receiver, publication, emission, None)
            .unwrap();
        (branch, receiver)
    }

    pub(crate) fn keep_only_rtc_receiver(
        &mut self,
        (branch, receiver): (FabricLocalBranch, ParticipantHandle),
    ) {
        let publication = self
            .core
            .execution
            .runtime
            .publication_id(self.binding().track)
            .unwrap();
        let connection = self
            .core
            .execution
            .registry
            .connection_id(receiver)
            .unwrap();
        self.core
            .execution
            .apply_receiver_update(&ReceiverUpdate::withdraw(
                self.core.execution.runtime.fixture_source(publication),
                [connection],
            ));
        assert!(!self.core.execution.quic_rtp_branch_live(branch, receiver));
    }

    pub(crate) fn read_quic_receiver(
        &mut self,
        (branch, receiver): (FabricLocalBranch, ParticipantHandle),
        now: Instant,
        agreement: pulsebeam_core::fabric::packet::Agreement,
        output: &mut [u8],
    ) -> usize {
        let mut size = 0;
        assert_eq!(
            self.core
                .execution
                .admit_quic_rtp(branch, receiver, now, |_, packet, _| {
                    size = agreement.write(&packet, output).map_err(|_| ())?;
                    Ok(())
                }),
            Ok(Some(()))
        );
        size
    }

    pub(crate) fn attach_publisher_ingress_with_clock(
        &mut self,
        ingress: crate::rtp::fabric_ingress::RtpIngressShadow,
        at: Instant,
        global: pulsebeam_clock::time::GlobalInstant,
    ) -> bool {
        let (source, publisher) = (self.binding().source, self.publisher);
        let execution = &mut self.core.execution;
        execution.global_clock = Some(crate::clock::reference::ShardClock::fixture(at, global));
        execution.attach_fabric_ingress_at(source, publisher, ingress, at)
    }

    fn binding(&self) -> FixtureRtpBinding {
        self.binding.expect("fixture publication is routed")
    }

    pub(crate) fn install_peer_publisher_probe(
        &mut self,
        publisher: crate::route::publication::DataPublisher,
        now: Instant,
    ) -> (
        crate::link::wan_host::SendFixture,
        crate::link::routing::CompiledPublisherSend,
    ) {
        use crate::link::routing::{CompiledPublisherSend, PublisherSendChange};
        use pulsebeam_core::fabric::wan::Window;
        use pulsebeam_fabric::wan::relay::LiveNextHop;
        let ssrc = std::num::NonZeroU32::MIN;
        let window = Window::new(Profile::Data, 0, 0, ssrc, 0).unwrap();
        let expires_at = now + std::time::Duration::from_secs(2);
        let (fixture, peer, tx) = crate::link::wan_host::SendFixture::new(window, expires_at);
        let lifetime = tx.cutoff();
        let route = CompiledPublisherSend {
            publisher: publisher.into(),
            shard: self.core.execution.shard_id,
            next: LiveNextHop {
                peer,
                key: pulsebeam_link::NodeRouteKey::from_bytes(ssrc.get().to_be_bytes()),
            },
            tx,
        };
        assert!(
            self.core
                .execution
                .update_publisher_send(PublisherSendChange::Install {
                    route: route.clone(),
                    lifetime
                })
        );
        (fixture, route)
    }

    pub(crate) fn probe_peer_publisher_lookup(
        &mut self,
        route: crate::link::routing::CompiledPublisherSend,
        unit: pulsebeam_fabric::media::fanout::DataExpectation,
        request: pulsebeam_fabric::media::fanout::RepairRequest,
    ) -> pulsebeam_runtime::sync::oneshot::Receiver<
        Option<crate::link::routing::relay::LocatedRepair>,
    > {
        use crate::link::routing::{
            PublisherObservation,
            relay::{PeerRepairLookup, PublisherRepairLookup},
        };
        use pulsebeam_fabric::media::fanout::PropagationOutcome;
        let (owner, mut resident) = crate::fabric_node::fabric_owner::channel();
        let observation = PublisherObservation {
            route: route.clone(),
            unit,
            outcome: PropagationOutcome::Confirmed,
            expires: route.tx.expires(),
        };
        // A receipt for the wrong owner or branch cannot settle this expectation.
        let mut wrong_owner = observation.clone();
        wrong_owner.route.shard = RoutePartition::new(route.shard.index() + 1);
        wrong_owner.outcome = PropagationOutcome::Failed;
        let mut wrong_branch = wrong_owner.clone();
        wrong_branch.route.shard = route.shard;
        wrong_branch.route.next.key = pulsebeam_link::NodeRouteKey::from_bytes(2u32.to_be_bytes());
        let expired = PublisherObservation {
            outcome: PropagationOutcome::Failed,
            expires: Instant::now(),
            ..observation.clone()
        };
        owner.try_publisher_observation(0, &expired).unwrap();
        owner.try_publisher_observation(0, &wrong_branch).unwrap();
        while owner.try_publisher_observation(0, &wrong_owner).is_ok() {}
        assert!(matches!(
            owner.try_publisher_observation(0, &observation),
            Err(pulsebeam_queue::TrySendError::Full(()))
        ));
        assert!(resident.drain(&mut self.core));
        let mut reply = owner
            .locate_repair(
                0,
                PeerRepairLookup::Publisher(PublisherRepairLookup {
                    route,
                    request,
                    branch: std::num::NonZeroU64::MIN,
                }),
            )
            .unwrap();
        while resident.drain(&mut self.core) {}
        assert!(matches!(
            reply.try_recv(),
            Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Empty)
        ));
        owner.try_publisher_observation(0, &observation).unwrap();
        resident.drain(&mut self.core);
        reply
    }

    pub(crate) fn sample_data_publisher_anchor(
        &mut self,
        publisher: crate::route::publication::DataPublisher,
    ) -> Option<u64> {
        self.core
            .execution
            .sample_publisher_anchor(publisher.into(), Instant::now())
            .map(|sample| sample.sequence)
    }

    pub(crate) fn publisher(&mut self) -> &mut crate::participant::Connection {
        let publisher = self.publisher;
        self.core.execution.registry.resolve_mut(publisher).unwrap()
    }

    pub(crate) fn receiver(&mut self) -> &mut crate::participant::Connection {
        self.core
            .execution
            .registry
            .resolve_mut(self.receiver)
            .unwrap()
    }

    pub(crate) fn use_negotiated_publication(
        &mut self,
        publication: crate::entity::PublicationKey,
        refresh_ssrc: Option<std::num::NonZeroU32>,
    ) {
        let old = self
            .core
            .execution
            .runtime
            .publication_id(self.binding().track)
            .unwrap();
        let receiver = self.receiver().connection_id;
        self.core
            .execution
            .apply_receiver_update(&ReceiverUpdate::withdraw(
                self.core.execution.runtime.fixture_source(old),
                [receiver],
            ));
        self.core.execution.retire_publication(old);
        let publisher = self.publisher().connection_id;
        let track = self
            .core
            .execution
            .runtime
            .install_local_track(publication, self.publisher, publisher)
            .unwrap();
        assert!(self.core.execution.apply_participant_effect(
            publisher,
            crate::participant::ParticipantEffect::TrackPublished {
                publication_id: publication
            }
        ));
        self.core
            .execution
            .apply_receiver_update(&ReceiverUpdate::install(
                PublicationSource {
                    publication,
                    publisher,
                },
                [receiver],
            ));
        let source = self
            .core
            .execution
            .install_fabric_source(track, self.publisher, self.emission, refresh_ssrc)
            .unwrap();
        let branch = self
            .core
            .execution
            .install_fabric_branch(track, source, self.receiver, self.emission)
            .unwrap();
        self.binding = Some(FixtureRtpBinding {
            track,
            source,
            branch,
        });
    }

    pub(crate) fn attach_publisher_ingress(
        &mut self,
        ingress: crate::rtp::fabric_ingress::RtpIngressShadow,
    ) -> bool {
        let (source, publisher) = (self.binding().source, self.publisher);
        self.core
            .execution
            .attach_fabric_ingress(source, publisher, ingress)
    }

    pub(crate) fn attach_data(
        &mut self,
        parameters: pulsebeam_proto::state::SctpDataV1Parameters,
        publish: pulsebeam_rtc::DataChannelInstallation,
        subscribe: pulsebeam_rtc::DataChannelInstallation,
    ) {
        use crate::participant::data_fabric::PreparedSctp;
        use pulsebeam_proto::data_control::SubscriberBinding;
        use pulsebeam_proto::data_endpoint::Endpoint;

        let prepared =
            |installation| PreparedSctp::from_negotiation(parameters, installation).unwrap();
        let FixtureRtpBinding {
            track,
            source: old_source,
            ..
        } = self.binding();
        assert!(self.core.execution.runtime.retire_fabric_source(old_source));
        let (stale, binding) = self
            .core
            .execution
            .reserve_fabric_data_publisher(track, self.publisher, prepared(subscribe), None)
            .unwrap();
        assert!(
            self.core
                .execution
                .registry
                .resolve_mut(self.publisher)
                .unwrap()
                .attach_fabric_data_source(stale, binding)
                .is_none()
        );
        assert!(self.core.execution.runtime.retire_fabric_source(stale));
        let (handle, binding) = self
            .core
            .execution
            .reserve_fabric_data_publisher(track, self.publisher, prepared(publish), None)
            .unwrap();
        assert_eq!(
            self.core.execution.runtime.fabric_source_for_track(track),
            None
        );
        let attached = self
            .core
            .execution
            .registry
            .resolve_mut(self.publisher)
            .unwrap()
            .attach_fabric_data_source(handle, binding)
            .unwrap();
        assert_eq!(
            self.core.execution.runtime.fabric_source_for_track(track),
            None
        );
        assert!(self.core.execution.runtime.publish_reserved_data_source(
            track,
            self.publisher,
            attached
        ));
        assert_eq!(
            self.core.execution.runtime.fabric_source_for_track(track),
            Some(handle)
        );
        let Endpoint::Publisher(publisher) = binding.endpoint else {
            panic!("expected a publisher binding");
        };
        let source = publisher.source;
        let branch = self
            .core
            .execution
            .install_fabric_branch(track, handle, self.receiver, self.emission)
            .unwrap();
        self.binding = Some(FixtureRtpBinding {
            track,
            source: handle,
            branch,
        });
        assert!(self.core.execution.attach_fabric_data_egress(
            branch,
            self.receiver,
            prepared(subscribe).bind(Endpoint::Subscriber(SubscriberBinding {
                source,
                branch: std::num::NonZeroU64::MIN,
            })),
            None,
        ));
    }

    #[cfg(feature = "transport-conformance")]
    pub(crate) fn retry_receiver_fabric(&mut self, now: Instant) {
        self.core.execution.rearm_rtc_fabric_readers(self.receiver);
        self.core.execution.drive_rtc_fabric_readers(now);
    }

    pub(crate) fn flush_publisher_media(&mut self, now: Instant) -> usize {
        self.core.execution.flush_stream_buffers(now, 64)
    }

    pub(crate) fn fire_fabric_control_timers(&mut self, now: Instant) {
        self.core.execution.fire_timers(now);
    }

    pub(crate) fn has_fabric_control_work(&self) -> bool {
        self.core
            .execution
            .runtime
            .next_fabric_data_propagation()
            .is_some()
    }

    pub(crate) fn publisher_with_sink(
        &mut self,
    ) -> (
        &mut crate::participant::Connection,
        crate::fabric_node::events::PipelineSinkRef<'_>,
    ) {
        let publisher = self.publisher;
        Self::participant_with_sink(&mut self.core.execution, publisher)
    }

    pub(crate) fn receiver_with_sink(
        &mut self,
    ) -> (
        &mut crate::participant::Connection,
        crate::fabric_node::events::PipelineSinkRef<'_>,
    ) {
        Self::participant_with_sink(&mut self.core.execution, self.receiver)
    }

    fn participant_with_sink(
        execution: &mut RoutingState,
        handle: ParticipantHandle,
    ) -> (
        &mut crate::participant::Connection,
        crate::fabric_node::events::PipelineSinkRef<'_>,
    ) {
        let receiver = execution.registry.resolve_mut(handle).unwrap();
        let mut sink =
            execution
                .pipeline
                .participant_sink(crate::fabric_node::events::ParticipantBinding {
                    participant_id: receiver.participant_id,
                    connection_id: receiver.connection_id,
                    handle,
                });
        sink.media_clock = execution
            .global_clock
            .as_ref()
            .map(crate::clock::reference::ShardClock::snapshot);
        (receiver, sink)
    }

    pub(crate) fn take_published_track(
        &mut self,
        publication: crate::entity::PublicationKey,
    ) -> Option<crate::track::Track> {
        while let Some(event) = self.core.execution.pipeline.pop_shard_event() {
            if let RoutingFact::TrackPublished(track) = event
                && track.id() == publication
            {
                return Some(track);
            }
        }
        None
    }

    pub(crate) fn install_data_subscription_receiver(
        &mut self,
        track: &crate::track::Track,
        reference: u64,
    ) {
        use crate::participant::ParticipantEffect;
        let connection = self.receiver().connection_id;
        let subscriber = self.receiver().participant_id;
        assert!(std::iter::from_fn(|| self.core.execution.pipeline.pop_shard_event()).any(|event| matches!(event,
            RoutingFact::OwnedSubscriptionSet { connection_id, request }
            if connection_id == connection && request.reference == reference && request.track == track.id()
                && request.source_room == track.meta().room && request.subscriber == subscriber && request.enabled)));
        self.core
            .execution
            .install_publication_mirror(PublicationSource::from(track), 0);
        assert!(self.core.execution.apply_participant_effect(
            connection,
            ParticipantEffect::TrackCandidateAdded {
                track: Box::new(track.clone()),
            }
        ));
        self.core
            .execution
            .apply_receiver_update(&ReceiverUpdate::install(
                PublicationSource::from(track),
                [connection],
            ));
    }

    pub(crate) fn flush_receiver_feedback(&mut self) {
        self.flush_receiver_feedback_with_clock(Instant::now);
    }

    pub(crate) fn flush_receiver_feedback_with_clock(&mut self, now: impl Fn() -> Instant) {
        self.core
            .execution
            .flush_participant_events_with_clock(64, now);
    }

    pub(crate) fn offer(
        &mut self,
        now: Instant,
        arrival: Instant,
        sequence: u64,
        packet: OwnedPacket,
    ) {
        assert_eq!(
            self.offer_report(now, arrival, sequence, packet).enqueued,
            1
        );
    }

    pub(crate) fn offer_report(
        &mut self,
        now: Instant,
        arrival: Instant,
        sequence: u64,
        packet: OwnedPacket,
    ) -> Offers {
        self.core
            .execution
            .offer_fabric(
                self.binding().source,
                self.publisher,
                now,
                arrival,
                sequence,
                packet,
            )
            .unwrap()
    }

    pub(crate) fn detach_rtp_offer(
        &mut self,
        now: Instant,
    ) -> (
        FabricLocalBranch,
        RtpVideoSelection,
        pulsebeam_fabric::media::fanout::OwnedRtpOffer,
    ) {
        let FixtureRtpBinding { track, branch, .. } = self.binding();
        let target = self
            .core
            .execution
            .runtime
            .fabric_branch_target(branch)
            .unwrap();
        let (offer, _) = self
            .core
            .execution
            .runtime
            .with_fabric_rtp(branch, self.receiver, now, None, |offer, _| {
                offer.into_owned()
            })
            .unwrap();
        (
            branch,
            RtpVideoSelection {
                track,
                encoding: None,
                target,
            },
            offer,
        )
    }

    pub(crate) fn bind_output(
        &mut self,
        leg: crate::rtp::fabric_egress::SenderLeg<FabricLocalBranch>,
        metadata: crate::rtp::fabric_egress::SourceMetadata,
    ) -> bool {
        let branch = self.binding().branch;
        self.core
            .execution
            .attach_fabric_rtp_egress(branch, self.receiver, leg, metadata)
    }

    pub(crate) fn write(
        &mut self,
        now: Instant,
        leg: &mut crate::rtp::fabric_egress::SenderLeg<FabricLocalBranch>,
        metadata: crate::rtp::fabric_egress::SourceMetadata,
    ) {
        assert_eq!(self.try_write(now, leg, metadata), Ok(Some(())));
    }

    pub(crate) fn try_write(
        &mut self,
        now: Instant,
        leg: &mut crate::rtp::fabric_egress::SenderLeg<FabricLocalBranch>,
        metadata: crate::rtp::fabric_egress::SourceMetadata,
    ) -> Result<Option<()>, crate::rtp::fabric_egress::AdmissionError> {
        self.core.execution.write_fabric_rtp(
            self.binding().branch,
            self.receiver,
            now,
            leg,
            metadata,
        )
    }

    pub(crate) fn staged_receiver_handoff(&mut self) -> Option<Handoff> {
        self.core
            .execution
            .registry
            .resolve_mut(self.receiver)?
            .staged_handoff()
    }

    pub(crate) fn queue_receiver_datagrams(&mut self) {
        let ticket = self.staged_receiver_handoff();
        let execution = &mut self.core.execution;
        if let Some(ticket) = ticket {
            execution.dispatch_protected_write(self.receiver, ticket);
        }
        let receiver = execution.registry.resolve_mut(self.receiver).unwrap();
        receiver.drain_network(&mut execution.udp_send_batch);
        assert!(!receiver.network_pending());
    }

    #[cfg(feature = "transport-conformance")]
    pub(crate) fn flush_receiver_udp(
        &mut self,
        listener: &mut net::UdpListener,
        now: Instant,
    ) -> bool {
        self.queue_receiver_datagrams();
        self.core
            .execution
            .flush_udp(
                &mut |batch, now, authorize| {
                    Ok(batch.flush_checked(&mut listener.writer(), now, authorize))
                },
                now,
            )
            .expect("fixture writer is active")
    }

    pub(crate) fn submit_receiver(
        &mut self,
        send: impl FnOnce(&[pulsebeam_udp::SendDatagram<'_>]) -> usize,
    ) {
        self.queue_receiver_datagrams();
        let execution = &mut self.core.execution;
        let unix_now = execution.fabric_unix_time();
        let submission = execution.udp_send_batch.submit(
            Instant::now(),
            |handoff| {
                RoutingState::authorize_media_handoff(
                    &execution.runtime,
                    &mut execution.registry,
                    handoff,
                    unix_now,
                    None,
                )
            },
            |offered| pulsebeam_udp::SendReport {
                accepted: send(offered),
                stop: None,
            },
        );
        execution.resolve_media_submissions(submission.completions);
    }

    pub(crate) fn reset_output(&mut self) {
        self.core
            .execution
            .reset_fabric_output(self.receiver, self.binding().branch);
    }

    pub(crate) fn replace_source(&mut self) -> FabricLocalBranch {
        let FixtureRtpBinding {
            track,
            source: old_source,
            ..
        } = self.binding();
        assert!(self.core.execution.runtime.retire_fabric_source(old_source));
        let source = self
            .core
            .execution
            .install_fabric_source(track, self.publisher, self.emission, None)
            .unwrap();
        let branch = match self.target {
            Some(target) => self.core.execution.install_fabric_filtered_branch(
                track,
                source,
                self.receiver,
                self.emission,
                target,
                Instant::now(),
            ),
            None => self.core.execution.install_fabric_branch(
                track,
                source,
                self.receiver,
                self.emission,
            ),
        }
        .unwrap();
        self.binding = Some(FixtureRtpBinding {
            track,
            source,
            branch,
        });
        branch
    }
}

fn participant(
    execution: &mut RoutingState,
    slot: u32,
    name: &str,
) -> (ConnectionId, NodeTransportAddress, ParticipantHandle) {
    participant_for_connection(execution, slot, name, ConnectionId::new())
}

fn participant_for_connection(
    execution: &mut RoutingState,
    slot: u32,
    name: &str,
    connection_id: ConnectionId,
) -> (ConnectionId, NodeTransportAddress, ParticipantHandle) {
    let address = NodeTransportAddress::new(TransportRoute::new(execution.shard_id, slot), 1);
    assert!(execution.add_participant(
        address,
        ConnectionConfig {
            residence: None,
            scope: ProjectRoomKey::fixture(RoomId::new("fabric-candidate").unwrap()).into(),
            participant_id: ParticipantId::new(name).unwrap(),
            connection_id,
            profile: SignalingProtocol::State,
            authorization_expiry: None,
            rtc: crate::control::application_only_test_connection(),
            resources: NegotiatedResources::empty_for_test(),
        }
    ));
    (
        connection_id,
        address,
        execution
            .registry
            .resolve_connection(connection_id)
            .unwrap(),
    )
}

fn packet(sequence: u32) -> OwnedPacket {
    FabricPacket::new(
        Header {
            profile: Profile::Opus,
            marker: false,
            sequence,
            timestamp: 24,
        },
        &[],
        Box::from(&b"opaque"[..]),
    )
    .unwrap()
}

pub(super) fn register_quic_rtp_owner(
    execution: &mut RoutingState,
    slot: u32,
) -> (ConnectionId, ParticipantHandle, std::num::NonZeroU64) {
    let connection = ConnectionId::new();
    let transport = NodeTransportAddress::new(TransportRoute::new(execution.shard_id, slot), 1);
    let association = std::num::NonZeroU64::new(u64::from(slot)).unwrap();
    assert!(execution.registry.insert_quic(
        connection,
        transport,
        association,
        crate::fabric_node::participants::QuicGrant {
            revision: 1,
            expiry: pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(100),
        },
    ));
    (
        connection,
        execution.registry.resolve_connection(connection).unwrap(),
        association,
    )
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn quic_reader_visits_only_four_ready_branches_at_two_scales() {
    const ACTIVE: usize = 4;
    const PER_SOURCE: usize = 64;
    const DORMANT_PER_READER: usize = 60;
    const SOURCES_PER_PUBLISHER: usize = 16;

    for installed in [64usize, 16_384] {
        let now = Instant::now();
        let shard = RoutePartition::new(0);
        let (_writer, updates) =
            crate::fabric_node::fabric_owner::revision::revision_channel(shard);
        let mut core = RoutingFixture::new(
            shard,
            8,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
            updates,
        );
        let dormant_sources = (installed - ACTIVE).div_ceil(PER_SOURCE);
        let reader_groups = dormant_sources.div_ceil(DORMANT_PER_READER);
        let publishers = (0..(dormant_sources + ACTIVE).div_ceil(SOURCES_PER_PUBLISHER))
            .map(|index| {
                let (connection, _, handle) = participant(
                    &mut core.execution,
                    u32::try_from(index + 1).unwrap(),
                    &format!("source-{index}"),
                );
                (connection, handle)
            })
            .collect::<Vec<_>>();
        let readers = (0..reader_groups * PER_SOURCE)
            .map(|index| {
                register_quic_rtp_owner(&mut core.execution, u32::try_from(index + 512).unwrap())
            })
            .collect::<Vec<_>>();
        let (_, active_reader, active_association) = readers[0];
        let emission = Emission::new(Profile::Opus, &[]).unwrap();
        let mut active = Vec::with_capacity(ACTIVE);
        let mut installed_count = 0;
        for ordinal in 0..dormant_sources + ACTIVE {
            let (connection, publisher) = publishers[ordinal / SOURCES_PER_PUBLISHER];
            let publication =
                connection.fixture_publication(TrackKind::Audio, &format!("opus-{ordinal}"));
            let track = core
                .execution
                .runtime
                .install_track(publication, Some(publisher));
            let destinations = if ordinal < ACTIVE {
                &readers[..1]
            } else {
                let idle = ordinal - ACTIVE;
                let offset = idle / DORMANT_PER_READER * PER_SOURCE;
                let fanout = (installed - ACTIVE - idle * PER_SOURCE).min(PER_SOURCE);
                &readers[offset..offset + fanout]
            };
            core.execution
                .apply_receiver_update(&ReceiverUpdate::install(
                    core.execution.runtime.fixture_source(publication),
                    destinations.iter().map(|&(id, _, _)| id),
                ));
            let source = core
                .execution
                .install_fabric_source(track, publisher, emission, None)
                .unwrap();
            for &(_, receiver, _) in destinations {
                let branch = core
                    .install_quic_rtp_branch(receiver, publication, emission, None)
                    .unwrap();
                let grant = core.register_quic_fabric_reader(receiver, branch).unwrap();
                installed_count += 1;
                if ordinal < ACTIVE {
                    active.push((source, publisher, grant));
                }
            }
        }
        assert_eq!(installed_count, installed);
        while core.pop_ready_quic().is_some() {} // Settle installation wakes before measuring media.
        assert_eq!(core.pop_quic_fabric_reader(active_reader, now), None);

        for &(source, publisher, _) in &active {
            let report = core
                .execution
                .runtime
                .offer_fabric(source, publisher, now, now, 1, packet(1))
                .unwrap();
            assert_eq!(report.enqueued, 1);
            core.execution.dispatch_fabric_rtp_ready(source, now);
        }
        assert_eq!(core.pop_ready_quic(), Some(active_association));
        assert_eq!(core.pop_ready_quic(), None);
        let mut deferred = None;
        for (index, (_, _, grant)) in active.iter().enumerate() {
            assert_eq!(
                core.pop_quic_fabric_reader(active_reader, now),
                Some(grant.branch)
            );
            let (image, receipt) = core
                .execution
                .runtime
                .with_fabric_rtp(
                    grant.branch,
                    active_reader,
                    now,
                    Some(&grant.port),
                    |offer, _authority| {
                        assert_eq!(offer.sequence, 1);
                        offer.packet.payload().as_ptr()
                    },
                )
                .unwrap();
            if index == 0 {
                deferred = Some((receipt, image));
            } else {
                assert!(core.execution.runtime.accept_fabric_rtp(receipt));
            }
        }
        assert_eq!(core.pop_quic_fabric_reader(active_reader, now), None);

        let (source, publisher, ref grant) = active[0];
        let branch = grant.branch;
        let report = core
            .execution
            .runtime
            .offer_fabric(source, publisher, now, now, 2, packet(2))
            .unwrap();
        assert_eq!(report.enqueued, 1);
        core.execution.dispatch_fabric_rtp_ready(source, now);
        assert_eq!(core.pop_ready_quic(), None);
        assert_eq!(core.pop_quic_fabric_reader(active_reader, now), None);
        core.rearm_quic_fabric_reader(active_reader, branch, false);
        assert_eq!(
            core.pop_quic_fabric_reader(active_reader, now),
            Some(branch)
        );
        let (image, receipt) = core
            .execution
            .runtime
            .with_fabric_rtp(
                branch,
                active_reader,
                now,
                Some(&grant.port),
                |offer, _authority| {
                    assert_eq!(offer.sequence, 1, "deferred position must not advance");
                    offer.packet.payload().as_ptr()
                },
            )
            .unwrap();
        let (superseded, retained_image) = deferred.unwrap();
        assert_eq!(image, retained_image);
        assert!(core.execution.runtime.accept_fabric_rtp(receipt));
        assert!(!core.execution.runtime.accept_fabric_rtp(superseded));
        core.rearm_quic_fabric_reader(active_reader, branch, false);
        assert_eq!(
            core.pop_quic_fabric_reader(active_reader, now),
            Some(branch)
        );
        let (sequence, receipt) = core
            .execution
            .runtime
            .with_fabric_rtp(
                branch,
                active_reader,
                now,
                Some(&grant.port),
                |offer, _authority| offer.sequence,
            )
            .unwrap();
        assert_eq!(sequence, 2);
        assert!(core.execution.runtime.accept_fabric_rtp(receipt));
        assert_eq!(core.pop_quic_fabric_reader(active_reader, now), None);
    }
}

#[test]
fn quic_raw_video_uses_one_authenticated_fabric_timeline() {
    use crate::{
        fabric_node::fabric_owner::worker_media::RtpSourceEncoding,
        rtp::fabric_ingress::QuicRtpIngress,
    };
    use pulsebeam_agent_quic::data_bindings::FabricOffer;
    use pulsebeam_core::fabric::{Extension, MAJOR, packet::MAX_PACKET_BYTES};
    use pulsebeam_proto::state::{self as wire, validation::QuicRtpBinding};

    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let shard = RoutePartition::new(0);
    let now = Instant::now();
    let (mut writer, updates) = crate::fabric_node::fabric_owner::revision::revision_channel(shard);
    let (owner, mut resident) = crate::fabric_node::fabric_owner::channel();
    let mut core = RoutingFixture::new(
        shard,
        8,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
        updates,
    );
    core.execution.global_clock = Some(crate::clock::reference::ShardClock::fixture(
        now,
        pulsebeam_clock::time::GlobalInstant::from_nanos(1_800_000_000_000_000_000),
    ));
    let (publisher_id, publisher, association) = register_quic_rtp_owner(&mut core.execution, 7);
    let (receiver_id, receiver, _) = register_quic_rtp_owner(&mut core.execution, 8);
    let offer = FabricOffer::CURRENT;
    for (candidate, (profile, label)) in crate::control::rtp::quic_capabilities(true)
        .codecs
        .into_iter()
        .skip(1)
        .zip([
            (Profile::H264, "h264"),
            (Profile::Vp8, "vp8"),
            (Profile::Vp9, "vp9"),
            (Profile::Av1, "av1"),
        ])
    {
        let parameters = wire::QuicRtpParameters {
            binding_id: 7,
            incarnation: 9,
            primary_ssrc: 39,
            codec: Some(wire::RtpCodecParameters {
                payload_type: Some(125),
                format: candidate.format,
                ..Default::default()
            }),
            video_dd: Some(wire::QuicVideoDd::Absent as i32),
        };
        let binding = QuicRtpBinding::compile(&parameters, wire::TrackKind::Video).unwrap();
        let ingress = QuicRtpIngress::new(binding).unwrap();
        let tx = offer
            .bind_rtp_publisher(offer, profile, Some(false))
            .unwrap()
            .agreement;
        let rx = offer
            .bind_rtp_receiver(offer, profile, Some(wire::QuicVideoDd::Accept))
            .unwrap()
            .agreement;
        let emission = |agreement: pulsebeam_core::fabric::packet::Agreement| {
            Emission::from_wire_profile(
                profile as u8,
                agreement.extension_mask(),
                MAJOR,
                agreement.revision(),
            )
            .unwrap()
        };
        let publication = publisher_id.fixture_publication(TrackKind::Video, label);
        let (source, incarnation) = core
            .install_quic_rtp_source(
                publisher,
                publication,
                association,
                true,
                RtpSourceEncoding {
                    primary: binding.ssrc().get().into(),
                    rid: None,
                    payload_type: binding.payload_type().into(),
                },
                emission(tx),
            )
            .unwrap();
        let capture = [0x24; 8];
        let media = FabricPacket::new(
            Header {
                profile,
                marker: true,
                sequence: 0x10001,
                timestamp: 0xffff_fffe,
            },
            &[Extension {
                kind: ExtensionKind::AbsoluteCaptureTime,
                value: &capture,
            }],
            [0x42, 0x24],
        )
        .unwrap();
        let mut input = [0; MAX_PACKET_BYTES];
        let len = tx.write(&media, &mut input).unwrap();
        let packet = tx.decode(&input[..len]).unwrap();
        let track = core.execution.runtime.track_handle(publication).unwrap();
        let publisher_anchor = crate::route::publication::PublisherAnchor {
            publication,
            connection: publisher_id,
            incarnation,
            emission: emission(tx),
        };
        let expiry = now + std::time::Duration::from_millis(100);
        if publisher_anchor.emission.supports_wan_rtp() {
            use crate::link::routing::PublisherInterest;
            let lease = PublisherInterest {
                shard,
                publisher: publisher_anchor,
                expires: expiry,
            };
            let stale = crate::route::publication::PublisherAnchor {
                incarnation: incarnation.checked_add(1).unwrap(),
                ..publisher_anchor
            };
            owner.offer_publisher_interest(
                0,
                PublisherInterest {
                    publisher: stale,
                    ..lease
                },
            );
            owner.offer_publisher_interest(
                0,
                PublisherInterest {
                    shard: RoutePartition::new(shard.index() + 1),
                    ..lease
                },
            );
            resident.drain(&mut core);
            assert!(!core.execution.has_publisher_interest(track, now));

            let generation = writer.published_through() + 1;
            writer.stage_receiver_updates(
                generation,
                vec![ReceiverUpdate::withdraw(
                    core.execution.runtime.fixture_source(publication),
                    [receiver_id],
                )],
            );
            assert_eq!(writer.publish(), Some(generation));
            owner.offer_publisher_interest(generation, lease);
            owner.offer_publisher_interest(generation, lease);
            resident.drain(&mut core);
            assert!(!core.execution.has_publisher_interest(track, now));
            assert_eq!(core.apply_updates(1), 1);
            resident.drain(&mut core);
            assert_eq!(core.execution.publisher_interests.len(), 1);
            assert!(core.execution.has_publisher_interest(track, now));
        }
        assert_eq!(
            core.execution.runtime.fabric_sequence_anchor(source, now),
            None
        );
        core.ingest_quic_media_packet(source, publisher, ingress, &packet, expiry);
        assert_eq!(
            core.execution
                .runtime
                .fabric_sequence_anchor(source, expiry),
            None
        );
        core.execution.advance_publisher_interests(expiry);
        assert!(core.execution.publisher_interests.is_empty());
        core.execution
            .apply_receiver_update(&ReceiverUpdate::install(
                core.execution.runtime.fixture_source(publication),
                [receiver_id],
            ));
        let branch = core
            .install_quic_rtp_branch(receiver, publication, emission(rx), None)
            .unwrap();
        let now = expiry;
        core.ingest_quic_media_packet(source, receiver, ingress, &packet, now);
        assert_eq!(
            core.execution
                .admit_quic_rtp(branch, receiver, now, |_, _, _| panic!("foreign owner")),
            Ok(None)
        );
        core.ingest_quic_media_packet(source, publisher, ingress, &packet, now);
        let mut output = [0; MAX_PACKET_BYTES];
        let mut len = 0;
        assert_eq!(
            core.execution
                .admit_quic_rtp(branch, receiver, now, |_, packet, _| {
                    len = rx.write(&packet, &mut output).map_err(|_| ())?;
                    Ok(())
                }),
            Ok(Some(()))
        );
        let packet = rx.decode(&output[..len]).unwrap();
        assert_eq!(packet.header().profile, profile);
        assert!(packet.header().marker);
        assert_eq!(packet.payload(), &[0x42, 0x24]);
        assert_eq!(packet.extensions().next().unwrap().value, &capture);

        let wire = |execution: &mut RoutingState| {
            RoutingState::publisher_output_authority(
                &execution.runtime,
                &mut execution.registry,
                None,
                receiver,
                branch,
            )
        };
        let previous = wire(&mut core.execution).unwrap();
        assert!(previous.is_live_at(0));
        assert!(core.set_quic_media_enabled(source, association, false));
        assert!(!previous.is_live_at(0));
        assert!(wire(&mut core.execution).is_none());
        assert!(core.set_quic_media_enabled(source, association, true));
        assert!(wire(&mut core.execution).unwrap().is_live_at(0));
        assert!(!previous.is_live_at(0));

        core.retire_quic_publication(publication);
        assert!(!core.quic_rtp_branch_live(branch, receiver));
    }
}

#[test]
fn quic_data_ingress_fences_owner_association_and_binding_before_admission() {
    use crate::participant::data_fabric::{Error, QuicInstallation, r3_record};
    use pulsebeam_agent_quic::data_bindings::DataBinding;
    use pulsebeam_proto::state::{DataV1Delivery, QuicDataV1Parameters};
    use std::num::NonZeroU64;

    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let now = Instant::now();
    let mut execution = RoutingState::new(
        RoutePartition::new(0),
        8,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
    );
    let connection = ConnectionId::new();
    let transport = NodeTransportAddress::new(
        crate::route::TransportRoute::new(RoutePartition::new(0), 7),
        1,
    );
    assert!(execution.registry.insert_quic(
        connection,
        transport,
        NonZeroU64::MIN,
        crate::fabric_node::participants::QuicGrant {
            revision: 1,
            expiry: pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(100)
        },
    ));
    let publisher = execution.registry.resolve_connection(connection).unwrap();
    let subscriber_connection = ConnectionId::new();
    let subscriber_transport =
        NodeTransportAddress::new(TransportRoute::new(RoutePartition::new(0), 8), 1);
    assert!(execution.registry.insert_quic(
        subscriber_connection,
        subscriber_transport,
        NonZeroU64::new(2).unwrap(),
        crate::fabric_node::participants::QuicGrant {
            revision: 1,
            expiry: pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(100)
        },
    ));
    let other = execution
        .registry
        .resolve_connection(subscriber_connection)
        .unwrap();
    let publication = connection.fixture_publication(TrackKind::Data, "quic-data");
    let track = execution
        .runtime
        .install_track(publication, Some(publisher));
    let source = execution
        .runtime
        .install_fabric_source(track, publisher, Emission::data(false), None, None)
        .unwrap();
    let installation = QuicInstallation {
        association: NonZeroU64::MIN,
        binding: DataBinding::from_parameters(QuicDataV1Parameters {
            binding_id: 7,
            version: 1,
            incarnation: 1,
            delivery: DataV1Delivery::Reliable as i32,
            record_dd: false,
        })
        .unwrap(),
    };
    let wrong_association = QuicInstallation {
        association: NonZeroU64::new(2).unwrap(),
        ..installation
    };
    let wrong_incarnation = QuicInstallation {
        binding: DataBinding {
            incarnation: NonZeroU64::new(2).unwrap(),
            ..installation.binding
        },
        ..installation
    };
    assert!(
        !execution
            .runtime
            .bind_quic_data_publisher(source, other, installation, None)
    );
    assert!(
        execution
            .runtime
            .bind_quic_data_publisher(source, publisher, installation, None)
    );
    assert!(execution.fabric_publisher_authorized(publisher, source));
    assert!(
        execution
            .runtime
            .install_fabric_branch(track, source, other, Emission::data(false), None)
            .is_none()
    );
    execution.apply_receiver_update(&ReceiverUpdate::install(
        execution.runtime.fixture_source(publication),
        [subscriber_connection],
    ));
    let branch = execution
        .runtime
        .install_fabric_branch(track, source, other, Emission::data(false), None)
        .unwrap();
    let lease = crate::participant::data_fabric::SubscriberLease {
        owned: 1,
        branch,
        endpoint: pulsebeam_proto::data_control::SubscriberBinding {
            source: execution.runtime.fabric_incarnation(source).unwrap(),
            branch: NonZeroU64::new(11).unwrap(),
        },
    };
    assert!(execution.registry.bind_quic_data_receiver(other, lease));
    assert_eq!(
        execution
            .registry
            .reliable_receiver(other, branch, Some(99)),
        Some(lease)
    );
    assert!(
        execution
            .registry
            .reliable_receiver(other, branch, Some(100))
            .is_none()
    );
    assert!(
        execution
            .registry
            .reliable_receiver(publisher, branch, Some(99))
            .is_none()
    );
    let unit = pulsebeam_fabric::media::fanout::DataExpectation {
        unit_seq: 3,
        fragment_count: 1,
    };
    let receipt = pulsebeam_proto::data_control::SubscriberControl {
        record: Some(
            pulsebeam_proto::data_control::subscriber_control::Record::AssemblyReceipt(
                lease.expectation(unit),
            ),
        ),
    };
    let bytes = pulsebeam_proto::data_control::encode(lease.endpoint, &receipt).unwrap();
    assert!(
        matches!(crate::participant::event::FabricSubscriberFeedback::decode(lease, &bytes),
        Some(feedback) if matches!(feedback.kind, crate::participant::event::FabricFeedbackKind::Assembled(received) if received == unit))
    );
    let stale = crate::participant::data_fabric::SubscriberLease {
        endpoint: pulsebeam_proto::data_control::SubscriberBinding {
            branch: NonZeroU64::MIN,
            ..lease.endpoint
        },
        ..lease
    };
    assert!(crate::participant::event::FabricSubscriberFeedback::decode(stale, &bytes).is_none());
    let request = pulsebeam_fabric::media::fanout::RepairRequest {
        id: NonZeroU64::MIN,
        fragment: pulsebeam_fabric::media::fanout::RepairFragment {
            unit_seq: unit.unit_seq,
            index: 0,
        },
    };
    let status = pulsebeam_proto::data_control::RepairStatus::HandedOff;
    execution.report_fabric_repair(other, lease, request, status);
    assert!(execution.registry.pop_ready_quic().is_some());
    assert_eq!(
        execution.registry.pop_quic_subscriber_control(other),
        Some((lease, lease.repair_outcome(request, status)))
    );
    let record = pulsebeam_proto::data_control::subscriber_observation::Record::Expectation(
        lease.expectation(unit),
    );
    for _ in 0..64 {
        assert!(
            execution
                .registry
                .enqueue_quic_subscriber_control(other, lease, record)
        );
    }
    assert!(
        !execution
            .registry
            .enqueue_quic_subscriber_control(other, lease, record)
    );
    assert_eq!(
        execution.registry.pop_quic_subscriber_control(other),
        Some((lease, record))
    );
    execution.registry.unbind_quic_data_receiver(other, branch);
    assert!(
        execution
            .registry
            .pop_quic_subscriber_control(other)
            .is_none()
    );
    assert!(
        execution
            .registry
            .reliable_receiver(other, branch, Some(99))
            .is_none()
    );
    for (owner, candidate) in [
        (other, installation),
        (publisher, wrong_association),
        (publisher, wrong_incarnation),
    ] {
        assert!(matches!(
            execution.runtime.admit_quic_data(
                source,
                owner,
                candidate,
                crate::participant::data_fabric::QuicDataInput::Record(&[]),
                now,
                Default::default()
            ),
            Err(Error::Fenced)
        ));
    }
    let packet = r3_record();
    let admitted = execution
        .runtime
        .admit_quic_data(
            source,
            publisher,
            installation,
            crate::participant::data_fabric::QuicDataInput::Record(&packet),
            now,
            Default::default(),
        )
        .unwrap();
    assert_eq!(admitted.installation, installation);
    let reliable = admitted.reliable.unwrap();
    assert_eq!(reliable.installation, installation);
    assert_eq!(reliable.unit.unit_seq, 3);
    assert_eq!(
        execution
            .runtime
            .request_quic_data_original(source, publisher, request.fragment, now),
        crate::participant::data_fabric::OriginalResolution::Cached {
            sequence: admitted.sequence,
            expires: reliable.expires
        }
    );
    assert_eq!(
        execution
            .runtime
            .request_quic_data_original(source, other, request.fragment, now),
        crate::participant::data_fabric::OriginalResolution::Revoked
    );
    assert_eq!(
        execution.runtime.request_quic_data_original(
            source,
            publisher,
            request.fragment,
            reliable.expires
        ),
        crate::participant::data_fabric::OriginalResolution::Unavailable
    );
    let missing = pulsebeam_fabric::media::fanout::RepairFragment {
        index: 1,
        ..request.fragment
    };
    let crate::participant::data_fabric::OriginalResolution::Request(demand) = execution
        .runtime
        .request_quic_data_original(source, publisher, missing, now)
    else {
        panic!("missing original request")
    };
    assert!(
        !execution
            .runtime
            .settle_quic_original_unavailable(source, other, demand, now)
    );
    let stale = pulsebeam_proto::data_control::OriginalDemand {
        request_id: demand.request_id + 1,
        ..demand
    };
    assert!(
        !execution
            .runtime
            .settle_quic_original_unavailable(source, publisher, stale, now)
    );
    assert!(
        execution
            .runtime
            .settle_quic_original_unavailable(source, publisher, demand, now)
    );
    assert_eq!(
        execution
            .runtime
            .request_quic_data_original(source, publisher, missing, now),
        crate::participant::data_fabric::OriginalResolution::Unavailable
    );
    assert!(!execution.runtime.accept_quic_data_expectation(
        source,
        other,
        reliable,
        now,
        |_, _| None
    ));
    assert!(!execution.runtime.accept_quic_data_expectation(
        source,
        publisher,
        reliable,
        reliable.expires,
        |_, _| None
    ));
    assert!(execution.runtime.accept_quic_data_expectation(
        source,
        publisher,
        reliable,
        now,
        |_, _| None
    ));
    assert!(matches!(
        execution
            .runtime
            .offer_quic_fabric_data(other, now, &admitted),
        Err(pulsebeam_fabric::media::fanout::Rejection::Binding)
    ));
    execution
        .runtime
        .offer_quic_fabric_data(publisher, now, &admitted)
        .unwrap();
    execution
        .wall
        .observe_execution(pulsebeam_runtime::net::ReceiveTime {
            wall: std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100),
            monotonic: now,
        });
    assert!(!execution.fabric_publisher_authorized(publisher, source));
    assert!(execution.runtime.retire_fabric_source(source));
    assert!(matches!(
        execution
            .runtime
            .offer_quic_fabric_data(publisher, now, &admitted),
        Err(pulsebeam_fabric::media::fanout::Rejection::Binding)
    ));
    assert!(matches!(
        execution.runtime.admit_quic_data(
            source,
            publisher,
            installation,
            crate::participant::data_fabric::QuicDataInput::Record(&packet),
            now,
            Default::default()
        ),
        Err(Error::Fenced)
    ));
}

#[test]
fn opus_anchor_samples_only_the_exact_live_publisher_emission() {
    use crate::route::publication::PublisherAnchor;
    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let now = Instant::now();
    let mut execution = RoutingState::new(
        RoutePartition::new(0),
        8,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
    );
    let (connection, _, publisher) = participant(&mut execution, 1, "publisher");
    let (other, _, _) = participant(&mut execution, 2, "not-publisher");
    let publication = connection.fixture_publication(TrackKind::Audio, "opus-anchor");
    let track = execution
        .runtime
        .install_track(publication, Some(publisher));
    let emission = Emission::new(Profile::Opus, &[]).unwrap();
    let source = execution
        .install_fabric_source(track, publisher, emission, None)
        .unwrap();
    let incarnation = execution.runtime.fabric_incarnation(source).unwrap();
    let query = || PublisherAnchor {
        publication,
        connection,
        incarnation,
        emission,
    };
    assert_eq!(execution.sample_publisher_anchor(query(), now), None);

    let sequence = u64::from(u32::MAX) + 2;
    execution
        .offer_fabric(source, publisher, now, now, sequence, packet(1))
        .unwrap();
    assert_eq!(
        execution
            .sample_publisher_anchor(query(), now)
            .map(|sample| sample.sequence),
        Some(sequence)
    );
    assert_eq!(
        execution.sample_publisher_anchor(
            PublisherAnchor {
                connection: other,
                ..query()
            },
            now
        ),
        None
    );
    assert_eq!(
        execution.sample_publisher_anchor(
            PublisherAnchor {
                incarnation: std::num::NonZeroU64::new(incarnation.get() + 1).unwrap(),
                ..query()
            },
            now
        ),
        None
    );
    assert_eq!(
        execution.sample_publisher_anchor(
            PublisherAnchor {
                emission: Emission::new(Profile::Opus, &[ExtensionKind::AudioLevel]).unwrap(),
                ..query()
            },
            now
        ),
        None
    );
    assert_eq!(
        execution.sample_publisher_anchor(query(), now + std::time::Duration::from_secs(1)),
        None
    );
    execution
        .runtime
        .fence_local_fabric_source(source, publisher);
    assert_eq!(execution.sample_publisher_anchor(query(), now), None);
}

#[test]
fn shard_data_notice_admits_only_current_exact_receivers() {
    use crate::fabric_node::fabric_owner::worker_media::{
        ShardDataReceiver, WorkerMediaControl, WorkerMediaRelation, WorkerMediaRetirement,
        WorkerMediaWithdrawal,
    };
    use crate::fabric_node::fabric_owner::{self, WithdrawalBatch};
    use pulsebeam_fabric::media::fanout::{
        DataExpectation, ExpectationWrite, PropagationOutcome, PropagationStep, ReceiptAcceptance,
    };
    use pulsebeam_fabric::media::worker::{
        MediaAdmission as WorkerMediaCutoff, MediaOwner as WorkerMediaOwner,
    };
    use pulsebeam_fabric::media::{
        reliable::PortNotice,
        worker::{MediaMesh, OrderedFeedback, PreparedMediaControl, WorkerMedia},
    };
    use std::num::{NonZeroU64, NonZeroUsize};

    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let now = Instant::now();
    let shard = RoutePartition::new(0);
    let origin = RoutePartition::new(1);
    let anchor = WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now);
    let media = WorkerMedia::default();
    // Distinct logical shards share one worker here. The worker ingress tests
    // exercise projection and feedback between distinct workers.
    let (_origin_writer, origin_updates) =
        crate::fabric_node::fabric_owner::revision::revision_channel(origin);
    let (mut writer, updates) = crate::fabric_node::fabric_owner::revision::revision_channel(shard);
    let mut producer_core =
        RoutingFixture::fixture_with_media(origin, 8, anchor, origin_updates, media.clone());
    let mut receiver_core =
        RoutingFixture::fixture_with_media(shard, 8, anchor, updates, media.clone());
    let producer = &mut producer_core.execution;
    let execution = &mut receiver_core.execution;
    let (publisher_id, _, publisher) = participant(producer, 1, "publisher");
    let (receiver_id, _, receiver_handle) = participant(execution, 1, "current");
    let (replacement_id, _, replacement) = participant(execution, 2, "replaced");
    let publication = publisher_id.fixture_publication(TrackKind::Data, "remote-ordered");
    let publisher_track = producer.runtime.install_track(publication, Some(publisher));
    let emission = Emission::data(false);
    let publisher_source = producer
        .install_fabric_source(publisher_track, publisher, emission, None)
        .unwrap();
    let track = execution.runtime.install_track(publication, None);
    execution.apply_receiver_update(&ReceiverUpdate::install(
        execution.runtime.fixture_source(publication),
        [receiver_id, replacement_id],
    ));
    let binding = WorkerMediaRelation {
        destination: shard,
        publication,
        origin,
        incarnation: producer
            .runtime
            .fabric_incarnation(publisher_source)
            .unwrap(),
    };
    let (mesh, _inboxes) = MediaMesh::new(NonZeroUsize::MIN, NonZeroUsize::MIN);
    let port = mesh
        .prepare_ordered(0, 0, binding.incarnation, None)
        .unwrap();
    let control = WorkerMediaControl {
        cutoff: WorkerMediaCutoff::default(),
        prepared: PreparedMediaControl::Ordered(port.clone()),
    };
    producer.install_worker_media(&WorkerMediaInstall::Sender {
        binding,
        group: None,
        control: control.clone(),
    });
    execution.install_worker_media(&WorkerMediaInstall::Receiver {
        binding,
        encoding: None,
        emission,
        replica: None,
        control: control.clone(),
    });
    let source = execution.runtime.shard_fabric_source(binding).unwrap();
    let branch = execution
        .install_fabric_branch(track, source, receiver_handle, emission)
        .unwrap();
    let replaced_branch = execution
        .install_fabric_branch(track, source, replacement, emission)
        .unwrap();

    let receiver = ShardDataReceiver {
        connection: receiver_id,
        branch: NonZeroU64::MIN,
    };
    let stale = ShardDataReceiver {
        connection: replacement_id,
        branch: NonZeroU64::MIN,
    };
    let current = ShardDataReceiver {
        branch: NonZeroU64::MAX,
        ..stale
    };
    assert_eq!(
        execution
            .runtime
            .register_ordered_receiver(branch, receiver_handle, receiver),
        Some(port.id()),
    );
    assert_eq!(
        execution
            .runtime
            .register_ordered_receiver(replaced_branch, replacement, current),
        Some(port.id()),
    );
    let unit = DataExpectation {
        unit_seq: 3,
        fragment_count: 2,
    };
    let expires = now + std::time::Duration::from_secs(1);
    let project = |at, id, member: ShardDataReceiver| {
        port.project(
            &media,
            at,
            PortNotice {
                port: id,
                unit,
                expires,
                receivers: Box::new([receiver.obligation(), member.obligation()]),
            },
        )
    };
    assert_eq!(
        project(
            now,
            pulsebeam_fabric::distribution::ChildPort::allocate(),
            stale
        ),
        ExpectationWrite::Revoked
    );
    assert_eq!(project(now, port.id(), stale), ExpectationWrite::Queued);
    assert_eq!(project(now, port.id(), current), ExpectationWrite::Queued);
    assert_eq!(
        execution.runtime.tick_fabric_data_propagation(
            source,
            now,
            |candidate, _, expected, incarnation| {
                assert_eq!(
                    (candidate, expected, incarnation),
                    (branch, unit, receiver.branch)
                );
                ExpectationWrite::Queued
            }
        ),
        Some(PropagationStep::Attempted)
    );
    assert_eq!(
        execution
            .runtime
            .tick_fabric_data_propagation(source, now, |_, _, _, _| panic!("no second member")),
        None
    );
    assert!(execution.runtime.settle_fabric_data_propagation(
        receiver_handle,
        branch,
        unit,
        PropagationOutcome::Confirmed,
        now
    ));
    use pulsebeam_fabric::media::fanout::{
        RepairAdmission, RepairFragment, RepairQueue, RepairRequest,
    };
    let target = branch.repair_target(
        execution.runtime.fabric_subscriber(receiver_handle),
        receiver.branch,
    );
    let request = RepairRequest {
        fragment: RepairFragment {
            unit_seq: unit.unit_seq,
            index: 1,
        },
        id: NonZeroU64::MIN,
    };
    assert_eq!(
        execution
            .runtime
            .repair_fanout(source)
            .unwrap()
            .request_data_repair(now, target, request),
        RepairAdmission::First
    );
    let packet = FabricPacket::new(
        Header {
            profile: Profile::Data,
            marker: true,
            sequence: 0,
            timestamp: 3,
        },
        &[],
        Box::<[u8]>::from(crate::participant::data_fabric::R4.as_slice()),
    )
    .unwrap();
    assert_eq!(
        execution
            .runtime
            .repair_fanout(source)
            .unwrap()
            .enqueue_repair_image(now, target, request, 0, packet, None),
        RepairQueue::Queued
    );
    assert!(
        execution
            .runtime
            .admit_fabric_data(
                branch,
                receiver_handle,
                now,
                Some(receiver.branch),
                |offer| {
                    assert_eq!((offer.sequence, offer.repair), (0, Some(request)));
                    assert_eq!(offer.packet.payload(), crate::participant::data_fabric::R4);
                    true
                }
            )
            .is_some_and(|handoff| handoff.completed == Some(request))
    );
    let lease = crate::participant::data_fabric::SubscriberLease {
        owned: 1,
        branch,
        endpoint: pulsebeam_proto::data_control::SubscriberBinding {
            source: binding.incarnation,
            branch: receiver.branch,
        },
    };
    assert_eq!(
        execution
            .runtime
            .record_fabric_assembly_receipt(receiver_handle, lease, unit, now),
        Some(ReceiptAcceptance::First)
    );
    assert!(execution.runtime.next_fabric_delivery_report().is_some());
    let receipt = OrderedFeedback::Receipt {
        unit,
        branch: receiver.branch,
    };
    execution.advance_fabric_control(now);
    assert_eq!(
        producer
            .runtime
            .take_worker_ordered_feedback(publisher_source),
        Some((port.id(), binding, publisher, receipt))
    );
    execution.advance_fabric_control(now + std::time::Duration::from_millis(100));
    assert_eq!(
        producer
            .runtime
            .take_worker_ordered_feedback(publisher_source),
        Some((port.id(), binding, publisher, receipt))
    );
    execution.advance_fabric_control(expires + std::time::Duration::from_millis(101));
    assert_eq!(
        producer
            .runtime
            .take_worker_ordered_feedback(publisher_source),
        None
    );
    assert!(execution.runtime.next_fabric_delivery_report().is_none());
    assert_eq!(
        execution
            .runtime
            .record_fabric_assembly_receipt(receiver_handle, lease, unit, now),
        Some(ReceiptAcceptance::Replay)
    );
    assert_eq!(
        execution
            .runtime
            .record_fabric_assembly_receipt(receiver_handle, lease, unit, expires),
        None
    );
    assert_eq!(
        project(expires, port.id(), stale),
        ExpectationWrite::Revoked
    );
    control.cutoff.fence();
    assert!(execution.runtime.shard_fabric_source(binding).is_none());
    let retirement = WorkerMediaRetirement {
        publisher: publisher_id,
        binding,
        replica: None,
        cutoff: control.cutoff.clone(),
    };
    let (sender, mut sender_owner) = fabric_owner::channel();
    let (receiver, mut receiver_owner) = fabric_owner::channel();
    assert!(
        sender
            .try_withdraw_worker_media(WithdrawalBatch {
                after: 0,
                requests: vec![WorkerMediaWithdrawal {
                    owner: WorkerMediaOwner::Sender,
                    retirement: retirement.clone()
                }],
            })
            .is_ok()
    );
    assert!(
        receiver
            .try_withdraw_worker_media(WithdrawalBatch {
                after: 1,
                requests: vec![WorkerMediaWithdrawal {
                    owner: WorkerMediaOwner::Receiver,
                    retirement
                }],
            })
            .is_ok()
    );
    assert_eq!(
        producer_core.apply_updates_with_retirement(1, Some(&mut sender_owner), |_, _| None),
        1
    );
    assert!(control.cutoff.owner_drained(WorkerMediaOwner::Sender));
    assert!(!control.cutoff.is_drained());
    assert_eq!(
        receiver_core.apply_updates_with_retirement(1, Some(&mut receiver_owner), |_, _| None),
        0
    );
    assert!(
        receiver_core
            .execution
            .runtime
            .fabric_incarnation(source)
            .is_some()
    );
    writer.stage_receiver_updates(
        1,
        vec![ReceiverUpdate::withdraw(
            receiver_core.execution.runtime.fixture_source(publication),
            [receiver_id, replacement_id],
        )],
    );
    assert_eq!(writer.publish(), Some(1));
    assert_eq!(
        receiver_core.apply_updates_with_retirement(1, Some(&mut receiver_owner), |_, _| None),
        1
    );
    assert!(
        receiver_core
            .execution
            .runtime
            .fabric_incarnation(source)
            .is_none()
    );
    assert!(control.cutoff.is_drained());
    assert_eq!(project(now, port.id(), stale), ExpectationWrite::Revoked);
}

#[test]
fn fabric_refresh_budget_is_shared_by_live_branches_of_one_source() {
    use pulsebeam_runtime::time::Duration;
    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let start = Instant::now();
    let mut execution = RoutingState::new(
        RoutePartition::new(0),
        4,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, start),
    );
    let (publisher_id, _, publisher) = participant(&mut execution, 1, "publisher");
    let (left_id, _, left) = participant(&mut execution, 2, "left");
    let (right_id, _, right) = participant(&mut execution, 3, "right");
    let publication_id = publisher_id.fixture_publication(TrackKind::Video, "video");
    let track = execution
        .runtime
        .install_track(publication_id, Some(publisher));
    execution.apply_receiver_update(&ReceiverUpdate::install(
        execution.runtime.fixture_source(publication_id),
        [left_id, right_id],
    ));
    let emission = Emission::new(Profile::H264, &[ExtensionKind::DependencyDescriptor]).unwrap();
    let source = execution
        .install_fabric_source(track, publisher, emission, std::num::NonZeroU32::new(123))
        .unwrap();
    let target = pulsebeam_core::dd::evidence::DecodeTarget::new(0).unwrap();
    let left_branch = execution
        .install_fabric_filtered_branch(track, source, left, emission, target, start)
        .unwrap();
    assert_eq!(
        execution
            .runtime
            .awaiting_fabric_refresh(source, |_, key| key == left),
        Some((left_branch, left))
    );
    assert_eq!(
        execution
            .runtime
            .awaiting_fabric_refresh(source, |_, key| key == right),
        None
    );
    let right_branch = execution
        .install_fabric_branch(track, source, right, emission)
        .unwrap();
    let never = |_, _| panic!("unauthorized or throttled refresh reached publisher");
    assert!(
        !execution
            .runtime
            .request_fabric_refresh(left_branch, right, start, never)
    );
    assert!(
        !execution
            .runtime
            .request_fabric_refresh(left_branch, left, start, |owner, ssrc| {
                assert_eq!((owner, ssrc), (publisher, 123));
                false
            })
    );
    assert!(
        execution
            .runtime
            .request_fabric_refresh(right_branch, right, start, |owner, ssrc| {
                assert_eq!((owner, ssrc), (publisher, 123));
                true
            })
    );
    assert!(!execution.runtime.request_fabric_refresh(
        left_branch,
        left,
        start + Duration::from_millis(499),
        never
    ));
    assert!(execution.runtime.request_fabric_refresh(
        left_branch,
        left,
        start + Duration::from_millis(500),
        |_, _| true
    ));
    execution.apply_receiver_update(&ReceiverUpdate::withdraw(
        execution.runtime.fixture_source(publication_id),
        [left_id, right_id],
    ));
    assert!(!execution.runtime.request_fabric_refresh(
        left_branch,
        left,
        start + Duration::from_secs(1),
        never
    ));
}

#[cfg(all(target_os = "linux", not(feature = "sim")))]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn wan_vp9_publisher_refresh_shares_one_followup_on_the_live_route() {
    use std::num::NonZeroU32;

    use crate::link::routing::{
        CompiledPublisherSend,
        relay::{MediaRepairLookup, MediaRepairParent},
    };
    use crate::route::publication::PublisherAnchor;
    use pulsebeam_core::fabric::{ExtensionKind, wan::Window};
    use pulsebeam_fabric::wan::relay::LiveNextHop;
    use pulsebeam_link::NodeRouteKey;
    use pulsebeam_runtime::time::Duration;

    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let start = Instant::now();
    let shard = RoutePartition::new(0);
    let mut execution = RoutingState::new(
        shard,
        4,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, start),
    );
    let (connection, _, publisher) = participant(&mut execution, 1, "publisher");
    let publication = connection.fixture_publication(TrackKind::Video, "video");
    let track = execution
        .runtime
        .install_track(publication, Some(publisher));
    let emission = Emission::new(Profile::Vp9, &[ExtensionKind::DependencyDescriptor]).unwrap();
    let source = execution
        .install_fabric_source(track, publisher, emission, NonZeroU32::new(123))
        .unwrap();
    let incarnation = execution.runtime.fabric_incarnation(source).unwrap();
    let window = Window::new(Profile::Vp9, 0, 0, NonZeroU32::new(7).unwrap(), 0).unwrap();
    let expires_at = start + Duration::from_secs(4);
    let (_left, _right, _control, peer, tx) =
        crate::link::wan_host::live_send_fixture(window, incarnation, expires_at)
            .await
            .unwrap();
    let now = Instant::now();
    let position = window.start();
    let lifetime = tx.cutoff();
    let route = CompiledPublisherSend {
        publisher: PublisherAnchor {
            publication,
            connection,
            incarnation,
            emission,
        },
        shard,
        next: LiveNextHop {
            peer,
            key: NodeRouteKey::from_bytes(window.ssrc().get().to_be_bytes()),
        },
        tx,
    };
    let lookup = MediaRepairLookup {
        parent: MediaRepairParent::Publisher(route.clone()),
        position,
    };
    let runtime = &mut execution.runtime;
    let never = |_| panic!("unauthorized or throttled refresh reached publisher");
    let kind = PeerMediaRefresh::RepairMiss;
    assert!(!runtime.request_peer_media_refresh(source, &route, position, now, kind, never));
    assert!(runtime.install_publisher_send(source, route.clone(), lifetime.clone(), now));
    assert!(
        runtime
            .locate_media_repair(lookup, Some(source), now)
            .is_none()
    );
    assert!(!runtime.request_peer_media_refresh(
        source,
        &route,
        position + pulsebeam_core::fabric::wan::WINDOW_SPAN,
        now,
        kind,
        never
    ));
    let refresh = |ssrc| {
        assert_eq!(ssrc, 123);
        true
    };
    assert!(runtime.request_peer_media_refresh(source, &route, position, now, kind, refresh));
    let explicit = PeerMediaRefresh::Explicit;
    let followup = now + Duration::from_millis(200);
    assert!(!runtime.request_peer_media_refresh(source, &route, position, now, explicit, never));
    assert!(!runtime.request_peer_media_refresh(source, &route, position, followup, kind, never));
    assert!(
        runtime.request_peer_media_refresh(source, &route, position, followup, explicit, refresh)
    );
    let retry = now + crate::track::KEYFRAME_DEBOUNCE;
    assert!(!runtime.request_peer_media_refresh(
        source,
        &route,
        position,
        retry - Duration::from_millis(1),
        explicit,
        never
    ));
    assert!(runtime.request_peer_media_refresh(source, &route, position, retry, kind, refresh));
    lifetime.fence();
    assert!(!runtime.request_peer_media_refresh(
        source,
        &route,
        position,
        retry + Duration::from_millis(200),
        explicit,
        never
    ));
}

#[test]
fn exact_receiver_membership_and_endpoint_incarnations_fence_local_handoff() {
    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let now = Instant::now();
    let mut execution = RoutingState::new(
        RoutePartition::new(0),
        4,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
    );
    let (publisher_id, publisher_address, publisher) = participant(&mut execution, 1, "publisher");
    let (receiver_id, _, receiver) = participant(&mut execution, 2, "receiver");
    let now = Instant::now();
    let publication_id = publisher_id.fixture_publication(TrackKind::Audio, "audio");
    let exact_source = PublicationSource {
        publication: publication_id,
        publisher: publisher_id,
    };
    let stale_source = PublicationSource {
        publisher: receiver_id,
        ..exact_source
    };
    let track = execution
        .runtime
        .install_local_track(publication_id, publisher, publisher_id)
        .unwrap();
    let emission = Emission::new(Profile::Opus, &[ExtensionKind::AudioLevel]).unwrap();
    let core_only = Emission::new(Profile::Opus, &[]).unwrap();
    assert!(
        execution
            .install_fabric_source(track, receiver, emission, None)
            .is_none()
    );
    let source = execution
        .install_fabric_source(track, publisher, emission, None)
        .unwrap();
    assert!(
        execution
            .install_fabric_branch(track, source, receiver, emission)
            .is_none()
    );
    assert_eq!(
        execution.apply_receiver_update(&ReceiverUpdate::install(stale_source, [receiver_id])),
        0
    );
    assert!(execution.runtime.receivers(track).is_empty());
    let install_receiver = ReceiverUpdate::install(exact_source, [receiver_id]);
    assert_eq!(execution.apply_receiver_update(&install_receiver), 1);
    assert!(
        execution
            .install_fabric_branch(track, source, receiver, core_only)
            .is_none()
    );
    let original = execution
        .install_fabric_branch(track, source, receiver, emission)
        .unwrap();
    assert_eq!(
        execution.offer_fabric(source, receiver, now, now, 1, packet(1)),
        Err(Rejection::Binding)
    );
    assert_eq!(
        execution
            .offer_fabric(source, publisher, now, now, 1, packet(1))
            .unwrap()
            .enqueued,
        1
    );
    assert_eq!(
        execution.runtime.fabric_handoff_owner(original, receiver),
        Some(crate::fabric_node::router::FabricOwner::Local(publisher))
    );
    assert_eq!(
        execution.runtime.fabric_handoff_owner(original, publisher),
        None
    );
    assert_eq!(
        execution.apply_receiver_update(&ReceiverUpdate::withdraw(stale_source, [receiver_id])),
        0
    );
    assert_eq!(execution.runtime.receivers(track), [receiver]);
    assert_eq!(
        execution.apply_receiver_update(&ReceiverUpdate::withdraw(exact_source, [receiver_id])),
        1
    );
    assert_eq!(
        execution.runtime.fabric_handoff_owner(original, receiver),
        None
    );
    let must_not_write = |_: &mut crate::participant::Connection,
                          _: u64,
                          _: PacketView<'_>,
                          _: pulsebeam_fabric::media::fanout::OutputEvidence|
     -> Result<(), ()> {
        panic!("an unbound or empty branch must not expose a packet")
    };
    assert_eq!(
        execution.admit_fabric(original, receiver, now, must_not_write),
        Ok(None)
    );
    execution.apply_receiver_update(&install_receiver);
    let successor = execution
        .install_fabric_branch(track, source, receiver, emission)
        .unwrap();
    assert_eq!(
        execution.runtime.fabric_handoff_owner(successor, receiver),
        Some(crate::fabric_node::router::FabricOwner::Local(publisher))
    );
    assert_eq!(
        execution.runtime.fabric_handoff_owner(original, receiver),
        None
    );
    assert_eq!(
        execution.admit_fabric(successor, receiver, now, must_not_write),
        Ok(None)
    );
    assert_eq!(
        execution
            .offer_fabric(source, publisher, now, now, 2, packet(2))
            .unwrap()
            .enqueued,
        1
    );
    assert_eq!(
        execution.admit_fabric(original, receiver, now, must_not_write),
        Ok(None)
    );
    assert_eq!(
        execution.admit_fabric(successor, publisher, now, must_not_write),
        Ok(None)
    );
    use crate::rtp::fabric_egress::{
        AdmissionError, CaptureClock, EndpointHints, OutputLeg, SenderLeg, SourceMetadata, Vad,
        timeline,
    };
    let hints = EndpointHints::new(
        Profile::Opus,
        crate::rtp::fabric_ingress::ExtensionForm::OneByte,
        &[],
    )
    .unwrap();
    let mut leg = SenderLeg::new(
        OutputLeg {
            mid: crate::media::Mid::new("absent").unwrap(),
            primary: Some(1),
            max_wire_bytes: 1200,
            replace_queued: false,
        },
        hints,
        timeline::Timeline::new(500, 1500, 48_000, 64).unwrap(),
    );
    assert_eq!(
        execution.write_fabric_rtp(
            successor,
            receiver,
            now,
            &mut leg,
            SourceMetadata {
                vad: Vad::On,
                capture: CaptureClock::Unmapped,
                same_topology: true,
            }
        ),
        Err(AdmissionError::Rtc(
            pulsebeam_rtc::WriteError::UnknownStream
        )),
    );
    assert_eq!(
        execution.admit_fabric(successor, receiver, now, |_, sequence, packet, _| {
            assert_eq!(sequence, 2);
            assert_eq!(packet.header().sequence, 2);
            Err::<(), _>(pulsebeam_rtc::WriteError::WouldBlock)
        }),
        Err(pulsebeam_rtc::WriteError::WouldBlock)
    );
    assert_eq!(
        execution.admit_fabric(successor, receiver, now, |_, sequence, packet, _| {
            assert_eq!(sequence, 2);
            assert_eq!(packet.payload(), b"opaque");
            assert_eq!(packet.remaining_hops(), 7);
            Ok::<_, ()>(())
        }),
        Ok(Some(()))
    );
    assert_eq!(
        execution.admit_fabric(successor, receiver, now, must_not_write),
        Ok(None)
    );
    execution
        .offer_fabric(source, publisher, now, now, 3, packet(3))
        .unwrap();
    assert!(
        execution
            .retire_participant(TransportCutoffTarget {
                connection: publisher_id,
                transport: publisher_address,
            })
            .writers
            .is_empty()
    );
    assert_eq!(
        execution.admit_fabric(successor, receiver, now, must_not_write),
        Ok(None)
    );
    assert_eq!(
        execution.offer_fabric(source, publisher, now, now, 4, packet(4)),
        Err(Rejection::Binding)
    );
}
