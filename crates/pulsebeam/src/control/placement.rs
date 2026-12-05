use std::io;

#[cfg(test)]
mod tests;

use pulsebeam_runtime::rt::{ResidentReservation, RunnableRegistrar};

use crate::route::RoutePartition;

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
    ) -> io::Result<(RoutePartition, ResidentReservation)> {
        let adapters = self.workers.iter().copied().enumerate();
        let mut ordered = adapters
            .clone()
            .skip(self.next)
            .chain(adapters.take(self.next));
        let mut workers = Vec::new();
        for (_, worker) in ordered.clone() {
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
        let (index, _) = ordered
            .find(|&(_, worker)| worker == reservation.worker())
            .ok_or_else(|| io::Error::other("reservation has no ingress adapter"))?;
        let next = index.saturating_add(1);
        self.next = if next == self.workers.len() { 0 } else { next };
        Ok((RoutePartition::new(index), reservation))
    }
}
