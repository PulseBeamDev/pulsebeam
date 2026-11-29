use vstd::prelude::*;

verus! {

pub struct Domain {
    pub peers: Set<nat>,
    pub shards: Set<nat>,
    pub candidates: Set<nat>,
    pub incumbent: nat,
}

pub struct Selection {
    pub candidate: nat,
    pub predecessor: nat,
    pub pin: Map<nat, nat>,
}

pub struct Reservation {
    pub candidate: nat,
    pub attempt: nat,
}

pub struct Stamp {
    pub attempt: nat,
    pub predecessor: nat,
    pub generation: nat,
}

pub struct Batch {
    pub stamp: Stamp,
    pub requested: Set<nat>,
    pub observed: Set<nat>,
    pub failed: Set<nat>,
    pub retired: bool,
}

pub struct Retirement {
    pub stamp: Stamp,
    pub observed: Set<nat>,
}

pub struct Installation {
    pub reservation: Reservation,
    pub retirement: Retirement,
}

pub struct State {
    pub current: nat,
    pub live: Set<nat>,
    pub attempt: nat,
    pub pending: Option<Selection>,
    pub reserved: Option<Reservation>,
    pub proof_current: bool,
    pub fresh: Set<nat>,
    pub revisions: Map<nat, nat>,
    pub generation: nat,
    pub batch: Option<Batch>,
    pub issued: Set<(nat, Stamp)>,
    pub retirement: Option<Retirement>,
    pub installed: Option<Installation>,
}

pub enum Action {
    PeerView(nat, bool, nat),
    Offer(nat, bool),
    Reserve,
    RevokeProof,
    RequestCutoff(nat, nat),
    ObserveCutoff(nat, Stamp, bool),
    RetryCutoff,
    RetirePredecessor,
    Abort,
    Commit,
}

pub open spec fn valid(d: Domain) -> bool {
    d.peers != Set::empty() && d.shards != Set::empty() && d.candidates != Set::empty()
        && !d.candidates.contains(d.incumbent)
}

pub open spec fn owner(d: Domain, id: nat) -> bool {
    id == d.incumbent || d.candidates.contains(id)
}

pub open spec fn selected(s: State, p: Selection) -> Reservation {
    Reservation { candidate: p.candidate, attempt: s.attempt }
}

pub open spec fn current_stamp(s: State, p: Selection) -> Stamp {
    Stamp { attempt: s.attempt, predecessor: p.predecessor, generation: s.generation }
}

pub open spec fn revalidated(d: Domain, s: State, p: Selection) -> bool {
    s.proof_current && s.fresh == d.peers && s.revisions == p.pin && s.current == p.predecessor
}

pub open spec fn init(d: Domain) -> State {
    State {
        current: d.incumbent, live: Set::empty().insert(d.incumbent), attempt: 0,
        pending: None, reserved: None, proof_current: false, fresh: d.peers,
        revisions: Map::new(d.peers, |p: nat| 0nat), generation: 0,
        batch: None, issued: Set::empty(), retirement: None, installed: None,
    }
}

pub open spec fn clear(s: State) -> State {
    State { pending: None, reserved: None, proof_current: false, batch: None, ..s }
}

pub open spec fn accounted(d: Domain, batch: Batch) -> bool {
    d.shards.subset_of(batch.observed.union(batch.failed))
}

// The stamp covers one predecessor incarnation in this single-endpoint relation.
// Abort may leave it retired; only installation consumes that physical evidence.
pub open spec fn issued_for(s: State, shards: Set<nat>, stamp: Stamp) -> bool {
    forall |shard: nat| #[trigger] shards.contains(shard) ==> s.issued.contains((shard, stamp))
}

pub open spec fn complete(d: Domain, s: State, proof: Retirement) -> bool {
    proof.observed == d.shards
        && issued_for(s, proof.observed, proof.stamp)
        && owner(d, proof.stamp.predecessor)
        && 0 < proof.stamp.generation <= s.generation
        && 0 < proof.stamp.attempt <= s.attempt
}

// None disables the action. Some(s) retains the labelled refusal or stale completion.
pub open spec fn step(d: Domain, s: State, action: Action) -> Option<State> {
    match action {
        Action::PeerView(peer, fresh, revision) => {
            if d.peers.contains(peer) && revision >= s.revisions[peer] {
                Some(State {
                    fresh: if fresh { s.fresh.insert(peer) } else { s.fresh.remove(peer) },
                    revisions: s.revisions.insert(peer, revision),
                    ..s
                })
            } else { None }
        },
        Action::Offer(candidate, authorized) => {
            if s.pending.is_some() || candidate == s.current || !d.candidates.contains(candidate) {
                None
            } else if authorized && s.fresh == d.peers {
                Some(State {
                    pending: Some(Selection { candidate, predecessor: s.current, pin: s.revisions }),
                    proof_current: true, attempt: s.attempt + 1, ..s
                })
            } else { Some(s) }
        },
        Action::Reserve => match s.pending {
            Some(p) if revalidated(d, s, p) && s.reserved.is_none() =>
                Some(State { reserved: Some(selected(s, p)), ..s }),
            _ => None,
        },
        Action::RevokeProof => {
            if s.pending.is_some() && s.proof_current {
                Some(State { proof_current: false, ..s })
            } else { None }
        },
        Action::RequestCutoff(shard, generation) => match s.pending {
            Some(p) if d.shards.contains(shard) && s.reserved == Some(selected(s, p)) => {
                let stamp = Stamp { generation, ..current_stamp(s, p) };
                let batch = match s.batch {
                    None if revalidated(d, s, p) && generation == s.generation + 1 => Some(Batch {
                        stamp, requested: Set::empty().insert(shard), observed: Set::empty(),
                        failed: Set::empty(), retired: false,
                    }),
                    Some(b) if !b.retired && b.stamp == stamp && !b.requested.contains(shard) =>
                        Some(Batch { requested: b.requested.insert(shard), ..b }),
                    _ => None,
                };
                if batch.is_some() {
                    Some(State { generation, batch, issued: s.issued.insert((shard, stamp)), ..s })
                } else { None }
            },
            _ => None,
        },
        Action::ObserveCutoff(shard, stamp, accepted) => {
            if !s.issued.contains((shard, stamp)) {
                None
            } else {
                match s.batch {
                    Some(b) if !b.retired && stamp == b.stamp && b.requested.contains(shard)
                        && !b.failed.contains(shard) && !b.observed.contains(shard) => {
                        let b = if accepted { Batch { observed: b.observed.insert(shard), ..b } }
                            else { Batch { failed: b.failed.insert(shard), ..b } };
                        Some(State { batch: Some(b), ..s })
                    },
                    _ => Some(s),
                }
            }
        },
        Action::RetryCutoff => match s.batch {
            Some(b) if !b.retired && b.failed != Set::empty() && accounted(d, b) =>
                Some(State { batch: None, ..s }),
            _ => None,
        },
        Action::RetirePredecessor => match s.batch {
            Some(b) if !b.retired && b.failed == Set::empty() && accounted(d, b) => Some(State {
                live: s.live.remove(b.stamp.predecessor), batch: Some(Batch { retired: true, ..b }),
                retirement: Some(Retirement { stamp: b.stamp, observed: b.observed }), ..s
            }),
            _ => None,
        },
        Action::Abort => match s.pending {
            Some(p) if !revalidated(d, s, p) => Some(clear(s)),
            _ => None,
        },
        Action::Commit => match (s.pending, s.retirement) {
            (Some(p), Some(retirement)) if revalidated(d, s, p)
                && s.reserved == Some(selected(s, p)) && retirement.stamp.predecessor == p.predecessor
                && complete(d, s, retirement) => {
                Some(clear(State {
                    current: p.candidate, live: s.live.insert(p.candidate), retirement: None,
                    installed: Some(Installation { reservation: selected(s, p), retirement }), ..s
                }))
            },
            _ => None,
        },
    }
}

pub open spec fn replacement_safe(d: Domain, s: State) -> bool {
    &&& owner(d, s.current)
    &&& s.live.subset_of(Set::empty().insert(s.current))
    &&& s.fresh.subset_of(d.peers)
    &&& s.revisions.dom() == d.peers
    &&& match s.retirement {
        Some(r) => complete(d, s, r) && r.stamp.predecessor == s.current && s.live == Set::empty(),
        None => s.live == Set::empty().insert(s.current),
    }
    &&& match s.installed {
        Some(i) => d.candidates.contains(s.current) && i.reservation.candidate == s.current
            && complete(d, s, i.retirement) && i.retirement.stamp.predecessor != s.current
            && i.retirement.stamp.attempt <= i.reservation.attempt <= s.attempt,
        None => s.current == d.incumbent,
    }
    &&& match s.pending {
        None => s.reserved.is_none() && s.batch.is_none() && !s.proof_current,
        Some(p) => {
            &&& 0 < s.attempt
            &&& p.candidate != s.current && d.candidates.contains(p.candidate)
            &&& p.predecessor == s.current && p.pin.dom() == d.peers
            &&& (s.reserved.is_none() || s.reserved == Some(selected(s, p)))
            &&& match s.batch {
                None => true,
                Some(b) => {
                    &&& s.reserved == Some(selected(s, p))
                    &&& b.stamp == current_stamp(s, p) && s.generation > 0
                    &&& b.requested.subset_of(d.shards) && issued_for(s, b.requested, b.stamp)
                    &&& b.observed.subset_of(b.requested) && b.failed.subset_of(b.requested)
                    &&& b.observed.disjoint(b.failed)
                    &&& (b.retired ==> s.retirement == Some(Retirement { stamp: b.stamp, observed: b.observed }))
                },
            }
        },
    }
}

pub proof fn abort_after_retirement(d: Domain, s: State, p: Selection)
    requires replacement_safe(d, s), s.pending == Some(p), s.retirement.is_some(), !revalidated(d, s, p),
    ensures
        step(d, s, Action::Abort) == Some(clear(s)),
        clear(s).live == Set::empty(),
        clear(s).current == s.current,
        clear(s).retirement == s.retirement,
        clear(s).pending.is_none() && clear(s).reserved.is_none() && clear(s).batch.is_none(),
{
}

pub proof fn replacement_induction(d: Domain, prior: Option<(State, Action)>, post: State)
    requires
        valid(d),
        match prior {
            None => post == init(d),
            Some((s, a)) => replacement_safe(d, s) && step(d, s, a) == Some(post),
        },
    ensures
        replacement_safe(d, post),
        match prior {
            Some((s, Action::Commit)) => post.installed.is_some()
                && s.retirement == Some(post.installed.unwrap().retirement)
                && s.reserved == Some(post.installed.unwrap().reservation)
                && complete(d, s, post.installed.unwrap().retirement),
            _ => true,
        },
{
    if let Some((s, a)) = prior {
        match a {
            Action::PeerView(_, _, _) => {
                assert(post.revisions.dom() =~= d.peers);
                assert(replacement_safe(d, post));
            },
            Action::RequestCutoff(shard, _) => {
                assert(post.generation >= s.generation);
                let b = post.batch.unwrap();
                assert(post.issued == s.issued.insert((shard, b.stamp)));
                assert(issued_for(post, b.requested, b.stamp));
                assert(replacement_safe(d, post));
            },
            Action::ObserveCutoff(_, _, _) => {
                assert(replacement_safe(d, post));
            },
            Action::RetirePredecessor => {
                let b = s.batch.unwrap();
                assert(b.observed =~= d.shards);
                assert(post.live =~= Set::empty());
                assert(replacement_safe(d, post));
            },
            Action::Commit => {
                assert(post.live =~= Set::empty().insert(post.current));
                assert(replacement_safe(d, post));
            },
            _ => { assert(replacement_safe(d, post)); },
        }
    } else {
        assert(post.revisions.dom() =~= d.peers);
        assert(replacement_safe(d, post));
    }
}

}
