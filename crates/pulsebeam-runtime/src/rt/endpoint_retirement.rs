use std::{collections::HashMap, future::Future, hash::Hash, pin::Pin, task::Context};

use crate::sync::oneshot;

/// A worker has withdrawn an endpoint's ports but still owes its terminal
/// disposition. Only that incarnation's writers can hold its cutoff open.
pub struct EndpointRetirements<K, V>(HashMap<K, Retirement<V>>);

struct Retirement<V> {
    outcome: V,
    writers: Vec<oneshot::Receiver<()>>,
    cutoffs: Vec<oneshot::Sender<()>>,
}

impl<K, V> Default for EndpointRetirements<K, V> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<K: Copy + Eq + Hash, V> EndpointRetirements<K, V> {
    pub fn begin(&mut self, key: K, writers: Vec<oneshot::Receiver<()>>, outcome: V) {
        let entry = self.0.entry(key);
        let std::collections::hash_map::Entry::Vacant(entry) = entry else {
            crate::fatal!("endpoint retirement started twice");
        };
        entry.insert(Retirement {
            outcome,
            writers,
            cutoffs: Vec::new(),
        });
    }

    pub fn any(&self, mut matches: impl FnMut(&V) -> bool) -> bool {
        self.0.values().any(|entry| matches(&entry.outcome))
    }

    pub fn fence(&mut self, key: K, cutoff: oneshot::Sender<()>) {
        if let Some(entry) = self.0.get_mut(&key) {
            entry.cutoffs.push(cutoff);
        } else {
            let _ = cutoff.send(());
        }
    }

    /// A flow task owns both the socket and its completion sender. Drop of the
    /// task cancels its writes too, so a closed receipt is also terminal.
    pub fn poll_ready(&mut self, cx: &mut Context<'_>, mut settled: impl FnMut(K, V)) -> bool {
        let mut progressed = false;
        for (key, entry) in self.0.extract_if(|_, entry| {
            entry
                .writers
                .retain_mut(|writer| Pin::new(writer).poll(cx).is_pending());
            entry.writers.is_empty()
        }) {
            settled(key, entry.outcome);
            for cutoff in entry.cutoffs {
                let _ = cutoff.send(());
            }
            progressed = true;
        }
        progressed
    }
}
