use super::Runnable;
use vstd::prelude::*;

verus! {
impl<F, P> Runnable<F, P> {
    // The executor's start registry and worker factory are the only bootstrap.
    // Neither a move request nor a mailbox completion creates a runnable owner.
    pub fn initial(id: usize, worker: usize, future: F, slot: P) -> (owner: Self)
        ensures owner.identity() == (id, worker, 0), owner.payload() == future, owner.permit() == slot,
    {
        Self { id, worker, generation: 0, future, slot }
    }
}
}
