use std::{num::NonZeroU64, time::UNIX_EPOCH};

use pulsebeam_core::{
    auth::ApiSigningKey,
    fabric::wan::{WINDOW_SPAN, Window},
    identity::NodeId,
};

use super::*;
use crate::{
    control::controller::{
        ownership::receipt::{Issuer, epoch::Trust, issue_accepted},
        peer_ownership::target_demand::Demand,
        replacement_tests::{authorization_lease, regional_origin_publisher},
    },
    link::wan_host::{SendFixture, WanTx},
};

struct Fixture {
    actor: ControllerActor,
    origin: Member,
    relay: Issuer,
    key: ApiSigningKey,
    tree: RegionTree,
    leases: Leases,
    sends: BranchSends,
    _host: SendFixture,
    tx: WanTx,
    now: Instant,
    wall: SystemTime,
    accepted_deadline: Instant,
}

impl Fixture {
    fn new() -> Self {
        let now = Instant::now();
        let wall = UNIX_EPOCH + Duration::from_secs(100);
        let (mut actor, room, publisher) = regional_origin_publisher(now, wall, 110);
        let [local, direct, relay] = std::array::from_fn(|_| Issuer {
            node: NodeId::new(),
            incarnation: NonZeroU64::MIN,
            trust_domain: [1; 16],
        });
        let [key, direct_key, relay_key] =
            [1, 2, 3].map(|seed| ApiSigningKey::from_seed([seed; 32]));
        let mut trust = Trust::new(local, key.clone(), direct, direct_key.public_key()).unwrap();
        trust.pin_peer(relay, relay_key.public_key()).unwrap();
        for (peer, signing) in [(direct, direct_key), (relay, relay_key)] {
            let remote = Trust::new(peer, signing, local, key.public_key()).unwrap();
            let view = trust
                .validate_checkpoint(
                    (peer.node, peer.incarnation),
                    NonZeroU64::MIN,
                    remote.checkpoint(),
                    now,
                    now + Duration::from_secs(10),
                )
                .unwrap();
            trust.install_checkpoint(view).unwrap();
        }
        actor.receipt_trust = Some(Authority::Provisioned(Box::new(trust)));
        let origin = Member {
            node: local.node,
            generation: local.incarnation,
        };
        let source = WanSourceWindow {
            origin: Some(origin),
            ..WanSourceWindow::from_sample(room, publisher, 42)
        };
        let live = media_permit::live_publisher(&actor, source, wall).unwrap();
        let (endpoint, claim) = (live.endpoint, live.claim);
        issue_accepted(
            actor.receipt_trust.as_deref_mut().unwrap(),
            endpoint,
            claim,
            100,
        )
        .unwrap();
        let tree: RegionTree = serde_json::from_value(serde_json::json!({
            "regions": [{"name": "stage", "members": [
                {"node": local.node, "generation": 1, "role": "router", "media_key": key.public_key()},
                {"node": direct.node, "generation": 1, "role": "edge"},
                {"node": relay.node, "generation": 1, "role": "edge"}
            ]}],
            "borders": [],
        })).unwrap();
        let (descriptor, permit) =
            media_permit::issue(&actor, &tree, origin, &key, source, wall).unwrap();
        let window = Window::new(
            publisher.emission.profile(),
            source.window_start,
            source.forms(),
            NonZeroU32::MIN,
            publisher.emission.wire_profile().1,
        )
        .unwrap();
        let accepted_deadline = now + Duration::from_secs(3);
        let (_host, network, tx) = SendFixture::new(window, accepted_deadline);
        let downstream = Member {
            node: direct.node,
            generation: direct.incarnation,
        };
        let link = Link {
            member: downstream,
            stream: NonZeroU64::MIN,
        };
        let ack = WanLiveRouteAck {
            room,
            publication: publisher.publication,
            incarnation: publisher.incarnation,
            sequence_anchor: source.sequence_anchor,
            offer_cut: None,
            rtx: None,
            window,
        };
        let branch = Lease {
            source,
            descriptor,
            permit,
            ack,
            downstream: Edge { link, network },
            visited: vec![downstream],
            border: None,
            attempt: 0,
            expires: now + TTL,
            issued_ms: 100_000,
            wall_expiry_ms: 103_000,
            permit_deadline: accepted_deadline,
            protection: None,
        };
        let mut leases = Leases::default();
        leases.inner.insert(
            (
                downstream,
                origin,
                source.scope(),
                source.window_start,
                None,
            ),
            branch,
        );
        let mut sends = BranchSends::default();
        assert!(
            sends
                .peers
                .entry(network)
                .or_default()
                .insert_test_route(
                    network,
                    SendPermit {
                        source: &source,
                        ack,
                        protected_wire_bps: None,
                        regional: Some(RegionalGrant {
                            claim,
                            downstream,
                            stream: link.stream
                        }),
                    },
                    tx.clone(),
                    false
                )
                .is_none()
        );
        Self {
            actor,
            origin,
            relay,
            key,
            tree,
            leases,
            sends,
            _host,
            tx,
            now,
            wall,
            accepted_deadline,
        }
    }

    fn replace_unrelated_relay(&mut self) {
        let authority = self.actor.receipt_trust.as_mut().unwrap();
        assert!(authority.ready());
        let Authority::Provisioned(trust) = authority else {
            unreachable!()
        };
        trust
            .advance_peer(Issuer {
                incarnation: NonZeroU64::new(2).unwrap(),
                ..self.relay
            })
            .unwrap();
        assert!(!authority.ready());
    }

    fn step(&mut self, now: Instant, wall: SystemTime) {
        self.leases.expire(now, wall);
        self.sends.step(
            &mut self.actor,
            self.origin,
            &self.leases,
            Outputs::new(),
            now,
            wall,
        );
    }

    fn branch(&mut self) -> &mut Lease {
        self.leases.inner.values_mut().next().unwrap()
    }
}

#[test]
fn regional_origin_retains_only_installed_authority_during_view_refresh() {
    let mut f = Fixture::new();
    let now = f.now;
    let wall = f.wall;
    let peer = f.branch().downstream.network;
    let source = f.branch().source;
    let claim = media_permit::live_publisher(&f.actor, source, wall)
        .unwrap()
        .claim;
    let active = f.leases.iter().next().unwrap();
    let downstream = active.downstream;
    let next = WanSourceWindow {
        origin: Some(f.origin),
        ..WanSourceWindow::from_sample(
            source.room,
            source.publisher,
            source.sequence_anchor + WINDOW_SPAN,
        )
    };
    let (descriptor, permit) =
        media_permit::issue(&f.actor, &f.tree, f.origin, &f.key, next, wall).unwrap();
    let ack = WanLiveRouteAck {
        sequence_anchor: next.sequence_anchor,
        window: Window::new(
            next.publisher.emission.profile(),
            next.window_start,
            next.forms(),
            NonZeroU32::new(2).unwrap(),
            next.publisher.emission.wire_profile().1,
        )
        .unwrap(),
        ..active.ack
    };
    let awaiting = Lease {
        source: next,
        descriptor,
        permit,
        ack,
        downstream,
        visited: active.visited.clone(),
        border: None,
        attempt: 0,
        expires: active.expires,
        issued_ms: active.issued_ms,
        wall_expiry_ms: active.wall_expiry_ms,
        permit_deadline: active.permit_deadline,
        protection: None,
    };
    let pending = SendPermit {
        source: &next,
        ack,
        protected_wire_bps: None,
        regional: Some(RegionalGrant {
            claim,
            downstream: downstream.link.member,
            stream: downstream.link.stream,
        }),
    };
    let (_host, _, pending_tx) = SendFixture::new(ack.window, f.accepted_deadline);
    let pending_cutoff = pending_tx.cutoff();
    let receipt = f
        .sends
        .peers
        .get_mut(&peer)
        .unwrap()
        .insert_test_route(peer, pending, pending_tx, true)
        .unwrap();
    receipt.send(true).unwrap();
    f.leases.inner.insert(
        (
            downstream.link.member,
            f.origin,
            next.scope(),
            next.window_start,
            None,
        ),
        awaiting,
    );
    let demand = Demand {
        label: NonZeroU32::MIN,
        incarnation: source.publisher.incarnation,
        generation: NonZeroU64::MIN,
        projection: None,
        ttl_ms: 0,
    };
    assert!(
        f.sends
            .live_output(&f.actor, peer, demand.label, demand.incarnation, now)
            .is_some()
    );

    f.replace_unrelated_relay();
    assert!(
        f.sends
            .live_output(&f.actor, peer, demand.label, demand.incarnation, now)
            .is_none()
    );
    assert!(media_permit::issue(&f.actor, &f.tree, f.origin, &f.key, source, wall).is_none());
    let later_deadline = f.accepted_deadline + Duration::from_secs(1);
    for branch in f.leases.inner.values_mut() {
        branch.expires = later_deadline;
        branch.permit_deadline = later_deadline;
        branch.wall_expiry_ms = 104_000;
    }
    f.step(now, wall);
    assert!(
        f.tx.is_live(),
        "an unrelated relay boot must not fence the installed direct send"
    );
    assert!(
        !pending_cutoff.is_live(),
        "the pending install must not become authority"
    );
    assert!(!f.sends.retired(peer, demand.label));
    assert!(f.sends.retired(peer, ack.window.ssrc()));
    assert_eq!(f.tx.expires(), f.accepted_deadline);
    f.step(f.accepted_deadline, wall + Duration::from_secs(3));
    assert!(
        !f.tx.is_live(),
        "a later demand must not extend the accepted grant"
    );
    assert!(f.sends.peers.is_empty());
}

#[test]
fn regional_origin_fences_ineligible_and_changed_grants_during_view_refresh() {
    type Invalidate = fn(&mut Fixture) -> (Instant, SystemTime);
    for (reason, invalidate) in [
        (
            "publisher authorization expiry",
            (|f: &mut Fixture| {
                let source = f.branch().source;
                let publisher = media_permit::live_publisher(&f.actor, source, f.wall).unwrap();
                let endpoint = publisher.endpoint;
                f.actor.core.registry.update_authorization(
                    &endpoint.participant,
                    source.publisher.connection,
                    authorization_lease(
                        101,
                        f.wall,
                        f.now,
                        "stage",
                        endpoint.room.room,
                        endpoint.participant,
                    ),
                );
                (f.now, f.wall + Duration::from_secs(1))
            }) as Invalidate,
        ),
        ("known lineage retirement", |f: &mut Fixture| {
            let source = f.branch().source;
            let live = media_permit::live_publisher(&f.actor, source, f.wall).unwrap();
            let (endpoint, claim) = (live.endpoint, live.claim);
            f.actor
                .receipt_trust
                .as_deref_mut()
                .unwrap()
                .retire(endpoint, claim);
            (f.now, f.wall)
        }),
        ("changed route window", |f: &mut Fixture| {
            let branch = f.branch();
            branch.ack.window = branch
                .ack
                .window
                .repair_window(branch.source.sequence_anchor, NonZeroU32::new(2).unwrap())
                .unwrap();
            (f.now, f.wall)
        }),
        ("downstream boot", |f: &mut Fixture| {
            f.branch().downstream.link.member.generation = NonZeroU64::new(2).unwrap();
            (f.now, f.wall)
        }),
        ("association cutoff", |f: &mut Fixture| {
            f.tx.cutoff().fence();
            (f.now, f.wall)
        }),
    ] {
        let mut f = Fixture::new();
        f.replace_unrelated_relay();
        let (now, wall) = invalidate(&mut f);
        f.step(now, wall);
        assert!(!f.tx.is_live(), "{reason}");
        assert!(f.sends.peers.is_empty(), "{reason}");
    }
}
