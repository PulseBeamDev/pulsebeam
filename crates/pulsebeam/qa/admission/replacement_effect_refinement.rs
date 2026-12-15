// This proof is composed with the shipped AckSlot and the abstract step relation.

spec fn effect_outstanding(s: State, part: nat) -> bool {
    match s.batch {
        Some(b) => !b.retired && b.requested.contains(part)
            && !b.observed.contains(part) && !b.failed.contains(part),
        None => false,
    }
}

spec fn effect_stamp(s: State) -> Stamp {
    match s.batch {
        Some(b) => b.stamp,
        None => Stamp { attempt: 0, predecessor: 0, generation: 0 },
    }
}

spec fn effect_key<E>(endpoint: E, part: nat, stamp: Stamp) -> (E, nat, nat, nat, nat) {
    (endpoint, stamp.attempt, stamp.predecessor, part, stamp.generation)
}

proof fn cutoff_issue_refines_step(d: Domain, s: State, part: nat, generation: nat, post: State)
    requires
        replacement_safe(d, s),
        step(d, s, Action::RequestCutoff(part, generation)) == Some(post),
    ensures
        effect_outstanding(post, part),
        effect_stamp(post) == (Stamp { generation, ..current_stamp(s, s.pending.unwrap()) }),
        post.issued.contains((part, effect_stamp(post))),
{
}

proof fn cutoff_ack_refines_step<E>(
    d: Domain, s: State, endpoint: E, requested_part: nat,
    received_endpoint: E, received_part: nat, received_stamp: Stamp, applied: bool,
)
    requires replacement_safe(d, s),
    ensures
        matches_ack(
            effect_outstanding(s, requested_part),
            effect_key(endpoint, requested_part, effect_stamp(s)),
            effect_key(received_endpoint, received_part, received_stamp),
        ) == (endpoint == received_endpoint && requested_part == received_part
            && step(d, s, Action::ObserveCutoff(received_part, received_stamp, applied)) != None
            && step(d, s, Action::ObserveCutoff(received_part, received_stamp, applied)) != Some(s)),
        matches_ack(
            effect_outstanding(s, requested_part),
            effect_key(endpoint, requested_part, effect_stamp(s)),
            effect_key(received_endpoint, received_part, received_stamp),
        ) ==> {
            let b = s.batch.unwrap();
            let recorded = if applied { Batch { observed: b.observed.insert(requested_part), ..b } }
                else { Batch { failed: b.failed.insert(requested_part), ..b } };
            let post = State { batch: Some(recorded), ..s };
            &&& step(d, s, Action::ObserveCutoff(received_part, received_stamp, applied)) == Some(post)
            &&& !effect_outstanding(post, requested_part)
        },
{
    if let Some(b) = s.batch {
        if effect_outstanding(s, requested_part) {
            assert(s.issued.contains((requested_part, b.stamp)));
        }
    }
}
