------------------------------ MODULE RegionalBoot ------------------------------
EXTENDS Naturals, Sequences

CONSTANTS StaleApply, OwnerDecisions, OwnerApplies
ASSUME StaleApply \in BOOLEAN

\* A single enrolled direct slot, a one-place input and one-place admitted lane.
\* The candidate records represent authenticated boots, not unauthenticated frames.
Boots == [gen : 1..2, pin : 1..2]
None == [gen |-> 0, pin |-> 0]
InitialFloor == [gen |-> 1, pin |-> 0]
Target == [gen |-> 2, pin |-> 2]

VARIABLES disk, phase, work, input, output, lane, authority, active, retired, stable
vars == <<disk, phase, work, input, output, lane, authority, active, retired, stable>>

TypeOK ==
    /\ disk \in Boots \cup {InitialFloor}
    /\ phase \in {"ready", "write", "publish", "uncertain", "down"}
    /\ work \in Boots \cup {None}
    /\ input \in {<<>>} \cup {<<b>> : b \in Boots}
    /\ output \in {<<>>} \cup {<<b>> : b \in Boots}
    /\ lane \in {"open", "closed"}
    /\ authority \in Boots \cup {None}
    /\ active \in Boots \cup {None}
    /\ retired \in Boots \cup {None}
    /\ stable \in BOOLEAN

Init ==
    /\ disk = InitialFloor
    /\ phase = "ready"
    /\ work = None
    /\ input = <<>>
    /\ output = <<>>
    /\ lane = "open"
    /\ authority = None
    /\ active = None
    /\ retired = None
    /\ stable = FALSE

\* Source::Direct rules of generation_floor_transition::decide.
Decision(old, b) == IF old = b THEN 1
                    ELSE IF (old.pin = 0 /\ b.gen >= old.gen)
                            \/ (b.gen > old.gen /\ b.pin # old.pin) THEN 2 ELSE 0
Reuse(b) == Decision(disk, b) = 1
Advance(b) == Decision(disk, b) = 2
Backed(b) == b.gen < disk.gen \/ b = disk
Applies(old, b) == b >= old

DecisionRow(old, b) == 10000 * old.gen + 1000 * old.pin + 100 * b.gen + 10 * b.pin + Decision(old, b)
ApplyRow(old, b) == 100 * old + 10 * b + IF Applies(old, b) THEN 1 ELSE 0

OwnerAgreement ==
    /\ OwnerDecisions = {DecisionRow(old, b) : old \in Boots \cup {InitialFloor}, b \in Boots}
    /\ OwnerApplies = {ApplyRow(old, b) : old \in 0..2, b \in 1..2}

Offer(b) ==
    /\ phase \notin {"uncertain", "down"}
    /\ Len(input) = 0
    /\ input' = Append(input, b)
    /\ UNCHANGED <<disk, phase, work, output, lane, authority, active, retired, stable>>

Take ==
    /\ phase = "ready"
    /\ Len(input) > 0
    /\ LET b == Head(input) IN
        /\ input' = Tail(input)
        /\ phase' = IF Reuse(b) THEN "publish" ELSE IF Advance(b) THEN "write" ELSE "ready"
        /\ work' = IF phase' = "ready" THEN None ELSE b
    /\ UNCHANGED <<disk, output, lane, authority, active, retired, stable>>

Commit ==
    /\ phase = "write"
    /\ disk' = work
    /\ phase' = "publish"
    /\ UNCHANGED <<work, input, output, lane, authority, active, retired, stable>>

Ambiguous ==
    /\ ~stable
    /\ phase = "write"
    /\ disk' \in {disk, work}
    /\ phase' = "uncertain"
    /\ work' = None
    /\ UNCHANGED <<input, output, lane, authority, active, retired, stable>>

Publish ==
    /\ phase = "publish"
    /\ lane = "open"
    /\ Len(output) = 0
    /\ output' = Append(output, work)
    /\ phase' = "ready"
    /\ work' = None
    /\ UNCHANGED <<disk, input, lane, authority, active, retired, stable>>

ClosedSend ==
    /\ phase = "publish"
    /\ lane = "closed"
    /\ phase' = "down"
    /\ work' = None
    /\ input' = <<>>
    /\ UNCHANGED <<disk, output, lane, authority, active, retired, stable>>

\* Only Tail drains a live FIFO. The mutation keeps the stale predecessor
\* on a reconnect instead of applying the boot delivered by this FIFO item.
Apply ==
    /\ Len(output) > 0
    /\ LET b == Head(output) IN
        /\ output' = Tail(output)
        /\ authority' = IF Applies(authority.gen, b.gen) THEN b ELSE authority
        /\ active' = IF ~Applies(authority.gen, b.gen) THEN active
                     ELSE IF StaleApply /\ b = authority /\ retired # None THEN retired ELSE b
        /\ retired' = IF b.gen > authority.gen THEN authority ELSE retired
    /\ UNCHANGED <<disk, phase, work, input, lane, stable>>

Disconnect ==
    /\ ~stable
    /\ active # None
    /\ active' = None
    /\ UNCHANGED <<disk, phase, work, input, output, lane, authority, retired, stable>>

CloseLane ==
    /\ ~stable
    /\ lane = "open"
    /\ lane' = "closed"
    /\ UNCHANGED <<disk, phase, work, input, output, authority, active, retired, stable>>

Crash ==
    /\ ~stable
    /\ phase # "down"
    /\ phase' = "down"
    /\ disk' \in IF phase = "write" THEN {disk, work} ELSE {disk}
    /\ work' = None
    /\ input' = <<>>
    /\ output' = <<>>
    /\ lane' = "closed"
    /\ authority' = None
    /\ active' = None
    /\ retired' = None
    /\ UNCHANGED stable

Reopen ==
    /\ phase \in {"down", "uncertain"}
    /\ phase' = "ready"
    /\ work' = None
    /\ input' = <<>>
    /\ lane' = "open"
    /\ UNCHANGED <<disk, output, authority, active, retired, stable>>

Stabilize ==
    /\ ~stable
    /\ phase = "ready"
    /\ lane = "open"
    /\ stable' = TRUE
    /\ UNCHANGED <<disk, phase, work, input, output, lane, authority, active, retired>>

Next == (\E b \in Boots : Offer(b)) \/ Take \/ Commit \/ Ambiguous \/ Publish
        \/ ClosedSend \/ Apply \/ Disconnect \/ CloseLane \/ Crash \/ Reopen \/ Stabilize
Safety == Init /\ [][Next]_vars
Fair == Safety /\ SF_vars(Offer(Target)) /\ WF_vars(Take) /\ WF_vars(Commit)
        /\ WF_vars(Publish) /\ WF_vars(Apply)

\* An already-produced result remains durably backed even while a later
\* write is uncertain. Uncertainty itself has no work token to publish.
DurablePublication ==
    /\ (phase = "publish" => work = disk)
    /\ (phase \in {"ready", "uncertain", "down"} => work = None)
    /\ \A i \in 1..Len(output) : Backed(output[i])

MonotoneAuthority ==
    /\ active \in {None, authority}
    /\ (authority # None => Backed(authority))
    /\ \A i \in 1..Len(output) : output[i].gen >= authority.gen

\* The premise excludes a stable newer pin that can never be admitted as the
\* target for the same generation. Fair service is only for this direct lane.
Eligible == Reuse(Target) \/ Advance(Target)
ConditionalProgress == (stable /\ []Eligible) ~> (active = Target)

NoDelayedFullWitness == ~(phase = "publish" /\ Len(output) = 1 /\ Head(output).gen < work.gen)
NoClosedLaneWitness == ~(phase = "publish" /\ lane = "closed" /\ work.gen = 2)
NoAmbiguousWitness == ~(phase = "uncertain" /\ disk = Target /\ Len(output) = 1)
NoRecoveryWitness == ~(phase = "ready" /\ disk = Target /\ authority = None
                       /\ Len(input) = 0 /\ Len(output) = 0)
=============================================================================
