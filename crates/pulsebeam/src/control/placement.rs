use std::io;

#[cfg(test)]
mod tests;

use pulsebeam_runtime::rt::{ResidentReservation, RunnableRegistrar};

use crate::id::ShardId;

/// Selects an initial executor residence, then identifies the pinned adapter
/// for that worker. The adapter address is not the owner's identity.
pub(super) struct Admissions {
    registrar: RunnableRegistrar,
    workers: Vec<usize>,
    next: usize,
}

impl Admissions {
    pub(super) fn new(registrar: RunnableRegistrar, workers: Vec<usize>) -> Self {
        Self {
            registrar,
            workers,
            next: 0,
        }
    }

    pub(super) fn reserve(
        &mut self,
        forced: Option<usize>,
    ) -> io::Result<(ShardId, ResidentReservation)> {
        let ordered =
            (0..self.workers.len()).map(|offset| (self.next + offset) % self.workers.len());
        let mut workers = Vec::new();
        for worker in ordered.clone().map(|index| self.workers[index]) {
            if !workers.contains(&worker) {
                workers.push(worker);
            }
        }
        let reservation = if let Some(worker) = forced {
            if !workers.contains(&worker) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "worker has no ingress adapter",
                ));
            }
            self.registrar.reserve(worker)?
        } else {
            self.registrar.reserve_available(&workers)?
        };
        let index = ordered
            .into_iter()
            .find(|&i| self.workers[i] == reservation.worker())
            .ok_or_else(|| io::Error::other("reservation has no ingress adapter"))?;
        self.next = (index + 1) % self.workers.len();
        Ok((ShardId::new(index), reservation))
    }
}
