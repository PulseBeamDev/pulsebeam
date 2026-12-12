use alloc::{string::String, vec::Vec};

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub uri: String,
    pub headers: Vec<HttpHeader>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// Bound the entire exchange, including the body. Expiry reports HttpEvent::Failed.
    pub const TIMEOUT_MS: u32 = 10_000;
}

impl core::fmt::Debug for HttpRequest {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("uri", &self.uri)
            .field("headers", &self.headers)
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct HttpHeader {
    pub name: String,
    pub value: String,
}

impl core::fmt::Debug for HttpHeader {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("HttpHeader")
            .field("name", &self.name)
            .field(
                "value",
                &if self.name.eq_ignore_ascii_case("authorization")
                    || self.name.eq_ignore_ascii_case("pulsebeam-owner")
                {
                    "[REDACTED]"
                } else {
                    &self.value
                },
            )
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum HttpMethod {
    Post,
    Patch,
    Delete,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct HttpResponse {
    /// Effective URL if the host did not guarantee a direct response to the request.
    pub effective_uri: Option<String>,
    pub status: u16,
    pub headers: Vec<HttpHeader>,
    pub body: Vec<u8>,
}

pub(crate) fn signaling_url(value: &str) -> Option<url::Url> {
    let authority = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))?
        .split(['/', '?', '#'])
        .next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let parsed = url::Url::parse(value).ok()?;
    (matches!(parsed.scheme(), "https" | "http")
        && parsed.host().is_some()
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.fragment().is_none()
        && !value.contains('\\')
        && !value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace()))
    .then_some(parsed)
}

impl HttpResponse {
    pub const SIGNALING_HEADERS: [&'static str; 3] = [
        "location",
        "etag",
        pulsebeam_core::disclosure::CATALOG_DISCLOSURE_HEADER,
    ];

    /// None attests a direct response. A reported URL must identify the
    /// exact request, not just another resource at the same origin.
    pub(crate) fn direct(&self, endpoint: &str) -> bool {
        self.effective_uri.as_deref().is_none_or(|uri| {
            signaling_url(uri).is_some_and(|url| Some(url) == signaling_url(endpoint))
        })
    }
}

pub(crate) fn secure_quic_origin(value: &str) -> bool {
    signaling_url(value).is_some_and(|url| {
        url.scheme() == "https"
            || match url.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            }
    })
}

pub(crate) fn resolve_location(
    endpoint: &str,
    effective_uri: Option<&str>,
    location: &str,
) -> Result<String, String> {
    let invalid = || String::from("response Location is invalid or crosses the signaling origin");
    let requested = signaling_url(endpoint).ok_or_else(invalid)?;
    let effective = match effective_uri {
        Some(uri) => signaling_url(uri).ok_or_else(invalid)?,
        None => requested.clone(),
    };
    if effective.origin() != requested.origin()
        || location.len() > 2048
        || location.contains(['\\', '#'])
        || location
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(invalid());
    }
    let target = if location.starts_with('/') && !location.starts_with("//") {
        effective.join(location).ok()
    } else {
        signaling_url(location)
    }
    .ok_or_else(invalid)?;
    if target.origin() != effective.origin() {
        return Err(invalid());
    }
    Ok(target.into())
}

impl core::fmt::Debug for HttpResponse {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .field("body_bytes", &self.body.len())
            .finish()
    }
}
