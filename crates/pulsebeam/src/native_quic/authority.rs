use crate::{
    control::native::handoff::ExecutionAuthority,
    participant::media_authority::{
        MediaAuthority, MediaGrant, PublisherOutputAuthority, RtpWritePermission, unix_now,
    },
    route::fabric::local::BranchAuthority,
};

pub(crate) struct ResourceGeneration {
    issuer: MediaGrant,
    pub(crate) authority: MediaAuthority,
}

impl Default for ResourceGeneration {
    fn default() -> Self {
        let (issuer, authority) = MediaGrant::pair(None);
        Self { issuer, authority }
    }
}

impl ResourceGeneration {
    pub(crate) fn fence(&self) {
        self.issuer.fence();
    }
}

#[derive(Clone)]
pub(crate) struct WireAuthority {
    pub(crate) connection: MediaAuthority,
    pub(crate) execution: ExecutionAuthority,
    pub(crate) resource: Option<MediaAuthority>,
    pub(crate) delivery: Option<RtpWritePermission>,
    pub(crate) subscriber_control: Option<(BranchAuthority, PublisherOutputAuthority)>,
}

impl WireAuthority {
    pub(crate) fn is_live(&self) -> bool {
        self.is_live_at(unix_now())
    }

    pub(crate) fn is_live_at(&self, now: u64) -> bool {
        self.connection.authorizes(now)
            && self.execution.is_live()
            && self
                .resource
                .as_ref()
                .is_none_or(|authority| authority.authorizes(now))
            && self
                .delivery
                .as_ref()
                .is_none_or(|permission| permission.is_live_at(now))
            && self
                .subscriber_control
                .as_ref()
                .is_none_or(|(branch, publisher)| branch.is_live() && publisher.is_live_at(now))
    }
}
