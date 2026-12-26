//! Operator-provisioned point-to-point ownership observation over Link.
//! No address, certificate, or incarnation is learned from membership gossip.

use std::{
    num::NonZeroU64,
    task::{Context, Poll},
    time::Duration,
};

use super::super::publisher_handoffs::Frame as HandoffFrame;
use super::{
    ControllerActor, Session,
    ownership::{
        receipt::{
            Authority, Issuer, PeerTrust, epoch::Trust, standby::wire::Frame as StandbyFrame,
        },
        wire,
    },
    transfer::{self, Frame},
};
use pulsebeam_core::identity::NodeId;
use pulsebeam_link::{LinkTime, PeerControl};
use pulsebeam_runtime::{sync::mpsc, time::Instant};

use crate::cluster::{ReceiptPeer, admission::AdmittedBoot};
const REFRESH: Duration = Duration::from_secs(3);
const REOPEN: Duration = Duration::from_secs(1);
const LIVENESS: Duration = Duration::from_secs(15);
const FRAME_TTL: Duration = Duration::from_millis(450);
const IMAGE_REFRESH_MIN_INTERVAL: Duration = Duration::from_millis(450);
const RECEIVE_BUDGET: usize = 16;

pub(in crate::control) struct Peer {
    remote: (NodeId, NonZeroU64),
    transport: Transport,
    association: Option<Association>,
    next_step: Instant,
    last_revision: u64,
}

enum Transport {
    Ownership(mpsc::Receiver<PeerControl>),
    Admitted(Option<PeerControl>),
}
#[cfg(test)]
pub(crate) mod tests;
struct Association {
    lane: PeerControl,
    epoch: Instant,
    session: Option<Session>,
    reader: transfer::Reader,
    sender: transfer::Sender,
    standby_cursor: usize,
    image_refresh: ImageRefresh,
    refresh: Instant,
    live_until: Instant,
}

struct ImageRefresh {
    announce: bool,
    announce_after: Instant,
    pull: bool,
    pull_after: Instant,
}

impl ImageRefresh {
    fn new(now: Instant) -> Self {
        Self {
            announce: false,
            announce_after: now,
            pull: false,
            pull_after: now,
        }
    }
}

impl Peer {
    pub(in crate::control) fn deadline(&self) -> Instant {
        self.next_step
    }

    pub(in crate::control) fn poll_control(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.association
            .as_mut()
            .filter(|association| association.session.is_some())
            .map_or(Poll::Pending, |association| {
                association.lane.poll_readable(cx)
            })
    }

    pub(in crate::control::controller) fn ownership_changed(&mut self) {
        if let Some(association) = &mut self.association {
            association.image_refresh.announce = true;
        }
    }

    fn step(&mut self, actor: &mut ControllerActor, now: Instant) {
        if self
            .association
            .as_ref()
            .is_some_and(|assoc| now >= assoc.live_until || assoc.lane.is_closed())
        {
            // An expired authority view still invalidates the routes it established.
            if let Some(session) = self.association.take().and_then(|assoc| assoc.session) {
                let _ = actor.close_ownership_peer(session);
            }
            self.next_step = now.checked_add(REOPEN).unwrap_or(now);
        }
        if now < self.next_step {
            if let Some(assoc) = &mut self.association
                && let Some(session) = assoc.session
                && assoc.lane.is_ready()
            {
                assoc.drain_control(actor, self.remote, session, &mut self.last_revision, now);
            }
            return;
        }
        self.next_step = now.checked_add(transfer::RETRY).unwrap_or(now);
        if let Some(assoc) = &mut self.association {
            assoc.step(actor, self.remote, &mut self.last_revision, now);
        } else {
            let lane = match &mut self.transport {
                Transport::Ownership(sessions) => sessions.try_recv().ok(),
                Transport::Admitted(lane) => lane.take(),
            };
            if let Some(lane) = lane.filter(PeerControl::is_ready) {
                self.association = Some(Association {
                    lane,
                    epoch: actor.ownership_epoch,
                    session: None,
                    reader: transfer::Reader::default(),
                    sender: transfer::Sender::default(),
                    standby_cursor: 0,
                    image_refresh: ImageRefresh::new(now),
                    refresh: now,
                    live_until: now.checked_add(LIVENESS).unwrap_or(now),
                });
            } else {
                self.next_step = now.checked_add(REOPEN).unwrap_or(now);
            }
        }
    }
}
impl Association {
    fn start_ownership_image(
        &mut self,
        actor: &mut ControllerActor,
        revision: NonZeroU64,
        now: Instant,
    ) {
        if let Some(Authority::Provisioned(trust)) = &actor.receipt_trust
            && let Ok(snapshot) = actor.local_endpoint_snapshot()
            && let Ok(bytes) = wire::encode_claims(revision, trust.checkpoint(), &snapshot)
        {
            self.sender.set_image(now, bytes);
        }
    }
    fn drain_control(
        &mut self,
        actor: &mut ControllerActor,
        remote: (NodeId, NonZeroU64),
        session: Session,
        last_revision: &mut u64,
        now: Instant,
    ) {
        let Some(expires_at) = self.reply_deadline(now) else {
            return;
        };
        let mut sampled = false;
        for _ in 0..RECEIVE_BUDGET {
            let Some(bytes) = self.lane.try_recv() else {
                break;
            };
            if let Some(frame) = StandbyFrame::decode(&bytes) {
                let _ =
                    actor.receive_standby_control(session, frame, now, super::SystemTime::now());
                continue;
            }
            if let Some(frame) = HandoffFrame::decode(&bytes) {
                if let Some(ack) = actor.receive_publisher_handoff(session, frame) {
                    let _ = self.lane.try_send(ack, expires_at);
                }
                continue;
            }
            match Frame::decode(&bytes) {
                Some(Frame::ImageChanged) => self.image_refresh.pull = true,
                Some(Frame::Pull(pull)) => {
                    if !sampled
                        && self.sender.needs_image(pull)
                        && let Some(revision) =
                            last_revision.checked_add(1).and_then(NonZeroU64::new)
                    {
                        sampled = true;
                        *last_revision = revision.get();
                        tracing::debug!(?remote, revision, "ownership pull received");
                        self.start_ownership_image(actor, revision, now);
                    }
                    for frame in self.sender.respond(now, pull) {
                        if self.lane.try_send(frame, expires_at).is_err() {
                            break;
                        }
                    }
                }
                Some(Frame::Chunk(chunk)) => {
                    let Some((bytes, deadline)) = self.reader.receive(now, chunk) else {
                        continue;
                    };
                    if !self.lane.is_ready() {
                        continue;
                    }
                    let Ok((revision, authority, endpoints)) = wire::decode_claims(&bytes) else {
                        continue;
                    };
                    if actor
                        .apply_ownership_snapshot(
                            session,
                            revision,
                            endpoints,
                            deadline,
                            Some(authority),
                        )
                        .is_err()
                    {
                        continue;
                    }
                    tracing::debug!(?remote, revision, "ownership image installed");
                    // A pull started before a partition may complete with
                    // less than a refresh interval left on its original cut.
                    let remaining = deadline.saturating_duration_since(now);
                    self.refresh = remaining
                        .checked_div(2)
                        .and_then(|half| now.checked_add(REFRESH.min(half)))
                        .unwrap_or(now);
                    self.live_until = now.checked_add(LIVENESS).unwrap_or(now);
                }
                None => {}
            }
        }
    }

    fn reply_deadline(&self, now: Instant) -> Option<LinkTime> {
        let at = now.checked_add(FRAME_TTL)?;
        u64::try_from(at.saturating_duration_since(self.epoch).as_nanos())
            .ok()
            .map(LinkTime)
    }

    fn step(
        &mut self,
        actor: &mut ControllerActor,
        remote: (NodeId, NonZeroU64),
        last_revision: &mut u64,
        now: Instant,
    ) {
        if !self.lane.is_ready() {
            return;
        }
        let session = if let Some(session) = self.session {
            session
        } else {
            let session = match actor.open_ownership_peer(remote.0, remote.1) {
                Ok(session) => session,
                Err(error) => {
                    tracing::debug!(?remote, ?error, "ownership open rejected");
                    return;
                }
            };
            tracing::debug!(?remote, "ownership opened");
            self.session = Some(session);
            session
        };
        let Some(expires_at) = self.reply_deadline(now) else {
            return;
        };
        if self.image_refresh.announce
            && now >= self.image_refresh.announce_after
            && self
                .lane
                .try_send(transfer::IMAGE_CHANGED.into(), expires_at)
                .is_ok()
        {
            self.image_refresh.announce = false;
            self.image_refresh.announce_after =
                now.checked_add(IMAGE_REFRESH_MIN_INTERVAL).unwrap_or(now);
        }
        // Schedule the local pull before responding to the peer's bulk window.
        // Both directions remain bounded even when media or the peer is stalled.
        if self.image_refresh.pull && now >= self.image_refresh.pull_after {
            self.image_refresh.pull = false;
            self.image_refresh.pull_after =
                now.checked_add(IMAGE_REFRESH_MIN_INTERVAL).unwrap_or(now);
            // A replacement grant may have invalidated the image in the current round.
            let _ = self.reader.start(now);
        } else if now >= self.refresh && !self.reader.pending(now) {
            let _ = self.reader.start(now);
        }
        if let Some(frame) = self.reader.pull(now) {
            let _ = self.lane.try_send(frame, expires_at);
        }
        if let Some(offer) = actor.publisher_handoffs.offer(remote, now) {
            let _ = self.lane.try_send(offer, expires_at);
        }
        if !actor.standby_outbox.is_empty()
            && let Some(Authority::Provisioned(trust)) = &actor.receipt_trust
            && actor.provisioned_claim_views_ready(trust, now)
        {
            actor
                .standby_outbox
                .send(&self.lane, expires_at, &mut self.standby_cursor);
        }
        self.drain_control(actor, remote, session, last_revision, now);
    }
}
impl ControllerActor {
    pub(crate) fn set_regional_boot_admissions(
        &mut self,
        admitted: mpsc::Receiver<AdmittedBoot>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.admitted_boots.is_none() && self.lifecycle.member().is_some(),
            "boot admission requires a single enrolled owner"
        );
        self.admitted_boots = Some(admitted);
        Ok(())
    }
    pub(in crate::control) fn drive_regional_boots(&mut self, now: Instant) {
        for _ in 0..crate::cluster::MAX_PROVISIONED_PEERS {
            let Some(boot) = self
                .admitted_boots
                .as_mut()
                .and_then(|rx| rx.try_recv().ok())
            else {
                break;
            };
            if let Err(error) = self.admit_ownership_boot(boot, now) {
                tracing::warn!(%error,"could not install admitted ownership boot");
            }
        }
    }
    pub(crate) fn add_ownership_peer(
        &mut self,
        spec: ReceiptPeer,
        sessions: Option<mpsc::Receiver<PeerControl>>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.lifecycle
                .member()
                .and_then(|member| member.origin(spec.remote.0))
                .is_some(),
            "ownership peer has no provisioned Fabric origin"
        );
        let transport = match sessions {
            Some(sessions) => Transport::Ownership(sessions),
            None => Transport::Admitted(None),
        };
        anyhow::ensure!(
            spec.authority_epoch != [0; 16],
            "empty ownership authority epoch"
        );
        let issuer = |(node, incarnation)| Issuer {
            trust_domain: spec.authority_epoch,
            node,
            incarnation,
        };
        let local = issuer(spec.local);
        let remote = issuer(spec.remote);
        match &mut self.receipt_trust {
            Some(Authority::Provisioned(trust)) => {
                anyhow::ensure!(
                    trust.matches_local(local, spec.receipt_key.public_key()),
                    "inconsistent provisioned receipt authority"
                );
                trust
                    .pin_peer(remote, spec.peer_receipt_key)
                    .map_err(|_| anyhow::anyhow!("invalid additional receipt authority"))?;
            }
            Some(Authority::Local(_)) => {
                anyhow::bail!("cannot mix local and provisioned receipt authority")
            }
            None => {
                let trust = Trust::new(local, spec.receipt_key, remote, spec.peer_receipt_key)
                    .map_err(|_| anyhow::anyhow!("invalid provisioned receipt authority"))?;
                self.receipt_trust = Some(Authority::Provisioned(Box::new(trust)));
            }
        }
        self.provisioned_peers.push(Peer {
            remote: spec.remote,
            transport,
            association: None,
            next_step: Instant::now(),
            last_revision: 0,
        });
        Ok(())
    }

    pub(in crate::control) fn admit_ownership_boot(
        &mut self,
        admission: AdmittedBoot,
        now: Instant,
    ) -> anyhow::Result<()> {
        let boot = admission.into_session();
        let peer = self
            .provisioned_peers
            .iter_mut()
            .find(|peer| peer.remote.0 == boot.peer.node)
            .ok_or_else(|| anyhow::anyhow!("admitted boot has no ownership slot"))?;
        let Transport::Admitted(lane) = &mut peer.transport else {
            anyhow::bail!("admitted ownership boot requires an enrolled slot")
        };
        let generation = boot.peer.generation;
        if !boot.peer.meets_floor(peer.remote.1) {
            return Ok(());
        }
        let mut superseded = None;
        if generation > peer.remote.1 {
            let Some(Authority::Provisioned(trust)) = &mut self.receipt_trust else {
                anyhow::bail!("enrolled ownership boot requires provisioned receipt authority");
            };
            trust
                .advance_peer(Issuer {
                    node: boot.peer.node,
                    incarnation: generation,
                    trust_domain: trust.issuer().trust_domain,
                })
                .map_err(|error| anyhow::anyhow!("advancing receipt authority: {error:?}"))?;
            peer.remote.1 = generation;
            peer.last_revision = 0;
            superseded = peer.association.take();
        }
        *lane = boot.control.is_ready().then_some(boot.control);
        peer.next_step = now;
        if let Some(session) = superseded.and_then(|old| old.session) {
            let _ = self.close_ownership_peer(session);
        }
        Ok(())
    }

    pub(in crate::control) fn drive_provisioned_peers(&mut self, now: Instant) {
        if !self.standby_outbox.is_empty() {
            self.refresh_standby_outbox(now, super::SystemTime::now());
        }
        let mut peers = std::mem::take(&mut self.provisioned_peers);
        for peer in &mut peers {
            peer.step(self, now);
        }
        self.provisioned_peers = peers;
    }
}
