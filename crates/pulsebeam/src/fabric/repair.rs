use super::ViewerRepair;
use super::{Instant, SharedPacket};

impl ViewerRepair {
    pub(crate) fn live(&self, now: Instant) -> bool {
        now < self.expires() && self.authority.is_live_at(crate::clock::unix_now())
    }

    fn same_output(&self, other: &Self) -> bool {
        self.miss == other.miss && self.authority.id() == other.authority.id()
    }

    pub(crate) fn expires(&self) -> Instant {
        Instant::from_std(self.miss.expires())
    }
}

pub(crate) struct Request {
    pub position: u64,
    pub target: ViewerRepair,
}

struct Pending {
    request: Request,
}

impl Pending {
    fn live(&self, now: Instant) -> bool {
        self.request.target.live(now)
    }
}

/// Owned by one receive installation, never shared across bindings or encodings.
#[derive(Default)]
pub(crate) struct Waiters<const N: usize>(Vec<Pending>);

impl<const N: usize> Waiters<N> {
    pub(crate) fn request(
        &mut self,
        now: Instant,
        request: Request,
        retained: impl Fn(u64) -> bool,
        send: impl FnOnce() -> bool,
    ) -> bool {
        let position = request.position;
        let pending = Pending { request };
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

    /// Consume a requested response even if the last waiter has since retired.
    pub(crate) fn complete(&mut self, now: Instant, packet: &SharedPacket) -> bool {
        let mut requested = false;
        self.0.retain(|pending| {
            if pending.request.position != packet.position {
                return true;
            }
            requested = true;
            if pending.live(now) && packet.live(now) {
                pending.request.target.submit(packet);
            }
            false
        });
        requested
    }
}
