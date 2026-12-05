use vstd::prelude::*;

verus! {
#[derive(Clone, Copy)]
pub struct MoveStamp {
    pub id: usize,
    pub source: usize,
    pub destination: usize,
    pub previous: u64,
    pub generation: u64,
    pub attempt: u64,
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
        && expected.destination == observed.destination && expected.previous == observed.previous
        && expected.generation == observed.generation && expected.attempt == observed.attempt
}

pub fn in_frozen_frontier(sequence: u64, cutoff: u64) -> (included: bool)
    ensures included == (0 < sequence && sequence <= cutoff),
{
    sequence != 0 && sequence <= cutoff
}

pub fn accepts_move(id: usize, worker: usize, previous: u64, route: MoveStamp) -> (accepted: bool)
    ensures accepted == (route.id == id && route.source == worker && route.destination != worker
        && route.previous == previous && route.attempt != 0
        && route.generation as int == previous as int + 1),
{
    route.id == id && route.source == worker && route.destination != worker
        && route.previous == previous && route.attempt != 0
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
                && route.source != route.destination && route.previous == self.identity().2
                && route.attempt != 0 && route.generation as int == self.identity().2 as int + 1),
            transit is Some ==> transit->Some_0.route_spec() == route
                && transit->Some_0.payload() == self.payload()
                && transit->Some_0.legs() == (Leg::Outbound { source: self.permit(), destination }),
    {
        if !accepts_move(self.id, self.worker, self.generation, route) {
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

    pub open spec fn installed_generation(&self) -> u64 {
        if self.legs() is Outbound { self.route_spec().generation } else { self.route_spec().previous }
    }

    pub fn install(self, worker: usize, registered: bool) -> (runnable: Option<Runnable<F, P>>)
        ensures
            (runnable is Some) == (registered && worker == self.expected_worker()),
            runnable is Some ==> runnable->Some_0.identity()
                == (self.route_spec().id, worker, self.installed_generation()),
            runnable is Some ==> runnable->Some_0.payload() == self.payload(),
            runnable is Some ==> runnable->Some_0.permit() == match self.legs() {
                Leg::Outbound { destination, .. } => destination,
                Leg::Returning { source } => source,
            },
    {
        let (target, generation, slot) = match self.leg {
            Leg::Outbound { destination, .. } => (self.route.destination, self.route.generation, destination),
            Leg::Returning { source } => (self.route.source, self.route.previous, source),
        };
        if worker != target || !registered {
            return None;
        }
        Some(Runnable {
            id: self.route.id,
            generation,
            worker,
            future: self.future,
            slot,
        })
    }
}
}
