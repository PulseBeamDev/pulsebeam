---- MODULE IceOwnership ----
EXTENDS Naturals, IceOwnershipRust

Slots == 1..2
Owners == 1..3
Absent == 0
Bind == 1
Withdraw == 2
Replace == 3
Commands == Withdraw..Replace
Idle == <<0, 0>>

VARIABLES owner, issued, pending, stale
vars == <<owner, issued, pending, stale>>

Apply(current, kind, expected, next) == Changes[current + 1][kind][expected][next]

Init == /\ owner = [k \in Slots |-> Absent]
        /\ issued = [k \in Slots |-> 0]
        /\ pending = [k \in Slots |-> Idle]
        /\ stale = [k \in Slots |-> 0]

Install(k) ==
    /\ issued[k] < 3
    /\ LET current == owner[k]
           next == issued[k] + 1
           kind == IF current = Absent THEN Bind ELSE Replace
           expected == IF current = Absent THEN 1 ELSE current
       IN owner' = [owner EXCEPT ![k] = Apply(current, kind, expected, next)]
    /\ issued' = [issued EXCEPT ![k] = @ + 1]
    /\ UNCHANGED <<pending, stale>>

Close(k) ==
    /\ owner[k] # Absent
    /\ owner' = [owner EXCEPT ![k] = Apply(@, Withdraw, @, 1)]
    /\ UNCHANGED <<issued, pending, stale>>

Hold(k, kind) ==
    /\ owner[k] # Absent
    /\ pending[k] = Idle
    /\ kind = Withdraw \/ issued[k] < 3
    /\ pending' = [pending EXCEPT ![k] = <<kind, owner[k]>>]
    /\ UNCHANGED <<owner, issued, stale>>

Deliver(k) ==
    /\ pending[k] # Idle
    /\ LET kind == pending[k][1]
           expected == pending[k][2]
           next == IF kind = Withdraw THEN 1 ELSE expected + 1
           result == Apply(owner[k], kind, expected, next)
       IN /\ owner' = [owner EXCEPT ![k] = result]
          /\ issued' = [issued EXCEPT ![k] = IF result > @ THEN result ELSE @]
          /\ stale' = [stale EXCEPT ![k] = IF owner[k] > expected THEN kind ELSE @]
    /\ pending' = [pending EXCEPT ![k] = Idle]

Next == \E k \in Slots:
    Install(k) \/ Close(k) \/ Deliver(k) \/ (\E kind \in Commands: Hold(k, kind))

Spec == Init /\ [][Next]_vars

TypeOK == /\ owner \in [Slots -> 0..3]
          /\ issued \in [Slots -> 0..3]
          /\ pending \in [Slots -> ({Idle} \cup (Commands \X Owners))]
          /\ stale \in [Slots -> ({0} \cup Commands)]

LiveOwnerWasIssued == \A k \in Slots: owner[k] = Absent \/ owner[k] = issued[k]

ExactLookup == \A current \in 0..3, expected \in Owners:
    Lookup[current + 1][expected] = (current = expected)

TransitionAgreement == \A current \in 0..3, expected, next \in Owners:
    /\ Apply(current, Bind, expected, next) = IF current = Absent THEN next ELSE current
    /\ Apply(current, Withdraw, expected, next) = IF current = expected THEN Absent ELSE current
    /\ Apply(current, Replace, expected, next) = IF current = expected THEN next ELSE current

NoOverlapWitness == ~(stale[1] = Withdraw /\ stale[2] = Replace)
====
