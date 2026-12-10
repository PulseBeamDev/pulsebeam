use crate::MAX_SCOPE_BYTES;
#[cfg(not(target_arch = "wasm32"))]
mod canonical;
#[cfg(not(target_arch = "wasm32"))]
pub use canonical::*;

pub const MAX_APPLICATION_NAME_BYTES: usize = 36;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum IdValidationError {
    #[error("ID is empty")]
    Empty,
    #[error("ID exceeds maximum length of {0}")]
    TooLong(usize),
    #[error("ID contains invalid characters")]
    InvalidCharacters,
    #[error("invalid ID prefix; expected {expected}")]
    InvalidPrefix { expected: &'static str },
    #[error("invalid ID length; expected {expected}, got {actual}")]
    InvalidLength { expected: usize, actual: usize },
    #[error("unsupported ID encoding version")]
    UnsupportedVersion,
    #[error("invalid Crockford Base32 encoding")]
    InvalidEncoding,
    #[error("invalid UUID variant")]
    InvalidUuidVariant,
    #[error("invalid UUID version")]
    InvalidUuidVersion,
}

pub fn validate_application_name(value: &str) -> Result<(), IdValidationError> {
    if value.is_empty() {
        return Err(IdValidationError::Empty);
    }
    if value.len() > MAX_APPLICATION_NAME_BYTES {
        return Err(IdValidationError::TooLong(MAX_APPLICATION_NAME_BYTES));
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(IdValidationError::InvalidCharacters);
    }
    Ok(())
}

pub fn validate_external(value: &str) -> Result<(), IdValidationError> {
    if value.is_empty() {
        return Err(IdValidationError::Empty);
    }
    if value.len() > MAX_SCOPE_BYTES {
        return Err(IdValidationError::TooLong(MAX_SCOPE_BYTES));
    }
    if value.chars().any(char::is_control) {
        return Err(IdValidationError::InvalidCharacters);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_names_accept_only_the_address_segment_grammar() {
        for valid in ["A", "z", "7", "-", "_", "Stage-A_9"] {
            assert_eq!(validate_application_name(valid), Ok(()));
        }
        assert_eq!(validate_application_name(&"A".repeat(36)), Ok(()));
        assert_eq!(
            validate_application_name(&"A".repeat(37)),
            Err(IdValidationError::TooLong(36))
        );
        assert_eq!(validate_application_name(""), Err(IdValidationError::Empty));
        for invalid in ["stage.main", "x/y", "x%2Fy", " x", "x\n", "é", "*"] {
            assert_eq!(
                validate_application_name(invalid),
                Err(IdValidationError::InvalidCharacters)
            );
        }
    }
}
