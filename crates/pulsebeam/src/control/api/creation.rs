mod delivery;
#[cfg(test)]
pub(crate) use delivery::MAX_DELIVERIES;
pub(crate) use delivery::{Delivery, DeliveryBudget};

use std::io::{self, Write};

use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use hyper::header::{CACHE_CONTROL, CONTENT_ENCODING, CONTENT_TYPE, ETAG, LOCATION};
use pulsebeam_core::{
    auth::VerifiedAuthorization,
    disclosure::{CATALOG_DISCLOSURE_HEADER, CatalogDisclosure, MAX_CATALOG_DISCLOSURE_BYTES},
    grants::GrantSet,
    identity::{ParticipantId, ProjectId},
};
use pulsebeam_proto::state::RtpCapabilities;

use super::NativeResponse;
use crate::{control::controller::ownership::MAX_RESULT_BYTES, entity::ConnectionId};

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PreflightError {
    #[error("exactly one Idempotency-Key UUID is required")]
    IdempotencyKey,
    #[error("malformed Accept-Encoding header")]
    AcceptEncoding,
    #[error("cached creation responses require acceptable identity encoding")]
    IdentityRequired,
}

pub(super) fn idempotency_key(headers: &HeaderMap) -> Result<uuid::Uuid, PreflightError> {
    let mut values = headers.get_all("idempotency-key").iter();
    let value = values
        .next()
        .and_then(|value| value.to_str().ok())
        .ok_or(PreflightError::IdempotencyKey)?;
    let key = uuid::Uuid::try_parse(value).map_err(|_| PreflightError::IdempotencyKey)?;
    if values.next().is_some()
        || value.len() != uuid::fmt::Hyphenated::LENGTH
        || key.get_variant() != uuid::Variant::RFC4122
        || key.get_version().is_none()
    {
        return Err(PreflightError::IdempotencyKey);
    }
    Ok(key)
}

pub(crate) fn require_identity(headers: &HeaderMap) -> Result<(), PreflightError> {
    let mut explicit_identity = false;
    let mut wildcard_denial = false;
    for value in headers.get_all(hyper::header::ACCEPT_ENCODING) {
        let value = value.to_str().map_err(|_| PreflightError::AcceptEncoding)?;
        for item in value
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            let (coding, quality) = item.split_once(';').unwrap_or((item, "q=1"));
            let coding = coding.trim();
            if coding.is_empty()
                || !coding
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
            {
                return Err(PreflightError::AcceptEncoding);
            }
            let quality = quality.trim();
            let quality = quality
                .strip_prefix("q=")
                .or_else(|| quality.strip_prefix("Q="))
                .ok_or(PreflightError::AcceptEncoding)?;
            let (whole, fraction) = quality.split_once('.').unwrap_or((quality, ""));
            if !matches!(whole, "0" | "1")
                || fraction.len() > 3
                || !fraction.bytes().all(|byte| byte.is_ascii_digit())
                || (whole == "1" && fraction.bytes().any(|byte| byte != b'0'))
            {
                return Err(PreflightError::AcceptEncoding);
            }
            let positive = whole == "1" || fraction.bytes().any(|byte| byte != b'0');
            if coding.eq_ignore_ascii_case("identity") {
                // Ambiguous duplicate denials must not turn an admitted cached 201 into a 406.
                if !positive {
                    return Err(PreflightError::IdentityRequired);
                }
                explicit_identity = true;
            } else if coding == "*" && !positive {
                wildcard_denial = true;
            }
        }
    }
    if wildcard_denial && !explicit_identity {
        return Err(PreflightError::IdentityRequired);
    }
    Ok(())
}

const NATIVE_PREFIX: &[u8] = b"HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-encoding: identity\r\nlocation: ";
const SEPARATOR: &[u8] = b"\r\n\r\n";
const DISCLOSURE_LINE: &[u8] = b"\r\npulsebeam-catalog-disclosure: ";

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Error {
    #[error("complete creation response exceeds its byte limit")]
    TooLarge,
    #[error("creation response cannot be serialized")]
    Serialization,
    #[error("invalid cached creation response")]
    InvalidImage,
}

enum CreationBody<'a> {
    Native(NativeResponse<'a>),
    Lite(&'a pulsebeam_proto::native_lite::Bootstrap),
}

pub(crate) struct CreationResponse<'a> {
    location: &'a HeaderValue,
    disclosure: Option<CatalogDisclosure>,
    body: CreationBody<'a>,
}

pub(crate) struct PreparedCreation<'a> {
    response: CreationResponse<'a>,
    size: usize,
}

impl<'a> CreationResponse<'a> {
    pub(crate) fn native(
        location: &'a HeaderValue,
        authorization: &'a VerifiedAuthorization,
        connection: ConnectionId,
        capabilities: &'a RtpCapabilities,
        answer: &'a str,
        resources: Option<&'a pulsebeam_proto::native_lite::WebResourceBootstrap>,
    ) -> Self {
        Self {
            location,
            disclosure: resources.map(|_| {
                catalog_disclosure(
                    authorization.project_id,
                    &authorization.participant_id,
                    &authorization.grants,
                )
            }),
            body: CreationBody::Native(NativeResponse::new(
                authorization,
                connection,
                capabilities,
                answer,
                resources,
            )),
        }
    }

    pub(crate) fn lite(
        location: &'a HeaderValue,
        bootstrap: &'a pulsebeam_proto::native_lite::Bootstrap,
        authorization: &'a VerifiedAuthorization,
    ) -> Self {
        Self {
            location,
            disclosure: Some(catalog_disclosure(
                authorization.project_id,
                &authorization.participant_id,
                &authorization.grants,
            )),
            body: CreationBody::Lite(bootstrap),
        }
    }

    pub(crate) fn validate(self) -> Result<PreparedCreation<'a>, Error> {
        if self.location.is_empty() {
            return Err(Error::Serialization);
        }
        let mut writer = LimitedWriter::new(io::sink(), MAX_RESULT_BYTES);
        self.write_to(&mut writer).map_err(|_| {
            if writer.exceeded {
                Error::TooLarge
            } else {
                Error::Serialization
            }
        })?;
        Ok(PreparedCreation {
            response: self,
            size: writer.size,
        })
    }

    fn write_to(&self, writer: &mut impl Write) -> io::Result<()> {
        writer.write_all(NATIVE_PREFIX)?;
        writer.write_all(self.location.as_bytes())?;
        if let Some(disclosure) = self.disclosure.as_ref().and_then(disclosure_header) {
            writer.write_all(DISCLOSURE_LINE)?;
            writer.write_all(disclosure.as_bytes())?;
        }
        writer.write_all(SEPARATOR)?;
        match &self.body {
            CreationBody::Native(response) => {
                serde_json::to_writer(writer, response).map_err(io::Error::other)
            }
            CreationBody::Lite(response) => {
                serde_json::to_writer(writer, response).map_err(io::Error::other)
            }
        }
    }
}

impl PreparedCreation<'_> {
    // Validate before claiming ownership, then encode these same immutable facts under its reservation.
    pub(crate) fn encode(self) -> Vec<u8> {
        let mut writer = LimitedWriter::new(Vec::with_capacity(self.size), self.size);
        self.response.write_to(&mut writer).unwrap_or_else(|_| {
            pulsebeam_runtime::fatal!(
                "validated immutable creation response changed during encoding"
            );
        });
        if writer.size != self.size {
            pulsebeam_runtime::fatal!("validated creation response changed its encoded length");
        }
        writer.target
    }
}

struct LimitedWriter<W> {
    target: W,
    size: usize,
    limit: usize,
    exceeded: bool,
}

impl<W> LimitedWriter<W> {
    fn new(target: W, limit: usize) -> Self {
        Self {
            target,
            size: 0,
            limit,
            exceeded: false,
        }
    }
}

impl<W: Write> Write for LimitedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self
            .size
            .checked_add(bytes.len())
            .is_none_or(|size| size > self.limit)
        {
            self.exceeded = true;
            return Err(io::Error::other("creation response byte limit exceeded"));
        }
        let written = self.target.write(bytes)?;
        self.size = self
            .size
            .checked_add(written)
            .filter(|size| *size <= self.limit)
            .ok_or_else(|| io::Error::other("creation response writer exceeded its byte limit"))?;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.target.flush()
    }
}

pub(super) fn catalog_disclosure(
    project: ProjectId,
    subject: &ParticipantId,
    grants: &GrantSet,
) -> CatalogDisclosure {
    CatalogDisclosure {
        project: *project.as_bytes(),
        subject: subject.as_str().to_owned(),
        scope: grants.discover_scope(),
    }
}

pub(super) fn disclosure_header(disclosure: &CatalogDisclosure) -> Option<HeaderValue> {
    let bytes = serde_json::to_vec(disclosure).ok()?;
    if bytes.len() > MAX_CATALOG_DISCLOSURE_BYTES {
        return None;
    }
    let mut header = HeaderValue::from_bytes(&bytes).ok()?;
    header.set_sensitive(true);
    Some(header)
}

pub(crate) fn into_response(result: Delivery) -> Result<Response, Error> {
    if result.as_ref().len() > MAX_RESULT_BYTES {
        return Err(Error::InvalidImage);
    }
    let encoded = result.into_bytes();
    if !encoded.starts_with(NATIVE_PREFIX) {
        return Err(Error::InvalidImage);
    }
    let location_start = NATIVE_PREFIX.len();
    let headers_end = encoded
        .get(location_start..)
        .ok_or(Error::InvalidImage)?
        .windows(SEPARATOR.len())
        .position(|bytes| bytes == SEPARATOR)
        .and_then(|offset| location_start.checked_add(offset))
        .ok_or(Error::InvalidImage)?;
    let suffix = encoded
        .get(location_start..headers_end)
        .ok_or(Error::InvalidImage)?;
    let disclosure = suffix
        .windows(DISCLOSURE_LINE.len())
        .position(|bytes| bytes == DISCLOSURE_LINE);
    let location_end = location_start
        .checked_add(disclosure.unwrap_or(suffix.len()))
        .ok_or(Error::InvalidImage)?;
    let body_start = headers_end
        .checked_add(SEPARATOR.len())
        .ok_or(Error::InvalidImage)?;
    if body_start == encoded.len() {
        return Err(Error::InvalidImage);
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        LOCATION,
        HeaderValue::from_maybe_shared(encoded.slice(location_start..location_end))
            .map_err(|_| Error::InvalidImage)?,
    );
    if disclosure.is_some() {
        let start = location_end
            .checked_add(DISCLOSURE_LINE.len())
            .ok_or(Error::InvalidImage)?;
        let mut header = HeaderValue::from_maybe_shared(encoded.slice(start..headers_end))
            .map_err(|_| Error::InvalidImage)?;
        header.set_sensitive(true);
        headers.insert(CATALOG_DISCLOSURE_HEADER, header);
    }
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(ETAG, super::grant_etag(1).map_err(|_| Error::InvalidImage)?);
    // The cached byte owner must survive delivery, rather than a compressor copying it into uncharged storage.
    headers.insert(CONTENT_ENCODING, HeaderValue::from_static("identity"));
    Ok((
        StatusCode::CREATED,
        headers,
        Body::from(encoded.slice(body_start..)),
    )
        .into_response())
}

#[cfg(test)]
pub(in crate::control) async fn check_delivery_lifetime(
    image: crate::control::controller::ownership::ResultBytes,
    location: &str,
    expected: &[u8],
) {
    use axum::{body::to_bytes, http::Request};
    use tower::ServiceExt;
    let budget = DeliveryBudget::new();
    let mut held: Vec<_> = (0..MAX_DELIVERIES)
        .map(|_| Delivery::new(image.clone(), budget.reserve().unwrap()))
        .collect();
    assert!(budget.reserve().is_none());
    let mut cached = Some(into_response(held.pop().unwrap()).unwrap());
    let service = tower::service_fn(move |_: Request<Body>| {
        let response = cached.take().unwrap();
        async move { Ok::<_, std::convert::Infallible>(response) }
    });
    let response = tower::Layer::layer(&tower_http::compression::CompressionLayer::new(), service)
        .oneshot(
            Request::builder()
                .header(hyper::header::ACCEPT_ENCODING, "zstd")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()[LOCATION], location);
    assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
    assert_eq!(response.headers()[hyper::header::CACHE_CONTROL], "no-store");
    assert_eq!(response.headers()[hyper::header::ETAG], "\"auth-1\"");
    assert_eq!(
        response.headers()[hyper::header::CONTENT_ENCODING],
        "identity"
    );
    let (parts, body) = response.into_parts();
    let payload = to_bytes(Body::new(body), MAX_RESULT_BYTES).await.unwrap();
    assert_eq!(payload.as_ref(), expected);
    assert!(budget.reserve().is_none());
    drop(parts);
    let alias = payload.clone();
    drop(payload);
    assert!(
        budget.reserve().is_none(),
        "the final body alias retains its slot"
    );
    drop(alias);
    assert!(budget.reserve().is_some());

    let response = into_response(Delivery::new(image, budget.reserve().unwrap())).unwrap();
    let location = response.headers()[LOCATION].clone();
    drop(response);
    assert!(
        budget.reserve().is_none(),
        "a retained header also owns the slot"
    );
    drop(location);
    assert!(budget.reserve().is_some());
    drop(held);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    async fn assert_negotiated(probe: &axum::Router, headers: HeaderMap) {
        let mut request = axum::http::Request::new(Body::empty());
        *request.headers_mut() = headers;
        let response = probe.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(
            response.headers().get(CONTENT_ENCODING).unwrap(),
            "identity"
        );
    }

    #[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
    async fn creation_preflight_requires_one_uuid_and_identity() {
        let probe = axum::Router::new()
            .route(
                "/",
                axum::routing::get(|| async {
                    (
                        StatusCode::CREATED,
                        [(CONTENT_ENCODING, "identity")],
                        "cached creation response",
                    )
                }),
            )
            .layer(tower_http::compression::CompressionLayer::new());
        let mut headers = HeaderMap::new();
        assert_eq!(
            idempotency_key(&headers),
            Err(PreflightError::IdempotencyKey)
        );
        let key = HeaderValue::from_static("00000000-0000-4000-8000-000000000001");
        headers.insert("idempotency-key", key.clone());
        assert!(idempotency_key(&headers).is_ok());
        headers.append("idempotency-key", key);
        assert_eq!(
            idempotency_key(&headers),
            Err(PreflightError::IdempotencyKey)
        );
        assert_eq!(require_identity(&HeaderMap::new()), Ok(()));
        assert_negotiated(&probe, HeaderMap::new()).await;
        for value in [
            "",
            "gzip, br, zstd",
            "gzip;q=0.000",
            "identity;q=1.000",
            "ZSTD;q=0, IDENTITY;Q=0.001",
            "*;q=0, identity;q=1",
        ] {
            headers.insert(
                hyper::header::ACCEPT_ENCODING,
                HeaderValue::from_str(value).unwrap(),
            );
            assert_eq!(require_identity(&headers), Ok(()), "{value}");
            assert_negotiated(&probe, headers.clone()).await;
        }
        for value in [
            "identity;q=0",
            "*;q=0",
            "zstd;q=1, identity;q=0",
            "identity;q=1, identity;q=0",
            "*;q=1, *;q=0",
        ] {
            headers.insert(
                hyper::header::ACCEPT_ENCODING,
                HeaderValue::from_str(value).unwrap(),
            );
            assert_eq!(
                require_identity(&headers),
                Err(PreflightError::IdentityRequired),
                "{value}"
            );
        }
        for value in [
            "identity;q=0.0000",
            "zstd;q=1.001",
            "gzip;Q =1",
            ";q=1",
            "gzip;q=-1",
            "identity;foo=1",
            "gzip;q=.5",
        ] {
            headers.insert(
                hyper::header::ACCEPT_ENCODING,
                HeaderValue::from_str(value).unwrap(),
            );
            assert_eq!(
                require_identity(&headers),
                Err(PreflightError::AcceptEncoding),
                "{value}"
            );
        }
        headers.insert(
            hyper::header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip"),
        );
        headers.append(
            hyper::header::ACCEPT_ENCODING,
            HeaderValue::from_static("*;q=0"),
        );
        assert_eq!(
            require_identity(&headers),
            Err(PreflightError::IdentityRequired)
        );
        headers.append(
            hyper::header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity;q=0.5"),
        );
        assert_eq!(require_identity(&headers), Ok(()));
        assert_negotiated(&probe, headers.clone()).await;
        headers.insert(
            hyper::header::ACCEPT_ENCODING,
            HeaderValue::from_bytes(&[0xff]).unwrap(),
        );
        assert_eq!(
            require_identity(&headers),
            Err(PreflightError::AcceptEncoding)
        );
    }
}
