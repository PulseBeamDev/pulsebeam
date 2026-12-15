use super::*;
pub(super) use agent_core::observer::ResourceNotification;
use agent_core::observer::ResourceObservers;

impl Control {
    pub(in crate::native_actor) fn observe_resource<T>(
        &self,
        owner: u64,
        observe: impl FnOnce(
            &mut ResourceObservers,
            &agent_core::Agent,
            u64,
        ) -> Result<T, agent_core::AgentError>,
    ) -> Result<T, Error> {
        let core = self
            .core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut observers = self
            .resource_observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(observe(&mut observers, &core, owner)?)
    }

    pub(super) fn resource_notifications(
        &self,
        core: &agent_core::Agent,
        closing: bool,
    ) -> Vec<ResourceNotification> {
        let mut notifications = self
            .resource_observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prepare(core, closing);
        notifications.extend(self.watch_notifications(core, closing));
        notifications
    }
}
