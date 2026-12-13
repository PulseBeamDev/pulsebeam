use std::sync::Arc;

/// Owned executable dependencies supplied for one peer, separate from its
/// PeerConfiguration values. Providers are retained by native peer/environment
/// owners, not borrowed from the caller or factory builder.
#[derive(Clone, Default)]
pub struct PeerConnectionDependencies {
    /// Overrides the factory environment's trials for this peer. Does not
    /// change the factory environment or subsequently created default peers.
    pub field_trials: Option<Arc<dyn crate::FieldTrialsView>>,
    /// Independently owned callable video bitrate allocator factory/products.
    pub video_bitrate_allocator_factory: Option<crate::VideoBitrateAllocatorFactory>,
}
impl PeerConnectionDependencies {
    pub fn video_bitrate_allocator_factory(
        mut self,
        factory: &crate::VideoBitrateAllocatorFactory,
    ) -> Self {
        self.video_bitrate_allocator_factory = Some(factory.clone());
        self
    }
    pub fn video_bitrate_allocator_provider(
        self,
        provider: impl crate::VideoBitrateAllocatorFactoryProvider,
    ) -> Self {
        self.video_bitrate_allocator_factory(&crate::VideoBitrateAllocatorFactory::from_provider(
            provider,
        ))
    }
    pub fn field_trials(mut self, view: impl crate::FieldTrialsView) -> Self {
        self.field_trials = Some(Arc::new(view));
        self
    }
}
