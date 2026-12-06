use std::collections::VecDeque;

/// Accepted input for one endpoint lifetime. The sole consumer owns this inbox;
/// socket aliases resolve the lifetime before offering to it. No executor
/// context or socket is stored with the input.
pub struct EndpointInbox<T> {
    inputs: VecDeque<T>,
    capacity: usize,
}

impl<T> EndpointInbox<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            inputs: VecDeque::new(),
            capacity,
        }
    }

    pub fn offer(&mut self, input: T) -> Result<(), T> {
        if self.inputs.len() >= self.capacity {
            return Err(input);
        }
        self.inputs.push_back(input);
        Ok(())
    }

    pub fn offer_with(&mut self, input: impl FnOnce() -> T) -> bool {
        if self.inputs.len() >= self.capacity {
            return false;
        }
        self.inputs.push_back(input());
        true
    }

    pub fn front_mut(&mut self) -> Option<&mut T> {
        self.inputs.front_mut()
    }

    pub fn pop(&mut self) -> Option<T> {
        self.inputs.pop_front()
    }

    pub fn shed_oldest(&mut self, matches: impl FnMut(&T) -> bool) -> Option<T> {
        self.inputs
            .iter()
            .position(matches)
            .and_then(|position| self.inputs.remove(position))
    }

    pub fn len(&self) -> usize {
        self.inputs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inputs.is_empty()
    }

    pub fn clear(&mut self) {
        self.inputs.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::EndpointInbox;

    #[test]
    fn capacity_and_selective_shedding_preserve_the_surviving_input_order() {
        let mut inbox = EndpointInbox::new(3);
        assert_eq!(inbox.offer(1), Ok(()));
        assert_eq!(inbox.offer(2), Ok(()));
        assert_eq!(inbox.offer(3), Ok(()));
        assert_eq!(inbox.offer(4), Err(4));
        assert_eq!(inbox.shed_oldest(|n| *n % 2 == 0), Some(2));
        assert_eq!(inbox.offer(4), Ok(()));
        assert_eq!(inbox.pop(), Some(1));
        assert_eq!(inbox.pop(), Some(3));
        assert_eq!(inbox.pop(), Some(4));
        assert_eq!(inbox.pop(), None);
    }
}
