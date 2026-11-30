//! One-shot probe of a normally queued regional owner reply. The reply stays
//! in the routing inbox, owned by routing, until the old boot is withdrawn.

use std::{
    cell::RefCell,
    num::NonZeroU64,
    rc::{Rc, Weak},
};

use pulsebeam_core::identity::NodeId;
use pulsebeam_runtime::sync::oneshot;

pub type Boot = (NodeId, NonZeroU64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Entry {
    pub stream: NonZeroU64,
    pub reply: NonZeroU64,
}

#[derive(Debug)]
pub struct Replacement {
    pub successor: Boot,
    pub pending_before: bool,
    pub pending_after: bool,
}

pub struct Hold {
    pub queued: oneshot::Receiver<Entry>,
    pub replacement: oneshot::Receiver<Replacement>,
    _probe: Rc<RefCell<Probe>>,
}

pub(crate) struct Probe {
    receiver: NodeId,
    origin: Boot,
    pub(crate) publication: String,
    pub(crate) entry: Option<Entry>,
    queued: Option<oneshot::Sender<Entry>>,
    replacement: Option<oneshot::Sender<Replacement>>,
}

thread_local! {
    static PROBE: RefCell<Weak<RefCell<Probe>>> = const { RefCell::new(Weak::new()) };
}

pub fn hold(receiver: NodeId, origin: Boot, publication: String) -> Hold {
    let (on_queued, queued) = oneshot::channel();
    let (on_replacement, replacement) = oneshot::channel();
    let probe = Rc::new(RefCell::new(Probe {
        receiver,
        origin,
        publication,
        entry: None,
        queued: Some(on_queued),
        replacement: Some(on_replacement),
    }));
    PROBE.with_borrow_mut(|active| {
        assert!(
            active.upgrade().is_none(),
            "a regional permit is already held"
        );
        *active = Rc::downgrade(&probe);
    });
    Hold {
        queued,
        replacement,
        _probe: probe,
    }
}

pub(crate) fn observe<T>(
    receiver: NodeId,
    origin: Boot,
    f: impl FnOnce(&mut Probe) -> T,
) -> Option<T> {
    let probe = PROBE.with_borrow(Weak::upgrade)?;
    let mut probe = probe.borrow_mut();
    (probe.receiver == receiver && probe.origin == origin && probe.replacement.is_some())
        .then(|| f(&mut probe))
}

impl Probe {
    pub(crate) fn capture(&mut self, entry: Entry) {
        self.entry = Some(entry);
        if let Some(queued) = self.queued.take() {
            let _ = queued.send(entry);
        }
    }

    pub(crate) fn complete(&mut self, result: Replacement) {
        if let Some(replacement) = self.replacement.take() {
            let _ = replacement.send(result);
        }
    }
}
