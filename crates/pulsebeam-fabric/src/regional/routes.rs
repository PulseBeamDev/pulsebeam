use std::{collections::BTreeMap, num::NonZeroU64};

use pulsebeam_link::{LinkTime, NetworkId, PeerControl};
use pulsebeam_runtime::{sync::mpsc, time::Instant};

use crate::{media::branch_lease::Attachment, mesh::Exchange};

use super::{
    ControlEpoch, Member,
    forwarding::{Link, Links},
};

#[derive(Default)]
pub struct Border {
    sessions: Option<mpsc::Receiver<PeerControl>>,
    lane: Option<(NonZeroU64, PeerControl)>,
    control_epoch: ControlEpoch,
    media: Option<NetworkId>,
}

impl Border {
    pub fn configured(sessions: mpsc::Receiver<PeerControl>) -> Self {
        Self {
            sessions: Some(sessions),
            ..Self::default()
        }
    }

    pub fn advance(&mut self) {
        if self.live().is_some() {
            return;
        }
        self.lane = None;
        if let Some(sessions) = &mut self.sessions
            && let Ok(lane) = sessions.try_recv()
        {
            self.install_lane(lane);
        }
    }

    pub fn install_lane(&mut self, lane: PeerControl) {
        if let Some(live) = self
            .control_epoch
            .install(|| lane.is_ready().then_some(lane))
        {
            self.lane = Some(live);
        }
    }

    pub fn live(&self) -> Option<(NonZeroU64, &PeerControl)> {
        let (stream, lane) = self.lane.as_ref().filter(|(_, lane)| lane.is_ready())?;
        Some((*stream, lane))
    }

    pub fn try_recv(&mut self) -> Option<(NonZeroU64, Box<[u8]>)> {
        let (stream, lane) = self.lane.as_mut()?;
        Some((*stream, lane.try_recv()?))
    }

    pub fn media(&self) -> Option<NetworkId> {
        self.media
    }

    pub fn attach_media(&mut self, association: NetworkId) -> bool {
        if self.media.is_some() {
            return false;
        }
        self.media = Some(association);
        true
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct MediaEdge {
    pub link: Link,
    pub network: NetworkId,
}

impl Attachment for MediaEdge {
    type Association = NetworkId;

    fn association(&self) -> NetworkId {
        self.network
    }
}

pub trait RoutedPeer {
    fn member(&self) -> Member;
    fn control(&self, member: Member) -> Option<(NonZeroU64, &PeerControl)>;
    fn media(&self, member: Member) -> Option<NetworkId>;
}

pub struct Connected<'a, P> {
    pub epoch: Instant,
    pub now: Instant,
    pub mesh: Option<&'a Exchange>,
    pub peers: &'a [P],
    pub borders: &'a BTreeMap<Member, Border>,
}

impl<P: RoutedPeer> Connected<'_, P> {
    pub fn discovery_links(&self) -> Vec<Link> {
        self.borders
            .keys()
            .copied()
            .chain(self.peers.iter().map(RoutedPeer::member))
            .filter_map(|member| self.link(member))
            .collect()
    }

    pub fn media_edge(&self, link: Link) -> Option<MediaEdge> {
        if self.link(link.member) != Some(link) {
            return None;
        }
        let network = self
            .borders
            .get(&link.member)
            .and_then(Border::media)
            .or_else(|| self.peers.iter().find_map(|peer| peer.media(link.member)))?;
        Some(MediaEdge { link, network })
    }

    fn lane(&self, target: Member) -> Option<(NonZeroU64, &PeerControl)> {
        self.borders
            .get(&target)
            .and_then(Border::live)
            .or_else(|| self.peers.iter().find_map(|peer| peer.control(target)))
    }
}

impl<P: RoutedPeer> Links for Connected<'_, P> {
    fn first_local_hop(&self, destination: Member) -> Option<Member> {
        let mesh = self.mesh?;
        let primary = *mesh.path(destination)?.first()?;
        if self.lane(primary).is_some() {
            return Some(primary);
        }
        // The installed media path can drain while its control lane is closed.
        // Route new control requests over a live, independent first hop.
        let (_, alternate) = mesh.protection_paths(destination, self.now)?;
        alternate
            .first()
            .copied()
            .filter(|hop| self.lane(*hop).is_some())
    }

    fn link(&self, member: Member) -> Option<Link> {
        Some(Link {
            member,
            stream: self.lane(member)?.0,
        })
    }

    fn send(&self, link: Link, bytes: Box<[u8]>, expires: Instant) -> bool {
        let Some((stream, lane)) = self.lane(link.member) else {
            return false;
        };
        let expiry = expires.saturating_duration_since(self.epoch);
        stream == link.stream
            && u64::try_from(expiry.as_nanos())
                .is_ok_and(|deadline| lane.try_send(bytes, LinkTime::from_nanos(deadline)).is_ok())
    }
}
