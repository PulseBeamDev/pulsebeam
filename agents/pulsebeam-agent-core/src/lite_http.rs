//! Sans-I/O Native Lite HTTPS request construction and validation. The host
//! owns TLS, disables redirects, reports HTTP operation IDs and attests which
//! installed UDP association supplied the correlated Lite control proof.

use alloc::{string::String, vec, vec::Vec};
use core::num::NonZeroU64;

use pulsebeam_proto::{
    native_lite::{Bootstrap, Create, InvalidBootstrap},
    state::validation::is_application_name,
};

use crate::{
    ConnectionId, HttpHeader, HttpMethod, HttpRequest, HttpResponse,
    http::{resolve_location, signaling_url},
    lite_control::SuccessorProof,
    validate_authorization_token,
};

const CREATE_PATH: &str = "/api/v1/native/lite";
const MAX_CREATE_BYTES: usize = 262_144;
/// Also the maximum body size the HTTPS executor needs to collect for creation.
pub const MAX_ANSWER_BYTES: usize = 1_048_576;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Error {
    #[error("Native Lite requires an HTTPS origin")]
    Endpoint,
    #[error("invalid bearer credential")]
    Credential,
    #[error("invalid or reused idempotency key")]
    Key,
    #[error("invalid Native Lite bootstrap: {0}")]
    Bootstrap(InvalidBootstrap),
    #[error("invalid or oversized Native Lite JSON")]
    Body,
    #[error("Native Lite creation returned HTTP {0}")]
    Status(u16),
    #[error("Native Lite creation was redirected")]
    Redirect,
    #[error("missing, duplicate, or invalid Native Lite Location")]
    Location,
    #[error("Native Lite identity does not match the authenticated attempt")]
    Identity,
    #[error("successor receipt must come from the current installed Lite control binding")]
    Predecessor,
}

/// One immutable, replayable HTTP creation attempt. A retry reuses the entire
/// request, including the bearer, idempotency key, and encoded JSON bytes.
pub struct CreateAttempt {
    request: HttpRequest,
    key: String,
    room: String,
    subject: Option<String>,
    predecessor: Option<(ConnectionId, String)>,
}

pub(crate) struct OrphanLocation {
    endpoint: String,
    predecessor: Option<String>,
}

impl OrphanLocation {
    pub(crate) fn accept_location(&self, response: &HttpResponse) -> Result<String, Error> {
        accept_location(&self.endpoint, self.predecessor.as_deref(), response)
    }
}

pub struct Created {
    pub session: Session,
    pub bootstrap: Bootstrap,
}

/// A validated connection key paired with the exact resolved, opaque resource
/// URL. Keep this handle scoped to its exact authenticated control binding.
pub struct Session {
    endpoint: String,
    key: String,
    room: String,
    subject: String,
    connection: ConnectionId,
    location: String,
}

/// `connection` identifies the receive path that yielded `proof` from the
/// exact installed Lite control binding, not the incoming payload or a
/// lookup by logical participant after that connection has changed.
pub struct AuthenticatedOwnership<'a> {
    pub connection: &'a ConnectionId,
    pub proof: SuccessorProof,
}

impl CreateAttempt {
    /// The HTTPS edge authenticates the bearer and returns its subject. Supply
    /// `subject` if the host already knows the expected identity; otherwise
    /// pin the canonical identity from the first accepted response.
    pub fn new(
        endpoint: &str,
        token: &str,
        subject: Option<&str>,
        key: &str,
        create: Create,
    ) -> Result<Self, Error> {
        if create.successor_receipt.is_some() {
            return Err(Error::Predecessor);
        }
        if subject.is_some_and(|name| !is_application_name(name)) {
            return Err(Error::Identity);
        }
        let subject = subject.map(String::from);
        let url = signaling_url(endpoint).ok_or(Error::Endpoint)?;
        if url.scheme() != "https" || url.query().is_some() {
            return Err(Error::Endpoint);
        }
        let endpoint = format!("{}{CREATE_PATH}", url.as_str().trim_end_matches('/'));
        Self::encode(endpoint, token, subject, key, create, None)
    }

    fn encode(
        endpoint: String,
        token: &str,
        subject: Option<String>,
        key: &str,
        create: Create,
        predecessor: Option<(ConnectionId, String)>,
    ) -> Result<Self, Error> {
        if !valid_key(key) {
            return Err(Error::Key);
        }
        create.validate().map_err(Error::Bootstrap)?;
        let body = serde_json::to_vec(&create).map_err(|_| Error::Body)?;
        if body.len() > MAX_CREATE_BYTES {
            return Err(Error::Body);
        }
        Ok(Self {
            request: HttpRequest {
                method: HttpMethod::Post,
                uri: endpoint,
                headers: vec![
                    bearer(token)?,
                    header("Idempotency-Key", key.into()),
                    header("Content-Type", "application/json".into()),
                    header("Accept-Encoding", "identity".into()),
                ],
                body,
            },
            key: key.into(),
            room: create.room,
            subject,
            predecessor,
        })
    }

    pub fn request(&self) -> &HttpRequest {
        &self.request
    }

    /// Validate a reply before passing its bootstrap to the RTC owner. Install
    /// at most one session per attempt; a replay is not a new physical binding.
    pub fn accept(&self, response: &HttpResponse) -> Result<Created, Error> {
        let location = self.accept_location(response)?;
        if response.body.len() > MAX_ANSWER_BYTES {
            return Err(Error::Body);
        }
        let bootstrap: Bootstrap =
            serde_json::from_slice(&response.body).map_err(|_| Error::Body)?;
        self.accept_bootstrap(location, bootstrap)
    }

    pub(crate) fn orphan(&self) -> OrphanLocation {
        OrphanLocation {
            endpoint: self.request.uri.clone(),
            predecessor: self
                .predecessor
                .as_ref()
                .map(|(_, location)| location.clone()),
        }
    }

    pub(crate) fn accept_location(&self, response: &HttpResponse) -> Result<String, Error> {
        accept_location(
            &self.request.uri,
            self.predecessor
                .as_ref()
                .map(|(_, location)| location.as_str()),
            response,
        )
    }

    fn accept_bootstrap(&self, location: String, bootstrap: Bootstrap) -> Result<Created, Error> {
        bootstrap.validate().map_err(Error::Bootstrap)?;
        let connection = ConnectionId::from_lite_response(bootstrap.connection_id.clone())
            .ok_or(Error::Identity)?;
        if bootstrap.room_id != self.room
            || self
                .subject
                .as_ref()
                .is_some_and(|expected| *expected != bootstrap.participant_id)
            || self
                .predecessor
                .as_ref()
                .is_some_and(|(prior, _)| *prior == connection)
        {
            return Err(Error::Identity);
        }
        Ok(Created {
            session: Session {
                endpoint: self.request.uri.clone(),
                key: self.key.clone(),
                room: self.room.clone(),
                subject: bootstrap.participant_id.clone(),
                connection,
                location,
            },
            bootstrap,
        })
    }
}

impl Session {
    pub fn connection_id(&self) -> &ConnectionId {
        &self.connection
    }

    pub fn location(&self) -> &str {
        &self.location
    }

    pub(crate) fn direct_create_response(&self, response: &HttpResponse) -> bool {
        direct_response(&self.endpoint, response)
    }

    /// A grant replacement uses the new bearer and the current observed grant
    /// revision, not a guessed revision from the attempted replacement.
    pub fn patch(&self, token: &str, revision: NonZeroU64) -> Result<HttpRequest, Error> {
        let mut request = self.resource_request(HttpMethod::Patch, token)?;
        request
            .headers
            .push(header("If-Match", format!("\"auth-{revision}\"")));
        Ok(request)
    }

    pub fn delete(&self, token: &str) -> Result<HttpRequest, Error> {
        self.resource_request(HttpMethod::Delete, token)
    }

    fn resource_request(&self, method: HttpMethod, token: &str) -> Result<HttpRequest, Error> {
        Ok(HttpRequest {
            method,
            uri: self.location.clone(),
            headers: vec![bearer(token)?],
            body: Vec::new(),
        })
    }

    /// Call on the current installed session, with fresh client association
    /// parameters and a fresh key. The server validates the opaque proof and
    /// drains the predecessor; no request is issued to the prior Location.
    pub fn successor(
        &self,
        reply: AuthenticatedOwnership<'_>,
        unix_now: u64,
        token: &str,
        key: &str,
        mut create: Create,
    ) -> Result<CreateAttempt, Error> {
        if reply.connection != &self.connection || create.successor_receipt.is_some() {
            return Err(Error::Predecessor);
        }
        if create.room != self.room.as_str() {
            return Err(Error::Identity);
        }
        if key.eq_ignore_ascii_case(&self.key) {
            return Err(Error::Key);
        }
        let receipt = reply.proof.into_receipt();
        if unix_now >= receipt.expires_at_unix_seconds {
            return Err(Error::Predecessor);
        }
        create.successor_receipt = Some(receipt.proof);
        CreateAttempt::encode(
            self.endpoint.clone(),
            token,
            Some(self.subject.clone()),
            key,
            create,
            Some((self.connection.clone(), self.location.clone())),
        )
    }
}

fn accept_location(
    endpoint: &str,
    predecessor: Option<&str>,
    response: &HttpResponse,
) -> Result<String, Error> {
    if response.status != 201 {
        return Err(Error::Status(response.status));
    }
    if !direct_response(endpoint, response) {
        return Err(Error::Redirect);
    }
    let mut locations = response
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("Location"));
    let location = locations.next().ok_or(Error::Location)?;
    if locations.next().is_some() {
        return Err(Error::Location);
    }
    let location = resolve_location(endpoint, response.effective_uri.as_deref(), &location.value)
        .map_err(|_| Error::Location)?;
    if predecessor.is_some_and(|prior| prior == location) {
        return Err(Error::Identity);
    }
    Ok(location)
}

pub(crate) fn direct_response(endpoint: &str, response: &HttpResponse) -> bool {
    // None denotes a direct response guaranteed by the executor. Same origin
    // alone is insufficient for a reported effective request URL.
    response
        .effective_uri
        .as_deref()
        .is_none_or(|uri| signaling_url(uri).is_some_and(|url| url.as_str() == endpoint))
}

fn header(name: &str, value: String) -> HttpHeader {
    HttpHeader {
        name: name.into(),
        value,
    }
}

fn bearer(token: &str) -> Result<HttpHeader, Error> {
    validate_authorization_token(token).map_err(|_| Error::Credential)?;
    Ok(header("Authorization", format!("Bearer {token}")))
}

fn valid_key(key: &str) -> bool {
    // The server requires a hyphenated RFC 4122 UUID with a recognized version.
    key.len() == 36
        && key.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            14 => matches!(b, b'1'..=b'8'),
            19 => matches!(b, b'8' | b'9' | b'a' | b'b' | b'A' | b'B'),
            _ => b.is_ascii_hexdigit(),
        })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) mod tests;
