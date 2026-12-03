uniffi::setup_scaffolding!();

use enum_imported::ImportedKind;
use std::collections::HashMap;

#[derive(Debug, uniffi::Enum)]
#[uniffi::export(Debug)]
pub enum Symbolic {
    H264,
    HTTPReady,
    PacketReady,
}

#[uniffi::export]
pub fn preferred_codec() -> Symbolic {
    Symbolic::H264
}

#[uniffi::export]
impl Symbolic {
    pub fn is_codec(&self) -> bool {
        matches!(self, Self::H264)
    }
}

#[derive(uniffi::Enum)]
pub enum ExplicitZero {
    Start = 0,
    Next,
}

#[derive(uniffi::Enum)]
pub enum Explicit {
    Zero = 0,
    Next,
    Sparse = 10,
    Negative = -3,
    AfterNegative,
}

#[repr(u8)]
#[derive(uniffi::Enum)]
pub enum ReprOnly {
    Zero,
    Next,
}

#[repr(u8)]
#[derive(uniffi::Enum)]
pub enum Flags {
    Read = 1,
    Write = 2,
    All = 3,
}

#[allow(clippy::upper_case_acronyms)]
#[derive(uniffi::Enum)]
pub enum ImplicitID {
    None,
    Read,
    Write,
}

#[repr(u64)]
#[derive(uniffi::Enum)]
pub enum Wide {
    Small = 7,
    Big = 9_007_199_254_740_993,
    Next,
}

#[derive(uniffi::Enum)]
pub enum Payload {
    Idle,
    Busy { count: u16 },
}

#[derive(Debug, uniffi::Error)]
#[uniffi(flat_error)]
pub enum FlatFault {
    NotReady,
}

impl std::fmt::Display for FlatFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not ready")
    }
}

#[derive(uniffi::Record)]
pub struct Defaults {
    #[uniffi(default = None)]
    pub selection: Option<Symbolic>,
}

#[derive(uniffi::Record)]
pub struct Nested {
    pub from_dependency: ImportedKind,
    pub defaults: Defaults,
    pub items: Vec<Symbolic>,
    pub by_id: HashMap<i32, Symbolic>,
}

#[uniffi::export]
pub fn echo_nested(nested: Nested) -> Nested {
    nested
}

#[uniffi::export]
pub fn echo_payload(payload: Payload) -> Payload {
    payload
}

#[uniffi::export]
pub fn fail_flat() -> Result<(), FlatFault> {
    Err(FlatFault::NotReady)
}
