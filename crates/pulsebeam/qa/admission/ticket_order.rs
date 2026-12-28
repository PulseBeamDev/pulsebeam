// Verus otherwise assigns false to the comparison contracts of derived
// implementations, contradicting the ordered index's key requirements.
impl<P: PartialEq, F: PartialEq> vstd::std_specs::cmp::PartialEqSpecImpl for Ticket<P, F> {
    closed spec fn obeys_eq_spec() -> bool {
        <(P, F) as vstd::std_specs::cmp::PartialEqSpec>::obeys_eq_spec()
    }

    closed spec fn eq_spec(&self, other: &Self) -> bool {
        vstd::std_specs::cmp::PartialEqSpec::eq_spec(
            &(self.principal, self.key), &(other.principal, other.key),
        )
    }
}

impl<P: PartialOrd, F: PartialOrd> vstd::std_specs::cmp::PartialOrdSpecImpl for Ticket<P, F> {
    closed spec fn obeys_partial_cmp_spec() -> bool {
        <(P, F) as vstd::std_specs::cmp::PartialOrdSpec>::obeys_partial_cmp_spec()
    }

    closed spec fn partial_cmp_spec(&self, other: &Self) -> Option<core::cmp::Ordering> {
        vstd::std_specs::cmp::PartialOrdSpec::partial_cmp_spec(
            &(self.principal, self.key), &(other.principal, other.key),
        )
    }
}

impl<P: Ord, F: Ord> vstd::std_specs::cmp::OrdSpecImpl for Ticket<P, F> {
    closed spec fn obeys_cmp_spec() -> bool {
        <(P, F) as vstd::std_specs::cmp::OrdSpec>::obeys_cmp_spec()
    }

    closed spec fn cmp_spec(&self, other: &Self) -> core::cmp::Ordering {
        vstd::std_specs::cmp::OrdSpec::cmp_spec(
            &(self.principal, self.key), &(other.principal, other.key),
        )
    }
}
