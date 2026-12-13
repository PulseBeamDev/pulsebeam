use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue},
    response::{IntoResponse, Response},
};
use pulsebeam_core::{auth::VerifiedPrincipal, identity::RoomId};
use pulsebeam_queue::TrySendError;

use super::{
    ApiError, AppState, MAX_NATIVE_BODY_BYTES, ProblemResponse, authenticate_bearer, bearer_token,
    creation, ensure_json_content_type, native_message, native_participant_state,
    parse_native_request,
};
use crate::control::controller;

fn authenticate(state: &AppState, headers: &HeaderMap) -> Result<VerifiedPrincipal, ApiError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    authenticate_bearer(headers, &state.key_registry, now)
}

fn enqueue(state: &AppState, command: controller::AdmissionCommand) -> Result<(), ApiError> {
    state
        .controller
        .try_send(command.into())
        .map_err(|error| match error {
            TrySendError::Full(_) => ApiError::RateLimited,
            TrySendError::Closed(_) => ApiError::ServiceUnavailable,
        })
}

pub(super) enum RtcBootstrapKind {
    WebRtc,
    Lite,
}

pub(super) async fn create(
    State(state): State<AppState>,
    request: Request,
    kind: RtcBootstrapKind,
) -> Result<Response, ApiError> {
    let headers = request.headers().clone();
    let principal = authenticate(&state, &headers)?;
    ensure_json_content_type(&headers)?;
    let key = creation::idempotency_key(&headers)?;
    creation::require_identity(&headers)?;
    let body = to_bytes(request.into_body(), MAX_NATIVE_BODY_BYTES)
        .await
        .map_err(|_| ApiError::PayloadTooLarge)?;
    let (message, connection, successor_receipt) = match kind {
        RtcBootstrapKind::WebRtc => {
            let request = parse_native_request(&body)?;
            let room = request
                .room
                .as_deref()
                .map(RoomId::new)
                .transpose()
                .map_err(|_| ApiError::BadRequest("invalid room external id".to_owned()))?;
            let authorization = principal
                .authorize_presence(room)
                .map_err(|_| controller::ControllerError::AuthorizationRejected)?;
            let (message, _) = native_message(&authorization, request.offer, SystemTime::now())?;
            let connection = message.state.connection_id;
            (message.into(), connection, request.successor_receipt)
        }
        RtcBootstrapKind::Lite => {
            let mut request: pulsebeam_proto::native_lite::Create = serde_json::from_slice(&body)
                .map_err(|_| {
                ApiError::BadRequest("invalid Native Lite JSON request".to_owned())
            })?;
            request
                .validate()
                .map_err(|err| ApiError::BadRequest(err.to_string()))?;
            let room = RoomId::new(&request.room)
                .map_err(|_| ApiError::BadRequest("invalid room external id".to_owned()))?;
            let authorization = principal
                .authorize_presence(Some(room))
                .map_err(|_| controller::ControllerError::AuthorizationRejected)?;
            let state = native_participant_state(&authorization, SystemTime::now(), None)?;
            let connection = state.connection_id;
            let successor_receipt = request.successor_receipt.take();
            (
                controller::OwnedRtcCreate::Lite(state, Box::new(request)),
                connection,
                successor_receipt,
            )
        }
    };
    let path = format!("/native/{connection}");
    let location = format!("{}{path}", state.api_config.base_path);
    let location = HeaderValue::from_str(&location).map_err(|_| ApiError::BadUrl)?;
    let (reply, received) = pulsebeam_runtime::sync::oneshot::channel();
    let binding =
        match controller::ownership::RequestBinding::for_native(&body, bearer_token(&headers)?) {
            Ok(binding) => binding,
            Err(error) => {
                return Ok(
                    ProblemResponse::from(controller::OwnedAdmissionError::from(error))
                        .into_response(),
                );
            }
        };
    let command = controller::AdmissionCommand::create_http(
        message,
        key,
        location,
        binding,
        successor_receipt,
        reply,
    );
    enqueue(&state, command)?;
    let delivery = match received.await.map_err(|_| ApiError::ServiceUnavailable)? {
        Ok(delivery) => delivery,
        Err(problem) => return Ok(problem.into_response()),
    };
    creation::into_response(delivery)
        .map_err(|_| ApiError::Unknown("invalid owned creation response".to_owned()))
}
