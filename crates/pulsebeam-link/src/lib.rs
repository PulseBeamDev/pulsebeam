#![forbid(unsafe_code)]

//! Bounded delivery between independently owned execution contexts.

use std::collections::HashMap;
use std::num::NonZeroUsize;

mod control;
mod network;
pub mod wan;
pub use control::{CONTROL_FRAME_BYTES, PeerControl, StreamControl, StreamInbound, StreamOutbound};
pub use network::{CodecError, LinkError, NetworkId, NetworkPeer, NodeRouteKey};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct LinkTime(pub u64);

impl LinkTime {
    pub const fn from_nanos(ticks: u64) -> Self {
        Self(ticks)
    }
    pub const fn as_nanos(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceiveTime {
    pub monotonic: LinkTime,
    pub wall: Option<std::time::SystemTime>,
}

// Only provisioning writes these independent lifecycle words. Packet paths read
// them without locks or RMWs; queued packets carry indices, not shared refcounts.
#[allow(
    clippy::disallowed_types,
    reason = "cold-owned lifecycle table; independent atomic fences, no packet-rate writes or reference-count operations"
)]
mod lifecycle {
    pub(super) use std::sync::Arc;
    pub(super) use std::sync::atomic::{AtomicU64, Ordering};
    pub(super) type Shared<T> = Arc<T>;
    pub(super) type Fence = AtomicU64;
}
use lifecycle::{Fence, Ordering, Shared};

const QUEUE_CAPACITY: NonZeroUsize = const { NonZeroUsize::new(1024).unwrap() };
// Local ports reserve one entry for Receiver::readable's prefetch.
const LOCAL_RING_SIZE: NonZeroUsize =
    const { NonZeroUsize::new(QUEUE_CAPACITY.get().saturating_sub(1)).unwrap() };
const MAX_BINDINGS: usize = 65_536;
const MAX_PORTS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeliveryTag(u64);

impl DeliveryTag {
    pub const fn from_raw(value: u64) -> Self {
        Self(value)
    }

    pub const fn as_raw(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortId {
    owner: u64,
    slot: usize,
    generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BindingId {
    owner: u64,
    slot: usize,
    generation: u64,
}

pub struct Destination {
    pub port: PortId,
    pub tag: DeliveryTag,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindError {
    Closed,
    Capacity,
    UnsupportedProfile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendErrorKind {
    Full,
    Closed,
    Stale,
    NotReady,
    TooLarge,
}

#[derive(Debug)]
pub struct SendError<P> {
    pub kind: SendErrorKind,
    pub packet: P,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FabricPurpose {
    Live,
    RepairOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FabricIngress {
    pub association: NetworkId,
    pub key: NodeRouteKey,
    pub purpose: FabricPurpose,
}

#[derive(Debug)]
pub struct Received<P> {
    pub tag: DeliveryTag,
    pub packet: P,
    pub received_at: ReceiveTime,
}

struct Pending<P> {
    binding: BindingId,
    expires_at: LinkTime,
    received: Received<P>,
}

struct Table {
    bindings: Box<[Fence]>,
    ports: Box<[Fence]>,
}

impl Table {
    fn live(words: &[Fence], slot: usize, generation: u64) -> bool {
        words
            .get(slot)
            .is_some_and(|word| word.load(Ordering::Acquire) == generation)
    }

    fn binding_live(&self, binding: BindingId) -> bool {
        Self::live(&self.bindings, binding.slot, binding.generation)
    }

    fn port_live(&self, port: PortId) -> bool {
        Self::live(&self.ports, port.slot, port.generation)
    }

    fn allocate(words: &[Fence]) -> Option<(usize, u64)> {
        words.iter().enumerate().find_map(|(slot, word)| {
            let previous = word.load(Ordering::Relaxed);
            if previous % 2 != 0 {
                return None;
            }
            let generation = previous.checked_add(1)?;
            // Leave the final generation retired permanently, never wrap.
            if generation == u64::MAX {
                return None;
            }
            word.store(generation, Ordering::Release);
            Some((slot, generation))
        })
    }

    fn retire(words: &[Fence], slot: usize, generation: u64) {
        if let Some(word) = words.get(slot) {
            let _ = word.compare_exchange(
                generation,
                generation.saturating_add(1),
                Ordering::Release,
                Ordering::Relaxed,
            );
        }
    }
}

/// A generation-specific fence that a shard can apply at its lifecycle cutoff.
/// LinkControl still owns the binding record and its cleanup.
#[derive(Clone)]
pub struct BindingCutoff {
    table: Shared<Table>,
    binding: BindingId,
}

impl std::fmt::Debug for BindingCutoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BindingCutoff")
            .field("binding", &self.binding)
            .finish()
    }
}

impl BindingCutoff {
    pub fn id(&self) -> BindingId {
        self.binding
    }

    pub fn is_live(&self) -> bool {
        self.table.binding_live(self.binding)
    }

    pub fn fence(&self) {
        Table::retire(
            &self.table.bindings,
            self.binding.slot,
            self.binding.generation,
        );
    }
}

/// One provisioning owner. The clock closure must use the host's injected
/// monotonic domain, in production and simulation alike.
pub struct LinkControl<P> {
    owner: u64,
    table: Shared<Table>,
    clock: Shared<dyn Fn() -> LinkTime + Send + Sync>,
    ports: HashMap<usize, pulsebeam_queue::Sender<Pending<P>>>,
    bindings: HashMap<BindingId, BindingTarget>,
    next_network: u64,
}

impl<P> LinkControl<P> {
    pub fn new(clock: impl Fn() -> LinkTime + Send + Sync + 'static) -> Result<Self, BindError> {
        // Process-local identity allocation is cold-path only. Exhaustion fails
        // rather than making an old control's handles valid on another control.
        static NEXT_OWNER: Fence = Fence::new(1);
        let owner = NEXT_OWNER
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| BindError::Capacity)?;
        Ok(Self {
            owner,
            table: Shared::new(Table {
                bindings: (0..MAX_BINDINGS).map(|_| Fence::new(0)).collect(),
                ports: (0..MAX_PORTS).map(|_| Fence::new(0)).collect(),
            }),
            clock: Shared::new(clock),
            ports: HashMap::new(),
            bindings: HashMap::new(),
            next_network: 0,
        })
    }

    pub fn create_port(&mut self) -> Result<(PortId, LinkRx<P>), BindError> {
        let (slot, generation) = Table::allocate(&self.table.ports).ok_or(BindError::Capacity)?;
        let port = PortId {
            owner: self.owner,
            slot,
            generation,
        };
        let (sender, receiver) = pulsebeam_queue::bounded(LOCAL_RING_SIZE);
        self.ports.insert(slot, sender);
        Ok((
            port,
            LinkRx {
                port,
                table: self.table.clone(),
                clock: self.clock.clone(),
                receiver,
                drops: DropCounts::default(),
            },
        ))
    }

    pub fn bind_send(&mut self, to: Destination) -> Result<(BindingId, LinkTx<P>), BindError> {
        let Destination { port, tag } = to;
        if port.owner != self.owner || !self.table.port_live(port) {
            return Err(BindError::Closed);
        }
        let sender = self.ports.get(&port.slot).ok_or(BindError::Closed)?.clone();
        let binding = self.allocate_binding(BindingTarget::Local(port))?;
        Ok((
            binding,
            LinkTx {
                binding,
                port,
                tag,
                sender,
                table: self.table.clone(),
                clock: self.clock.clone(),
            },
        ))
    }

    fn allocate_binding(&mut self, target: BindingTarget) -> Result<BindingId, BindError> {
        let (slot, generation) =
            Table::allocate(&self.table.bindings).ok_or(BindError::Capacity)?;
        let binding = BindingId {
            owner: self.owner,
            slot,
            generation,
        };
        self.bindings.insert(binding, target);
        Ok(binding)
    }

    pub fn unbind(&mut self, binding: BindingId) {
        if self.bindings.remove(&binding).is_some() {
            Table::retire(&self.table.bindings, binding.slot, binding.generation);
        }
    }

    fn retire(&mut self, target: BindingTarget) {
        self.bindings.retain(|binding, held| {
            if *held == target {
                Table::retire(&self.table.bindings, binding.slot, binding.generation);
                false
            } else {
                true
            }
        });
    }

    pub fn close_port(&mut self, port: PortId) {
        if port.owner == self.owner && self.table.port_live(port) {
            Table::retire(&self.table.ports, port.slot, port.generation);
            self.retire(BindingTarget::Local(port));
            if let Some(sender) = self.ports.remove(&port.slot) {
                sender.close();
            }
        }
    }
}

impl<P> Drop for LinkControl<P> {
    fn drop(&mut self) {
        for word in self.table.ports.iter().chain(self.table.bindings.iter()) {
            let value = word.load(Ordering::Relaxed);
            if value % 2 != 0 {
                word.store(value.saturating_add(1), Ordering::Release);
            }
        }
        for sender in self.ports.values() {
            sender.close();
        }
    }
}

#[derive(PartialEq, Eq)]
enum BindingTarget {
    Local(PortId),
    Peer(NetworkId),
}

pub struct LinkTx<P> {
    binding: BindingId,
    table: Shared<Table>,
    clock: Shared<dyn Fn() -> LinkTime + Send + Sync>,
    port: PortId,
    tag: DeliveryTag,
    sender: pulsebeam_queue::Sender<Pending<P>>,
}

impl<P> std::fmt::Debug for LinkTx<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkTx")
            .field("binding", &self.binding)
            .finish_non_exhaustive()
    }
}

impl<P> PartialEq for LinkTx<P> {
    fn eq(&self, other: &Self) -> bool {
        self.binding == other.binding
    }
}
impl<P> Eq for LinkTx<P> {}

impl<P> Clone for LinkTx<P> {
    fn clone(&self) -> Self {
        Self {
            binding: self.binding,
            table: self.table.clone(),
            clock: self.clock.clone(),
            port: self.port,
            tag: self.tag,
            sender: self.sender.clone(),
        }
    }
}

impl<P> LinkTx<P> {
    pub fn is_live(&self) -> bool {
        self.table.binding_live(self.binding)
    }

    pub fn cutoff(&self) -> Option<BindingCutoff> {
        self.is_live().then(|| BindingCutoff {
            table: self.table.clone(),
            binding: self.binding,
        })
    }

    pub fn delivery_tag(&self) -> DeliveryTag {
        self.tag
    }

    pub fn try_send(&self, packet: P, expires_at: LinkTime) -> Result<(), SendError<P>> {
        self.try_send_received(
            packet,
            ReceiveTime {
                monotonic: (self.clock)(),
                wall: None,
            },
            expires_at,
        )
    }

    /// Retain the original host observation through a local ownership handoff.
    pub fn try_send_received(
        &self,
        packet: P,
        received_at: ReceiveTime,
        expires_at: LinkTime,
    ) -> Result<(), SendError<P>> {
        if !self.table.port_live(self.port) {
            return Err(SendError {
                kind: SendErrorKind::Closed,
                packet,
            });
        }
        if !self.is_live() {
            return Err(SendError {
                kind: SendErrorKind::Stale,
                packet,
            });
        }
        self.sender
            .try_send(Pending {
                binding: self.binding,
                expires_at,
                received: Received {
                    tag: self.tag,
                    packet,
                    received_at,
                },
            })
            .map_err(|error| {
                let (kind, pending) = match error {
                    pulsebeam_queue::TrySendError::Full(value) => (SendErrorKind::Full, value),
                    pulsebeam_queue::TrySendError::Closed(value) => (SendErrorKind::Closed, value),
                };
                SendError {
                    kind,
                    packet: pending.received.packet,
                }
            })
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropCounts {
    pub expired: u64,
    pub stale: u64,
    pub closed: u64,
}

pub struct LinkRx<P> {
    port: PortId,
    table: Shared<Table>,
    clock: Shared<dyn Fn() -> LinkTime + Send + Sync>,
    receiver: pulsebeam_queue::Receiver<Pending<P>>,
    drops: DropCounts,
}

impl<P> LinkRx<P> {
    /// Examines at most max queued items, including discarded items. Returns the
    /// number appended, preserving the caller's work bound under stale floods.
    pub fn try_recv_batch(&mut self, out: &mut Vec<Received<P>>, max: usize) -> usize {
        let before = out.len();
        let now = (self.clock)();
        for _ in 0..max {
            let Ok(pending) = self.receiver.try_recv() else {
                break;
            };
            if !self.table.port_live(self.port) {
                self.drops.closed = self.drops.closed.saturating_add(1);
            } else if !self.table.binding_live(pending.binding) {
                self.drops.stale = self.drops.stale.saturating_add(1);
            } else if pending.expires_at <= now {
                self.drops.expired = self.drops.expired.saturating_add(1);
            } else {
                out.push(pending.received);
            }
        }
        out.len().saturating_sub(before)
    }

    pub async fn readable(&mut self) -> bool {
        if !self.table.port_live(self.port) {
            return false;
        }
        self.receiver.readable().await && self.table.port_live(self.port)
    }

    pub fn drop_counts(&self) -> DropCounts {
        self.drops
    }
}

#[cfg(test)]
mod tests;
