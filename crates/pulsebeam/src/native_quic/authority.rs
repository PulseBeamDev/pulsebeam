use crate::{
    control::native::handoff::ExecutionAuthority,
    native_quic::projection::OutputAuthority,
    participant::media_authority::{
        MediaAuthority, MediaGrant, PublisherOutputAuthority, RtpWritePermission, unix_now,
    },
};
use pulsebeam_fabric::media::fanout::BranchAuthority;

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

#[expect(
    clippy::disallowed_types,
    reason = "the Fabric observer and native resident inspect the same immutable output grant set"
)]
type SharedOutputGrants = std::sync::Arc<Vec<(OutputAuthority, WireAuthority)>>;

#[derive(Clone, Default)]
pub(crate) struct OutputGrants(Option<SharedOutputGrants>);

impl OutputGrants {
    pub(crate) fn new(grants: Vec<(OutputAuthority, WireAuthority)>) -> Self {
        Self((!grants.is_empty()).then(|| SharedOutputGrants::new(grants)))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub(crate) fn entries(&self) -> &[(OutputAuthority, WireAuthority)] {
        self.0.as_deref().map_or(&[], Vec::as_slice)
    }

    pub(crate) fn get(&self, tag: OutputAuthority) -> Option<&WireAuthority> {
        self.entries()
            .iter()
            .find_map(|(granted, grant)| (*granted == tag).then_some(grant))
    }

    pub(crate) fn authorizes(&self, tag: OutputAuthority) -> bool {
        self.get(tag).is_some_and(WireAuthority::is_live)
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
