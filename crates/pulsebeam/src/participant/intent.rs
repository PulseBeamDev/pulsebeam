use crate::entity::PublicationKey;

#[derive(Clone)]
pub struct VideoIntent {
    pub publication_id: PublicationKey,
    pub target_height: u32,
    pub min_height: u32,
    pub min_fps: u32,
    pub priority: u32,
}
