---------------------------- MODULE DeclarationCut ----------------------------
EXTENDS Naturals, FiniteSets, Sequences
CONSTANT OwnerTrace
VARIABLES scope, cut

(* Finite representatives: two projects and kinds, three rooms. Room 0 is
   the wildcard. Capacity 2 makes both exact fit and overflow reachable. *)
Projects == 1..2
Kinds == 1..2
Rooms == 1..3
Items == 1..5
Item(n) == CASE n \in 1..3 -> [project |-> 1, room |-> n, kind |-> 1]
              [] n = 4 -> [project |-> 2, room |-> 1, kind |-> 1]
              [] OTHER -> [project |-> 1, room |-> 1, kind |-> 2]
Scopes == [project: Projects, room: Rooms \cup {0}, kind: Kinds, future: BOOLEAN]
Fits(s, n) == /\ Item(n).project = s.project
              /\ Item(n).kind = s.kind
              /\ (s.room = 0 \/ Item(n).room = s.room)
Capacity == 2
Rev == 1..4
Empty(w) == [watermark |-> w, phase |-> "unknown", items |-> {}, origin |-> 0]
Result(c, code) == [cut |-> c, code |-> code]

(* Operations are compact tuples for the transition alphabet and owner replay.
   Results: 0 ok, 1 stale, 2 scope, 3 capacity, 4 needs snapshot. *)
Start(r) == <<"start", r>>
ItemAt(r, n) == <<"item", r, n>>
Final(r, count) == <<"final", r, count>>
Delta(base, r, n, present) == <<"delta", r, n, base, present>>
Operations == {Start(r) : r \in Rev}
              \cup {ItemAt(r, n) : r \in Rev, n \in Items}
              \cup {Final(r, count) : r \in Rev, count \in 0..(Capacity + 1)}
              \cup {Delta(base, r, n, p) : base, r \in Rev, n \in Items, p \in BOOLEAN}

Apply(s, c, op) ==
    LET r == op[2]
        staging == c.phase = "staging" /\ r = c.watermark
    IN CASE op[1] = "start" ->
              IF r <= c.watermark THEN Result(c, 1)
              ELSE Result([Empty(r) EXCEPT !.phase = "staging"], 0)
         [] op[1] = "item" ->
              IF ~staging THEN Result(c, 1)
              ELSE IF ~Fits(s, op[3]) THEN Result(Empty(r), 2)
              ELSE IF op[3] \in c.items THEN Result(Empty(r), 4)
              ELSE IF Cardinality(c.items) = Capacity THEN Result(Empty(r), 3)
              ELSE Result([c EXCEPT !.items = @ \cup {op[3]}], 0)
         [] op[1] = "final" ->
              IF ~staging THEN Result(c, 1)
              ELSE IF Cardinality(c.items) # op[3] THEN Result(Empty(r), 4)
              ELSE Result([c EXCEPT !.phase = "ready", !.origin = r], 0)
         [] OTHER ->
              IF ~s.future THEN Result(c, 2)
              ELSE IF r <= c.watermark THEN Result(c, 1)
              ELSE IF c.phase # "ready" \/ op[4] # c.watermark \/ r # op[4] + 1
                   THEN Result(Empty(r), 4)
              ELSE IF ~Fits(s, op[3]) THEN Result(Empty(r), 2)
              ELSE LET nextItems == IF op[5] THEN c.items \cup {op[3]}
                                             ELSE c.items \ {op[3]}
                   IN IF Cardinality(nextItems) > Capacity THEN Result(Empty(r), 3)
                      ELSE Result([c EXCEPT !.watermark = r, !.items = nextItems], 0)

Init == /\ scope \in Scopes
        /\ cut = Empty(0)
Next == /\ UNCHANGED scope
        /\ \E op \in Operations: cut' = Apply(scope, cut, op).cut
Spec == Init /\ [][Next]_<<scope, cut>>

TypeOK == /\ scope \in Scopes
          /\ cut \in [watermark: Rev \cup {0}, phase: {"unknown", "staging", "ready"},
                       items: SUBSET Items, origin: Rev \cup {0}]
ScopedBound == /\ Cardinality(cut.items) <= Capacity
               /\ \A n \in cut.items: Fits(scope, n)
FinalProvenance == IF cut.phase = "ready"
                   THEN /\ cut.origin \in 1..cut.watermark
                        /\ ~scope.future => cut.watermark = cut.origin
                   ELSE /\ cut.origin = 0
                        /\ cut.phase = "unknown" => cut.items = {}

(* Transition obligations over every operation at every reachable prefix. *)
CutStep == \A op \in Operations:
    LET n == Apply(scope, cut, op).cut
        matchedFinal == /\ op[1] = "final"
                        /\ cut.phase = "staging" /\ op[2] = cut.watermark
                        /\ op[3] = Cardinality(cut.items)
        deltaItems == IF op[1] # "delta" THEN {}
                      ELSE IF op[5] THEN cut.items \cup {op[3]} ELSE cut.items \ {op[3]}
        canDelta == /\ op[1] = "delta" /\ cut.phase = "ready"
                    /\ op[4] = cut.watermark /\ op[2] = cut.watermark + 1
                    /\ Fits(scope, op[3]) /\ Cardinality(deltaItems) <= Capacity
    IN /\ n.watermark >= cut.watermark
       /\ (cut.phase # "ready" /\ n.phase = "ready") <=> matchedFinal
       /\ matchedFinal => n.items = cut.items
       /\ (op[1] = "delta" /\ (~scope.future \/ op[2] <= cut.watermark)) => n = cut
       /\ (op[1] = "delta" /\ scope.future /\ op[2] > cut.watermark) =>
              IF canDelta
              THEN /\ n.phase = "ready" /\ n.items = deltaItems
                   /\ n.watermark = op[2] /\ n.origin = cut.origin
              ELSE n = Empty(op[2])
       /\ (cut.phase = "staging" /\ n.phase = "staging" /\ n.items # cut.items
            /\ n.watermark = cut.watermark) =>
              op[1] = "item" /\ n.items = cut.items \cup {op[3]}

(* Only the public outcome (result and ready contents) is compared to Rust. *)
ProbeScope(room, future) == [project |-> 1, room |-> room, kind |-> 1, future |-> future]
Scripts == <<
  <<ProbeScope(0, TRUE), <<Start(1), ItemAt(1, 1), Final(2, 1), Final(1, 1),
                          Delta(1, 2, 2, TRUE), Delta(1, 3, 1, FALSE), Start(3), Start(4), Final(4, 0)>>>>,
  <<ProbeScope(1, FALSE), <<Start(1), ItemAt(1, 1), Final(1, 1), Delta(1, 2, 1, FALSE),
                           Start(2), ItemAt(2, 2), Final(2, 0), Start(3), Final(3, 0)>>>>,
  <<ProbeScope(0, TRUE), <<Start(1), ItemAt(1, 4), Final(1, 0), Start(2), ItemAt(2, 5),
                          Start(3), ItemAt(3, 1), ItemAt(3, 1), Final(3, 1)>>>>
>>
RECURSIVE Replay(_, _, _)
Replay(s, ops, i) == IF i = 0 THEN Result(Empty(0), 0)
                     ELSE Apply(s, Replay(s, ops, i - 1).cut, ops[i])
Row(script, step) ==
    LET res == Replay(Scripts[script][1], Scripts[script][2], step)
        c == res.cut
        ready == IF c.phase = "ready" THEN c.watermark ELSE 0
        a == IF ready # 0 /\ 1 \in c.items THEN 1 ELSE 0
        b == IF ready # 0 /\ 2 \in c.items THEN 2 ELSE 0
    IN script * 10000 + step * 1000 + res.code * 100 + ready * 10 + a + b
ModelTrace == {Row(script, step) : script \in 1..Len(Scripts), step \in 0..9}
OwnerAgreement == OwnerTrace = ModelTrace

NoStagingFull == ~(cut.phase = "staging" /\ Cardinality(cut.items) = Capacity)
NoReadyFull == ~(cut.phase = "ready" /\ Cardinality(cut.items) = Capacity /\ cut.watermark > cut.origin)
=============================================================================
