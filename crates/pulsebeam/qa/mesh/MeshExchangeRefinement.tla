----------------------- MODULE MeshExchangeRefinement -----------------------
EXTENDS MeshSync, TLC

VARIABLES fixture, stepped, envelope
allVars == <<vars, fixture, stepped, envelope>>

PriorGen(p) == IF p = 0 THEN 0 ELSE ((p - 1) \div 4) + 1
PriorRev(p) == IF p = 0 THEN 0 ELSE (((p - 1) \div 2) % 2) + 1
PriorLease(p) == IF p = 0 THEN 0 ELSE (p - 1) % 2
Prior(p) == IF p = 0 THEN Empty ELSE Report(PriorGen(p), PriorRev(p), 1)

Direct == {<<0, c, p, pin, g, v, claim, 1, 0>> :
    c \in 0..2, p \in 0..8, pin \in 1..2, g \in 1..2, v \in 1..2, claim \in 0..2}
Envelope == {<<0, 1, p, stamp[1], stamp[1], stamp[2], 1, fresh, source>> :
    p \in 0..2, stamp \in {<<1, 1>>, <<1, 2>>, <<2, 1>>}, fresh \in 0..2, source \in 0..6}
Lifecycle ==
    {<<op, c, p, 0, 0, 0, 0, 0, 0>> : op \in {1, 3}, c \in 0..2, p \in 0..8}
    \union {<<2, c, 0, 2, up, due, 0, 0, 0>> : c \in 0..2, up \in 0..1, due \in 0..1}
Adapter == {<<4, id, 0, 0, 0, 0, 0, 0, 0>> : id \in 0..5}
Fixtures == {k \in Direct \union Envelope \union Lifecycle \union Adapter : k[1] # 0 \/ PriorGen(k[3]) <= k[4]}

ProbeInit ==
    /\ fixture \in Fixtures
    /\ stepped = FALSE
    /\ LET op == fixture[1]
           id == IF op = 4 THEN fixture[2] ELSE 6
           p == IF id = 5 THEN 4 ELSE fixture[3]
           pin == IF fixture[4] = 0 THEN 1 ELSE fixture[4]
           a == IF op = 4 THEN Report(1, IF id < 2 THEN 1 ELSE 2, 1) ELSE Report(1, 1, fixture[2])
       IN /\ origin = [r \in Routers |-> IF r = "a" THEN a ELSE Report(pin, IF id = 5 THEN 2 ELSE 1, 1)]
          /\ view = [r \in Routers |->
                      IF r = "a" THEN [report |-> Prior(p), live |-> PriorLease(p) > 0]
                      ELSE [report |-> Empty, live |-> FALSE]]
          /\ reachable = IF op = 2 /\ fixture[5] = 0 THEN {"b"} ELSE Routers
          /\ pending = [r \in Routers |->
                          CASE r = "b" /\ op = 0 -> Report(fixture[5], fixture[6], fixture[7])
                            [] (r = "a" /\ id = 2) \/ (r = "b" /\ id = 4) -> Report(1, 1, 1)
                            [] OTHER -> Empty]
          /\ watermark = [r \in Routers |-> Rank(view[r].report)]
          /\ envelope = IF p = 0 THEN <<0, 0, 0>> ELSE <<1, 20 + PriorGen(p), PriorLease(p)>>
          /\ lane = IF id = 5 THEN "fresh" ELSE "initial"
          /\ sent = [r \in Routers |-> r = "a" /\ id \in {1, 4, 5}]
          /\ retired = IF id = 5 THEN [lane |-> "initial", report |-> Report(1, 1, 1)] ELSE NoRetired
    /\ timely = FALSE
    /\ advanced = TRUE

EnvelopeOK ==
    /\ fixture[8] = 1
    /\ fixture[9] \in {0, 2, 3}
    /\ ~(fixture[9] = 2 /\ fixture[5] = view["a"].report.gen)

Projected ==
    LET a == origin["a"]
        b == view["a"].report
        ab == << <<"a", a.gen>>, <<"b", b.gen>> >>
        ba == <<ab[2], ab[1]>>
        edges == EdgesAt("a")
        edgeAB == 100 * (10 + a.gen) + 20 + b.gen
        edgeBA == 100 * (20 + b.gen) + 10 + a.gen
    IN << <<a.gen, a.rev, a.peerGen, b.gen, b.rev, b.peerGen,
            envelope[1], envelope[2], envelope[3]>>,
          CASE ab \in edges /\ ba \in edges -> <<edgeAB, edgeBA>>
            [] ab \in edges -> <<edgeAB>>
            [] ba \in edges -> <<edgeBA>>
            [] OTHER -> <<>> >>

Emit(label) == PrintT(<<"MESH_EDGE", fixture, label, Projected, Projected'>>)
Skip == UNCHANGED <<vars, envelope>> /\ Emit("Stutter")
AdapterEdge(label, value) == PrintT(<<"MESH_ADAPTER", fixture[2], label, value>>)

AdapterNext ==
    /\ UNCHANGED envelope
    /\ CASE fixture[2] \in {0, 1, 2, 3} ->
                IF ENABLED Flush("a") THEN Flush("a") /\ AdapterEdge("Flush", pending'["a"].rev)
                ELSE UNCHANGED vars /\ AdapterEdge("Stutter", 0)
          [] fixture[2] = 4 ->
                /\ OpenLane /\ ~sent'["a"] /\ pending'["a"] = Empty
                /\ AdapterEdge("OpenLane", origin'["a"].rev)
          [] fixture[2] = 5 ->
                /\ RefuseRetired /\ retired'.lane = "refused-after-renewal"
                /\ AdapterEdge("RefuseRetired", view'["a"].report.rev)

ProbeNext ==
    /\ ~stepped /\ stepped' = TRUE /\ UNCHANGED fixture
    /\ CASE fixture[1] = 0 ->
               IF EnvelopeOK THEN
                   \/ /\ Accept("b")
                      /\ envelope' = <<IF fixture[9] = 2 THEN 2 ELSE 1,
                                       IF fixture[9] = 3 THEN 31 ELSE 20 + fixture[4], 2>>
                      /\ Emit("Accept")
                   \/ /\ Refuse("b") /\ UNCHANGED envelope /\ Emit("Stutter")
               ELSE Skip
          [] fixture[1] = 1 ->
               IF view["a"].live THEN
                   /\ Expire("a") /\ envelope' = <<envelope[1], envelope[2], 0>> /\ Emit("Expire")
               ELSE Skip
          [] fixture[1] = 2 ->
               IF fixture[6] = 1 \/ fixture[2] # fixture[4] * fixture[5] THEN
                   /\ Publish("a") /\ UNCHANGED envelope /\ Emit("Publish")
               ELSE Skip
          [] fixture[1] = 3 ->
               /\ Reboot /\ envelope' = <<0, 0, 0>> /\ Emit("Reboot")
          [] fixture[1] = 4 -> AdapterNext

ProbeSpec == ProbeInit /\ [][ProbeNext]_allVars
ProjectionOK == TypeOK /\ (view["a"].live <=> envelope[3] > 0) /\ BilateralEdgeAdmission
=============================================================================
