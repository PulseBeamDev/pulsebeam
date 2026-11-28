---- MODULE ResultContract ----
EXTENDS Naturals
VARIABLE stage

Init == stage = 0
Advance == /\ stage < 2
           /\ stage' = stage + 1
Park == /\ stage = 2
        /\ UNCHANGED stage
Next == Advance \/ Park

Spec == Init /\ [][Next]_stage /\ WF_stage(Advance)
TypeOK == stage \in {0, 1, 2}
Settled == <> (stage = 2)
====
