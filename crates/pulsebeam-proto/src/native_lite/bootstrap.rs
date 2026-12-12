use std::{collections::BTreeSet, fmt};

use serde::{Deserialize, Deserializer, Serialize};

use crate::state::{MAX_SUCCESSOR_RECEIPT_BYTES, validation::is_application_name};

use super::{
    AssociationRole, ControlBinding, DirectionalCapabilities, ProfileTable, UdpAssociation,
    profile::MID_URI,
};

/// Body of `POST /api/v1/native/lite`. The HTTP owner must cap bytes before
/// decoding and call `validate` before negotiation or admission.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    pub room: String,
    pub association: UdpAssociation,
    pub capabilities: DirectionalCapabilities,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_receipt"
    )]
    pub successor_receipt: Option<Vec<u8>>,
}

impl Create {
    pub fn validate(&self) -> Result<(), InvalidBootstrap> {
        if !is_application_name(&self.room) {
            return Err(InvalidBootstrap::Identity);
        }
        if self.association.role() != AssociationRole::Client {
            return Err(InvalidBootstrap::Role);
        }
        if !valid_receipt(self.successor_receipt.as_deref()) {
            return Err(InvalidBootstrap::Receipt);
        }
        self.capabilities
            .validate()
            .map_err(|_| InvalidBootstrap::Rtp)
    }
}

/// Body of the successful create response. `Location` stays an HTTP header.
/// The edge supplies these identities from the joined connection, not the
/// requested values. The caller validates against its attempt before use.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Bootstrap {
    pub room_id: String,
    pub participant_id: String,
    pub connection_id: String,
    pub association: UdpAssociation,
    pub control: ControlBinding,
    pub profiles: ProfileTable,
}

impl Bootstrap {
    /// Check answer shape and reserved control mappings. This does not verify
    /// identity, the DTLS peer, or that the profiles match the client's offer.
    pub fn validate(&self) -> Result<(), InvalidBootstrap> {
        if !is_application_name(&self.room_id)
            || !is_application_name(&self.participant_id)
            || !(1..=128).contains(&self.connection_id.len())
            || self
                .connection_id
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(InvalidBootstrap::Identity);
        }
        if self.association.role() != AssociationRole::Edge {
            return Err(InvalidBootstrap::Role);
        }
        self.control.validate()?;
        for profile in self.profiles.iter() {
            let reserved =
                |pt| pt == self.control.payload_type || pt == self.control.repair_payload_type;
            let mid_id = u32::from(self.control.mid_extension_id);
            if reserved(profile.payload_type)
                || profile.rtx_payload_type.is_some_and(reserved)
                || profile
                    .header_extensions
                    .iter()
                    .any(|ext| (ext.uri == MID_URI) != (ext.id == mid_id))
            {
                return Err(InvalidBootstrap::Control);
            }
        }
        Ok(())
    }
}

impl ControlBinding {
    pub fn validate(&self) -> Result<(), InvalidBootstrap> {
        let ssrcs: BTreeSet<_> = self.client.into_iter().chain(self.edge).collect();
        if ssrcs.len() != 4
            || ssrcs.contains(&0)
            || !(96..=127).contains(&self.payload_type)
            || !(96..=127).contains(&self.repair_payload_type)
            || self.payload_type == self.repair_payload_type
            || self.mid_extension_id == 0
        {
            return Err(InvalidBootstrap::Control);
        }
        Ok(())
    }
}

fn valid_receipt(proof: Option<&[u8]>) -> bool {
    proof.is_none_or(|bytes| (1..=MAX_SUCCESSOR_RECEIPT_BYTES).contains(&bytes.len()))
}

fn deserialize_receipt<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<u8>>, D::Error> {
    let receipt = Option::<Vec<u8>>::deserialize(deserializer)?;
    if !valid_receipt(receipt.as_deref()) {
        return Err(serde::de::Error::custom(InvalidBootstrap::Receipt));
    }
    Ok(receipt)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvalidBootstrap {
    Identity,
    Role,
    Receipt,
    Rtp,
    Control,
}

impl fmt::Display for InvalidBootstrap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Identity => "invalid Native Lite identity",
            Self::Role => "unexpected Native Lite UDP association role",
            Self::Receipt => "invalid Native Lite successor receipt length",
            Self::Rtp => "invalid Native Lite directional RTP capabilities",
            Self::Control => "invalid or conflicting Native Lite control binding",
        })
    }
}

impl std::error::Error for InvalidBootstrap {}
