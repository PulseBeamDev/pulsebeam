//! A point-in-time projection of a scoped Fabric interest. It cannot read
//! packet values, activate a delivery, or administer the router.
use super::Profile;
use crate::identity::PublicationId;
use std::collections::BTreeMap;

/// Stable edge metadata. Route changes and declaration IDs do not constitute
/// a new publication and must not be exposed as discovery changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Publication {
    pub id: PublicationId,
    pub origin: u64,
    pub namespace: String,
    pub key: String,
    pub profile: Profile,
}

pub enum Snapshot {
    Pending,
    Incomplete,
    Ready(View),
}

pub struct View {
    pub revision: u64,
    available: BTreeMap<PublicationId, Publication>,
}

impl Snapshot {
    pub fn project<'a>(
        revision: Option<u64>,
        publications: impl Iterator<Item = &'a Publication>,
    ) -> Self {
        match revision {
            None => Self::Incomplete,
            Some(revision) => Self::Ready(View {
                revision,
                available: publications.map(|p| (p.id, p.clone())).collect(),
            }),
        }
    }
}

impl View {
    pub fn get(&self, id: PublicationId) -> Option<&Publication> {
        self.available.get(&id)
    }
    pub fn is_empty(&self) -> bool {
        self.available.is_empty()
    }
}
