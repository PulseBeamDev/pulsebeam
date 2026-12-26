use anyhow::{Context, Result};
use pulsebeam_link::PeerControl;
#[cfg(all(test, feature = "cluster-tests"))]
use pulsebeam_membership::NodeId;
use pulsebeam_runtime::{
    sync::{CancellationToken, mpsc},
    task,
};

use super::{generation_floor::Store, mesh::Member};

pub(crate) struct LocalBoot {
    pub(crate) member: Member,
    pub(crate) boot_id: [u8; 32],
    store: Store,
}

impl LocalBoot {
    pub(super) fn new(member: Member, store: Store) -> Result<Self> {
        let mut boot_id = [0; 32];
        rustls::crypto::aws_lc_rs::default_provider()
            .secure_random
            .fill(&mut boot_id)
            .map_err(|_| anyhow::anyhow!("generating local ownership boot identity"))?;
        Ok(Self {
            member,
            boot_id,
            store,
        })
    }

    #[cfg(not(all(test, feature = "cluster-tests")))]
    pub(crate) fn bind_ownership<T>(&self, peers: &mut [(super::ReceiptPeer, T)]) -> Result<()> {
        anyhow::ensure!(
            !peers.is_empty()
                && peers.iter().all(|(peer, _)| {
                    peer.local.0 == self.member.node
                        && peer.local.1 <= self.member.generation
                        && peer.authority_epoch == self.store.epoch()
                }),
            "ownership enrollment does not match local boot and epoch"
        );
        self.store
            .check_slots(peers.iter().map(|(peer, _)| peer.remote), [])?;
        // Enrollment pins a minimum, but receipts always name this committed boot.
        for (peer, _) in peers {
            peer.local.1 = self.member.generation;
        }
        Ok(())
    }

    pub(crate) async fn admit_sessions(
        self,
        candidates: mpsc::Receiver<BootSession>,
        admitted: mpsc::Sender<AdmittedBoot>,
        shutdown: CancellationToken,
    ) -> Result<()> {
        run(self.store, candidates, admitted, shutdown).await
    }
}

pub(crate) struct BootSession {
    pub(crate) peer: Member,
    pub(crate) boot_id: [u8; 32],
    #[cfg(all(test, not(feature = "sim")))]
    pub(crate) session: [u8; 32],
    pub(crate) control: PeerControl,
}

/// Only the durable admission owner can construct this proof. Controller code
/// uses the contained control lane only after replacing the old boot's state.
pub(crate) struct AdmittedBoot(BootSession);

impl AdmittedBoot {
    #[cfg(all(test, feature = "cluster-tests"))]
    pub(crate) fn peer(&self) -> Member {
        self.0.peer
    }

    pub(crate) fn into_session(self) -> BootSession {
        self.0
    }
}

async fn run(
    mut store: Store,
    mut candidates: mpsc::Receiver<BootSession>,
    admitted: mpsc::Sender<AdmittedBoot>,
    shutdown: CancellationToken,
) -> Result<()> {
    loop {
        let candidate = pulsebeam_runtime::select! {
        biased;
        _=shutdown.cancelled()=>return Ok(()),
        candidate=candidates.recv()=>match candidate {Some(candidate)=>candidate,None=>return Ok(())},
        };
        // Even if the lane closed while queued, remember an authenticated newer
        // boot. Its predecessor must not become eligible again after a connect flap.
        let peer = candidate.peer;
        let pin = candidate.boot_id;
        let (next, allowed) = task::spawn_blocking(move || {
            let permitted = store.admit(peer.node, peer.generation, pin);
            (store, permitted)
        })
        .await
        .context("joining regional boot persistence")?;
        store = next;
        if allowed? {
            let proof = AdmittedBoot(candidate);
            pulsebeam_runtime::select! {
                _ = shutdown.cancelled() => return Ok(()),
                result = admitted.send(proof) => {
                    if result.is_err() { return Ok(()); }
                }
            }
        }
    }
}

#[cfg(all(test, feature = "cluster-tests"))]
mod handoff_tests;

#[cfg(all(test, feature = "cluster-tests"))]
mod tests {
    use std::num::{NonZeroU64, NonZeroUsize};

    use crate::cluster::{REGIONAL_FRAME_BYTES, identity::Identity};
    use pulsebeam_link::StreamControl;

    use super::*;

    #[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
    async fn broker_publishes_only_durable_exact_boots() {
        let dir = tempfile::tempdir().unwrap();
        let identity = Identity::allocate(dir.path()).unwrap();
        let node = NodeId::new();
        let epoch = [8; 16];
        let store =
            Store::enroll(dir.path(), &identity, epoch, [(node, NonZeroU64::MIN)], []).unwrap();
        let (tx, rx) = mpsc::channel(1);
        let (admitted, mut accepted) = mpsc::channel(1);
        let shutdown = CancellationToken::new();
        let local = LocalBoot::new(
            Member {
                node: identity.node_id,
                generation: NonZeroU64::new(identity.generation).unwrap(),
            },
            store,
        )
        .unwrap();
        let broker = task::spawn(local.admit_sessions(rx, admitted, shutdown));
        let candidate = |generation, pin| {
            let (control, stream) =
                StreamControl::new_authenticated(NonZeroUsize::new(REGIONAL_FRAME_BYTES).unwrap());
            let input = BootSession {
                peer: Member {
                    node,
                    generation: NonZeroU64::new(generation).unwrap(),
                },
                boot_id: [pin; 32],
                #[cfg(not(feature = "sim"))]
                session: [pin; 32],
                control,
            };
            (input, stream)
        };
        let (current, _stream) = candidate(5, 5);
        tx.send(current).await.ok().unwrap();
        assert_eq!(
            accepted
                .recv()
                .await
                .unwrap()
                .into_session()
                .peer
                .generation
                .get(),
            5
        );
        let (stale, _stream) = candidate(4, 4);
        tx.send(stale).await.ok().unwrap();
        let (wrong_pin, _stream) = candidate(5, 9);
        tx.send(wrong_pin).await.ok().unwrap();
        let (reconnect, _stream) = candidate(5, 5);
        tx.send(reconnect).await.ok().unwrap();
        drop(tx);
        let accepted_pin = accepted.recv().await.unwrap().into_session().boot_id;
        assert_eq!(accepted_pin, [5; 32]);
        broker.await.unwrap().unwrap();
        assert!(accepted.recv().await.is_none());
    }
}
