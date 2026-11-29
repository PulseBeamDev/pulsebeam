-------------------------- MODULE RoutedDiscovery --------------------------
EXTENDS Naturals

\* One configured non-neighbor and one direct ingress. A beat represents the
\* earlier of signed expiry and the controller's monotonic deadline. The model
\* sees qualification at a drive boundary, not raw clock samples or metric cadence.
CONSTANT AllowBelowFloor
VARIABLES beat, clock, directLive, record, pending, candidate, ready, floor,
          current, withdrawn, advanced, replayed
vars == <<beat, clock, directLive, record, pending, candidate, ready, floor,
          current, withdrawn, advanced, replayed>>

Beats == 0..3
Generations == 1..2
Boots == [gen: Generations, issued: Beats, scope: {"roster", "other"}]
None == [gen |-> 0, issued |-> 0, scope |-> "none"]
Live(b, t) == b # None /\ b.issued <= t /\ t < b.issued + 2
Later(a, b) == a.gen > b.gen \/ (a.gen = b.gen /\ a.issued > b.issued)
Qualified == clock # "lost"
RoutedAvailable == current # None
RoutedUnavailable == ~RoutedAvailable
DirectAvailable == directLive
DirectUnavailable == ~DirectAvailable

Init ==
    /\ beat = 0
    /\ clock = "qualified"
    /\ directLive = TRUE
    /\ record = None /\ pending = FALSE /\ candidate = None /\ ready = None
    \* The durable floor can predate this observation window. No current
    \* observation, recipient, or usable path is restored from it.
    /\ floor \in Generations
    /\ current = None /\ withdrawn = None /\ advanced = FALSE /\ replayed = FALSE

Drive(t, c, live) ==
    /\ t \in {beat, beat + 1} \intersect Beats
    /\ c \in CASE clock = "qualified" -> {clock, "lost"}
             [] clock = "lost" -> {clock, "requalified"}
             [] OTHER -> {clock}
    /\ <<t, c, live>> # <<beat, clock, directLive>>
    /\ beat' = t /\ clock' = c /\ directLive' = live
    /\ current' = IF c # "lost" /\ Live(current, t) THEN current ELSE None
    /\ withdrawn' = IF current # None /\ current' = None THEN current ELSE withdrawn
    /\ UNCHANGED <<record, pending, candidate, ready, floor, advanced, replayed>>

\* A matching current ingress, a configured routed origin and a valid
\* signature are the domain. The scope and generation/issue ordering are
\* still explicit. Direct announcements can relay but do not enter this slot.
Observe(b) ==
    /\ Qualified /\ directLive /\ Live(b, beat)
    /\ LET remember == b.scope = "roster" /\ Later(b, record) IN
        /\ record' = IF remember THEN b ELSE record
        /\ pending' = (pending \/ remember)
    /\ replayed' = (replayed \/ (clock = "requalified" /\ withdrawn.gen = 2
                                 /\ record.gen = 2 /\ b.scope = "roster" /\ b.gen = 1))
    /\ UNCHANGED <<beat, clock, directLive, candidate, ready, floor, current, withdrawn, advanced>>

Submit ==
    /\ Qualified /\ pending /\ Live(record, beat) /\ candidate = None
    /\ candidate' = record /\ pending' = FALSE
    /\ UNCHANGED <<beat, clock, directLive, record, ready, floor, current, withdrawn, advanced, replayed>>

\* Successful durable service only. One bounded candidate and one published
\* result, in order. A stale candidate cannot manufacture a result.
Persist ==
    /\ candidate # None /\ ready = None
    /\ ready' = IF candidate.gen >= floor \/ AllowBelowFloor THEN candidate ELSE None
    /\ floor' = IF candidate.gen > floor THEN candidate.gen ELSE floor
    /\ advanced' = (advanced \/ candidate.gen > floor)
    /\ candidate' = None
    /\ UNCHANGED <<beat, clock, directLive, record, pending, current, withdrawn, replayed>>

Apply ==
    /\ ready # None
    /\ current' = CASE ready.gen < current.gen -> current
                   [] Qualified /\ Live(ready, beat) /\ Later(ready, current) -> ready
                   [] ready.gen > current.gen -> None
                   [] OTHER -> current
    /\ ready' = None
    /\ UNCHANGED <<beat, clock, directLive, record, pending, candidate, floor, withdrawn, advanced, replayed>>

Next == (\E t \in Beats, c \in {"qualified", "lost", "requalified"}, live \in BOOLEAN:
            Drive(t, c, live))
        \/ (\E b \in Boots: Observe(b)) \/ Submit \/ Persist \/ Apply
Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ beat \in Beats /\ clock \in {"qualified", "lost", "requalified"}
    /\ floor \in Generations
    /\ {record, candidate, ready, current, withdrawn} \subseteq Boots \cup {None}
    /\ {directLive, pending, advanced, replayed} \subseteq BOOLEAN
    /\ pending => record # None

Scoped == \A b \in {record, candidate, ready, current}: b # None => b.scope = "roster"
DurablyBacked == (ready # None => ready.gen = floor) /\ current.gen <= floor
QualifiedAvailability ==
    /\ RoutedAvailable => Qualified /\ Live(current, beat)
    /\ ~Qualified => RoutedUnavailable

\* Refute these exclusions to require concrete reachable lifecycle states.
NoFreshClockLoss == ~(clock = "lost" /\ Live(withdrawn, beat) /\ withdrawn.gen = 2
                       /\ RoutedUnavailable /\ DirectAvailable /\ advanced)
NoQualifiedExpiry == ~(clock = "qualified" /\ withdrawn # None /\ ~Live(withdrawn, beat)
                        /\ RoutedUnavailable /\ DirectAvailable)
NoIndependentDirectLoss == ~(DirectUnavailable /\ RoutedAvailable)
NoRequalifiedReplay == ~(clock = "requalified" /\ replayed /\ RoutedAvailable
                          /\ advanced /\ current.gen = 2 /\ Later(current, withdrawn))
=============================================================================
