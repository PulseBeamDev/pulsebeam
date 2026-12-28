use crate::ConnectionId;
use pulsebeam_core::identity;
use pulsebeam_proto::{
    native::{
        AssociationRole, Bootstrap, ControlBinding, DirectionCapabilities, DirectionalCapabilities,
        ProfileTable, UdpAssociation,
    },
    state::{ControlOwnershipResult, SuccessorReceipt, datagram},
};

use super::*;
use crate::resource_control::{ResourceControl, Update};

const ENDPOINT: &str = "https://edge.example:8443";
const POST_URI: &str = "https://edge.example:8443/api/v1/native/rtp";
const TOKEN: &str = "first.credential";
const SUBJECT: &str = "participant-2";
const ROOM: &str = "actual_Room";
const LOCATION: &str = "/resource%2Fopaque%2fhandle?b=%2b&a=1&a=2";
const SUCCESSOR_LOCATION: &str = "/other-session?alias=%2f";
const BUDGET: usize = datagram::MAX_CONTROL_BYTES;
const PROOF: [u8; 5] = [7, 255, 0, 31, 13];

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

fn create(ufrag: &str) -> Create {
    let direction = DirectionCapabilities {
        rtp: Default::default(),
        extension_forms: Vec::new(),
        opaque: vec![],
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

fn id(last: u8) -> ConnectionId {
    let mut bytes = [0; 16];
    bytes[6] = 0x70;
    bytes[8] = 0x80;
    bytes[15] = last;
    ConnectionId::from_server(identity::ConnectionId::from_bytes(bytes).as_str())
}

fn answer(instance: u8, location: &str, effective_uri: Option<&str>) -> HttpResponse {
    let bootstrap = Bootstrap {
        room_id: ROOM.into(),
        participant_id: SUBJECT.into(),
        connection_id: id(instance).as_str().into(),
        association: association(AssociationRole::Edge, "edge"),
        control: ControlBinding {
            client: [1001, 1002],
            edge: [2001, 2002],
            payload_type: 126,
            repair_payload_type: 127,
            mid_extension_id: 3,
        },
        profiles: ProfileTable::new(Vec::new()).unwrap(),
    };
    HttpResponse {
        effective_uri: effective_uri.map(String::from),
        status: 201,
        headers: vec![header("location", location)],
        body: serde_json::to_vec(&bootstrap).unwrap(),
    }
}

fn proof() -> SuccessorProof {
    let mut control = ResourceControl::default();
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
    proof
}

fn agent() -> Agent {
    // The only fixed entropy in these traces is the request namespace and the
    // test association. The Native constructor obtains production entropy.
    let mut agent = Agent::with_request_namespace(
        AgentConfig {
            endpoint: ENDPOINT.into(),
            token: TOKEN.into(),
            retry: Default::default(),
            log_level: crate::LogLevel::Off,
        },
        [8; 16],
    )
    .unwrap();
    agent.transport = Transport::Native;
    agent
}

fn event(agent: &mut Agent, event: NativeEvent) {
    agent.handle(HostEvent::Native(event)).unwrap();
}

fn prepared(agent: &mut Agent, generation: Generation, ufrag: &str) {
    let offer = create(ufrag);
    event(
        agent,
        NativeEvent::Prepared {
            generation,
            association: offer.association,
            capabilities: Box::new(offer.capabilities),
            unix_now: 10,
        },
    );
}

fn effects(agent: &mut Agent) -> Vec<Effect> {
    let effects: Vec<_> = core::iter::from_fn(|| agent.next_effect()).collect();
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Rtc(_) | Effect::DataChannel(_))),
        "{effects:?}"
    );
    effects
}

fn request(effects: &[Effect], method: HttpMethod) -> (OperationId, &HttpRequest) {
    effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Http(HttpEffect::Request {
                operation, request, ..
            }) if request.method == method => Some((*operation, request)),
            _ => None,
        })
        .expect("HTTP request")
}

fn prepare_generation(effects: &[Effect]) -> Generation {
    effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Native(NativeEffect::Prepare { generation }) => Some(*generation),
            _ => None,
        })
        .expect("Native prepare")
}

fn response(agent: &mut Agent, operation: OperationId, response: HttpResponse) {
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response,
        }))
        .unwrap();
}

fn created(instance: u8, location: &str, etag: &str) -> HttpResponse {
    let mut reply = answer(instance, location, None);
    reply.headers.push(header("ETag", etag));
    reply
}

fn header(name: &str, value: &str) -> HttpHeader {
    HttpHeader {
        name: name.into(),
        value: value.into(),
    }
}

fn timer(effects: &[Effect], expected_zero: bool) -> (TimerId, Duration) {
    effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Timer(TimerEffect::Schedule { timer, after })
                if after.is_zero() == expected_zero =>
            {
                Some((*timer, *after))
            }
            _ => None,
        })
        .expect("timer schedule")
}

fn advance(agent: &mut Agent, effects: &[Effect], immediate: bool) {
    let (timer, delay) = timer(effects, immediate);
    agent
        .handle_at(
            HostEvent::Timer(TimerEvent::Fired { timer }),
            agent.data_now + delay,
        )
        .unwrap();
}

fn join(agent: &mut Agent) -> (Generation, OperationId, HttpRequest) {
    agent.command(AgentCommand::Join(ROOM.into())).unwrap();
    let generation = prepare_generation(&effects(agent));
    prepared(agent, generation, "old1");
    let emitted = effects(agent);
    let (operation, post) = request(&emitted, HttpMethod::Post);
    (generation, operation, post.clone())
}

fn ready(agent: &mut Agent, generation: Generation, instance: u8) {
    event(
        agent,
        NativeEvent::Ready {
            generation,
            connection: id(instance),
        },
    );
}

fn connect(agent: &mut Agent) -> Generation {
    let (generation, operation, _) = join(agent);
    response(agent, operation, created(1, LOCATION, r#""auth-1""#));
    effects(agent);
    ready(agent, generation, 1);
    generation
}

#[test]
fn invalid_create_never_installs_or_sends_credentials_to_an_unverified_location() {
    for location in [
        "https://other.example/opaque",
        "//edge.example:8443/resource",
        "http://edge.example:8443/opaque",
        "/opaque#fragment",
        "",
        LOCATION,
    ] {
        let mut agent = agent();
        let (_, post, _) = join(&mut agent);
        let mut reply = created(1, location, r#""auth-1""#);
        if location == LOCATION {
            reply.headers.push(header("LOCATION", location));
        }
        response(&mut agent, post, reply);
        assert!(!effects(&mut agent).iter().any(|effect| matches!(
            effect,
            Effect::Native(NativeEffect::ApplyBootstrap { .. })
                | Effect::Http(HttpEffect::Request { .. })
        )));
    }
    for (field, substitute) in [
        ("room_id", "other_room".to_owned()),
        ("participant_id", "not canonical".to_owned()),
        ("connection_id", id(33).as_str().to_ascii_lowercase()),
        (
            "connection_id",
            "conn_000000000000000000000000000".to_owned(),
        ),
    ] {
        let mut agent = agent();
        let (_, post, _) = join(&mut agent);
        let mut reply = created(33, LOCATION, r#""auth-1""#);
        let mut value: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
        value[field] = substitute.into();
        reply.body = serde_json::to_vec(&value).unwrap();
        response(&mut agent, post, reply);
        let emitted = effects(&mut agent);
        assert!(
            !emitted.iter().any(|effect| matches!(
                effect,
                Effect::Native(NativeEffect::ApplyBootstrap { .. })
            ))
        );
        assert_eq!(
            request(&emitted, HttpMethod::Delete).1.uri,
            format!("{ENDPOINT}{LOCATION}")
        );
    }
}

#[test]
fn exact_create_is_not_ready_and_close_waits_for_both_owners() {
    let mut agent = agent();
    agent.command(AgentCommand::Connect).unwrap();
    assert!(effects(&mut agent).is_empty());
    let (generation, operation, post) = join(&mut agent);
    assert_eq!(post.uri, POST_URI);
    assert_eq!(
        post.headers,
        vec![
            header("Authorization", "Bearer first.credential"),
            header("Content-Type", "application/json"),
            header("Accept-Encoding", "identity"),
            admission::idempotency_header([8; 16], generation),
        ]
    );
    assert_eq!(post.body, serde_json::to_vec(&create("old1")).unwrap());
    ready(&mut agent, generation, 1);
    assert_eq!(agent.snapshot.connection, ConnectionState::Joining);

    let accepted = created(1, LOCATION, r#""auth-1""#);
    let expected_body = accepted.body.clone();
    response(&mut agent, operation, accepted);
    let emitted = effects(&mut agent);
    let [
        Effect::Native(NativeEffect::ApplyBootstrap {
            generation: target,
            connection,
            bootstrap,
        }),
    ] = emitted.as_slice()
    else {
        panic!("one typed bootstrap, got {emitted:?}");
    };
    assert_eq!(*target, generation);
    assert_eq!(*connection, id(1));
    assert_eq!(bootstrap.connection_id, connection.as_str());
    assert_eq!(bootstrap.participant_id, SUBJECT);
    assert_eq!(serde_json::to_vec(bootstrap).unwrap(), expected_body);
    assert_eq!(
        agent.snapshot.connection,
        ConnectionState::WaitingForTransport
    );
    assert!(agent.snapshot.connection_id.is_none());
    ready(&mut agent, generation, 2);
    assert!(effects(&mut agent).is_empty());
    ready(&mut agent, generation, 1);
    assert_eq!(agent.snapshot.connection, ConnectionState::Connected);
    assert_eq!(agent.snapshot.connection_id, Some(id(1)));
    assert_eq!(
        agent.snapshot.accepted_join_revision,
        Some(agent.snapshot.join_revision)
    );
    let emitted = effects(&mut agent);
    assert!(
        emitted.contains(&Effect::Native(NativeEffect::Authorization {
            generation,
            revision: NonZeroU64::new(1),
            disclosure: None,
        }))
    );
    advance(&mut agent, &emitted, true);
    assert_eq!(
        effects(&mut agent),
        vec![Effect::Native(NativeEffect::Reconcile { generation })]
    );

    agent.command(AgentCommand::Disconnect).unwrap();
    let emitted = effects(&mut agent);
    let (operation, delete) = request(&emitted, HttpMethod::Delete);
    assert_eq!(delete.uri, format!("{ENDPOINT}{LOCATION}"));
    assert_eq!(
        delete.headers,
        vec![header("Authorization", "Bearer first.credential")]
    );
    assert!(emitted.contains(&Effect::Native(NativeEffect::Close { generation })));
    response(
        &mut agent,
        operation,
        HttpResponse {
            status: 204,
            headers: vec![],
            body: vec![],
            effective_uri: None,
        },
    );
    assert_eq!(agent.snapshot.connection, ConnectionState::Closing);
    event(&mut agent, NativeEvent::Closed { generation });
    assert_eq!(agent.snapshot.connection, ConnectionState::Disconnected);
    assert!(agent.snapshot.connection_id.is_none());
    ready(&mut agent, generation, 1);
    assert!(effects(&mut agent).is_empty());
}

#[test]
fn exact_replay_accepts_late_original_receipt_once() {
    let mut agent = agent();
    let (generation, original, post) = join(&mut agent);
    agent
        .handle(HostEvent::Http(HttpEvent::Failed {
            operation: original,
            message: "no receipt".into(),
        }))
        .unwrap();
    let emitted = effects(&mut agent);
    agent
        .command(AgentCommand::RenewAuthorization("next.credential".into()))
        .unwrap();
    advance(&mut agent, &emitted, false);
    let emitted = effects(&mut agent);
    let (replay, request) = request(&emitted, HttpMethod::Post);
    assert_ne!(original, replay);
    assert_eq!(*request, post);
    response(&mut agent, original, created(1, LOCATION, r#""auth-1""#));
    let emitted = effects(&mut agent);
    assert!(emitted.contains(&Effect::Http(HttpEffect::Cancel { operation: replay })));
    response(&mut agent, replay, created(1, LOCATION, r#""auth-1""#));
    assert!(effects(&mut agent).is_empty());
    ready(&mut agent, generation, 1);
    assert_eq!(agent.snapshot.accepted_credential_revision, Some(0));
}

#[test]
fn cancelled_response_cleans_only_the_captured_https_resource() {
    let mut agent = agent();
    let (generation, original, _) = join(&mut agent);
    agent
        .handle(HostEvent::Http(HttpEvent::Failed {
            operation: original,
            message: "no receipt".into(),
        }))
        .unwrap();
    let emitted = effects(&mut agent);
    advance(&mut agent, &emitted, false);
    let emitted = effects(&mut agent);
    let (alias, _) = request(&emitted, HttpMethod::Post);
    agent
        .handle(HostEvent::Http(HttpEvent::Failed {
            operation: alias,
            message: "lost replay".into(),
        }))
        .unwrap();
    let emitted = effects(&mut agent);
    advance(&mut agent, &emitted, false);
    let emitted = effects(&mut agent);
    let (replay, _) = request(&emitted, HttpMethod::Post);
    agent
        .command(AgentCommand::RenewAuthorization("next.credential".into()))
        .unwrap();
    agent.command(AgentCommand::Disconnect).unwrap();
    assert!(effects(&mut agent).contains(&Effect::Http(HttpEffect::Cancel { operation: replay })));
    event(&mut agent, NativeEvent::Closed { generation });
    assert_eq!(agent.snapshot.connection, ConnectionState::Disconnected);
    let mut redirected = created(2, SUCCESSOR_LOCATION, r#""auth-1""#);
    redirected.effective_uri = Some(format!("{ENDPOINT}/different-post"));
    response(&mut agent, replay, redirected);
    ready(&mut agent, generation, 2);
    assert!(effects(&mut agent).is_empty());
    response(&mut agent, original, created(1, LOCATION, r#""auth-1""#));
    let emitted = effects(&mut agent);
    let (_, delete) = request(&emitted, HttpMethod::Delete);
    assert_eq!(delete.uri, format!("{ENDPOINT}{LOCATION}"));
    assert_eq!(
        delete.headers,
        vec![header("Authorization", "Bearer first.credential")]
    );
    response(&mut agent, alias, created(1, LOCATION, r#""auth-1""#));
    assert!(
        effects(&mut agent).is_empty(),
        "one DELETE per physical claim"
    );
    assert!(agent.snapshot.connection_id.is_none());
}

#[test]
fn create_requires_exact_initial_https_grant() {
    let mut agent = agent();
    let (_, operation, _) = join(&mut agent);
    response(&mut agent, operation, created(1, LOCATION, r#""auth-2""#));
    let emitted = effects(&mut agent);
    assert!(
        !emitted
            .iter()
            .any(|effect| matches!(effect, Effect::Native(NativeEffect::ApplyBootstrap { .. })))
    );
    assert_eq!(
        request(&emitted, HttpMethod::Delete).1.uri,
        format!("{ENDPOINT}{LOCATION}")
    );
    assert_eq!(agent.snapshot.connection, ConnectionState::TerminalFailure);
}

#[test]
fn lost_joined_carrier_without_proof_cannot_make_a_fresh_claim() {
    let mut agent = agent();
    let generation = connect(&mut agent);
    effects(&mut agent);
    event(
        &mut agent,
        NativeEvent::Lost {
            generation,
            class: FailureClass::Transient,
        },
    );
    let emitted = effects(&mut agent);
    assert!(emitted.contains(&Effect::Native(NativeEffect::Fence { generation })));
    assert!(emitted.contains(&Effect::Native(NativeEffect::Close { generation })));
    assert!(
        !emitted
            .iter()
            .any(|effect| matches!(effect, Effect::Native(NativeEffect::Prepare { .. })))
    );
    assert_eq!(
        agent.snapshot.terminal_failure.as_ref().unwrap().class,
        FailureClass::ResourceExpired
    );
    let connection = id(1);
    event(
        &mut agent,
        NativeEvent::Successor {
            generation,
            connection,
            grant_revision: NonZeroU64::new(1).unwrap(),
            proof: Some(proof()),
        },
    );
    assert!(agent.successor().is_none());
}

#[test]
fn patch_commit_and_successor_are_scoped_to_installed_connection() {
    let mut agent = agent();
    let predecessor = connect(&mut agent);
    let emitted = effects(&mut agent);
    advance(&mut agent, &emitted, true);
    effects(&mut agent);
    agent
        .command(AgentCommand::RenewAuthorization(
            "renewed.credential".into(),
        ))
        .unwrap();
    let emitted = effects(&mut agent);
    advance(&mut agent, &emitted, true);
    let emitted = effects(&mut agent);
    let (patch, first) = request(&emitted, HttpMethod::Patch);
    assert_eq!(first.uri, format!("{ENDPOINT}{LOCATION}"));
    assert!(first.headers.contains(&header("If-Match", r#""auth-1""#)));
    assert!(
        emitted.contains(&Effect::Native(NativeEffect::Authorization {
            generation: predecessor,
            revision: None,
            disclosure: None,
        }))
    );
    let patch_response = |etag, effective_uri| HttpResponse {
        status: 204,
        headers: vec![header("ETag", etag)],
        body: vec![],
        effective_uri,
    };
    let mut replay = patch;
    for invalid in [
        patch_response(
            r#""auth-2""#,
            Some(format!("{ENDPOINT}{SUCCESSOR_LOCATION}")),
        ),
        patch_response(r#""auth-3""#, None),
    ] {
        response(&mut agent, replay, invalid);
        assert_eq!(agent.snapshot.accepted_credential_revision, Some(0));
        let retry = effects(&mut agent);
        advance(&mut agent, &retry, false);
        let wake = effects(&mut agent);
        advance(&mut agent, &wake, true);
        let emitted = effects(&mut agent);
        let (operation, repeated) = request(&emitted, HttpMethod::Patch);
        assert_ne!(operation, replay);
        assert_eq!(first, repeated);
        replay = operation;
    }
    response(&mut agent, patch, patch_response(r#""auth-2""#, None));
    assert_eq!(agent.snapshot.accepted_credential_revision, Some(0));
    response(
        &mut agent,
        replay,
        patch_response(r#""auth-2""#, Some(first.uri.clone())),
    );
    assert_eq!(agent.snapshot.accepted_credential_revision, Some(1));
    assert!(
        effects(&mut agent).contains(&Effect::Native(NativeEffect::Authorization {
            generation: predecessor,
            revision: NonZeroU64::new(2),
            disclosure: None,
        }))
    );

    let connection = id(1);
    let other = id(2);
    event(
        &mut agent,
        NativeEvent::Successor {
            generation: predecessor,
            connection: other.clone(),
            grant_revision: NonZeroU64::new(2).unwrap(),
            proof: Some(proof()),
        },
    );
    let wrong_generation = agent.ids.generation();
    event(
        &mut agent,
        NativeEvent::Successor {
            generation: wrong_generation,
            connection: connection.clone(),
            grant_revision: NonZeroU64::new(2).unwrap(),
            proof: Some(proof()),
        },
    );
    event(
        &mut agent,
        NativeEvent::Successor {
            generation: predecessor,
            connection: connection.clone(),
            grant_revision: NonZeroU64::new(1).unwrap(),
            proof: Some(proof()),
        },
    );
    assert!(agent.successor().is_none());
    event(
        &mut agent,
        NativeEvent::Successor {
            generation: predecessor,
            connection,
            grant_revision: NonZeroU64::new(2).unwrap(),
            proof: Some(proof()),
        },
    );
    event(
        &mut agent,
        NativeEvent::Lost {
            generation: predecessor,
            class: FailureClass::Transient,
        },
    );
    let emitted = effects(&mut agent);
    let successor = prepare_generation(&emitted);
    assert!(emitted.contains(&Effect::Native(NativeEffect::Fence {
        generation: predecessor
    })));
    prepared(&mut agent, successor, "new1");
    let emitted = effects(&mut agent);
    let (claim, post) = request(&emitted, HttpMethod::Post);
    let offer: Create = serde_json::from_slice(&post.body).unwrap();
    assert_eq!(offer.successor_receipt.as_deref(), Some(PROOF.as_slice()));
    assert!(
        post.headers
            .contains(&header("Authorization", "Bearer renewed.credential"))
    );
    assert!(
        post.headers
            .contains(&admission::idempotency_header([8; 16], successor))
    );
    response(
        &mut agent,
        claim,
        created(2, SUCCESSOR_LOCATION, r#""auth-1""#),
    );
    ready(&mut agent, predecessor, 1);
    assert_eq!(agent.snapshot.connection, ConnectionState::Reconnecting);
    ready(&mut agent, successor, 2);
    let emitted = effects(&mut agent);
    assert!(emitted.contains(&Effect::Native(NativeEffect::Close {
        generation: predecessor
    })));
    assert!(!emitted.iter().any(|effect| matches!(effect, Effect::Http(HttpEffect::Request { request, .. }) if request.method == HttpMethod::Delete)));
    assert_eq!(agent.snapshot.connection_id, Some(other));
    assert!(agent.successor().is_none());
}
