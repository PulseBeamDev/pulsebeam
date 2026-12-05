use std::borrow::Borrow;
use std::fmt;

/// Node-local prefix of a route address. Runtime placement can change without
/// changing the partition that resolves an existing address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(transparent)]
pub struct RoutePartition(usize);

impl RoutePartition {
    pub const fn new(index: usize) -> Self {
        Self(index)
    }

    pub const fn index(self) -> usize {
        self.0
    }
}

impl From<usize> for RoutePartition {
    fn from(index: usize) -> Self {
        Self::new(index)
    }
}

impl From<RoutePartition> for usize {
    fn from(id: RoutePartition) -> Self {
        id.index()
    }
}

impl fmt::Display for RoutePartition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl Borrow<usize> for RoutePartition {
    fn borrow(&self) -> &usize {
        &self.0
    }
}
