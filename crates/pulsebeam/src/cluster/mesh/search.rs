use vstd::prelude::*;

verus! {

pub const MAX_MEMBERS: usize = 64;

pub struct Network {
    pub weights: Vec<Vec<u16>>,
    pub routers: Vec<bool>,
}

pub struct Label {
    pub distance: u32,
    pub hops: Vec<usize>,
}

impl Network {
    pub open spec fn shaped(&self) -> bool {
        &&& self.weights@.len() <= MAX_MEMBERS
        &&& self.routers@.len() == self.weights@.len()
        &&& forall |row: int| 0 <= row < self.weights@.len()
            ==> #[trigger] self.weights@[row]@.len() == self.weights@.len()
    }

    pub open spec fn size(&self) -> nat {
        self.routers@.len()
    }

    pub open spec fn edge(&self, from: usize, to: usize) -> u16 {
        self.weights@[from as int]@[to as int]
    }

    pub open spec fn forwards(&self, from: usize, source: usize) -> bool {
        from == source || self.routers@[from as int]
    }
}

pub fn bilateral_weight(adjacent: bool, outbound: u16, inbound: u16) -> (weight: u16)
    ensures
        weight == 0 <==> !adjacent,
        adjacent && outbound == 0 && inbound == 0 ==> weight == 100,
        adjacent && (outbound != 0 || inbound != 0) ==> weight == (if outbound >= inbound { outbound } else { inbound }),
{
    if !adjacent {
        0
    } else if outbound == 0 && inbound == 0 {
        100
    } else if outbound >= inbound {
        outbound
    } else {
        inbound
    }
}

pub open spec fn simple_path(g: &Network, source: usize, destination: usize, path: Seq<usize>) -> bool {
    &&& path.len() > 0 && path[0] == source && path.last() == destination
    &&& path.no_duplicates()
    &&& forall |i: int| 0 <= i < path.len() ==> #[trigger] path[i] < g.size()
    &&& forall |i: int| 0 <= i < path.len() - 1 ==>
        #[trigger] g.edge(path[i], path[i + 1]) > 0 && g.forwards(path[i], source)
}

pub open spec fn distance(g: &Network, path: Seq<usize>) -> nat
    decreases path.len(),
{
    if path.len() <= 1 {
        0
    } else {
        distance(g, path.drop_last()) + g.edge(path[path.len() - 2], path.last()) as nat
    }
}

pub open spec fn prefix_of(a: Seq<usize>, b: Seq<usize>, n: int) -> bool {
    forall |i: int| 0 <= i < n ==> #[trigger] a[i] == b[i]
}

pub open spec fn lex_less(a: Seq<usize>, b: Seq<usize>) -> bool {
    ||| a.len() < b.len() && prefix_of(a, b, a.len() as int)
    ||| exists |i: int| 0 <= i < a.len() && i < b.len()
        && #[trigger] a[i] < #[trigger] b[i] && prefix_of(a, b, i)
}

pub open spec fn better(a_cost: nat, a: Seq<usize>, b_cost: nat, b: Seq<usize>) -> bool {
    a_cost < b_cost || (a_cost == b_cost && lex_less(a, b))
}

pub open spec fn no_worse(a_cost: nat, a: Seq<usize>, b_cost: nat, b: Seq<usize>) -> bool {
    better(a_cost, a, b_cost, b) || (a_cost == b_cost && a == b)
}

#[allow(clippy::indexing_slicing, reason = "Verus proves all indices are in bounds")]
pub fn precedes(a: &Label, b: &Label) -> (result: bool)
    ensures
        result == better(a.distance as nat, a.hops@, b.distance as nat, b.hops@),
        !result ==> no_worse(b.distance as nat, b.hops@, a.distance as nat, a.hops@),
{
    if a.distance != b.distance {
        return a.distance < b.distance;
    }
    let mut i: usize = 0;
    while i < a.hops.len() && i < b.hops.len()
        invariant
            a.distance == b.distance,
            i <= a.hops.len() && i <= b.hops.len(),
            prefix_of(a.hops@, b.hops@, i as int),
        decreases a.hops.len() - i,
    {
        let left = a.hops[i];
        let right = b.hops[i];
        if left < right {
            assert(lex_less(a.hops@, b.hops@));
            return true;
        }
        if left > right {
            assert(prefix_of(b.hops@, a.hops@, i as int));
            assert(lex_less(b.hops@, a.hops@));
            assert(!lex_less(a.hops@, b.hops@)) by {
                if a.hops@.len() < b.hops@.len() && prefix_of(a.hops@, b.hops@, a.hops@.len() as int) {
                    assert(left == right);
                }
                if exists |j: int| 0 <= j < a.hops@.len() && j < b.hops@.len()
                    && #[trigger] a.hops@[j] < #[trigger] b.hops@[j] && prefix_of(a.hops@, b.hops@, j)
                {
                    let j = choose |j: int| 0 <= j < a.hops@.len() && j < b.hops@.len()
                        && #[trigger] a.hops@[j] < #[trigger] b.hops@[j] && prefix_of(a.hops@, b.hops@, j);
                    if j < i {
                        assert(a.hops@[j] == b.hops@[j]);
                    } else if i < j {
                        assert(left == right);
                    }
                    assert(false);
                }
            }
            return false;
        }
        proof {
            assert(prefix_of(a.hops@, b.hops@, i as int + 1));
        }
        i = i.saturating_add(1);
    }
    proof {
        if a.hops@.len() == b.hops@.len() {
            assert(a.hops@ =~= b.hops@);
        } else if b.hops@.len() < a.hops@.len() {
            assert(prefix_of(b.hops@, a.hops@, i as int));
        }
    }
    a.hops.len() < b.hops.len()
}

pub fn extend(label: &Label, weight: u16, destination: usize) -> (next: Label)
    requires label.distance as int + weight as int <= u32::MAX,
    ensures
        next.distance as int == label.distance as int + weight as int,
        next.hops@ == label.hops@.push(destination),
{
    let mut hops = label.hops.clone();
    hops.push(destination);
    Label { distance: label.distance.saturating_add(weight as u32), hops }
}

pub open spec fn valid_label(g: &Network, source: usize, destination: usize, label: Label) -> bool {
    simple_path(g, source, destination, label.hops@) && label.distance as nat == distance(g, label.hops@)
}

pub open spec fn minimum_label(g: &Network, source: usize, destination: usize, label: Label) -> bool {
    &&& valid_label(g, source, destination, label)
    &&& forall |path: Seq<usize>| #[trigger] simple_path(g, source, destination, path)
        ==> no_worse(label.distance as nat, label.hops@, distance(g, path), path)
}

proof fn differing_hop(a: Seq<usize>, b: Seq<usize>) -> (i: int)
    requires lex_less(a, b),
    ensures
        0 <= i <= a.len() && i < b.len(),
        prefix_of(a, b, i),
        i < a.len() ==> a[i] < b[i],
{
    if a.len() < b.len() && prefix_of(a, b, a.len() as int) {
        a.len() as int
    } else {
        choose |i: int| 0 <= i < a.len() && i < b.len()
            && #[trigger] a[i] < #[trigger] b[i] && prefix_of(a, b, i)
    }
}

proof fn no_worse_transitive(ac: nat, a: Seq<usize>, bc: nat, b: Seq<usize>, cc: nat, c: Seq<usize>)
    requires no_worse(ac, a, bc, b), no_worse(bc, b, cc, c),
    ensures no_worse(ac, a, cc, c),
{
    if ac == cc && a != b && b != c {
        let x = differing_hop(a, b);
        let y = differing_hop(b, c);
        let k = if x <= y { x } else { y };
        assert forall |i: int| 0 <= i < k implies #[trigger] a[i] == c[i] by {
            assert(a[i] == b[i]);
            assert(b[i] == c[i]);
        }
        if k < a.len() {
            if x < y {
                assert(b[k] == c[k]);
            } else if y < x {
                assert(a[k] == b[k]);
            }
            assert(a[k] < c[k]);
        }
    }
}

pub proof fn unique_minimum(g: &Network, source: usize, to: usize, a: Label, b: Label)
    requires minimum_label(g, source, to, a), minimum_label(g, source, to, b),
    ensures a.distance == b.distance && a.hops@ == b.hops@,
{
    let p = a.hops@;
    let q = b.hops@;
    assert(simple_path(g, source, to, p) && simple_path(g, source, to, q));
    if p != q {
        let i = differing_hop(p, q);
        let j = differing_hop(q, p);
        if i < j {
            assert(p[i] == q[i]);
        } else if j < i {
            assert(p[j] == q[j]);
        }
        assert(false);
    }
}

// Different simple paths to the same endpoint cannot be proper prefixes of one another.
pub proof fn append_tie(g: &Network, source: usize, a: Seq<usize>, b: Seq<usize>, next: usize)
    requires
        simple_path(g, source, a.last(), a),
        simple_path(g, source, a.last(), b),
        no_worse(distance(g, a), a, distance(g, b), b),
    ensures
        no_worse(distance(g, a.push(next)), a.push(next), distance(g, b.push(next)), b.push(next)),
{
    assert(a.push(next).drop_last() =~= a);
    assert(b.push(next).drop_last() =~= b);
    assert(distance(g, a.push(next)) == distance(g, a) + g.edge(a.last(), next));
    assert(distance(g, b.push(next)) == distance(g, b) + g.edge(b.last(), next));
    if distance(g, a) == distance(g, b) && a != b {
        if a.len() < b.len() && prefix_of(a, b, a.len() as int) {
            assert(b[a.len() - 1] == a[a.len() - 1]);
            assert(b[b.len() - 1] == b[a.len() - 1]);
            assert(false);
        }
        let i = choose |i: int| 0 <= i < a.len() && i < b.len()
            && #[trigger] a[i] < #[trigger] b[i] && prefix_of(a, b, i);
        assert(prefix_of(a.push(next), b.push(next), i));
        assert(a.push(next)[i] < b.push(next)[i]);
    }
}

pub proof fn prefix_path(g: &Network, source: usize, destination: usize, path: Seq<usize>, end: int)
    requires simple_path(g, source, destination, path), 0 <= end < path.len(),
    ensures simple_path(g, source, path[end], path.take(end + 1)),
{
    let prefix = path.take(end + 1);
    assert forall |i: int| 0 <= i < prefix.len() implies #[trigger] prefix[i] < g.size() by {
        assert(prefix[i] == path[i]);
    }
    assert forall |i: int| 0 <= i < prefix.len() - 1 implies
        #[trigger] g.edge(prefix[i], prefix[i + 1]) > 0 && g.forwards(prefix[i], source) by {
        assert(prefix[i] == path[i] && prefix[i + 1] == path[i + 1]);
    }
    assert(prefix.no_duplicates());
}

pub proof fn prefix_cheaper(g: &Network, source: usize, destination: usize, path: Seq<usize>, end: int)
    requires simple_path(g, source, destination, path), 0 <= end < path.len() - 1,
    ensures distance(g, path.take(end + 1)) < distance(g, path),
    decreases path.len(),
{
    let before = path.drop_last();
    prefix_path(g, source, destination, path, path.len() - 2);
    assert(g.edge(path[path.len() - 2], path.last()) > 0);
    if end == path.len() - 2 {
        assert(before =~= path.take(end + 1));
    } else {
        assert(before =~= path.take(path.len() - 1));
        prefix_cheaper(g, source, before.last(), before, end);
        assert(before.take(end + 1) =~= path.take(end + 1));
    }
}

spec fn crossing(g: &Network, source: usize, settled: Seq<bool>, from: usize, to: usize) -> bool {
    from < g.size() && to < g.size() && settled[from as int] && !settled[to as int]
        && g.forwards(from, source) && g.edge(from, to) > 0
}

spec fn covers(g: &Network, labels: Seq<Option<Label>>, from: usize, to: usize) -> bool {
    match (labels[from as int], labels[to as int]) {
        (Some(previous), Some(next)) => no_worse(
            next.distance as nat, next.hops@,
            previous.distance as nat + g.edge(from, to) as nat, previous.hops@.push(to),
        ),
        _ => false,
    }
}

spec fn frontier(g: &Network, source: usize, settled: Seq<bool>, labels: Seq<Option<Label>>) -> bool {
    forall |from: usize, to: usize| #[trigger] crossing(g, source, settled, from, to)
        ==> covers(g, labels, from, to)
}

spec fn finalized(g: &Network, source: usize, settled: Seq<bool>, labels: Seq<Option<Label>>) -> bool {
    forall |to: usize| to < g.size() && #[trigger] settled[to as int]
        ==> labels[to as int].is_some() && minimum_label(g, source, to, labels[to as int].unwrap())
}

spec fn eligible(settled: Seq<bool>, labels: Seq<Option<Label>>, index: usize) -> bool {
    !settled[index as int] && labels[index as int].is_some()
}

spec fn cheapest(settled: Seq<bool>, labels: Seq<Option<Label>>, end: usize, pick: Option<usize>) -> bool {
    match pick {
        Some(best) => best < end && eligible(settled, labels, best) && (
            forall |other: usize| other < end && #[trigger] eligible(settled, labels, other)
                ==> labels[best as int].unwrap().distance <= labels[other as int].unwrap().distance),
        None => forall |other: usize| other < end ==> !(#[trigger] eligible(settled, labels, other)),
    }
}

#[allow(clippy::indexing_slicing, clippy::unwrap_used, reason = "Verus proves bounds and label presence")]
fn choose_next(labels: &[Option<Label>], settled: &[bool]) -> (pick: Option<usize>)
    requires labels@.len() == settled@.len(),
    ensures cheapest(settled@, labels@, labels.len(), pick),
{
    let mut pick: Option<usize> = None;
    let mut index = 0;
    while index < labels.len()
        invariant
            labels@.len() == settled@.len(),
            index <= labels@.len(),
            cheapest(settled@, labels@, index, pick),
        decreases labels@.len() - index,
    {
        if let (Some(current), false) = (&labels[index], settled[index]) {
            let replace = match pick {
                Some(best) => current.distance < labels[best].as_ref().unwrap().distance,
                None => true,
            };
            if replace {
                pick = Some(index);
            }
        }
        assert(cheapest(settled@, labels@, (index + 1) as usize, pick));
        index = index.saturating_add(1);
    }
    pick
}

proof fn enter_frontier(path: Seq<usize>, settled: Seq<bool>, end: int) -> (i: int)
    requires
        0 <= end < path.len(), settled[path[0] as int], !settled[path[end] as int],
    ensures
        0 < i <= end, settled[path[i - 1] as int], !settled[path[i] as int],
    decreases end,
{
    if settled[path[end - 1] as int] {
        end
    } else {
        enter_frontier(path, settled, end - 1)
    }
}

// A competing path enters the frontier across a settled edge. If it has not
// reached its destination there, its remaining positive edges make it dearer.
proof fn cut(
    g: &Network, source: usize, settled: Seq<bool>, labels: Seq<Option<Label>>,
    pick: Option<usize>, to: usize, path: Seq<usize>,
)
    requires
        g.shaped(), source < g.size(), settled[source as int],
        settled.len() == g.size(), labels.len() == g.size(),
        finalized(g, source, settled, labels), frontier(g, source, settled, labels),
        cheapest(settled, labels, g.size() as usize, pick),
        pick.is_none() || pick == Some(to),
        to < g.size(), !settled[to as int], simple_path(g, source, to, path),
    ensures
        pick.is_some() && no_worse(labels[to as int].unwrap().distance as nat,
            labels[to as int].unwrap().hops@, distance(g, path), path),
{
    let tip = path.len() - 1;
    let i = enter_frontier(path, settled, tip);
    let before = path[i - 1];
    let after = path[i];
    assert(g.edge(path[i - 1], path[(i - 1) + 1]) > 0);
    assert(g.forwards(before, source));
    assert(before < g.size() && after < g.size());
    assert(crossing(g, source, settled, before, after));
    assert(covers(g, labels, before, after));
    assert(eligible(settled, labels, after));
    assert(pick.is_some());
    let parent = labels[before as int].unwrap();
    let candidate = labels[after as int].unwrap();
    let prefix = path.take(i);
    prefix_path(g, source, to, path, i - 1);
    assert(simple_path(g, source, before, prefix));
    assert(minimum_label(g, source, before, parent));
    append_tie(g, source, parent.hops@, prefix, after);
    assert(parent.hops@.push(after).drop_last() =~= parent.hops@);
    assert(prefix.push(after) =~= path.take(i + 1));
    no_worse_transitive(
        candidate.distance as nat, candidate.hops@,
        distance(g, parent.hops@.push(after)), parent.hops@.push(after),
        distance(g, path.take(i + 1)), path.take(i + 1),
    );
    if i == tip {
        assert(path.take(i + 1) =~= path);
    } else {
        prefix_cheaper(g, source, to, path, i);
        assert(labels[to as int].unwrap().distance <= candidate.distance);
    }
}

spec fn unsettled(settled: Seq<bool>) -> Set<int> {
    Set::<int>::range(0, settled.len() as int).filter(|i: int| !settled[i])
}

proof fn remove_vertex(settled: Seq<bool>, index: int)
    requires 0 <= index < settled.len(), !settled[index],
    ensures unsettled(settled.update(index, true)).len() < unsettled(settled).len(),
{
    vstd::set_lib::lemma_int_range(0, settled.len() as int);
    assert(unsettled(settled).contains(index));
    assert(unsettled(settled.update(index, true)) =~= unsettled(settled).remove(index));
}

proof fn distance_bound(g: &Network, path: Seq<usize>)
    ensures distance(g, path) <= (if path.len() == 0 { 0 } else { path.len() - 1 }) * u16::MAX as nat,
    decreases path.len(),
{
    if path.len() > 1 {
        distance_bound(g, path.drop_last());
    }
}

proof fn path_bound(g: &Network, source: usize, to: usize, path: Seq<usize>)
    requires g.shaped(), simple_path(g, source, to, path),
    ensures distance(g, path) <= (MAX_MEMBERS - 1) * u16::MAX as nat,
{
    let as_int = |i: usize| i as int;
    path.lemma_no_duplicates_injective(as_int);
    let hops = path.map_values(as_int);
    hops.unique_seq_to_set();
    assert(hops.to_set().len() == path.len());
    let indices = vstd::set_lib::set_int_range(0, g.size() as int);
    vstd::set_lib::lemma_int_range(0, g.size() as int);
    assert forall |i: int| #[trigger] hops.to_set().contains(i) implies indices.contains(i) by {
        let j = choose |j: int| 0 <= j < hops.len() && #[trigger] hops[j] == i;
        assert(hops[j] == path[j] as int);
    }
    assert(hops.to_set().subset_of(indices));
    vstd::set_lib::lemma_len_subset(hops.to_set(), indices);
    assert(path.len() <= g.size());
    distance_bound(g, path);
}

spec fn parents_settled(path: Seq<usize>, settled: Seq<bool>) -> bool {
    forall |i: int| 0 <= i < path.len() - 1 ==> #[trigger] settled[path[i] as int]
}

proof fn legal_extension(
    g: &Network, source: usize, settled: Seq<bool>, path: Seq<usize>, from: usize, to: usize,
)
    requires
        simple_path(g, source, from, path),
        parents_settled(path, settled), crossing(g, source, settled, from, to),
    ensures
        simple_path(g, source, to, path.push(to)), parents_settled(path.push(to), settled),
        distance(g, path.push(to)) == distance(g, path) + g.edge(from, to) as nat,
{
    let next = path.push(to);
    assert(next.drop_last() =~= path);
    assert forall |i: int| 0 <= i < path.len() implies #[trigger] next[i] != to by {
        if i < path.len() - 1 {
            assert(settled[path[i] as int]);
        } else {
            assert(path[i] == from);
        }
    }
    assert(next.no_duplicates());
    assert forall |i: int| 0 <= i < next.len() implies #[trigger] next[i] < g.size() by {
        if i < path.len() { assert(next[i] == path[i]); }
    }
    assert forall |i: int| 0 <= i < next.len() - 1 implies
        #[trigger] g.edge(next[i], next[i + 1]) > 0 && g.forwards(next[i], source) by {
        if i < path.len() - 1 {
            assert(g.edge(path[i], path[i + 1]) > 0);
        }
    }
    assert(parents_settled(next, settled));
}

spec fn admissible_label(g: &Network, source: usize, settled: Seq<bool>, to: usize, label: Label) -> bool {
    valid_label(g, source, to, label) && parents_settled(label.hops@, settled)
}

spec fn witnesses(g: &Network, source: usize, settled: Seq<bool>, labels: Seq<Option<Label>>) -> bool {
    forall |to: usize| to < g.size() && (#[trigger] labels[to as int]).is_some()
        ==> admissible_label(g, source, settled, to, labels[to as int].unwrap())
}

spec fn partial_frontier(
    g: &Network, source: usize, settled: Seq<bool>, labels: Seq<Option<Label>>, newly_settled: usize, scanned: usize,
) -> bool {
    forall |u: usize, v: usize| #[trigger] crossing(g, source, settled, u, v) && (u != newly_settled || v < scanned)
        ==> covers(g, labels, u, v)
}

#[allow(clippy::indexing_slicing, clippy::unwrap_used, reason = "Verus proves bounds and label presence")]
fn relax(
    g: &Network, source: usize, settled: &[bool], best: usize, labels: &mut [Option<Label>],
)
    requires
        g.shaped(), settled@.len() == g.size(), old(labels)@.len() == g.size(),
        source < g.size(), best < g.size(), settled@[best as int],
        finalized(g, source, settled@, old(labels)@),
        witnesses(g, source, settled@, old(labels)@),
        partial_frontier(g, source, settled@, old(labels)@, best, 0),
    ensures
        final(labels)@.len() == g.size(),
        finalized(g, source, settled@, final(labels)@),
        witnesses(g, source, settled@, final(labels)@),
        frontier(g, source, settled@, final(labels)@),
{
    if best != source && !g.routers[best] {
        assert(frontier(g, source, settled@, labels@));
        return;
    }
    let mut to = 0;
    while to < labels.len()
        invariant
            g.shaped(), settled@.len() == g.size(), labels@.len() == g.size(),
            source < g.size(), best < g.size(), settled@[best as int], g.forwards(best, source),
            to <= g.size(),
            finalized(g, source, settled@, labels@),
            witnesses(g, source, settled@, labels@),
            partial_frontier(g, source, settled@, labels@, best, to),
        decreases g.size() - to,
    {
        let weight = g.weights[best][to];
        if weight != 0 && !settled[to] {
            let ghost prior = labels@;
            let parent = labels[best].as_ref().unwrap();
            proof {
                legal_extension(g, source, settled@, parent.hops@, best, to);
                path_bound(g, source, to, parent.hops@.push(to));
            }
            let proposal = extend(parent, weight, to);
            let update = match &labels[to] {
                None => true,
                Some(current) => precedes(&proposal, current),
            };
            if update {
                labels[to] = Some(proposal);
            }
            assert(admissible_label(g, source, settled@, to, labels@[to as int].unwrap()));
            assert(covers(g, labels@, best, to));
            proof {
                assert forall |v: usize| v < g.size() && #[trigger] settled@[v as int] implies
                    labels@[v as int].is_some() && minimum_label(g, source, v, labels@[v as int].unwrap()) by {
                    assert(v != to);
                }
                assert forall |u: usize, v: usize| #[trigger] crossing(g, source, settled@, u, v)
                    && (u != best || v <= to) implies covers(g, labels@, u, v) by {
                    if v == to && u != best {
                        assert(covers(g, prior, u, v));
                        let old_label = prior[to as int].unwrap();
                        let root = labels@[u as int].unwrap();
                        no_worse_transitive(
                            labels@[to as int].unwrap().distance as nat, labels@[to as int].unwrap().hops@,
                            old_label.distance as nat, old_label.hops@,
                            root.distance as nat + g.edge(u, to) as nat, root.hops@.push(to),
                        );
                    } else if v != to {
                        assert(covers(g, prior, u, v));
                    }
                }
            };
        }
        assert(partial_frontier(g, source, settled@, labels@, best, (to + 1) as usize));
        to = to.saturating_add(1);
    }
}

spec fn seed_only(source: usize, labels: Seq<Option<Label>>) -> bool {
    forall |i: usize| i < labels.len() && i != source ==> (#[trigger] labels[i as int]).is_none()
}

fn initialize(n: usize, source: usize) -> (state: (Vec<bool>, Vec<Option<Label>>))
    requires source < n,
    ensures
        state.0@.len() == n && state.1@.len() == n,
        forall |i: int| 0 <= i < n ==> !(#[trigger] state.0@[i]),
        seed_only(source, state.1@),
        state.1@[source as int].is_some(),
        state.1@[source as int].unwrap().distance == 0,
        state.1@[source as int].unwrap().hops@ == Seq::empty().push(source),
{
    let mut settled: Vec<bool> = Vec::new();
    let mut labels: Vec<Option<Label>> = Vec::new();
    while labels.len() < n
        invariant
            labels@.len() == settled@.len() <= n,
            forall |i: int| 0 <= i < settled@.len() ==> !(#[trigger] settled@[i]),
            seed_only(source, labels@),
            source < labels@.len() ==> labels@[source as int].is_some()
                && labels@[source as int].unwrap().distance == 0
                && labels@[source as int].unwrap().hops@ == Seq::empty().push(source),
        decreases n - labels@.len(),
    {
        if labels.len() == source {
            let hops = vstd::slice::slice_to_vec(&[source]);
            labels.push(Some(Label { distance: 0, hops }));
        } else {
            labels.push(None);
        }
        settled.push(false);
    }
    (settled, labels)
}

proof fn certify_choice(
    g: &Network, source: usize, settled: Seq<bool>, labels: Seq<Option<Label>>, best: usize,
)
    requires
        g.shaped(), source < g.size(), settled.len() == g.size(), labels.len() == g.size(),
        finalized(g, source, settled, labels), frontier(g, source, settled, labels),
        witnesses(g, source, settled, labels), cheapest(settled, labels, g.size() as usize, Some(best)),
        !settled[source as int] ==> seed_only(source, labels),
    ensures minimum_label(g, source, best, labels[best as int].unwrap()),
{
    let label = labels[best as int].unwrap();
    assert(valid_label(g, source, best, label));
    assert forall |path: Seq<usize>| #[trigger] simple_path(g, source, best, path)
        implies no_worse(label.distance as nat, label.hops@, distance(g, path), path) by {
        if settled[source as int] {
            cut(g, source, settled, labels, Some(best), best, path);
        } else {
            assert(best == source);
            assert(path.len() == 1);
            assert(label.hops@.len() == 1);
            assert(label.hops@ =~= path);
        }
    }
}

proof fn mark_choice(
    g: &Network, source: usize, before: Seq<bool>, labels: Seq<Option<Label>>, best: usize,
)
    requires
        source < g.size(), before.len() == g.size(), labels.len() == g.size(),
        best < g.size(), !before[best as int], labels[best as int].is_some(),
        minimum_label(g, source, best, labels[best as int].unwrap()),
        finalized(g, source, before, labels), frontier(g, source, before, labels),
        witnesses(g, source, before, labels),
    ensures
        finalized(g, source, before.update(best as int, true), labels),
        witnesses(g, source, before.update(best as int, true), labels),
        partial_frontier(g, source, before.update(best as int, true), labels, best, 0),
{
    let after = before.update(best as int, true);
    assert forall |to: usize| to < g.size() && #[trigger] after[to as int]
        implies labels[to as int].is_some() && minimum_label(g, source, to, labels[to as int].unwrap()) by {
        if to != best { assert(before[to as int]); }
    }
    assert forall |to: usize| to < g.size() && (#[trigger] labels[to as int]).is_some()
        implies admissible_label(g, source, after, to, labels[to as int].unwrap()) by {
        assert(admissible_label(g, source, before, to, labels[to as int].unwrap()));
        let hops = labels[to as int].unwrap().hops@;
        assert forall |i: int| 0 <= i < hops.len() - 1 implies #[trigger] after[hops[i] as int] by {
            assert(before[hops[i] as int]);
        }
    }
    assert forall |u: usize, v: usize| #[trigger] crossing(g, source, after, u, v) && u != best
        implies covers(g, labels, u, v) by {
        assert(crossing(g, source, before, u, v));
    }
}

pub open spec fn shortest_paths_complete(g: &Network, source: usize, labels: Seq<Option<Label>>) -> bool {
    &&& labels.len() == g.size()
    &&& forall |to: usize| to < g.size() ==> match #[trigger] labels[to as int] {
        Some(path) => minimum_label(g, source, to, path),
        None => forall |path: Seq<usize>| !(#[trigger] simple_path(g, source, to, path)),
    }
}

proof fn finish(g: &Network, source: usize, settled: Seq<bool>, labels: Seq<Option<Label>>)
    requires
        g.shaped(), source < g.size(), settled.len() == g.size(), labels.len() == g.size(),
        labels[source as int].is_some(),
        finalized(g, source, settled, labels), frontier(g, source, settled, labels),
        cheapest(settled, labels, g.size() as usize, None),
    ensures shortest_paths_complete(g, source, labels),
{
    assert(!eligible(settled, labels, source));
    assert(settled[source as int]);
    assert forall |to: usize| to < g.size() implies match #[trigger] labels[to as int] {
        Some(path) => minimum_label(g, source, to, path),
        None => forall |path: Seq<usize>| !(#[trigger] simple_path(g, source, to, path)),
    } by {
        if labels[to as int].is_some() {
            assert(!eligible(settled, labels, to));
            assert(settled[to as int]);
        } else {
            assert(!settled[to as int]);
            assert forall |path: Seq<usize>| !(#[trigger] simple_path(g, source, to, path)) by {
                if simple_path(g, source, to, path) {
                    cut(g, source, settled, labels, None, to, path);
                }
            }
        }
    }
}

#[allow(clippy::indexing_slicing, reason = "Verus proves all indices are in bounds")]
pub fn shortest_paths(g: &Network, source: usize) -> (result: Vec<Option<Label>>)
    requires g.shaped(), source < g.size(),
    ensures shortest_paths_complete(g, source, result@),
{
    let (mut settled, mut labels) = initialize(g.routers.len(), source);
    loop
        invariant
            g.shaped(), source < g.size(), settled@.len() == g.size(), labels@.len() == g.size(),
            labels@[source as int].is_some(),
            !settled@[source as int] ==> seed_only(source, labels@),
            finalized(g, source, settled@, labels@), frontier(g, source, settled@, labels@),
            witnesses(g, source, settled@, labels@),
        decreases unsettled(settled@).len(),
    {
        match choose_next(&labels, &settled) {
            None => {
                proof { finish(g, source, settled@, labels@); }
                return labels;
            },
            Some(best) => {
                let ghost before = settled@;
                proof {
                    certify_choice(g, source, before, labels@, best);
                    mark_choice(g, source, before, labels@, best);
                    remove_vertex(before, best as int);
                }
                settled[best] = true;
                assert(settled@[source as int]);
                relax(g, source, &settled, best, labels.as_mut_slice());
            },
        }
    }
}

}
