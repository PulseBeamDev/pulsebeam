use super::*;
use crate::{
    cluster::fabric::{provision::Id, session::fixture::loopback_pair},
    fabric::{Control, Emission},
};
use ownership::observations::{EndpointFact, PublicationFact};
use pulsebeam_core::fabric::Profile;
use pulsebeam_endpoint::client::ingress::RtpSourceEncoding;
use pulsebeam_runtime::sync::CancellationToken;
use std::num::{NonZeroU64, NonZeroUsize};
use wire::{control_selector_page_result::Outcome, datagram};

fn selector(
    actor: &mut ControllerActor,
    endpoint: &mut handoff::EndpointHandoff,
    reference: u64,
    active: bool,
) {
    use wire::control_intent::{Action, Retire};
    let action = if active {
        Action::Selector(wire::ControlSelector {
            spec: Some(Default::default()),
            enabled: Some(true),
        })
    } else {
        Action::Retire(Retire {})
    };
    request_receiver(
        actor,
        endpoint,
        &wire::ResourceRequest {
            generation: 1,
            intent: Some(wire::ControlIntent {
                resource: reference,
                revision: if active { 1 } else { 2 },
                action: Some(action),
            }),
            attachment: None,
        },
    );
    let observation = datagram::decode_resource_observation(
        &endpoint.output_datagram().unwrap(),
        datagram::MAX_CONTROL_BYTES,
    )
    .unwrap()
    .result
    .unwrap();
    assert_eq!(observation.resource, reference);
    assert!(
        matches!(
            observation.outcome,
            Some(
                wire::control_result::Outcome::Selector(_)
                    | wire::control_result::Outcome::Retired(_)
            )
        ),
        "{observation:?}"
    );
}

fn page(
    actor: &mut ControllerActor,
    endpoint: &mut handoff::EndpointHandoff,
    reference: u64,
) -> Outcome {
    let request = wire::ControlSelectorPageRequest {
        request: 1,
        grant_revision: 2,
        resource: reference,
        revision: 1,
        ..Default::default()
    };
    assert!(
        endpoint.input_datagram(
            &datagram::encode_selector_page_request(&request, datagram::MAX_CONTROL_BYTES).unwrap()
        ) == pulsebeam_endpoint::client::native::handoff::InputStatus::Queued
    );
    actor.service_native_connections();
    datagram::decode_selector_page_result(
        &endpoint.output_datagram().unwrap(),
        datagram::MAX_CONTROL_BYTES,
    )
    .unwrap()
    .outcome
    .unwrap()
}

async fn refresh(viewer: &mut ControllerActor, phase: &str) {
    assert!(
        pulsebeam_runtime::time::timeout(Duration::from_secs(3), viewer.native_ready_rx.readable())
            .await
            .unwrap_or_else(|_| panic!("no selector wake for {phase}"))
    );
    viewer.service_native_connections();
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn wildcard_subscribe_wakes_on_the_matching_declaration_and_withdraws_without_demand() {
    let room = ProjectRoomKey::fixture(RoomId::new("catalog-source").unwrap());
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let [origin, leaf] = loopback_pair(
        dirs.each_ref().map(tempfile::TempDir::path),
        room.fabric_namespace(),
        NonZeroUsize::new(4).unwrap(),
        false,
    )
    .await
    .unwrap();
    let mut publisher = actor();
    publisher.lifecycle = TrackLifecycle::with_publishers(Some(origin.registrar().unwrap()));
    let track = publish_catalog_audio(&mut publisher, room);
    let meta = track.meta();
    let id = meta.id.publication_id();
    let mut viewer = actor();
    viewer.lifecycle = TrackLifecycle::with_publishers(Some(leaf.registrar().unwrap()));
    let (_, connection, lease, mut client) = register_viewer_at(
        &mut viewer,
        room.project,
        connection_id(200),
        crate::control::fixture::web_resources(),
    );
    viewer
        .native_connections
        .get_mut(&connection)
        .unwrap()
        .handler
        .model
        .identify(room.project, connection);

    let mut authorization = *lease.authority;
    authorization.expiry = crate::entity::fixture_authorization_expiry();
    let renew = |viewer: &mut ControllerActor, expected_revision, authorization| {
        viewer
            .replace_authorization(
                ReplaceAuthorization {
                    authorization,
                    connection_id: connection,
                    expected_revision,
                },
                SystemTime::now(),
                Instant::now(),
            )
            .unwrap();
        viewer.service_native_connections();
    };
    authorization.grants = serde_json::from_value(serde_json::json!([
        {"rooms":["viewer-room"], "allow":["join"]},
        {"rooms":["catalog-source"], "participant":"publisher", "label":"events", "allow":["subscribe"]}
    ])).unwrap();
    renew(&mut viewer, 1, authorization.clone());

    // The independently authenticated publication fact cannot complete a selector.
    let boot = origin.boot();
    let session = viewer
        .peer_ownership
        .open(boot.node_id(), NonZeroU64::new(boot.generation()).unwrap())
        .unwrap();
    let endpoint = EndpointKey {
        room,
        participant: meta.origin,
    };
    let fact = EndpointFact {
        claim: meta.connection_id,
        publications: Box::new([PublicationFact::from_track(&track).unwrap()]),
    };
    let now = Instant::now();
    viewer
        .peer_ownership
        .snapshot(
            session,
            NonZeroU64::MIN,
            Box::new([(endpoint, fact)]),
            now,
            now + Duration::from_secs(30),
        )
        .unwrap();
    viewer.reconcile_peer_sources(endpoint, now);
    assert!(viewer.lifecycle.source_exact(room, meta.id).is_some());
    selector(&mut viewer, &mut client, RECEIVER, true);
    selector(&mut viewer, &mut client, RECEIVER + 1, true);
    assert_eq!(
        page(&mut viewer, &mut client, RECEIVER),
        Outcome::Pending(true)
    );

    let stop = CancellationToken::new();
    let low = Id(NonZeroU64::MIN);
    let high = Id(NonZeroU64::new(2).unwrap());
    let idle = || {
        assert!(origin.router(low).unwrap().demands().upstream(id).is_none());
        assert!(leaf.router(high).unwrap().demands().upstream(id).is_none());
    };
    let scenario = async {
        refresh(&mut viewer, "initial local cut").await;
        assert!(
            matches!(page(&mut viewer, &mut client, RECEIVER), Outcome::Page(p) if p.matches.is_empty())
        );
        let (_control, actor, _driver) = Control::fixture(meta.id);
        let audio = actor
            .publisher(Emission::new(Profile::Opus, &[]).unwrap(), None)
            .unwrap();
        publisher
            .lifecycle
            .set_local_rtp_source_ready(
                meta,
                RtpSourceEncoding {
                    primary: 1_u32.into(),
                    rid: None,
                    payload_type: 111_u8.into(),
                },
                audio.source(),
                &publisher.core.registry,
            )
            .unwrap();
        refresh(&mut viewer, "publication").await;
        for reference in [RECEIVER, RECEIVER + 1] {
            let outcome = page(&mut viewer, &mut client, reference);
            let Outcome::Page(page) = outcome else {
                panic!("{outcome:?}")
            };
            assert_eq!(page.total, 1);
            assert_eq!(page.matches[0].participant_id, "publisher");
            assert_eq!(page.matches[0].track_id, "events");
        }
        idle();
        // The client's wildcard was narrowed before Interest left the receiver.
        let projected = |key: &str| {
            let record = crate::cluster::fabric::Declare {
                namespace_id: room.fabric_namespace(),
                key: key.into(),
                ..Default::default()
            };
            origin
                .router(low)
                .unwrap()
                .interests()
                .matching_owners(&record)
                .contains(&2)
        };
        assert!(projected("publisher/audio/events"));
        assert!(!projected("other/audio/events"));
        assert!(!projected("publisher/audio/private"));
        selector(&mut viewer, &mut client, RECEIVER, false);
        let ticket = leaf.disable(2, 1, |_, _| {}).unwrap();
        refresh(&mut viewer, "session loss").await;
        assert!(
            matches!(page(&mut viewer, &mut client, RECEIVER + 1), Outcome::Page(p) if p.matches.is_empty())
        );
        assert!(viewer.lifecycle.source_exact(room, meta.id).is_some());
        leaf.restore(ticket, 1232, 1232, |_, _| {}).unwrap();
        refresh(&mut viewer, "restored supply").await;
        assert!(
            matches!(page(&mut viewer, &mut client, RECEIVER + 1), Outcome::Page(p) if p.total == 1)
        );
        idle();
        authorization.grants = serde_json::from_value(serde_json::json!([
            {"rooms":["viewer-room"], "allow":["join"]},
            {"rooms":["catalog-source"], "allow":["discover"]}
        ]))
        .unwrap();
        renew(&mut viewer, 2, authorization);
        while leaf
            .router(high)
            .unwrap()
            .declarations()
            .supply(id)
            .is_some()
        {
            pulsebeam_runtime::task::yield_now().await;
        }
        idle();
        stop.cancel();
    };
    let (a, b, ()) = pulsebeam_runtime::time::timeout(Duration::from_secs(10), async {
        pulsebeam_runtime::join!(
            origin.run(stop.clone(), |_, _| {}),
            leaf.run(stop.clone(), |_, _| {}),
            scenario
        )
    })
    .await
    .unwrap();
    a.unwrap();
    b.unwrap();
}
