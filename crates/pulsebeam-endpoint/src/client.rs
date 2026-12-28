use pulsebeam_core::auth::{
    KeyRegistry, TokenError, VerifiedPrincipal, authenticate_participant_token,
};

pub mod native;
pub mod rtp;
pub mod timeline;
pub mod webrtc;

/// A single, unambiguous credential for both authentication and attempt binding.
pub fn bearer<'a>(
    mut values: impl Iterator<Item = &'a [u8]>,
) -> Result<Option<&'a str>, TokenError> {
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(TokenError::Malformed);
    }
    let value = std::str::from_utf8(value).map_err(|_| TokenError::Malformed)?;
    let (scheme, token) = value.split_once(' ').ok_or(TokenError::Malformed)?;
    if !scheme.eq_ignore_ascii_case("Bearer")
        || token.is_empty()
        || !token.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(TokenError::Malformed);
    }
    Ok(Some(token))
}

pub fn authenticate(
    registry: &KeyRegistry,
    token: &str,
    now: u64,
) -> Result<VerifiedPrincipal, TokenError> {
    authenticate_participant_token(registry, token, now)
}
