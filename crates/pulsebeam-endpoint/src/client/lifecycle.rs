//! One worker-owned connection for both carriers. Terminal signaling can
//! drain after media has been fenced, but never reinstates the media lease.
use super::{SignalingProtocol, Slots, webrtc};
use pulsebeam_core::{auth::AuthorizationExpiry, fabric::cutoff::Guard};
use pulsebeam_rtc::{DataChannelConfig, DataChannelInstallation, DataChannelInstallationState};
pub const MAX_UPSTREAM_SLOT_PER_TYPE: usize = 32;
#[derive(thiserror::Error, Debug)]
pub enum DisconnectReason {
    #[error("RTC connection closed: {0:?}")]
    RtcClosed(pulsebeam_rtc::CloseReason),
    #[error("Native signaling input error")]
    SignalingInput,
    #[error("Native signaling output error")]
    SignalingOutput,
    #[error("Native signaling channel closed")]
    SignalingClosed,
    #[error("Exceeded upstream SDP track limit ({MAX_UPSTREAM_SLOT_PER_TYPE} per media kind)")]
    TooManyUpstreamTracks,
}

pub struct Connection {
    pub slots: Slots,
    profile: SignalingProtocol,
    execution: Option<Guard>,
    revision: u64,
    expiry: AuthorizationExpiry,
    terminal: bool,
    disconnect: Option<DisconnectReason>,
    control: webrtc::ResourceChannel,
}

impl Connection {
    pub fn new(
        profile: SignalingProtocol,
        slots: Slots,
        expiry: AuthorizationExpiry,
        execution: Option<Guard>,
    ) -> Self {
        Self {
            profile,
            slots,
            expiry,
            execution,
            revision: 1,
            terminal: false,
            disconnect: None,
            control: Default::default(),
        }
    }
    pub fn profile(&self) -> SignalingProtocol {
        self.profile
    }
    pub fn expiry(&self) -> AuthorizationExpiry {
        self.expiry
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn terminal(&self) -> bool {
        self.terminal
    }
    pub fn stopped(&self) -> bool {
        self.terminal || self.execution.as_ref().is_some_and(Guard::stopped)
    }
    pub fn live(&self, now: u64) -> bool {
        self.disconnect.is_none()
            && !self.terminal
            && !self.expiry.is_expired_at(now)
            && self
                .execution
                .as_ref()
                .is_none_or(|guard| guard.current(now))
    }
    pub fn current(&self, revision: u64, now: u64) -> bool {
        revision == self.revision && self.live(now)
    }
    /// Returns true exactly once when the worker must withdraw its installations.
    #[must_use]
    pub fn synchronize(&mut self, grant: Option<(u64, AuthorizationExpiry)>) -> bool {
        if self.terminal {
            return false;
        }
        if self.stopped() {
            self.terminal = true;
            self.expiry = AuthorizationExpiry::from_unix_seconds(0);
            return true;
        }
        if let Some((revision, expiry)) = grant
            && revision > self.revision
        {
            self.revision = revision;
            self.expiry = expiry;
        }
        false
    }
    pub fn disconnect(&mut self, reason: DisconnectReason) -> bool {
        if self.disconnect.is_some() {
            return false;
        }
        self.disconnect = Some(reason);
        true
    }
    pub fn reason(&self) -> Option<&DisconnectReason> {
        self.disconnect.as_ref()
    }
    pub fn control_channel(&self) -> Option<DataChannelInstallation> {
        self.control.active()
    }
    pub fn open_channel(
        &mut self,
        installation: DataChannelInstallation,
        config: DataChannelConfig,
        state: impl FnOnce() -> Option<DataChannelInstallationState>,
    ) -> Result<bool, DisconnectReason> {
        self.control.open(
            &mut self.slots.web_resource_channel,
            installation,
            config,
            state,
        )
    }
    pub fn frame(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        self.control.frame(payload)
    }
    #[cfg(feature = "test-utils")]
    pub fn set_fixture_expiry(&mut self, value: AuthorizationExpiry) {
        self.expiry = value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pulsebeam_core::fabric::cutoff::Lease;
    #[test]
    fn delayed_grant_cannot_reopen_a_stopped_connection() {
        let expiry = AuthorizationExpiry::from_unix_seconds;
        let lease = Lease::new(expiry(40));
        let mut c = Connection::new(
            SignalingProtocol::State,
            Slots::default(),
            expiry(30),
            Some(lease.guard()),
        );
        assert!(c.current(1, 29));
        assert!(!c.synchronize(Some((3, expiry(40)))));
        assert!(!c.synchronize(Some((2, expiry(80)))));
        assert!(!c.current(1, 29));
        assert!(c.current(3, 39));
        assert!(!c.current(3, 40));
        lease.revoke();
        assert!(!c.live(29));
        assert!(c.synchronize(Some((4, expiry(60)))));
        assert!(!c.synchronize(Some((5, expiry(70)))));
        assert!(!c.live(29));
        assert!(c.disconnect(DisconnectReason::SignalingClosed));
        assert!(!c.disconnect(DisconnectReason::SignalingOutput));
        assert!(matches!(
            c.reason(),
            Some(DisconnectReason::SignalingClosed)
        ));
    }
}
