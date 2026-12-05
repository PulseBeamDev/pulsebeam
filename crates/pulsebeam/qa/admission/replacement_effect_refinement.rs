// This proof is composed with the shipped AckSlot and the abstract step relation.

spec fn effect_outstanding(s: State, shard: nat) -> bool {
    match s.batch {
        Some(b) => !b.retired && b.requested.contains(shard)
            && !b.observed.contains(shard) && !b.failed.contains(shard),
        None => false,
    }
}

spec fn effect_stamp(s: State) -> Stamp {
    match s.batch {
        Some(b) => b.stamp,
        None => Stamp { attempt: 0, predecessor: 0, generation: 0 },
    }
}

spec fn effect_key<E>(endpoint: E, shard: nat, stamp: Stamp) -> (E, nat, nat, nat, nat) {
    (endpoint, stamp.attempt, stamp.predecessor, shard, stamp.generation)
}

proof fn cutoff_issue_refines_step(d: Domain, s: State, shard: nat, generation: nat, post: State)
    requires
        replacement_safe(d, s),
        step(d, s, Action::RequestCutoff(shard, generation)) == Some(post),
    ensures
        effect_outstanding(post, shard),
        effect_stamp(post) == (Stamp { generation, ..current_stamp(s, s.pending.unwrap()) }),
        post.issued.contains((shard, effect_stamp(post))),
{
}

proof fn retirement_waits_for_every_holder(d: Domain, s: State, b: Batch, holder: nat)
    requires s.batch == Some(b), d.holders.contains(holder), !b.observed.contains(holder),
    ensures step(d, s, Action::RetirePredecessor) == None,
{
    if b.failed == Set::empty() {
        assert(!b.observed.union(b.failed).contains(holder));
        assert(!accounted(d, b));
    }
}

proof fn cutoff_ack_refines_step<E>(
    d: Domain, s: State, endpoint: E, requested_shard: nat,
    received_endpoint: E, received_shard: nat, received_stamp: Stamp, applied: bool,
)
    requires replacement_safe(d, s),
    ensures
        matches_ack(
            effect_outstanding(s, requested_shard),
            effect_key(endpoint, requested_shard, effect_stamp(s)),
            effect_key(received_endpoint, received_shard, received_stamp),
        ) == (endpoint == received_endpoint && requested_shard == received_shard
            && step(d, s, Action::ObserveCutoff(received_shard, received_stamp, applied)) != None
            && step(d, s, Action::ObserveCutoff(received_shard, received_stamp, applied)) != Some(s)),
        matches_ack(
            effect_outstanding(s, requested_shard),
            effect_key(endpoint, requested_shard, effect_stamp(s)),
            effect_key(received_endpoint, received_shard, received_stamp),
        ) ==> {
            let b = s.batch.unwrap();
            let recorded = if applied { Batch { observed: b.observed.insert(requested_shard), ..b } }
                else { Batch { failed: b.failed.insert(requested_shard), ..b } };
            let post = State { batch: Some(recorded), ..s };
            &&& step(d, s, Action::ObserveCutoff(received_shard, received_stamp, applied)) == Some(post)
            &&& !effect_outstanding(post, requested_shard)
        },
{
    if let Some(b) = s.batch {
        if effect_outstanding(s, requested_shard) {
            assert(s.issued.contains((requested_shard, b.stamp)));
        }
    }
}
