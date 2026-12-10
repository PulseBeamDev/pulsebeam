use crate::state::{LogicalSourceAddress, validation::is_application_name};

pub const DEFAULT_CATALOG_PAGE_SIZE: u32 = 100;
pub const MAX_CATALOG_PAGE_SIZE: u32 = 500;
pub const MAX_TRACKS_PER_PARTICIPANT: usize = 64;
pub const MAX_CATALOG_ENTRY_BYTES: usize = 64 * 1024;
pub const MAX_CATALOG_CURSOR_BYTES: usize = 256;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CatalogError {
    InvalidAddress,
    InvalidRequest,
}

/// Validate the exact logical selector without normalizing or changing identity.
pub fn validate_address(address: &LogicalSourceAddress) -> Result<(), CatalogError> {
    if !is_application_name(&address.room)
        || !is_application_name(&address.participant_id)
        || !is_application_name(&address.track_id)
        || !matches!(address.kind, 1..=3)
    {
        return Err(CatalogError::InvalidAddress);
    }
    Ok(())
}

/// Validate the application watch scope and resolve its default page size.
pub fn validate_request(
    room: &str,
    participant_limit: u32,
    cursor: &[u8],
) -> Result<u32, CatalogError> {
    if !is_application_name(room)
        || (participant_limit != 0 && !(1..=MAX_CATALOG_PAGE_SIZE).contains(&participant_limit))
        || cursor.len() > MAX_CATALOG_CURSOR_BYTES
    {
        return Err(CatalogError::InvalidRequest);
    }
    Ok(if participant_limit == 0 {
        DEFAULT_CATALOG_PAGE_SIZE
    } else {
        participant_limit
    })
}
