use vstd::prelude::*;

verus! {

pub struct Domain {
    pub peers: Set<nat>,
    // Opaque slots in one frozen retirement roster, including pending permits and physical writers.
    pub holders: Set<nat>,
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
    d.peers != Set::empty() && d.holders != Set::empty() && d.candidates != Set::empty()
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
    d.holders.subset_of(batch.observed.union(batch.failed))
}

// The stamp covers one predecessor incarnation in this single-endpoint relation.
// Abort may leave it retired; only installation consumes that physical evidence.
pub open spec fn issued_for(s: State, holders: Set<nat>, stamp: Stamp) -> bool {
    forall |holder: nat| #[trigger] holders.contains(holder) ==> s.issued.contains((holder, stamp))
}

pub open spec fn complete(d: Domain, s: State, proof: Retirement) -> bool {
    proof.observed == d.holders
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
            Some(p) if d.holders.contains(shard) && s.reserved == Some(selected(s, p)) => {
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
                    &&& b.requested.subset_of(d.holders) && issued_for(s, b.requested, b.stamp)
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
                assert(b.observed =~= d.holders);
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

// The finite view uses the safety model's two peers, obligation slots and candidates,
// two attempts, revisions 0..=1 and two cutoff generations. Peer and shard
// identities start at 0 in separate namespaces; owner 0 is the incumbent.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct EdgeStamp {
    pub attempt: u32,
    pub predecessor: u32,
    pub generation: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct EdgeSelection {
    pub candidate: u32,
    pub predecessor: u32,
    pub pin: (u32, u32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct EdgeReservation {
    pub candidate: u32,
    pub attempt: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct EdgeBatch {
    pub stamp: EdgeStamp,
    pub requested: (bool, bool),
    pub observed: (bool, bool),
    pub failed: (bool, bool),
    pub retired: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct EdgeRetirement {
    pub stamp: EdgeStamp,
    pub observed: (bool, bool),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct EdgeInstallation {
    pub reservation: EdgeReservation,
    pub retirement: EdgeRetirement,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct EdgeState {
    pub current: u32,
    pub live: (bool, bool, bool),
    pub attempt: u32,
    pub pending: Option<EdgeSelection>,
    pub reserved: Option<EdgeReservation>,
    pub proof_current: bool,
    pub fresh: (bool, bool),
    pub revisions: (u32, u32),
    pub generation: u32,
    pub batch: Option<EdgeBatch>,
    pub issued: [bool; 24],
    pub retirement: Option<EdgeRetirement>,
    pub installed: Option<EdgeInstallation>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum EdgeAction {
    PeerView(u32, bool, u32),
    Offer(u32, bool),
    Reserve,
    RevokeProof,
    RequestCutoff(u32, u32),
    ObserveCutoff(u32, EdgeStamp, bool),
    RetryCutoff,
    RetirePredecessor,
    Abort,
    Commit,
}

pub open spec fn edge_domain() -> Domain {
    Domain {
        peers: edge_pair((true, true)), holders: edge_pair((true, true)),
        candidates: Set::empty().insert(1).insert(2), incumbent: 0,
    }
}

proof fn edge_domain_valid()
    ensures valid(edge_domain()),
{
    let d = edge_domain();
    assert(d.peers.contains(0) && d.holders.contains(0) && d.candidates.contains(1));
    assert(!Set::<nat>::empty().contains(0) && !Set::<nat>::empty().contains(1));
}

pub open spec fn edge_pair(bits: (bool, bool)) -> Set<nat> {
    let a = if bits.0 { Set::empty().insert(0) } else { Set::empty() };
    if bits.1 { a.insert(1) } else { a }
}

pub open spec fn edge_live(bits: (bool, bool, bool)) -> Set<nat> {
    let a = edge_pair((bits.0, bits.1));
    if bits.2 { a.insert(2) } else { a }
}

pub open spec fn edge_pin(pair: (u32, u32)) -> Map<nat, nat> {
    Map::new(edge_domain().peers, |i: nat| if i == 0 { pair.0 as nat } else { pair.1 as nat })
}

pub open spec fn edge_stamp(t: EdgeStamp) -> Stamp {
    Stamp { attempt: t.attempt as nat, predecessor: t.predecessor as nat, generation: t.generation as nat }
}

pub open spec fn edge_reservation(r: EdgeReservation) -> Reservation {
    Reservation { candidate: r.candidate as nat, attempt: r.attempt as nat }
}

pub open spec fn edge_retirement(r: EdgeRetirement) -> Retirement {
    Retirement { stamp: edge_stamp(r.stamp), observed: edge_pair(r.observed) }
}

pub open spec fn stamp_in_bounds(t: Stamp) -> bool {
    1 <= t.attempt <= 2 && t.predecessor <= 2 && 1 <= t.generation <= 2
}

pub open spec fn issued_slot(shard: nat, t: Stamp) -> int {
    (t.generation - 1) * 12 + (t.attempt - 1) * 6 + t.predecessor * 2 + shard
}

pub open spec fn issued_key(slot: int) -> (nat, Stamp) {
    ((slot % 2) as nat, Stamp {
        attempt: (((slot / 6) % 2) + 1) as nat,
        predecessor: ((slot / 2) % 3) as nat,
        generation: ((slot / 12) + 1) as nat,
    })
}

pub open spec fn edge_history(bits: Seq<bool>) -> Set<(nat, Stamp)> {
    Set::range(0, 24).filter(|slot: int| bits[slot]).map(|slot: int| issued_key(slot))
}

proof fn edge_history_contains(bits: Seq<bool>, pair: (nat, Stamp))
    ensures edge_history(bits).contains(pair) <==> pair.0 < 2 && stamp_in_bounds(pair.1)
        && bits[issued_slot(pair.0, pair.1)],
{
    let slots = Set::range(0, 24).filter(|slot: int| bits[slot]);
    if edge_history(bits).contains(pair) {
        let i = choose |i: int| #[trigger] slots.contains(i) && issued_key(i) == pair;
        assert(0 <= i < 24 && bits[i]);
        assert(issued_slot(pair.0, pair.1) == i);
    }
    if pair.0 < 2 && stamp_in_bounds(pair.1) && bits[issued_slot(pair.0, pair.1)] {
        let i = issued_slot(pair.0, pair.1);
        assert(0 <= i < 24 && issued_key(i) == pair);
        assert(slots.contains(i));
    }
}

pub open spec fn edge_state(e: EdgeState) -> State {
    State {
        current: e.current as nat, live: edge_live(e.live), attempt: e.attempt as nat,
        pending: match e.pending {
            Some(p) => Some(Selection {
                candidate: p.candidate as nat, predecessor: p.predecessor as nat, pin: edge_pin(p.pin),
            }),
            None => None,
        },
        reserved: match e.reserved { Some(r) => Some(edge_reservation(r)), None => None },
        proof_current: e.proof_current, fresh: edge_pair(e.fresh), revisions: edge_pin(e.revisions),
        generation: e.generation as nat,
        batch: match e.batch {
            Some(b) => Some(Batch {
                stamp: edge_stamp(b.stamp), requested: edge_pair(b.requested), observed: edge_pair(b.observed),
                failed: edge_pair(b.failed), retired: b.retired,
            }),
            None => None,
        },
        issued: edge_history(e.issued@),
        retirement: match e.retirement { Some(r) => Some(edge_retirement(r)), None => None },
        installed: match e.installed {
            Some(i) => Some(Installation {
                reservation: edge_reservation(i.reservation), retirement: edge_retirement(i.retirement),
            }),
            None => None,
        },
    }
}

pub open spec fn edge_action(a: EdgeAction) -> Action {
    match a {
        EdgeAction::PeerView(i, f, r) => Action::PeerView(i as nat, f, r as nat),
        EdgeAction::Offer(c, a) => Action::Offer(c as nat, a),
        EdgeAction::Reserve => Action::Reserve,
        EdgeAction::RevokeProof => Action::RevokeProof,
        EdgeAction::RequestCutoff(i, g) => Action::RequestCutoff(i as nat, g as nat),
        EdgeAction::ObserveCutoff(i, t, ok) => Action::ObserveCutoff(i as nat, edge_stamp(t), ok),
        EdgeAction::RetryCutoff => Action::RetryCutoff,
        EdgeAction::RetirePredecessor => Action::RetirePredecessor,
        EdgeAction::Abort => Action::Abort,
        EdgeAction::Commit => Action::Commit,
    }
}

pub open spec fn action_in_bounds(a: Action) -> bool {
    match a {
        Action::PeerView(i, _, r) => i < 2 && r <= 1,
        Action::Offer(c, _) => 1 <= c <= 2,
        Action::RequestCutoff(i, g) => i < 2 && 1 <= g <= 2,
        Action::ObserveCutoff(i, t, _) => i < 2 && stamp_in_bounds(t),
        _ => true,
    }
}

pub open spec fn finite_step(s: State, a: Action) -> Option<State> {
    match step(edge_domain(), s, a) {
        // Keep refusals at the attempt cap: only an increment leaves the slice.
        Some(post) if post.attempt <= 2 => Some(post),
        _ => None,
    }
}

pub open spec fn reservation_in_bounds(r: EdgeReservation) -> bool {
    1 <= r.candidate <= 2 && 1 <= r.attempt <= 2
}

pub open spec fn state_in_bounds(e: EdgeState) -> bool {
    &&& e.current <= 2 && e.attempt <= 2 && e.generation <= 2
    &&& e.revisions.0 <= 1 && e.revisions.1 <= 1
    &&& match e.pending {
        Some(p) => e.attempt > 0 && 1 <= p.candidate <= 2 && p.predecessor <= 2 && p.pin.0 <= 1 && p.pin.1 <= 1,
        None => true,
    }
    &&& match e.reserved { Some(r) => reservation_in_bounds(r), None => true }
    &&& match e.batch { Some(b) => stamp_in_bounds(edge_stamp(b.stamp)), None => true }
    &&& match e.retirement { Some(r) => stamp_in_bounds(edge_stamp(r.stamp)), None => true }
    &&& match e.installed {
        Some(i) => reservation_in_bounds(i.reservation) && stamp_in_bounds(edge_stamp(i.retirement.stamp)),
        None => true,
    }
}

pub fn edge_init() -> (e: EdgeState)
    ensures state_in_bounds(e), edge_state(e) == init(edge_domain()),
        replacement_safe(edge_domain(), edge_state(e)),
{
    let e = EdgeState {
        current: 0, live: (true, false, false), attempt: 0, pending: None, reserved: None,
        proof_current: false, fresh: (true, true), revisions: (0, 0), generation: 0,
        batch: None, issued: [false; 24], retirement: None, installed: None,
    };
    proof {
        let s = edge_state(e);
        let i = init(edge_domain());
        assert(s.live =~= i.live);
        assert(s.revisions =~= i.revisions);
        assert forall |pair| #[trigger] s.issued.contains(pair) implies false by {
            edge_history_contains(e.issued@, pair);
        }
        assert(s.issued =~= i.issued);
        edge_domain_valid();
        replacement_induction(edge_domain(), None, s);
    }
    e
}

fn edge_mark(bits: (bool, bool), i: u32, value: bool) -> (out: (bool, bool))
    requires i < 2,
    ensures edge_pair(out) == if value { edge_pair(bits).insert(i as nat) } else { edge_pair(bits).remove(i as nat) },
{
    let out = if i == 0 { (value, bits.1) } else { (bits.0, value) };
    assert(edge_pair(out) =~= (if value { edge_pair(bits).insert(i as nat) } else { edge_pair(bits).remove(i as nat) }));
    out
}

fn edge_isset(bits: (bool, bool), i: u32) -> (out: bool)
    requires i < 2,
    ensures out == edge_pair(bits).contains(i as nat),
{
    if i == 0 { bits.0 } else { bits.1 }
}

fn edge_owner_mark(bits: (bool, bool, bool), i: u32, value: bool) -> (out: (bool, bool, bool))
    requires i <= 2,
    ensures edge_live(out) == if value { edge_live(bits).insert(i as nat) } else { edge_live(bits).remove(i as nat) },
{
    let out = if i == 0 { (value, bits.1, bits.2) }
        else if i == 1 { (bits.0, value, bits.2) }
        else { (bits.0, bits.1, value) };
    assert(edge_live(out) =~= (if value { edge_live(bits).insert(i as nat) } else { edge_live(bits).remove(i as nat) }));
    out
}

fn edge_find_slot(i: u32, t: EdgeStamp) -> (slot: usize)
    requires i < 2, stamp_in_bounds(edge_stamp(t)),
    ensures slot < 24, slot == issued_slot(i as nat, edge_stamp(t)),
{
    ((t.generation - 1) * 12 + (t.attempt - 1) * 6 + t.predecessor * 2 + i) as usize
}

fn edge_issued(bits: &[bool; 24], i: u32, t: EdgeStamp) -> (out: bool)
    requires i < 2, stamp_in_bounds(edge_stamp(t)),
    ensures out == edge_history(bits@).contains((i as nat, edge_stamp(t))),
{
    proof { edge_history_contains(bits@, (i as nat, edge_stamp(t))); }
    bits[edge_find_slot(i, t)]
}

fn edge_issue(mut bits: [bool; 24], i: u32, t: EdgeStamp) -> (out: [bool; 24])
    requires i < 2, stamp_in_bounds(edge_stamp(t)),
    ensures edge_history(out@) == edge_history(bits@).insert((i as nat, edge_stamp(t))),
{
    let ghost before = bits@;
    let slot = edge_find_slot(i, t);
    bits[slot] = true;
    proof {
        assert forall |pair: (nat, Stamp)| #[trigger] edge_history(bits@).contains(pair)
            <==> edge_history(before).insert((i as nat, edge_stamp(t))).contains(pair) by {
            edge_history_contains(bits@, pair);
            edge_history_contains(before, pair);
            if pair.0 < 2 && stamp_in_bounds(pair.1) {
                assert(issued_slot(pair.0, pair.1) == slot <==> pair == (i as nat, edge_stamp(t)));
            }
        }
        assert(edge_history(bits@) =~= edge_history(before).insert((i as nat, edge_stamp(t))));
    }
    bits
}

proof fn edge_pair_characterize(bits: (bool, bool))
    ensures
        (edge_pair(bits) == edge_domain().peers) == (bits.0 && bits.1),
        (edge_pair(bits) == Set::empty()) == (!bits.0 && !bits.1),
{
    assert(edge_pair(bits).contains(0) == bits.0);
    assert(edge_pair(bits).contains(1) == bits.1);
    assert(edge_domain().peers.contains(0) && edge_domain().peers.contains(1));
    assert(!Set::<nat>::empty().contains(0) && !Set::<nat>::empty().contains(1));
    if !bits.0 && !bits.1 { assert(edge_pair(bits) =~= Set::empty()); }
}

fn edge_revalidated(s: &EdgeState, p: EdgeSelection) -> (out: bool)
    ensures out == revalidated(edge_domain(), edge_state(*s), Selection {
        candidate: p.candidate as nat, predecessor: p.predecessor as nat, pin: edge_pin(p.pin),
    }),
{
    proof {
        edge_pair_characterize(s.fresh);
        assert(edge_pin(s.revisions)[0] == s.revisions.0 && edge_pin(s.revisions)[1] == s.revisions.1);
        assert(edge_pin(p.pin)[0] == p.pin.0 && edge_pin(p.pin)[1] == p.pin.1);
    }
    s.proof_current && s.fresh.0 && s.fresh.1 && s.revisions.0 == p.pin.0
        && s.revisions.1 == p.pin.1 && s.current == p.predecessor
}

fn edge_accounted(o: (bool, bool), f: (bool, bool)) -> (out: bool)
    ensures out == edge_domain().holders.subset_of(edge_pair(o).union(edge_pair(f))),
{
    proof {
        let all = edge_domain().holders;
        let seen = edge_pair(o).union(edge_pair(f));
        assert(all.contains(0) && all.contains(1));
        assert(seen.contains(0) == (o.0 || f.0));
        assert(seen.contains(1) == (o.1 || f.1));
        if (o.0 || f.0) && (o.1 || f.1) {
            assert forall |i: nat| #[trigger] all.contains(i) implies seen.contains(i) by { }
        }
    }
    (o.0 || f.0) && (o.1 || f.1)
}

fn edge_clear(s: EdgeState) -> (out: EdgeState)
    requires state_in_bounds(s),
    ensures state_in_bounds(out), edge_state(out) == clear(edge_state(s)),
{
    EdgeState { pending: None, reserved: None, proof_current: false, batch: None, ..s }
}

fn edge_selected(s: &EdgeState, p: EdgeSelection) -> (out: bool)
    ensures out == (edge_state(*s).reserved == Some(Reservation { candidate: p.candidate as nat, attempt: s.attempt as nat })),
{
    match s.reserved {
        Some(r) => r.candidate == p.candidate && r.attempt == s.attempt,
        None => false,
    }
}

fn edge_complete(s: &EdgeState, r: EdgeRetirement) -> (out: bool)
    requires stamp_in_bounds(edge_stamp(r.stamp)),
    ensures out == complete(edge_domain(), edge_state(*s), edge_retirement(r)),
{
    let a = edge_issued(&s.issued, 0, r.stamp);
    let b = edge_issued(&s.issued, 1, r.stamp);
    proof {
        edge_pair_characterize(r.observed);
        let observed = edge_pair(r.observed);
        let issued = edge_state(*s).issued;
        let stamp = edge_stamp(r.stamp);
        assert(observed.contains(0) == r.observed.0 && observed.contains(1) == r.observed.1);
        if (r.observed.0 ==> a) && (r.observed.1 ==> b) {
            assert forall |i: nat| #[trigger] observed.contains(i) implies issued.contains((i, stamp)) by { }
        }
        assert(issued_for(edge_state(*s), observed, stamp) <==> ((r.observed.0 ==> a) && (r.observed.1 ==> b)));
    }
    r.observed.0 && r.observed.1 && a && b && r.stamp.generation <= s.generation
        && r.stamp.attempt <= s.attempt
}

fn edge_apply(s: EdgeState, a: EdgeAction) -> (out: Option<EdgeState>)
    requires state_in_bounds(s), action_in_bounds(edge_action(a)),
    ensures
        match out {
            Some(e) => state_in_bounds(e) && finite_step(edge_state(s), edge_action(a)) == Some(edge_state(e)),
            None => finite_step(edge_state(s), edge_action(a)).is_none(),
        },
{
    let ghost prior = edge_state(s);
    match a {
        EdgeAction::PeerView(i, fresh, revision) => {
            let seen = if i == 0 { s.revisions.0 } else { s.revisions.1 };
            if revision < seen { return None; }
            let revisions = if i == 0 { (revision, s.revisions.1) } else { (s.revisions.0, revision) };
            let out = EdgeState { revisions, fresh: edge_mark(s.fresh, i, fresh), ..s };
            assert(edge_state(out).revisions =~= prior.revisions.insert(i as nat, revision as nat));
            Some(out)
        },
        EdgeAction::Offer(candidate, authorized) => {
            if s.pending.is_some() || candidate == s.current { return None; }
            proof { edge_pair_characterize(s.fresh); }
            if !authorized || !s.fresh.0 || !s.fresh.1 { return Some(s); }
            if s.attempt == 2 { return None; }
            Some(EdgeState {
                pending: Some(EdgeSelection { candidate, predecessor: s.current, pin: s.revisions }),
                proof_current: true, attempt: s.attempt + 1, ..s
            })
        },
        EdgeAction::Reserve => match s.pending {
            Some(p) if edge_revalidated(&s, p) && s.reserved.is_none() => {
                Some(EdgeState { reserved: Some(EdgeReservation {
                    candidate: p.candidate, attempt: s.attempt,
                }), ..s })
            },
            _ => None,
        },
        EdgeAction::RevokeProof => {
            if s.pending.is_some() && s.proof_current { Some(EdgeState { proof_current: false, ..s }) }
            else { None }
        },
        EdgeAction::RequestCutoff(i, generation) => {
            let p = match s.pending {
                Some(p) if edge_selected(&s, p) => p,
                _ => return None,
            };
            let stamp = EdgeStamp { attempt: s.attempt, predecessor: p.predecessor, generation };
            let batch = match s.batch {
                None if edge_revalidated(&s, p) && generation == s.generation + 1 => EdgeBatch {
                    stamp, requested: edge_mark((false, false), i, true), observed: (false, false),
                    failed: (false, false), retired: false,
                },
                Some(b) if !b.retired && b.stamp.attempt == stamp.attempt
                    && b.stamp.predecessor == stamp.predecessor && b.stamp.generation == stamp.generation
                    && !edge_isset(b.requested, i) => EdgeBatch {
                    requested: edge_mark(b.requested, i, true), ..b
                },
                _ => return None,
            };
            assert(edge_pair((false, false)) =~= Set::empty());
            Some(EdgeState { generation, batch: Some(batch), issued: edge_issue(s.issued, i, stamp), ..s })
        },
        EdgeAction::ObserveCutoff(i, stamp, accepted) => {
            if !edge_issued(&s.issued, i, stamp) { return None; }
            match s.batch {
                Some(b) if !b.retired && b.stamp.attempt == stamp.attempt
                    && b.stamp.predecessor == stamp.predecessor && b.stamp.generation == stamp.generation
                    && edge_isset(b.requested, i) && !edge_isset(b.failed, i) && !edge_isset(b.observed, i) => {
                    let batch = if accepted { EdgeBatch { observed: edge_mark(b.observed, i, true), ..b } }
                        else { EdgeBatch { failed: edge_mark(b.failed, i, true), ..b } };
                    Some(EdgeState { batch: Some(batch), ..s })
                },
                _ => Some(s),
            }
        },
        EdgeAction::RetryCutoff => match s.batch {
            Some(b) if !b.retired && (b.failed.0 || b.failed.1) && edge_accounted(b.observed, b.failed) => {
                proof { edge_pair_characterize(b.failed); }
                Some(EdgeState { batch: None, ..s })
            },
            _ => {
                proof {
                    if let Some(b) = s.batch { edge_pair_characterize(b.failed); }
                }
                None
            },
        },
        EdgeAction::RetirePredecessor => {
            if let Some(b) = s.batch {
                proof { edge_pair_characterize(b.failed); }
                if !b.retired && !b.failed.0 && !b.failed.1 && edge_accounted(b.observed, b.failed) {
                    return Some(EdgeState {
                        live: edge_owner_mark(s.live, b.stamp.predecessor, false),
                        batch: Some(EdgeBatch { retired: true, ..b }),
                        retirement: Some(EdgeRetirement { stamp: b.stamp, observed: b.observed }), ..s
                    });
                }
            }
            None
        },
        EdgeAction::Abort => match s.pending {
            Some(p) if !edge_revalidated(&s, p) => Some(edge_clear(s)),
            _ => None,
        },
        EdgeAction::Commit => match (s.pending, s.retirement) {
            (Some(p), Some(retirement)) if edge_revalidated(&s, p) && edge_selected(&s, p)
                && retirement.stamp.predecessor == p.predecessor && edge_complete(&s, retirement) => {
                let out = EdgeState {
                    current: p.candidate, live: edge_owner_mark(s.live, p.candidate, true), retirement: None,
                    installed: Some(EdgeInstallation { reservation: s.reserved.unwrap(), retirement }), ..s
                };
                Some(edge_clear(out))
            },
            _ => None,
        },
    }
}

pub open spec fn edge_decoded(out: Option<EdgeState>) -> Option<State> {
    match out { Some(e) => Some(edge_state(e)), None => None }
}

// Equality of the whole option is both soundness and completeness for each
// labelled operation, including refusal/stale self-loops and disabled labels.
pub fn edge_next(s: EdgeState, a: EdgeAction) -> (out: Option<EdgeState>)
    requires state_in_bounds(s), action_in_bounds(edge_action(a)),
    ensures
        edge_decoded(out) == finite_step(edge_state(s), edge_action(a)),
        out.is_some() ==> state_in_bounds(out.unwrap()),
        out.is_some() && replacement_safe(edge_domain(), edge_state(s))
            ==> replacement_safe(edge_domain(), edge_state(out.unwrap())),
{
    let out = edge_apply(s, a);
    proof {
        let d = edge_domain();
        let pre = edge_state(s);
        if let Some(e) = out {
            if replacement_safe(d, pre) {
                edge_domain_valid();
                replacement_induction(d, Some((pre, edge_action(a))), edge_state(e));
            }
        }
    }
    out
}

proof fn edge_pair_injective(a: (bool, bool), b: (bool, bool))
    requires edge_pair(a) == edge_pair(b),
    ensures a == b,
{
    assert(edge_pair(a).contains(0) == a.0 && edge_pair(b).contains(0) == b.0);
    assert(edge_pair(a).contains(1) == a.1 && edge_pair(b).contains(1) == b.1);
}

proof fn edge_pin_injective(a: (u32, u32), b: (u32, u32))
    requires edge_pin(a) == edge_pin(b),
    ensures a == b,
{
    assert(edge_pin(a)[0] == a.0 && edge_pin(b)[0] == b.0);
    assert(edge_pin(a)[1] == a.1 && edge_pin(b)[1] == b.1);
}

proof fn edge_retirement_injective(a: EdgeRetirement, b: EdgeRetirement)
    requires edge_retirement(a) == edge_retirement(b),
    ensures a == b,
{
    edge_pair_injective(a.observed, b.observed);
}

// No duplicate normal forms: the array is compared by all 24 slot values,
// not by the address of its Rust representation.
pub proof fn edge_state_injective(a: EdgeState, b: EdgeState)
    requires edge_state(a) == edge_state(b),
    ensures a.issued@ == b.issued@, (EdgeState { issued: b.issued, ..a }) == b,
{
    edge_pair_injective(a.fresh, b.fresh);
    edge_pin_injective(a.revisions, b.revisions);
    assert(edge_live(a.live).contains(0) == a.live.0 && edge_live(b.live).contains(0) == b.live.0);
    assert(edge_live(a.live).contains(1) == a.live.1 && edge_live(b.live).contains(1) == b.live.1);
    assert(edge_live(a.live).contains(2) == a.live.2 && edge_live(b.live).contains(2) == b.live.2);
    if let (Some(p), Some(q)) = (a.pending, b.pending) {
        edge_pin_injective(p.pin, q.pin);
    }
    if let (Some(p), Some(q)) = (a.batch, b.batch) {
        edge_pair_injective(p.requested, q.requested);
        edge_pair_injective(p.observed, q.observed);
        edge_pair_injective(p.failed, q.failed);
    }
    if let (Some(p), Some(q)) = (a.retirement, b.retirement) { edge_retirement_injective(p, q); }
    if let (Some(p), Some(q)) = (a.installed, b.installed) { edge_retirement_injective(p.retirement, q.retirement); }
    assert forall |slot: int| 0 <= slot < 24 implies #[trigger] a.issued@[slot] == b.issued@[slot] by {
        let key = issued_key(slot);
        assert(issued_slot(key.0, key.1) == slot);
        edge_history_contains(a.issued@, key);
        edge_history_contains(b.issued@, key);
    }
    assert(a.issued@ =~= b.issued@);
}

pub const EDGE_LABEL_COUNT: u32 = 70;

pub open spec fn edge_label_spec(id: nat) -> Action {
    if id < 8 { Action::PeerView(id / 4, id / 2 % 2 == 1, id % 2) }
    else if id < 12 { Action::Offer(((id - 8) / 2 + 1) as nat, id % 2 == 1) }
    else if id < 16 { Action::RequestCutoff(((id - 12) / 2) as nat, id % 2 + 1) }
    else if id < 64 {
        let key = issued_key((id - 16) / 2);
        Action::ObserveCutoff(key.0, key.1, id % 2 == 1)
    }
    else if id == 64 { Action::Reserve }
    else if id == 65 { Action::RevokeProof }
    else if id == 66 { Action::RetryCutoff }
    else if id == 67 { Action::RetirePredecessor }
    else if id == 68 { Action::Abort }
    else { Action::Commit }
}

pub open spec fn edge_label_id(a: Action) -> int {
    match a {
        Action::PeerView(i, f, r) => i * 4 + (if f { 2int } else { 0int }) + r,
        Action::Offer(i, ok) => 8 + (i - 1) * 2 + (if ok { 1int } else { 0int }),
        Action::RequestCutoff(i, g) => 12 + i * 2 + (g - 1),
        Action::ObserveCutoff(i, t, ok) => 16 + issued_slot(i, t) * 2 + (if ok { 1int } else { 0int }),
        Action::Reserve => 64,
        Action::RevokeProof => 65,
        Action::RetryCutoff => 66,
        Action::RetirePredecessor => 67,
        Action::Abort => 68,
        Action::Commit => 69,
    }
}

pub proof fn edge_label_covers(a: Action)
    requires action_in_bounds(a),
    ensures 0 <= edge_label_id(a) < EDGE_LABEL_COUNT,
        edge_label_spec(edge_label_id(a) as nat) == a,
{
    match a {
        Action::ObserveCutoff(i, t, _) => { assert(issued_key(issued_slot(i, t)) == (i, t)); },
        _ => { },
    }
}

pub fn edge_issued_key(slot: u32) -> (key: (u32, EdgeStamp))
    requires slot < 24,
    ensures (key.0 as nat, edge_stamp(key.1)) == issued_key(slot as int),
{
    (slot % 2, EdgeStamp { attempt: slot / 6 % 2 + 1, predecessor: slot / 2 % 3, generation: slot / 12 + 1 })
}

pub fn edge_label(id: u32) -> (a: EdgeAction)
    requires id < EDGE_LABEL_COUNT,
    ensures action_in_bounds(edge_action(a)), edge_action(a) == edge_label_spec(id as nat),
        edge_label_id(edge_action(a)) == id,
{
    if id < 8 { EdgeAction::PeerView(id / 4, id / 2 % 2 == 1, id % 2) }
    else if id < 12 { EdgeAction::Offer((id - 8) / 2 + 1, id % 2 == 1) }
    else if id < 16 { EdgeAction::RequestCutoff((id - 12) / 2, id % 2 + 1) }
    else if id < 64 {
        let (shard, stamp) = edge_issued_key((id - 16) / 2);
        EdgeAction::ObserveCutoff(shard, stamp, id % 2 == 1)
    }
    else if id == 64 { EdgeAction::Reserve }
    else if id == 65 { EdgeAction::RevokeProof }
    else if id == 66 { EdgeAction::RetryCutoff }
    else if id == 67 { EdgeAction::RetirePredecessor }
    else if id == 68 { EdgeAction::Abort }
    else { EdgeAction::Commit }
}

}
