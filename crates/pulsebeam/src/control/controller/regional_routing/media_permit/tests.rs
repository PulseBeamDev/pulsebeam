use std::{num::NonZeroU64, time::Duration};

use pulsebeam_core::{fabric::wan::WINDOW_SPAN, identity::NodeId};
use pulsebeam_proto::state::{DataDelivery, DataTrack, track::Kind};

use super::*;
use crate::{
    entity::{ConnectionId, ProjectId, ProjectRoomKey, RoomId},
    fabric::Emission,
    fabric::PublisherAnchor,
};

#[test]
fn media_permit_pins_origin_incarnation_scope_window_descriptor_and_expiry() {
    let origin_key = ApiSigningKey::from_seed([1; 32]);
    let gateway_key = ApiSigningKey::from_seed([2; 32]);
    let origin = Member {
        node: NodeId::new(),
        generation: NonZeroU64::MIN,
    };
    let [gateway, other_gateway, child_in, child_router, child_out] =
        std::array::from_fn(|_| Member {
            node: NodeId::new(),
            generation: NonZeroU64::MIN,
        });
    let alternate_path = [other_gateway, child_in, child_router, child_out];
    let tree_for = |generation, key| {
        serde_json::from_value(serde_json::json!({
            "regions": [
                {"name":"region", "members":[
                    {"node":origin.node, "generation":generation, "role":"router", "media_key":key},
                    {"node":gateway.node, "generation":1, "role":"gateway"},
                    {"node":other_gateway.node, "generation":1, "role":"gateway"}
                ]},
                {"name":"child", "parent":"region", "members":[
                    {"node":child_in.node, "generation":1, "role":"gateway"},
                    {"node":child_router.node, "generation":1, "role":"router"},
                    {"node":child_out.node, "generation":1, "role":"gateway"}
                ]}
            ],
            "borders":[
                {"child":child_in.node, "parent":other_gateway.node},
                {"child":child_out.node, "parent":gateway.node}
            ]
        }))
        .unwrap()
    };
    let tree = tree_for(1, Some(origin_key.public_key()));
    let endpoint = EndpointKey {
        participant: ParticipantId::new("alice").unwrap(),
        room: ProjectRoomKey {
            project: ProjectId::new(),
            room: RoomId::new("room").unwrap(),
        },
    };
    let track = TrackId::new("feed").unwrap();
    let connection = ConnectionId::new();
    let publisher = PublisherAnchor {
        connection,
        publication: crate::entity::fixture_publication(connection, TrackKind::Data, "feed"),
        emission: Emission::opaque(DataTrack::topic(DataDelivery::Latest)).unwrap(),
        incarnation: NonZeroU64::new(7).unwrap(),
    };
    let source = WanSourceWindow {
        origin: Some(origin),
        ..WanSourceWindow::from_sample(endpoint.room, publisher, WINDOW_SPAN + 42)
    };
    let descriptor = Track {
        publication_id: publisher.publication.as_str(),
        room_id: endpoint.room.room.as_str().into(),
        participant_id: endpoint.participant.as_str().into(),
        track_id: track.as_str().into(),
        kind: Some(Kind::Data(DataTrack::topic(DataDelivery::Latest))),
    };
    let assertion = SourceAssertion {
        endpoint,
        track,
        descriptor: &descriptor,
        source,
    };
    let now = UNIX_EPOCH + Duration::from_secs(10);
    let until = 11_000;
    let permit = sign(&tree, &origin_key, assertion, now, until).unwrap();
    let check = |tree: &RegionTree, member, endpoint, descriptor: &Track, payload: &[u8], time| {
        verify(tree, member, endpoint, track, descriptor, payload, time)
    };
    let live = check(&tree, origin, endpoint, &descriptor, &permit, now).unwrap();
    assert_eq!(live.source, source);
    assert_eq!(live.expires_ms, until);

    use crate::control::{
        controller::{
            native_service::{InterestOwner, MediaInterest},
            regional_routing::{media_client::Demand, media_read::Row},
        },
        permissions::{Component, SubscriptionSelector},
    };
    use pulsebeam_core::auth::grants::{Action, Grant, GrantSet};
    use pulsebeam_runtime::time::Instant;

    let interest = |project, participant| MediaInterest {
        owner: (ConnectionId::new(), InterestOwner::Resource(1)),
        authorization: 1,
        expires_unix: u64::MAX,
        wants_media: true,
        project,
        selector: SubscriptionSelector {
            project: Component::Literal(project),
            room: Component::Literal(endpoint.room.room),
            participant: Component::Literal(ParticipantId::new(participant).unwrap()),
            kind: Component::Any,
            track: Component::Any,
        },
        scope: GrantSet::new(vec![
            Grant::new(
                vec!["room".into()],
                vec![Action::Subscribe],
                None,
                None,
                None,
            )
            .unwrap(),
        ])
        .unwrap()
        .subscribe_scope(None, Some(participant), None, None)
        .unwrap(),
    };
    let demand = |interests: &[MediaInterest]| {
        Demand::verify(
            &tree,
            origin,
            interests,
            Row::new(&descriptor, permit.clone()),
            Instant::now(),
            now,
        )
    };
    let verified = demand(&[interest(endpoint.room.project, "alice")]).unwrap();
    assert_eq!(verified.source, source);
    assert_eq!(verified.descriptor, descriptor);
    assert_eq!(verified.permit, permit);
    assert!(demand(&[interest(endpoint.room.project, "bob")]).is_none());
    assert!(demand(&[interest(ProjectId::new(), "alice")]).is_none());
    assert!(demand(&[]).is_none());
    super::super::media_client::check_attachment_limit(
        origin,
        || interest(endpoint.room.project, "alice"),
        |owners, offset| {
            let at = now + Duration::from_millis(offset);
            let renewed = sign(&tree, &origin_key, assertion, at, until).unwrap();
            Demand::verify(
                &tree,
                origin,
                owners,
                Row::new(&descriptor, renewed),
                Instant::now(),
                at,
            )
            .unwrap()
        },
    );
    check_branch(&tree, gateway, alternate_path, assertion, &permit, now);

    let video_source = WanSourceWindow {
        publisher: PublisherAnchor {
            publication: crate::entity::fixture_publication(connection, TrackKind::Video, "feed"),
            emission: Emission::new(
                pulsebeam_core::fabric::Profile::H264,
                &[pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor],
            )
            .unwrap(),
            ..publisher
        },
        ..source
    };
    let video_descriptor = Track {
        publication_id: video_source.publisher.publication.as_str(),
        kind: Some(Kind::Video(pulsebeam_proto::state::VideoTrack {
            guarantees_video_dd: true,
            ..Default::default()
        })),
        ..descriptor.clone()
    };
    let video = SourceAssertion {
        descriptor: &video_descriptor,
        source: video_source,
        ..assertion
    };
    let video_permit = sign(&tree, &origin_key, video, now, until).unwrap();
    check_branch(&tree, gateway, alternate_path, video, &video_permit, now);

    assert!(
        check(
            &tree,
            origin,
            endpoint,
            &descriptor,
            &permit,
            now + Duration::from_secs(1)
        )
        .is_none()
    );
    assert!(
        check(
            &tree,
            origin,
            endpoint,
            &descriptor,
            &permit,
            now - Duration::from_millis(1)
        )
        .is_none()
    );
    assert!(check(&tree, gateway, endpoint, &descriptor, &permit, now).is_none());
    assert!(
        check(
            &tree_for(1, None),
            origin,
            endpoint,
            &descriptor,
            &permit,
            now
        )
        .is_none()
    );
    assert!(
        check(
            &tree_for(2, Some(origin_key.public_key())),
            origin,
            endpoint,
            &descriptor,
            &permit,
            now
        )
        .is_none()
    );
    assert!(sign(&tree, &gateway_key, assertion, now, until).is_none());
    assert!(
        sign(
            &tree,
            &origin_key,
            SourceAssertion {
                source: WanSourceWindow {
                    offer_cut: Some(NonZeroU64::MIN),
                    ..source
                },
                ..assertion
            },
            now,
            until
        )
        .is_none()
    );
    let another = EndpointKey {
        room: ProjectRoomKey {
            project: ProjectId::new(),
            ..endpoint.room
        },
        ..endpoint
    };
    assert!(check(&tree, origin, another, &descriptor, &permit, now).is_none());
    let mismatch = Track {
        kind: Some(Kind::Data(DataTrack::topic(DataDelivery::Lossy))),
        ..descriptor.clone()
    };
    assert!(check(&tree, origin, endpoint, &mismatch, &permit, now).is_none());
    let (signed, signature) = permit.split_at(permit.len() - SIGNATURE_BYTES);
    let mut altered = DOMAIN.to_vec();
    let mut body: Statement = serde_json::from_slice(&signed[DOMAIN.len()..]).unwrap();
    body.source = WanSourceWindow {
        sequence_anchor: source.sequence_anchor + 1,
        ..source
    }
    .into();
    serde_json::to_writer(&mut altered, &body).unwrap();
    altered.extend_from_slice(signature);
    assert!(check(&tree, origin, endpoint, &descriptor, &altered, now).is_none());
}

fn check_branch(
    tree: &RegionTree,
    downstream: Member,
    [other_gateway, child_in, child_router, child_out]: [Member; 4],
    assertion: SourceAssertion<'_>,
    permit: &[u8],
    wall: SystemTime,
) {
    use crate::control::controller::{
        peer_ownership::relay::fabric::WanLiveRouteAck,
        regional_routing::{
            Link,
            forwarding::{Arrival, Forwarding, Links, Router},
            frames::{Frame, HOPS, Request},
            media_branch::{self, Edge, Leases, ProtectionPath},
            media_read::Row,
        },
    };
    use pulsebeam_core::fabric::wan::Window;
    use pulsebeam_link::LinkControl;
    use pulsebeam_runtime::time::Instant;
    use std::num::NonZeroU32;

    struct Direct(Link);
    impl Links for Direct {
        fn first_local_hop(&self, to: Member) -> Option<Member> {
            (to == self.0.member).then_some(to)
        }
        fn link(&self, to: Member) -> Option<Link> {
            (to == self.0.member).then_some(self.0)
        }
        fn send(&self, _: Link, _: Box<[u8]>, _: Instant) -> bool {
            false
        }
    }

    let source = assertion.source;
    let target = source.origin.unwrap();
    let local = target;
    let link = Link {
        member: downstream,
        stream: NonZeroU64::MIN,
    };
    let mut control = LinkControl::new().unwrap();
    let edge = Edge {
        link,
        network: control.reserve_network_id().unwrap(),
    };
    let router = Router {
        local,
        tree,
        links: Direct(link),
    };
    let ack = WanLiveRouteAck {
        room: source.room,
        publication: source.publisher.publication,
        incarnation: source.publisher.incarnation,
        sequence_anchor: source.sequence_anchor,
        offer_cut: None,
        rtx: NonZeroU32::new(3).unwrap(),
        window: Window::new(
            source.publisher.emission.profile(),
            source.window_start,
            source.forms(),
            NonZeroU32::MIN,
            source.publisher.emission.wire_profile().1,
        )
        .unwrap(),
    };
    let now = Instant::now();
    let mut fwd = Forwarding::default();
    let mut leases = Leases::default();
    let mut deliver = |from, ack, visited, protection, budget, permit: &[u8], wall| {
        let body = media_branch::encode(
            Row::new(assertion.descriptor, permit.into()),
            ack,
            visited,
            protection,
        )
        .unwrap();
        let frame = Frame::Branch(Request {
            target,
            border: None,
            budget,
            attempt: 0,
            payload: &body,
        })
        .encode()
        .unwrap();
        if let Some(Arrival::Branch(request)) = fwd.receive(&router, from, &frame, now) {
            let _ = leases.receive(tree, local, edge, request, now, wall);
        }
        (leases.iter().count(), leases.protected().count())
    };
    assert_eq!(
        deliver(
            Link {
                stream: NonZeroU64::new(2).unwrap(),
                ..link
            },
            ack,
            vec![downstream],
            None,
            HOPS,
            permit,
            wall,
        ),
        (0, 0),
        "wrong stream"
    );
    assert_eq!(
        deliver(link, ack, vec![downstream], None, HOPS - 1, permit, wall),
        (0, 0),
        "wrong budget"
    );
    assert_eq!(
        deliver(link, ack, vec![downstream], None, HOPS, &[], wall),
        (0, 0),
        "missing signed source"
    );
    assert_eq!(
        deliver(
            link,
            ack,
            vec![downstream],
            None,
            HOPS,
            permit,
            wall + Duration::from_secs(1)
        ),
        (0, 0),
        "permit at expiry"
    );
    let mut deliver = |ack, visited: Vec<Member>, protection| {
        let budget = HOPS + 1 - u8::try_from(visited.len()).unwrap();
        deliver(link, ack, visited, protection, budget, permit, wall)
    };
    assert_eq!(
        deliver(ack, vec![other_gateway], None),
        (0, 0),
        "wrong downstream"
    );
    assert_eq!(
        deliver(ack, vec![local, downstream], None),
        (0, 0),
        "visited local"
    );
    assert_eq!(
        deliver(ack, vec![child_in, downstream], None),
        (0, 0),
        "unpinned border"
    );
    assert_eq!(
        deliver(
            ack,
            vec![other_gateway, child_in, child_router, child_out, downstream],
            None
        ),
        (0, 0),
        "an adjacent and simple path that takes a border away from the origin"
    );
    let stale_window = Window::new(
        ack.window.profile(),
        source.window_start - WINDOW_SPAN,
        ack.window.forms(),
        ack.window.ssrc(),
        ack.window.emission(),
    )
    .unwrap();
    for stale in [
        WanLiveRouteAck {
            sequence_anchor: ack.sequence_anchor - 1,
            ..ack
        },
        WanLiveRouteAck {
            window: stale_window,
            ..ack
        },
    ] {
        assert_eq!(
            deliver(stale, vec![downstream], None),
            (0, 0),
            "stale ACK/window"
        );
    }
    assert_eq!(
        deliver(
            ack,
            vec![child_in, child_router, child_out, downstream],
            None
        ),
        (1, 0),
        "a border taken toward the origin"
    );
    assert_eq!(deliver(ack, vec![downstream], None), (1, 0));
    let protection = ProtectionPath::new(vec![downstream, local], NonZeroU64::MIN);
    assert_eq!(deliver(ack, vec![downstream], protection.clone()), (1, 0));
    let distinct = WanLiveRouteAck {
        rtx: NonZeroU32::new(4).unwrap(),
        window: Window::new(
            source.publisher.emission.profile(),
            source.window_start,
            source.forms(),
            NonZeroU32::new(2).unwrap(),
            source.publisher.emission.wire_profile().1,
        )
        .unwrap(),
        ..ack
    };
    let protected_count = usize::from(ack.window.profile().is_video());
    assert_eq!(
        deliver(distinct, vec![downstream], protection.clone()),
        (1, protected_count)
    );
    if protected_count == 1 {
        let changed_rate =
            ProtectionPath::new(vec![downstream, local], NonZeroU64::new(2).unwrap());
        assert_eq!(deliver(distinct, vec![downstream], changed_rate), (1, 1));
        let protected = leases.protected().next().unwrap();
        assert_eq!(protected.ack, distinct);
        assert_eq!(protected.protection, protection);
    }
    let lease = leases.iter().next().unwrap();
    assert_eq!(lease.downstream.network, edge.network);
    assert_eq!(lease.ack, ack);
    assert_eq!(lease.source, source);
    leases.expire(now + Duration::from_secs(1), wall + Duration::from_secs(1));
    assert_eq!(leases.iter().count(), 0);
    assert_eq!(leases.protected().count(), 0);

    let replacement = Edge {
        link: Link {
            stream: NonZeroU64::new(2).unwrap(),
            ..link
        },
        network: control.reserve_network_id().unwrap(),
    };
    let branch = |ack| {
        media_branch::encode(
            Row::new(assertion.descriptor, permit.into()),
            ack,
            vec![downstream],
            None,
        )
        .unwrap()
    };
    let old_now = now;
    let now = old_now + Duration::from_millis(1);
    let receive = |leases: &mut Leases, from, payload: &[u8], now| {
        leases
            .receive(
                tree,
                local,
                from,
                Request {
                    target,
                    border: None,
                    budget: HOPS,
                    attempt: 0,
                    payload,
                },
                now,
                wall,
            )
            .is_some()
    };
    assert!(receive(&mut leases, edge, &branch(ack), old_now));
    assert!(receive(&mut leases, replacement, &branch(distinct), now));
    let withdraw_old = media_branch::withdraw(ack).unwrap();
    let withdraw_current = media_branch::withdraw(distinct).unwrap();
    for (from, withdraw) in [(replacement, &withdraw_old), (edge, &withdraw_current)] {
        assert!(!receive(&mut leases, from, withdraw, now));
        let mut active = leases.iter();
        let current = active.next().unwrap();
        assert_eq!(current.ack, distinct);
        assert!(current.downstream == replacement);
        assert!(active.next().is_none());
    }
    for _ in 0..2 {
        assert!(!receive(&mut leases, replacement, &withdraw_current, now));
        assert!(leases.iter().next().is_none());
    }
}
