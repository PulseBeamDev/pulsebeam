use super::{Instant, SharedPacket};
use crate::link::wan_host::PeerRepair;
use pulsebeam_link::BindingCutoff;

/// A return capability for one actual submission. It never crosses the wire.
pub(crate) enum Target {
    Peer(PeerRepair),
    Viewer(super::ViewerRepair),
}

impl Target {
    pub(crate) fn live(&self, now: Instant) -> bool {
        now < self.expires()
            && match self {
                Self::Peer(peer) => peer.downstream.is_live(),
                Self::Viewer(viewer) => viewer.authority.is_live_at(crate::clock::unix_now()),
            }
    }

    fn same_output(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Peer(a), Self::Peer(b)) => a.same_output(b),
            (Self::Viewer(a), Self::Viewer(b)) => {
                a.miss == b.miss && a.authority.id() == b.authority.id()
            }
            _ => false,
        }
    }

    pub(crate) fn expires(&self) -> Instant {
        match self {
            Self::Peer(peer) => peer.expires,
            Self::Viewer(viewer) => Instant::from_std(viewer.miss.expires()),
        }
    }
}

pub(crate) struct Request {
    pub position: u64,
    pub target: Target,
}

struct Pending {
    upstream: Option<BindingCutoff>,
    request: Request,
}

impl Pending {
    fn live(&self, now: Instant) -> bool {
        self.upstream.as_ref().is_none_or(BindingCutoff::is_live) && self.request.target.live(now)
    }
}

/// Owned by one receive installation, never shared across windows or encodings.
#[derive(Default)]
pub(crate) struct Waiters<const N: usize>(Vec<Pending>);

impl<const N: usize> Waiters<N> {
    pub(crate) fn request(
        &mut self,
        now: Instant,
        upstream: Option<BindingCutoff>,
        request: Request,
        retained: impl Fn(u64) -> bool,
        send: impl FnOnce() -> bool,
    ) -> bool {
        let position = request.position;
        let pending = Pending { upstream, request };
        if !pending.live(now) || !retained(position) {
            return false;
        }
        self.0
            .retain(|p| p.live(now) && retained(p.request.position));
        let mut sent = false;
        for p in &self.0 {
            if p.request.position == position {
                if p.request.target.same_output(&pending.request.target) {
                    return true;
                }
                sent = true;
            }
        }
        if self.0.len() >= N || (!sent && !send()) {
            return false;
        }
        self.0.push(pending);
        true
    }

    pub(crate) fn authorized(&self, now: Instant, position: u64) -> bool {
        self.0
            .iter()
            .any(|p| p.request.position == position && p.live(now))
    }

    /// Consume a requested response even if the last waiter has since retired.
    pub(crate) fn complete(&mut self, now: Instant, packet: &SharedPacket) -> bool {
        let mut requested = false;
        self.0.retain(|pending| {
            if pending.request.position != packet.position {
                return true;
            }
            requested = true;
            if pending.live(now)
                && packet.live(now)
                && pending.upstream.as_ref().map(BindingCutoff::id)
                    == packet.parent().map(|p| p.path.cutoff.id())
            {
                match &pending.request.target {
                    Target::Peer(peer) => peer.submit(now, &packet.image),
                    Target::Viewer(viewer) => viewer.submit(packet),
                }
            }
            false
        });
        requested
    }

    #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}
