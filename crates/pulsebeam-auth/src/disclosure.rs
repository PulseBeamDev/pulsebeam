use serde::{Deserialize, Serialize};

use crate::grants::DiscoverScope;

pub const CATALOG_DISCLOSURE_HEADER: &str = "pulsebeam-catalog-disclosure";
pub const MAX_CATALOG_DISCLOSURE_BYTES: usize = 8 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogDisclosure {
    pub project: [u8; 16],
    pub subject: String,
    pub scope: DiscoverScope,
}

impl CatalogDisclosure {
    pub fn same_partition(&self, other: &Self) -> bool {
        self.project == other.project && self.subject == other.subject
    }
}
