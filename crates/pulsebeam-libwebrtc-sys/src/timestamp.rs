use std::fmt;

/// A pinned native time value cannot be converted or constructed safely.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimeValueError {
    InfiniteValue,
    OutOfRange,
}
impl fmt::Display for TimeValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InfiniteValue => "this native time operation requires a finite value",
            Self::OutOfRange => "time value is outside the native operation's safe range",
        })
    }
}
impl std::error::Error for TimeValueError {}

/// Owned native Timestamp, with signed microseconds and both infinity states.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Timestamp(i64);

impl Timestamp {
    pub(crate) const fn from_native_microsecond_bits(value: i64) -> Self {
        Self(value)
    }

    pub const fn microseconds(self) -> Result<i64, TimeValueError> {
        match self.0 {
            i64::MIN | i64::MAX => Err(TimeValueError::InfiniteValue),
            value => Ok(value),
        }
    }
}
