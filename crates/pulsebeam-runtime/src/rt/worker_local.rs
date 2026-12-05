use std::{
    any::Any,
    cell::{Cell, RefCell},
    io,
    rc::Rc,
    time::Duration,
};
use tokio::time::Instant;

/// Cumulative wall time since worker startup, split by whether a service was
/// being polled. Busy time belongs to the worker that performed it, even after
/// the service moves away or retires.
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkerOccupancy {
    pub busy: Duration,
    pub idle: Duration,
}

const SLOT_COUNT: usize = 3;
type Slots = [Option<Box<dyn Any>>; SLOT_COUNT];

/// A typed key for one subsystem in each worker's registry.
pub struct WorkerSlot<T> {
    index: usize,
    value: std::marker::PhantomData<fn() -> T>,
}

impl<T: 'static> WorkerSlot<T> {
    pub const INGRESS: Self = Self::new(0);
    pub const TX: Self = Self::new(1);
    pub const FABRIC: Self = Self::new(2);

    const fn new(index: usize) -> Self {
        Self {
            index,
            value: std::marker::PhantomData,
        }
    }

    /// Borrow this worker's subsystem synchronously. Neither the local registry
    /// nor its reference counts travel with a detachable owner.
    pub fn with<R>(&self, access: impl FnOnce(&mut T) -> R) -> io::Result<R> {
        ACTIVE
            .try_with(|local| {
                let slots = local.slots.borrow();
                let state = slots
                    .get(self.index)
                    .and_then(Option::as_ref)
                    .and_then(|value| value.downcast_ref::<Rc<RefCell<T>>>())
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::NotFound, "unknown worker slot")
                    })?;
                let mut state = state.try_borrow_mut().map_err(|_| {
                    io::Error::new(io::ErrorKind::WouldBlock, "worker slot already borrowed")
                })?;
                Ok(access(&mut state))
            })
            .map_err(|_| io::Error::other("outside a data worker operation"))?
    }
}

/// The data worker executing this synchronous operation, if any.
pub fn current_worker() -> Option<usize> {
    ACTIVE.try_with(|local| local.worker).ok()
}

/// Registers worker-local subsystems during pinned service startup. A failed
/// startup installs none of its slots.
pub struct WorkerStartup<'a> {
    local: &'a WorkerLocal,
    pending: Slots,
}

impl WorkerStartup<'_> {
    pub fn register<T: 'static>(
        &mut self,
        key: WorkerSlot<T>,
        state: Rc<RefCell<T>>,
    ) -> io::Result<()> {
        let pending = self
            .pending
            .get_mut(key.index)
            .ok_or_else(|| io::Error::other("invalid worker slot"))?;
        if pending.is_some()
            || self
                .local
                .slots
                .borrow()
                .get(key.index)
                .is_some_and(Option::is_some)
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "worker slot already registered",
            ));
        }
        *pending = Some(Box::new(state));
        Ok(())
    }
}

tokio::task_local! {
    static ACTIVE: Rc<WorkerLocal>;
}

pub(super) struct WorkerLocal {
    worker: usize,
    slots: RefCell<Slots>,
    started: Instant,
    busy: Cell<Duration>,
}

impl WorkerLocal {
    pub(super) fn new(worker: usize) -> Rc<Self> {
        Rc::new(Self {
            worker,
            slots: RefCell::default(),
            started: Instant::now(),
            busy: Cell::new(Duration::ZERO),
        })
    }

    pub(super) fn measure_poll<R>(self: &Rc<Self>, poll: impl FnOnce() -> R) -> (R, Duration) {
        let start = Instant::now();
        let result = self.with(poll);
        let elapsed = start.elapsed();
        self.busy.set(self.busy.get().saturating_add(elapsed));
        (result, elapsed)
    }

    pub(super) fn occupancy(&self) -> WorkerOccupancy {
        let busy = self.busy.get();
        WorkerOccupancy {
            busy,
            idle: self.started.elapsed().saturating_sub(busy),
        }
    }

    pub(super) fn with<R>(self: &Rc<Self>, operation: impl FnOnce() -> R) -> R {
        ACTIVE.sync_scope(self.clone(), operation)
    }

    pub(super) fn startup<R>(
        self: &Rc<Self>,
        launch: impl FnOnce(&mut WorkerStartup<'_>) -> io::Result<R>,
    ) -> io::Result<R> {
        let mut startup = WorkerStartup {
            local: self,
            pending: Slots::default(),
        };
        let result = self.with(|| launch(&mut startup))?;
        for (slot, pending) in self.slots.borrow_mut().iter_mut().zip(startup.pending) {
            if pending.is_some() {
                *slot = pending;
            }
        }
        Ok(result)
    }
}
