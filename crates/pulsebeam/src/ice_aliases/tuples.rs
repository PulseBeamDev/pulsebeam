use std::net::SocketAddr;

use arc_swap::ArcSwapOption;
use pulsebeam_runtime::time::Instant;

use super::{Addressed, Binding, Target};

const STRIPES: usize = 256;
const ENTRIES_PER_STRIPE: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Tuple(SocketAddr, SocketAddr);

impl Tuple {
    pub(super) fn new(source: SocketAddr, destination: SocketAddr) -> Self {
        fn canonical(address: SocketAddr) -> SocketAddr {
            match address {
                SocketAddr::V6(v6) => v6
                    .ip()
                    .to_ipv4_mapped()
                    .map_or(address, |ip| SocketAddr::new(ip.into(), address.port())),
                SocketAddr::V4(_) => address,
            }
        }
        Self(canonical(source), canonical(destination))
    }
}

#[derive(Clone)]
struct Entry {
    tuple: Tuple,
    binding: Binding,
    installed: Instant,
}

#[derive(Clone)]
#[allow(
    clippy::disallowed_types,
    reason = "readers share immutable sorted tuple pages from one controller"
)]
pub(super) struct Tuples {
    pages: std::sync::Arc<[ArcSwapOption<Vec<Entry>>]>,
    hash: ahash::RandomState,
}

#[allow(
    clippy::disallowed_types,
    reason = "only the controller replaces bounded immutable tuple pages"
)]
impl Tuples {
    pub(super) fn new() -> Self {
        Self {
            pages: (0..STRIPES).map(|_| ArcSwapOption::empty()).collect(),
            hash: ahash::RandomState::new(),
        }
    }

    fn page(&self, tuple: Tuple) -> &ArcSwapOption<Vec<Entry>> {
        self.pages
            .get(usize::from(
                self.hash
                    .hash_one(tuple)
                    .to_ne_bytes()
                    .first()
                    .copied()
                    .unwrap_or_default(),
            ))
            .unwrap_or_else(|| pulsebeam_runtime::fatal!("tuple page must exist"))
    }

    pub(super) fn lookup(&self, tuple: Tuple) -> Option<Addressed> {
        let page = self.page(tuple).load();
        let page = page.as_ref()?;
        let index = page
            .binary_search_by_key(&tuple, |entry| entry.tuple)
            .ok()?;
        page.get(index)?.binding.addressed()
    }

    pub(super) fn install(
        &self,
        tuple: Tuple,
        binding: Binding,
        now: Instant,
    ) -> Option<(Tuple, Target)> {
        let stripe = self.page(tuple);
        let mut entries = stripe.load().as_deref().cloned().unwrap_or_default();
        let entry = Entry {
            tuple,
            binding,
            installed: now,
        };
        let previous = match entries.binary_search_by_key(&tuple, |old| old.tuple) {
            Ok(index) => {
                let old = entries.get_mut(index)?;
                Some(std::mem::replace(old, entry))
            }
            Err(mut index) => {
                let evicted = if entries.len() == ENTRIES_PER_STRIPE {
                    let (victim, _) = entries
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, old)| old.installed)?;
                    if victim < index {
                        index = index.saturating_sub(1);
                    }
                    Some(entries.remove(victim))
                } else {
                    None
                };
                entries.insert(index, entry);
                evicted
            }
        };
        stripe.store(Some(std::sync::Arc::new(entries)));
        previous.map(|old| (old.tuple, old.binding.target))
    }

    pub(super) fn remove(&self, tuple: Tuple, target: Target) {
        let stripe = self.page(tuple);
        let view = stripe.load();
        let Some(page) = view.as_deref() else {
            return;
        };
        let Ok(index) = page.binary_search_by_key(&tuple, |entry| entry.tuple) else {
            return;
        };
        if page
            .get(index)
            .is_none_or(|entry| entry.binding.target != target)
        {
            return;
        }
        let mut entries = page.clone();
        entries.remove(index);
        stripe.store((!entries.is_empty()).then(|| std::sync::Arc::new(entries)));
    }
}
