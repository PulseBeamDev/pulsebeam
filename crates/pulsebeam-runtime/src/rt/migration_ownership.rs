//! Affine service ownership across native worker handoffs.

use vstd::prelude::*;

verus! {
#[derive(Clone, Copy)]
pub struct MoveStamp {
    pub id: usize,
    pub source: usize,
    pub destination: usize,
    pub generation: u64,
}

pub fn next_generation(previous: u64) -> (next: Option<u64>)
    ensures
        (next is None) == (previous == u64::MAX),
        next is Some ==> next->Some_0 as int == previous as int + 1,
{
    previous.checked_add(1)
}

pub fn matches_move(expected: MoveStamp, observed: MoveStamp) -> (matches: bool)
    ensures matches == (expected == observed),
{
    expected.id == observed.id && expected.source == observed.source
        && expected.destination == observed.destination && expected.generation == observed.generation
}

pub fn accepts_move(id: usize, worker: usize, previous: u64, route: MoveStamp) -> (accepted: bool)
    ensures accepted == (route.id == id && route.source == worker && route.destination != worker
        && route.generation as int == previous as int + 1),
{
    route.id == id && route.source == worker && route.destination != worker
        && next_generation(previous) == Some(route.generation)
}

pub struct Runnable<F, P> {
    id: usize,
    worker: usize,
    generation: u64,
    future: F,
    slot: P,
}

impl<F, P> Runnable<F, P> {
    pub closed spec fn identity(&self) -> (usize, usize, u64) {
        (self.id, self.worker, self.generation)
    }

    pub closed spec fn payload(&self) -> F { self.future }
    pub closed spec fn permit(&self) -> P { self.slot }

    // The executor's start registry and worker factory are the only bootstrap.
    // Neither a move request nor a mailbox completion creates a runnable owner.
    pub fn initial(id: usize, worker: usize, future: F, slot: P) -> (owner: Self)
        ensures owner.identity() == (id, worker, 0), owner.payload() == future, owner.permit() == slot,
    {
        Self { id, worker, generation: 0, future, slot }
    }

    pub fn stamp(&self) -> (stamp: (usize, usize, u64))
        ensures stamp == self.identity(),
    {
        (self.id, self.worker, self.generation)
    }

    pub fn future(&self) -> (future: &F)
        ensures *future == self.payload(),
    {
        &self.future
    }

    pub fn future_mut(&mut self) -> (future: &mut F)
        ensures final(self).identity() == old(self).identity(), final(self).permit() == old(self).permit(),
    {
        &mut self.future
    }

    pub fn retire(self) {}

    pub fn depart(self, route: MoveStamp, destination: P) -> (transit: Option<Transit<F, P>>)
        ensures
            (transit is Some) == (route.id == self.identity().0 && route.source == self.identity().1
                && route.source != route.destination && route.generation > self.identity().2),
            transit is Some ==> transit->Some_0.route_spec() == route
                && transit->Some_0.payload() == self.payload()
                && transit->Some_0.legs() == (Leg::Outbound { source: self.permit(), destination }),
    {
        if self.id != route.id || self.worker != route.source || route.source == route.destination
            || route.generation <= self.generation {
            return None;
        }
        Some(Transit {
            future: self.future,
            route,
            leg: Leg::Outbound { source: self.slot, destination },
        })
    }
}

pub enum Leg<P> {
    Outbound { source: P, destination: P },
    Returning { source: P },
}

pub struct Transit<F, P> {
    route: MoveStamp,
    future: F,
    leg: Leg<P>,
}

impl<F, P> Transit<F, P> {
    pub closed spec fn route_spec(&self) -> MoveStamp { self.route }
    pub closed spec fn payload(&self) -> F { self.future }
    pub closed spec fn legs(&self) -> Leg<P> { self.leg }

    pub fn route(&self) -> (route: MoveStamp)
        ensures route == self.route_spec(),
    {
        self.route
    }

    pub fn future_mut(&mut self) -> (future: &mut F)
        ensures final(self).route_spec() == old(self).route_spec(), final(self).legs() == old(self).legs(),
    {
        &mut self.future
    }

    // Consumes the outbound token and releases the unused destination slot.
    // A return leg cannot be rolled back again.
    pub fn rollback(self) -> (returning: Option<Self>)
        ensures
            (returning is Some) == (self.legs() is Outbound),
            returning is Some ==> returning->Some_0.route_spec() == self.route_spec()
                && returning->Some_0.payload() == self.payload()
                && returning->Some_0.legs() == (Leg::Returning { source: self.legs()->Outbound_source }),
    {
        match self.leg {
            Leg::Outbound { source, .. } => Some(Self {
                route: self.route,
                future: self.future,
                leg: Leg::Returning { source },
            }),
            Leg::Returning { .. } => None,
        }
    }

    pub open spec fn expected_worker(&self) -> usize {
        if self.legs() is Outbound { self.route_spec().destination } else { self.route_spec().source }
    }

    pub fn target(&self) -> (worker: usize)
        ensures worker == self.expected_worker(),
    {
        match self.leg {
            Leg::Outbound { .. } => self.route.destination,
            Leg::Returning { .. } => self.route.source,
        }
    }

    pub fn is_returning(&self) -> (returning: bool)
        ensures returning == (self.legs() is Returning),
    {
        match self.leg {
            Leg::Outbound { .. } => false,
            Leg::Returning { .. } => true,
        }
    }

    pub fn install(self, worker: usize, registered: bool) -> (runnable: Option<Runnable<F, P>>)
        ensures
            (runnable is Some) == (registered && worker == self.expected_worker()),
            runnable is Some ==> runnable->Some_0.identity()
                == (self.route_spec().id, worker, self.route_spec().generation),
            runnable is Some ==> runnable->Some_0.payload() == self.payload(),
            runnable is Some ==> runnable->Some_0.permit() == match self.legs() {
                Leg::Outbound { destination, .. } => destination,
                Leg::Returning { source } => source,
            },
    {
        let (target, slot) = match self.leg {
            Leg::Outbound { destination, .. } => (self.route.destination, destination),
            Leg::Returning { source } => (self.route.source, source),
        };
        if worker != target || !registered {
            return None;
        }
        Some(Runnable {
            id: self.route.id,
            generation: self.route.generation,
            worker,
            future: self.future,
            slot,
        })
    }
}
}
