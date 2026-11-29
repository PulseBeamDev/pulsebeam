----------------------------- MODULE BranchLease -----------------------------
EXTENDS Naturals, FiniteSets

CONSTANT AcceptPreviousBranchAck

\* One publisher (implicit), shared relay R, alternate gateway G, and two
\* viewers. Only viewer 1 has an alternate. A key is a hop plus its generation.
R == "relay"
G == "gateway"
V1 == "viewer1"
V2 == "viewer2"
Gateways == {R, G}
Viewers == {V1, V2}
Legs == {<<R, V1>>, <<R, V2>>, <<G, V1>>}
Publisher == "publisher"
Generations == 1..2
Key(g, endpoint, generation) == <<g, endpoint, generation>>
DownKeys == {Key(l[1], l[2], gen) : l \in Legs, gen \in Generations}
UpKeys == {Key(g, Publisher, gen) : g \in Gateways, gen \in Generations}
NoAck == Key("no-ack", "none", 0)
Staged == Key("staged", "none", 0)
Live == "live"
Withdrawn == "withdrawn"
Expired == "expired"

VARIABLES demand, selection, pressure, fault, epoch,
          receive, ack, issued, refs, upstream

env == <<demand, selection, pressure, fault, epoch>>
leases == <<receive, ack, issued, refs, upstream>>
vars == <<env, leases>>

\* Selection is the target and, during overlap, the protected old generation.
\* The shared upstream is not an overlap marker.
Primary == <<R, 0>>
Alternate == <<G, 0>>
Target(v) == IF v = V2 THEN R ELSE selection[1]
Overlap == selection[2] # 0
Available(g) == fault # g
Wanted(l) == demand[l[2]] = Live /\ Target(l[2]) = l[1]
DownKey(l) == Key(l[1], l[2], epoch[l[1]])
UpKey(g) == Key(g, Publisher, epoch[g])

UpstreamGrant(g) == upstream[g] \in UpKeys
SendGrant(l) == ack[l] # NoAck /\ UpstreamGrant(l[1])

Init ==
    /\ demand = [v \in Viewers |-> Live]
    /\ selection = Primary
    /\ pressure = FALSE
    /\ fault = "armed"
    /\ epoch = [g \in Gateways |-> 1]
    /\ receive = {}
    /\ ack = [l \in Legs |-> NoAck]
    /\ issued = {}
    /\ refs = [g \in Gateways |-> {}]
    /\ upstream = [g \in Gateways |-> NoAck]

StageReceive(l) ==
    /\ Wanted(l) /\ Available(l[1]) /\ ~pressure /\ l \notin receive
    /\ receive' = receive \cup {l}
    /\ issued' = issued \cup {DownKey(l)}
    /\ refs' = [refs EXCEPT ![l[1]] = @ \cup {l[2]}]
    /\ UNCHANGED <<env, ack, upstream>>

StageUpstream(g) ==
    /\ Available(g) /\ ~pressure /\ refs[g] # {} /\ upstream[g] = NoAck
    /\ upstream' = [upstream EXCEPT ![g] = Staged]
    /\ UNCHANGED <<env, receive, ack, issued, refs>>

AcceptUpstreamAck(g, k) ==
    /\ Available(g) /\ ~pressure /\ refs[g] # {} /\ upstream[g] = Staged
    /\ k = UpKey(g)
    /\ upstream' = [upstream EXCEPT ![g] = k]
    /\ UNCHANGED <<env, receive, ack, issued, refs>>

\* An issued ACK can be delayed or repeated even after lease retirement or a
\* crash. Receipt takes a supplied key, never the receiver's expected key.
Pending(l) ==
    /\ Wanted(l) /\ Available(l[1]) /\ ~pressure
    /\ l \in receive /\ ack[l] = NoAck /\ UpstreamGrant(l[1])

PreviousBranchAck(l, k) ==
    l = <<G, V1>> /\ k \in DownKeys /\ k[1] = R /\ k[2] = V1

Matches(l, k) == k = DownKey(l) \/ (AcceptPreviousBranchAck /\ PreviousBranchAck(l, k))

AcceptAck(l, k) ==
    /\ Pending(l) /\ k \in issued /\ Matches(l, k)
    /\ ack' = [ack EXCEPT ![l] = k]
    /\ UNCHANGED <<env, receive, issued, refs, upstream>>

\* A refused delivery has no lease effect. Issued ACKs from another viewer
\* are modeled as misrouted inputs, not fabricated protocol credentials.
RefuseAck(l, k) ==
    /\ k \in issued /\ ~(Pending(l) /\ Matches(l, k))
    /\ UNCHANGED vars

\* The model output is send eligibility, not an arrival or a packet counter.
\* ProjectSend and its authority invariant describe publisher and relay grants.
ProjectSend == [publisher |-> {g \in Gateways : UpstreamGrant(g)},
                relay |-> {l \in Legs : SendGrant(l)}]

BeginOverlap ==
    /\ selection = Primary /\ SendGrant(<<R, V1>>)
    /\ selection' = <<G, epoch[R]>>
    /\ UNCHANGED <<demand, pressure, fault, epoch, leases>>

Release(removed) ==
    /\ receive' = receive \ removed
    /\ ack' = [l \in Legs |-> IF l \in removed THEN NoAck ELSE ack[l]]
    /\ refs' = [g \in Gateways |->
                   refs[g] \ {v \in Viewers : <<g, v>> \in removed}]
    /\ upstream' = [g \in Gateways |-> IF refs'[g] = {} THEN NoAck ELSE upstream[g]]
    /\ UNCHANGED issued

FinishOverlap ==
    /\ Overlap /\ SendGrant(<<G, V1>>)
    /\ selection' = Alternate
    /\ Release({<<R, V1>>})
    /\ UNCHANGED <<demand, pressure, fault, epoch>>

DropDemand(v, reason) ==
    /\ demand[v] = Live
    /\ demand' = [demand EXCEPT ![v] = reason]
    /\ Release({l \in Legs : l[2] = v})
    /\ UNCHANGED <<selection, pressure, fault, epoch>>

Withdraw(v) == DropDemand(v, Withdrawn)
Expire(v) == DropDemand(v, Expired)

TogglePressure ==
    /\ pressure' = ~pressure
    /\ UNCHANGED <<demand, selection, fault, epoch, leases>>

Crash(g) ==
    /\ fault = "armed"
    /\ fault' = g
    /\ epoch' = [epoch EXCEPT ![g] = 2]
    /\ Release({l \in Legs : l[1] = g})
    /\ UNCHANGED <<demand, selection, pressure>>

Restart ==
    /\ fault \in Gateways
    /\ fault' = "spent"
    /\ UNCHANGED <<demand, selection, pressure, epoch, leases>>

Next ==
    \/ \E l \in Legs : StageReceive(l)
    \/ \E g \in Gateways : StageUpstream(g)
    \/ \E g \in Gateways, k \in UpKeys : AcceptUpstreamAck(g, k)
    \/ \E l \in Legs, k \in DownKeys : AcceptAck(l, k) \/ RefuseAck(l, k)
    \/ BeginOverlap \/ FinishOverlap
    \/ \E v \in Viewers : Withdraw(v) \/ Expire(v)
    \/ TogglePressure
    \/ \E g \in Gateways : Crash(g)
    \/ Restart

TypeOK ==
    /\ demand \in [Viewers -> {Live, Withdrawn, Expired}]
    /\ selection \in {Primary, Alternate} \cup {<<G, gen>> : gen \in Generations}
    /\ pressure \in BOOLEAN
    /\ fault \in Gateways \cup {"armed", "spent"}
    /\ epoch \in [Gateways -> Generations]
    /\ receive \subseteq Legs
    /\ ack \in [Legs -> DownKeys \cup {NoAck}]
    /\ issued \subseteq DownKeys
    /\ refs \in [Gateways -> SUBSET Viewers]
    /\ upstream \in [Gateways -> UpKeys \cup {NoAck, Staged}]

LeaseOwnership ==
    /\ \A g \in Gateways :
         /\ refs[g] = {v \in Viewers : <<g, v>> \in receive}
         /\ refs[g] = {} => upstream[g] = NoAck
    /\ \A l \in receive :
         /\ Available(l[1]) /\ demand[l[2]] = Live
         /\ Wanted(l) \/ (Overlap /\ l = <<R, V1>>)

ExactBranchAck ==
    \A l \in Legs : ack[l] # NoAck => ack[l] = DownKey(l)

AuthorizedSend ==
    /\ \A g \in ProjectSend.publisher :
         Available(g) /\ refs[g] # {} /\ upstream[g] = UpKey(g)
    /\ \A l \in Legs : ack[l] # NoAck => UpstreamGrant(l[1])
    /\ \A l \in ProjectSend.relay : l \in receive /\ ack[l] \in issued

ProtectedOverlap ==
    (Overlap /\ epoch[R] = selection[2] /\ demand[V1] = Live)
    => SendGrant(<<R, V1>>)

\* Reachability checks negate these witnesses; the wrapper requires their
\* named violations and the corresponding action sequences.
OtherChildRetained ==
    /\ refs'[R] = {V2} /\ upstream'[R] = upstream[R]
    /\ ack'[<<R, V2>>] = ack[<<R, V2>>]

NoSharedUpstreamWitness ==
    ~(/\ selection = Primary
      /\ \A v \in Viewers : SendGrant(<<R, v>>)
      /\ ENABLED (Withdraw(V1) /\ OtherChildRetained)
      /\ ENABLED (Expire(V1) /\ OtherChildRetained))

LastRelayRelease ==
    /\ refs'[R] = {} /\ upstream'[R] = NoAck
    /\ ack'[<<R, V2>>] = NoAck /\ <<R, V2>> \notin receive'

NoLastReleaseWitness ==
    ~(/\ selection = Primary /\ demand[V1] = Withdrawn /\ SendGrant(<<R, V2>>)
      /\ ENABLED (Withdraw(V2) /\ LastRelayRelease)
      /\ ENABLED (Expire(V2) /\ LastRelayRelease))

NoRecoveredOverlapWitness ==
    ~(/\ selection = Alternate /\ epoch[G] = 2 /\ Key(G, V1, 1) \in issued
      /\ SendGrant(<<G, V1>>) /\ SendGrant(<<R, V2>>))

NoWrongAckRefusalWitness ==
    ~(/\ Pending(<<G, V1>>)
      /\ Key(G, V1, 1) \in issued /\ epoch[G] = 2
      /\ DownKey(<<R, V1>>) \in issued
      /\ DownKey(<<R, V2>>) \in issued
      /\ ENABLED RefuseAck(<<G, V1>>, Key(G, V1, 1))
      /\ ENABLED RefuseAck(<<G, V1>>, DownKey(<<R, V1>>))
      /\ ENABLED RefuseAck(<<G, V1>>, DownKey(<<R, V2>>)))

Spec == Init /\ [][Next]_vars

ExactAck(l) == AcceptAck(l, DownKey(l))
ExactUpstreamAck(g) == AcceptUpstreamAck(g, UpKey(g))
FairSpec ==
    /\ Spec
    /\ \A l \in Legs : WF_vars(StageReceive(l)) /\ WF_vars(ExactAck(l))
    /\ \A g \in Gateways : WF_vars(StageUpstream(g)) /\ WF_vars(ExactUpstreamAck(g))

\* No fairness for restart, requests, cutover, pressure relief, withdrawal,
\* expiry, or delayed/wrong ACK delivery. Recovery is stable send eligibility
\* only if this leg remains wanted and its hop stays available and unpressured.
ConditionalRecovery ==
    \A l \in Legs :
       (<>[](Wanted(l) /\ Available(l[1]) /\ ~pressure)) => <>[]SendGrant(l)

LeaseEffects ==
    /\ selection # Alternate /\ selection' = Alternate =>
         SendGrant(<<G, V1>>) /\ <<R, V1>> \notin receive'
    /\ \A g \in Gateways :
         (refs'[g] \subseteq refs[g] /\ refs'[g] # refs[g] /\ refs'[g] # {})
         => upstream'[g] = upstream[g]
    /\ (pressure /\ pressure') =>
         /\ receive' \subseteq receive
         /\ (ProjectSend').publisher \subseteq ProjectSend.publisher
         /\ (ProjectSend').relay \subseteq ProjectSend.relay

LeaseContract == [][LeaseEffects]_vars /\ ConditionalRecovery

=============================================================================
