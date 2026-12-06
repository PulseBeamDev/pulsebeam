//! Wire hints for node-local dispatch, never proof of a route or a peer.

use super::{CID_LEN, Header, MIN_INITIAL, MTU, Type, invariant_cid, rand_bytes};

pub const RETRY_TOKEN_LIFETIME: std::time::Duration =
    std::time::Duration::from_millis(super::TOKEN_TTL_MS);
pub const PLACEMENT_CID_LEN: usize = 20;
pub type PlacementCid = [u8; PLACEMENT_CID_LEN];

pub fn mint_placement() -> Result<PlacementCid, boring::error::ErrorStack> {
    let mut cid = [0; PLACEMENT_CID_LEN];
    rand_bytes(&mut cid)?;
    Ok(cid)
}

pub struct Destination<'a> {
    pub cid: &'a [u8],
    pub live: bool,
    /// Only a full-sized Initial or an unsupported long version may use a
    /// placement entry. All other routable packets need an exact live CID.
    pub placement: bool,
}

pub fn destination(packet: &[u8]) -> Option<Destination<'_>> {
    if packet.len() > MTU {
        return None;
    }
    let (first, rest) = packet.split_first()?;
    if first & 0x80 == 0 {
        return (*first & 0x40 != 0).then_some(Destination {
            cid: rest.get(..CID_LEN)?,
            live: true,
            placement: false,
        });
    }
    let (version, rest) = rest.split_first_chunk::<4>()?;
    let version = u32::from_be_bytes(*version);
    if version == 0 {
        return None;
    }
    let (cid, rest) = invariant_cid(rest)?;
    let (source, _) = invariant_cid(rest)?;
    if !quiche::version_is_supported(version) {
        return (packet.len() >= MIN_INITIAL).then_some(Destination {
            cid,
            live: false,
            placement: true,
        });
    }
    if first & 0x40 == 0
        || cid.len() > quiche::MAX_CONN_ID_LEN
        || source.len() > quiche::MAX_CONN_ID_LEN
    {
        return None;
    }
    match first & 0x30 {
        0 if packet.len() >= MIN_INITIAL => Some(Destination {
            cid,
            live: true,
            placement: true,
        }),
        0x20 => Some(Destination {
            cid,
            live: true,
            placement: false,
        }),
        _ => None,
    }
}

/// Extract the original placement CID from a structurally valid Retry follow-up
/// Initial. This hint is untrusted until `ServerEdge` authenticates the token.
pub fn retry_hint(packet: &[u8]) -> Option<PlacementCid> {
    let dest = destination(packet)?;
    if !dest.placement || dest.cid.len() != CID_LEN {
        return None;
    }
    let mut scratch = [0; MTU];
    let copy = scratch.get_mut(..packet.len())?;
    copy.copy_from_slice(packet);
    let header = Header::from_slice(copy, CID_LEN).ok()?;
    if header.ty != Type::Initial || !quiche::version_is_supported(header.version) {
        return None;
    }
    let (hint, _) = invariant_cid(header.token.as_deref()?)?;
    hint.try_into().ok()
}
