#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Prune,
    ShedFirst,
    Ordinary,
    Protect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    pub priority: Priority,
    pub invalid_selection: bool,
}

/// Packet-local routing facts retained across pacing without retaining the payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub(super) count: u8,
    pub(super) classification: Classification,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Classification {
    Ordinary,
    Carrier,
    Explicit { discardable: u32, protected: u32 },
}

impl Selection {
    /// Caller supplies the current authorized branch selection. Zero withdraws it.
    pub fn select(self, demand: u32) -> Option<Decision> {
        if demand == 0 {
            return None;
        }
        let result = |priority| {
            Some(Decision {
                priority,
                invalid_selection: false,
            })
        };
        let (discardable, protected) = match self.classification {
            Classification::Carrier => return result(Priority::Protect),
            Classification::Ordinary => return result(Priority::Ordinary),
            Classification::Explicit {
                discardable,
                protected,
            } => (discardable, protected),
        };
        let whole = demand == u32::MAX;
        if !whole && u64::from(demand) >> self.count != 0 {
            return Some(Decision {
                priority: Priority::Ordinary,
                invalid_selection: true,
            });
        }
        result(if protected & demand != 0 {
            Priority::Protect
        } else if discardable & demand != 0 {
            Priority::ShedFirst
        } else if whole {
            Priority::Ordinary
        } else {
            Priority::Prune
        })
    }
}
