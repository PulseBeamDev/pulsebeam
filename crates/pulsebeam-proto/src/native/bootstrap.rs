use std::{collections::BTreeSet, fmt};

use crate::state::validation::is_application_name;
use serde::{Deserialize, Serialize};

use super::{
    AssociationRole, ControlBinding, DirectionalCapabilities, ProfileTable, UdpAssociation,
    profile::MID_URI,
};

/// Body of `POST /api/v1/native/rtp`. The HTTP owner must cap bytes before
/// decoding and call `validate` before negotiation or admission.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    pub room: String,
    pub association: UdpAssociation,
    pub capabilities: DirectionalCapabilities,
}

impl Create {
    pub fn validate(&self) -> Result<(), InvalidBootstrap> {
        if !is_application_name(&self.room) {
            return Err(InvalidBootstrap::Identity);
        }
        if self.association.role() != AssociationRole::Client {
            return Err(InvalidBootstrap::Role);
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
            let mid_id = u32::from(self.control.mid_extension_id);
            if profile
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
            || self.payload_type != Self::PRIMARY_PT
            || self.repair_payload_type != Self::REPAIR_PT
            || self.mid_extension_id == 0
        {
            return Err(InvalidBootstrap::Control);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvalidBootstrap {
    Identity,
    Role,
    Rtp,
    Control,
}

impl fmt::Display for InvalidBootstrap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Identity => "invalid Native identity",
            Self::Role => "unexpected Native UDP association role",
            Self::Rtp => "invalid Native directional RTP capabilities",
            Self::Control => "invalid or conflicting Native control binding",
        })
    }
}

impl std::error::Error for InvalidBootstrap {}
