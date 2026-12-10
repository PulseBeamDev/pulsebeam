use pulsebeam_core::identity;
use pulsebeam_proto::{
    native_lite::{
        AssociationRole, ControlBinding, DirectionCapabilities, DirectionalCapabilities,
        ProfileTable, UdpAssociation,
    },
    state::{ControlOwnershipResult, SuccessorReceipt, datagram},
};
use serde_json::json;

use super::*;
use crate::lite_control::{LiteControl, Update};

pub(crate) const ENDPOINT: &str = "https://edge.example:8443";
pub(crate) const POST_URI: &str = "https://edge.example:8443/api/v1/native/lite";
const KEY: &str = "00000000-0000-4000-8000-0000000000ab";
const NEXT_KEY: &str = "00000000-0000-4000-8000-0000000000ac";
pub(crate) const TOKEN: &str = "first.credential";
pub(crate) const SUBJECT: &str = "participant-2";
pub(crate) const ROOM: &str = "actual_Room";
pub(crate) const LOCATION: &str = "/resource%2Fopaque%2fhandle?b=%2b&a=1&a=2";
pub(crate) const SUCCESSOR_LOCATION: &str = "/other-session?alias=%2f";
const BUDGET: usize = datagram::MAX_CONTROL_BYTES;
pub(crate) const PROOF: [u8; 5] = [7, 255, 0, 31, 13];

fn association(role: AssociationRole, ufrag: &str) -> UdpAssociation {
    UdpAssociation::new(
        role,
        ufrag.into(),
        "validlengthpasswordvalue".into(),
        [83; 32],
        vec!["192.0.2.1:4567".parse().unwrap()],
    )
    .unwrap()
}

pub(crate) fn create(ufrag: &str) -> Create {
    let direction = DirectionCapabilities {
        rtp: Default::default(),
        extension_forms: Vec::new(),
        byte_record: None,
    };
    Create {
        room: ROOM.into(),
        association: association(AssociationRole::Client, ufrag),
        capabilities: DirectionalCapabilities {
            client_to_edge: direction.clone(),
            edge_to_client: direction,
        },
        successor_receipt: None,
    }
}

fn offer() -> CreateAttempt {
    CreateAttempt::new(ENDPOINT, TOKEN, Some(SUBJECT), KEY, create("old1")).unwrap()
}

pub(crate) fn id(last: u8) -> ConnectionId {
    let mut bytes = [0; 16];
    bytes[6] = 0x70;
    bytes[8] = 0x80;
    bytes[15] = last;
    ConnectionId::from_server(identity::ConnectionId::from_bytes(bytes).as_str())
}

pub(crate) fn answer(instance: u8, location: &str, effective_uri: Option<&str>) -> HttpResponse {
    let bootstrap = Bootstrap {
        room_id: ROOM.into(),
        participant_id: SUBJECT.into(),
        connection_id: id(instance).as_str().into(),
        association: association(AssociationRole::Edge, "edge"),
        control: ControlBinding {
            client: [1001, 1002],
            edge: [2001, 2002],
            payload_type: 120,
            repair_payload_type: 121,
            mid_extension_id: 3,
        },
        profiles: ProfileTable::new(Vec::new()).unwrap(),
    };
    HttpResponse {
        effective_uri: effective_uri.map(String::from),
        status: 201,
        headers: vec![header("location", location.into())],
        body: serde_json::to_vec(&bootstrap).unwrap(),
    }
}

#[test]
fn exact_post_replay_and_actual_resource_identity() {
    let attempt = offer();
    let original = attempt.request().clone();
    assert_eq!(original.method, HttpMethod::Post);
    assert_eq!(original.uri, POST_URI);
    assert_eq!(
        original.headers,
        [
            header("Authorization", format!("Bearer {TOKEN}")),
            header("Idempotency-Key", KEY.into()),
            header("Content-Type", "application/json".into()),
            header("Accept-Encoding", "identity".into()),
        ]
    );
    let decoded: Create = serde_json::from_slice(&original.body).unwrap();
    assert_eq!(decoded.room, ROOM);
    assert!(decoded.successor_receipt.is_none());
    assert_eq!(original.body, serde_json::to_vec(&create("old1")).unwrap());
    let mut sent = original.clone();
    sent.body.clear();
    sent.headers.clear();
    assert_eq!(attempt.request(), &original);

    let reply = answer(33, LOCATION, Some(POST_URI));
    for _ in 0..2 {
        let Created { session, bootstrap } = attempt.accept(&reply).unwrap();
        assert_eq!(session.connection_id(), &id(33));
        assert_eq!(bootstrap.connection_id, id(33).as_str());
        assert_eq!(bootstrap.participant_id, SUBJECT);
        assert_eq!(bootstrap.room_id, ROOM);
        assert_eq!(session.location(), format!("{ENDPOINT}{LOCATION}"));
        let patch = session
            .patch("new.token", NonZeroU64::new(7).unwrap())
            .unwrap();
        let delete = session.delete(TOKEN).unwrap();
        assert_eq!(
            patch,
            HttpRequest {
                method: HttpMethod::Patch,
                uri: format!("{ENDPOINT}{LOCATION}"),
                headers: vec![
                    header("Authorization", "Bearer new.token".into()),
                    header("If-Match", "\"auth-7\"".into())
                ],
                body: Vec::new(),
            }
        );
        assert_eq!(
            delete,
            HttpRequest {
                method: HttpMethod::Delete,
                uri: patch.uri,
                headers: vec![header("Authorization", format!("Bearer {TOKEN}"))],
                body: Vec::new(),
            }
        );
    }
}

#[test]
fn validates_the_authenticated_identity_not_location_text() {
    let attempt = offer();
    for (field, substitute) in [
        ("room_id", json!("other_room")),
        ("participant_id", json!("Other_Subject")),
        ("connection_id", json!(id(33).as_str().to_ascii_lowercase())),
        ("connection_id", json!("conn_000000000000000000000000000")),
    ] {
        let mut reply = answer(33, LOCATION, None);
        let mut value: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
        value[field] = substitute;
        reply.body = serde_json::to_vec(&value).unwrap();
        assert!(
            matches!(attempt.accept(&reply), Err(Error::Identity)),
            "{field}"
        );
    }
    assert!(matches!(
        CreateAttempt::new(ENDPOINT, TOKEN, Some("not canonical"), KEY, create("old1")),
        Err(Error::Identity)
    ));
}

#[test]
fn rejects_redirects_cross_origin_locations_and_invalid_answers() {
    let attempt = offer();
    for location in [
        "https://other.example/opaque",
        "//edge.example:8443/resource",
        "http://edge.example:8443/opaque",
        "/opaque#fragment",
        "",
    ] {
        assert!(
            matches!(
                attempt.accept(&answer(1, location, None)),
                Err(Error::Location)
            ),
            "{location}"
        );
    }
    let same_origin = format!("{ENDPOINT}{LOCATION}");
    assert_eq!(
        attempt
            .accept(&answer(1, &same_origin, None))
            .unwrap()
            .session
            .location(),
        same_origin
    );
    for effective in [
        "https://other.example/api/v1/native/lite",
        "https://edge.example:8443/api/v1/native/lite?redirect=1",
    ] {
        assert!(matches!(
            attempt.accept(&answer(1, LOCATION, Some(effective))),
            Err(Error::Redirect)
        ));
    }
    let mut reply = answer(1, LOCATION, None);
    reply.status = 307;
    assert!(matches!(attempt.accept(&reply), Err(Error::Status(307))));
    reply.status = 201;
    reply.headers.push(header("LOCATION", LOCATION.into()));
    assert!(matches!(attempt.accept(&reply), Err(Error::Location)));
    reply.headers.pop();
    reply.body.pop();
    assert!(matches!(attempt.accept(&reply), Err(Error::Body)));
    reply.body = vec![b' '; MAX_ANSWER_BYTES + 1];
    assert!(matches!(attempt.accept(&reply), Err(Error::Body)));
}

pub(crate) fn reply(connection: &ConnectionId) -> AuthenticatedOwnership<'_> {
    let mut control = LiteControl::default();
    let now = std::time::Duration::ZERO;
    control
        .connect_shared(1, core::num::NonZeroU64::MIN, BUDGET, None, now)
        .unwrap();
    control.request_ownership(1, now).unwrap();
    let sent = control.poll(now).unwrap().unwrap();
    let query = datagram::decode_ownership_request(&sent.payload, BUDGET).unwrap();
    let payload = datagram::encode_ownership_result(
        &ControlOwnershipResult {
            request: query.request,
            successor: Some(SuccessorReceipt {
                proof: PROOF.to_vec(),
                expires_at_unix_seconds: 11,
            }),
            ..Default::default()
        },
        BUDGET,
    )
    .unwrap();
    let Some(Update::Ownership(Some(proof))) = control.receive(1, &payload, now) else {
        panic!("expected authenticated proof");
    };
    AuthenticatedOwnership { connection, proof }
}

#[test]
fn successor_binds_current_connection_and_requires_fresh_key() {
    // A host without an externally supplied subject pins the one accepted by HTTPS.
    let predecessor = CreateAttempt::new(ENDPOINT, TOKEN, None, KEY, create("old1")).unwrap();
    let session = predecessor
        .accept(&answer(1, LOCATION, None))
        .unwrap()
        .session;
    let source = id(1);
    assert!(matches!(
        session.successor(reply(&id(2)), 10, TOKEN, NEXT_KEY, create("new1")),
        Err(Error::Predecessor)
    ));
    assert!(matches!(
        session.successor(reply(&source), 11, TOKEN, NEXT_KEY, create("new1")),
        Err(Error::Predecessor)
    ));
    assert!(matches!(
        session.successor(
            reply(&source),
            10,
            TOKEN,
            &KEY.to_uppercase(),
            create("new1")
        ),
        Err(Error::Key)
    ));
    let mut untrusted = create("new1");
    untrusted.successor_receipt = Some(PROOF.to_vec());
    assert!(matches!(
        CreateAttempt::new(ENDPOINT, TOKEN, Some(SUBJECT), KEY, untrusted),
        Err(Error::Predecessor)
    ));

    let successor = session
        .successor(
            reply(&source),
            10,
            "fresh.credential",
            NEXT_KEY,
            create("new1"),
        )
        .unwrap();
    let request = successor.request();
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(request.uri, predecessor.request().uri);
    assert!(
        request
            .headers
            .contains(&header("Idempotency-Key", NEXT_KEY.into()))
    );
    assert!(
        request
            .headers
            .contains(&header("Authorization", "Bearer fresh.credential".into()))
    );
    let decoded: Create = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(decoded.successor_receipt.as_deref(), Some(PROOF.as_slice()));
    assert!(matches!(
        successor.accept(&answer(1, SUCCESSOR_LOCATION, None)),
        Err(Error::Identity)
    ));
    assert!(matches!(
        successor.accept(&answer(2, LOCATION, None)),
        Err(Error::Identity)
    ));
    let mut wrong_subject = answer(2, SUCCESSOR_LOCATION, None);
    let mut bootstrap: Bootstrap = serde_json::from_slice(&wrong_subject.body).unwrap();
    bootstrap.participant_id = "another-participant".into();
    wrong_subject.body = serde_json::to_vec(&bootstrap).unwrap();
    assert!(matches!(
        successor.accept(&wrong_subject),
        Err(Error::Identity)
    ));
    let installed = successor
        .accept(&answer(2, SUCCESSOR_LOCATION, None))
        .unwrap()
        .session;
    assert_eq!(installed.connection_id(), &id(2));
    assert_eq!(
        installed.delete(TOKEN).unwrap().uri,
        format!("{ENDPOINT}{SUCCESSOR_LOCATION}")
    );
    assert!(matches!(
        installed.successor(reply(&source), 10, TOKEN, KEY, create("new2")),
        Err(Error::Predecessor)
    ));
}
