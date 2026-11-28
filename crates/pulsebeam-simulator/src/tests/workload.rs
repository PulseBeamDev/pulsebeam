use bolero_generator::driver::{Driver, Options, Rng};
use proptest::num::usize::BinarySearch;
use proptest::prelude::*;
use proptest::strategy::{NewTree, ValueTree};
use proptest::test_runner::{RngAlgorithm, TestRng, TestRunner};
use std::borrow::Cow;
use std::fmt::Debug;
use std::ops::Bound::{Excluded, Included};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Generation {
    Bolero,
    Legacy,
}

pub(super) fn seed_rng(seed: u64) -> TestRng {
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&seed.to_le_bytes());
    TestRng::from_seed(RngAlgorithm::ChaCha, &bytes)
}

pub(super) fn choose_index(driver: &mut impl Driver, len: usize) -> Option<usize> {
    driver.gen_usize(Included(&0), Excluded(&len))
}

impl Generation {
    pub(super) fn select<T: Clone + Debug + 'static>(
        self,
        values: impl Into<Cow<'static, [T]>>,
    ) -> BoxedStrategy<T> {
        let values = values.into();
        assert!(!values.is_empty(), "empty workload choice");
        match self {
            Self::Bolero => Choice(values).boxed(),
            Self::Legacy => proptest::sample::select(values).boxed(),
        }
    }

    pub(super) fn flag(self) -> BoxedStrategy<bool> {
        match self {
            Self::Bolero => self.select(&[false, true] as &[_]),
            Self::Legacy => any::<bool>().boxed(),
        }
    }
}

#[derive(Debug)]
struct Choice<T: Clone + 'static>(Cow<'static, [T]>);

impl<T: Clone + Debug + 'static> Strategy for Choice<T> {
    type Tree = ChoiceTree<T>;
    type Value = T;

    fn new_tree(&self, runner: &mut TestRunner) -> NewTree<Self> {
        let mut driver = Rng::new(runner.rng(), &Options::default());
        let index = choose_index(&mut driver, self.0.len())
            .ok_or("Bolero did not select a workload value")?;
        Ok(ChoiceTree(self.0.clone(), BinarySearch::new(index)))
    }
}

// Keep the legacy runner's discrete binary-search shrink until semantic reduction takes over.
struct ChoiceTree<T: Clone + 'static>(Cow<'static, [T]>, BinarySearch);

impl<T: Clone + Debug> ValueTree for ChoiceTree<T> {
    type Value = T;

    fn current(&self) -> T {
        self.0[self.1.current()].clone()
    }

    fn simplify(&mut self) -> bool {
        self.1.simplify()
    }

    fn complicate(&mut self) -> bool {
        self.1.complicate()
    }
}
