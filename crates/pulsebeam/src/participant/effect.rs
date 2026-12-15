#[derive(Debug, Clone)]
pub enum ParticipantEffect {
    NativeSourceRemoved {
        publication_id: crate::entity::PublicationKey,
        reference: u64,
    },
    LocalDemand {
        publication_id: crate::entity::PublicationKey,
        active: bool,
    },
    TrackPublished {
        publication_id: crate::entity::PublicationKey,
    },
    TrackUnpublished {
        publication_id: crate::entity::PublicationKey,
    },
}

impl ParticipantEffect {
    pub(crate) fn publication_id(&self) -> crate::entity::PublicationKey {
        match self {
            Self::NativeSourceRemoved { publication_id, .. }
            | Self::LocalDemand { publication_id, .. }
            | Self::TrackPublished { publication_id }
            | Self::TrackUnpublished { publication_id } => *publication_id,
        }
    }
}
