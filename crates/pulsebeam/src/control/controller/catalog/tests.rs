use super::*;

#[test]
fn continuations_are_scoped_to_the_exact_cut_and_expire() {
    let now = Instant::now();
    let mut codec = cursor::Codec::new(now, &mut pulsebeam_runtime::rand::seeded_rng(31)).unwrap();
    let scope = Scope {
        project: *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID,
        endpoint: ParticipantId::new("viewer").unwrap(),
        room: "room".into(),
        query: 1,
    };
    let cut = CatalogCut {
        connection: ConnectionId::new(),
        authorization: 1,
        member: Some(11),
        coverage: responders::Cut {
            local: owner::Revision {
                presence: 2,
                publications: 3,
            },
            peers: Box::new([]),
        },
    };
    let position = Position {
        after: Some("canonical-last".into()),
        rows: 5,
        view_revision: 7,
    };
    let token = codec.issue(&scope, &cut, &position, now).unwrap();
    let open = |scope: &Scope, connection: ConnectionId, authorization, now| {
        codec.open(scope, connection.as_bytes(), authorization, &token, now)
    };
    let continuation = open(&scope, cut.connection, 1, now).unwrap();
    assert_eq!(continuation.position.after, position.after);
    assert_eq!(continuation.position.rows, 5);
    assert_eq!(continuation.position.view_revision, 7);
    assert_eq!(
        continuation.require_current(&codec, now, Some(&cut)),
        Ok(())
    );
    let mut presence = cut.clone();
    presence.coverage.local.presence += 1;
    let mut publications = cut.clone();
    publications.coverage.local.publications += 1;
    let mut responders = cut.clone();
    responders.coverage.peers = Box::new([(
        (pulsebeam_core::identity::NodeId::new(), NonZeroU64::MIN),
        None,
    )]);
    let mut discovery = cut.clone();
    discovery.member = Some(12);
    for changed in [presence, publications, responders, discovery] {
        assert_eq!(
            continuation.require_current(&codec, now, Some(&changed)),
            Err(wire::FailureCode::ResourceGone)
        );
    }
    for changed in [
        Scope {
            query: 2,
            ..scope.clone()
        },
        Scope {
            room: "other".into(),
            ..scope.clone()
        },
        Scope {
            endpoint: ParticipantId::new("other").unwrap(),
            ..scope.clone()
        },
        Scope {
            project: ProjectId::from_bytes([42; 16]),
            ..scope.clone()
        },
    ] {
        assert_eq!(
            open(&changed, cut.connection, 1, now).err(),
            Some(wire::FailureCode::ResourceGone)
        );
    }
    assert_eq!(
        open(&scope, ConnectionId::new(), 1, now).err(),
        Some(wire::FailureCode::ResourceGone)
    );
    assert_eq!(
        open(&scope, cut.connection, 2, now).err(),
        Some(wire::FailureCode::ResourceGone)
    );
    let expiry = now.checked_add(CURSOR_LIFETIME).unwrap();
    let before = expiry.checked_sub(Duration::from_millis(1)).unwrap();
    assert!(open(&scope, cut.connection, 1, before).is_ok());
    assert_eq!(
        open(&scope, cut.connection, 1, expiry).err(),
        Some(wire::FailureCode::ResourceGone)
    );
}
