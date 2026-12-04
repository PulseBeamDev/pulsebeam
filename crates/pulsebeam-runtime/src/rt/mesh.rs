//! Bounded worker-to-worker lanes. Placement is resolved when a route is
//! installed; a send uses that route directly without a registry lookup.

use std::num::NonZeroUsize;

use pulsebeam_queue::bounded;
pub use pulsebeam_queue::{Receiver as MeshInbox, Sender as MeshRoute, TryRecvError};

/// The setup directory for one inbound MPSC lane per worker. Drop it when no
/// further routes need installing; prepared routes own their own lifetimes.
pub struct WorkerMesh<T> {
    routes: Vec<MeshRoute<T>>,
}

impl<T> Clone for WorkerMesh<T> {
    fn clone(&self) -> Self {
        Self {
            routes: self.routes.clone(),
        }
    }
}

impl<T> WorkerMesh<T> {
    /// Return inbound owners in the same order as their setup slots.
    pub fn new(workers: NonZeroUsize, capacity: NonZeroUsize) -> (Self, Vec<MeshInbox<T>>) {
        let (routes, inboxes) = (0..workers.get()).map(|_| bounded(capacity)).unzip();
        (Self { routes }, inboxes)
    }

    /// Resolve a peer slot during setup or placement updates only.
    pub fn prepare(&self, slot: usize) -> Option<MeshRoute<T>> {
        self.routes.get(slot).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        collections::TrySendError,
        rt::{
            self,
            readiness::{Readiness, Wake},
        },
    };

    #[test]
    #[allow(clippy::expect_used, reason = "fixed two-worker test fixture")]
    fn ready_lane_and_saturated_lane_are_independent() {
        rt::block_on(async {
            let workers = NonZeroUsize::new(2).expect("two workers");
            let (mesh, inboxes) = WorkerMesh::new(workers, NonZeroUsize::MIN);
            let first = mesh.prepare(0).expect("first worker");
            let second = mesh.prepare(1).expect("second worker");
            assert!(mesh.prepare(2).is_none());
            let Ok([mut a, mut b]) = <[_; 2]>::try_from(inboxes) else {
                unreachable!("worker count was two");
            };
            drop(mesh);
            let competing_producer = first.clone();
            first.try_send(1).expect("first accepts");
            assert!(matches!(
                competing_producer.try_send(2),
                Err(TrySendError::Full(2))
            ));
            second.try_send(3).expect("second independent");
            let mut readiness = Readiness::<()>::default();
            assert_eq!(readiness.wait(Some(&mut b)).await, Wake::Readable);
            assert_eq!(b.try_recv(), Ok(3));
            assert_eq!(a.try_recv(), Ok(1));
            drop(second);
            assert_eq!(readiness.wait(Some(&mut b)).await, Wake::LaneClosed);
        })
        .expect("local runtime");
    }
}
