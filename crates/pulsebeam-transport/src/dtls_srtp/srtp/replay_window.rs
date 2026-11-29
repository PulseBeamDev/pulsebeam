#[derive(Debug)]
pub(super) struct ReplayWindow {
    pub(super) highest: u64,
    pub(super) bitmap: u64,
}

impl ReplayWindow {
    pub(super) fn accept(&mut self, index: u64) -> bool {
        if index > self.highest {
            let Some(shift) = index.checked_sub(self.highest) else {
                debug_assert!(false, "replay index ordering changed");
                return false;
            };
            self.bitmap = if shift >= 64 {
                1
            } else {
                (self.bitmap << shift) | 1
            };
            self.highest = index;
            return true;
        }
        let Some(delta) = self.highest.checked_sub(index) else {
            debug_assert!(false, "replay index ordering changed");
            return false;
        };
        if delta >= 64 || self.bitmap & (1 << delta) != 0 {
            return false;
        }
        self.bitmap |= 1 << delta;
        true
    }
}
