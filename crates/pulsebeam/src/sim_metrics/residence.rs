use crate::entity::ConnectionId;
use std::{cell::RefCell, collections::HashMap};

thread_local! {
    static RESIDENTS: RefCell<HashMap<ConnectionId, usize>> = RefCell::new(HashMap::new());
}

pub(crate) fn admitted(connection: ConnectionId, resident: usize) {
    RESIDENTS.with_borrow_mut(|ids| assert!(ids.insert(connection, resident).is_none()));
}

pub(crate) fn retired(connection: ConnectionId) {
    RESIDENTS.with_borrow_mut(|ids| {
        ids.remove(&connection);
    });
}

pub fn admitted_resident(connection: ConnectionId) -> Option<usize> {
    RESIDENTS.with_borrow(|ids| ids.get(&connection).copied())
}
