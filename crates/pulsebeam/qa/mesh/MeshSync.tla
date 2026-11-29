------------------------------ MODULE MeshSync ------------------------------
EXTENDS Naturals

CONSTANT AllowStaleRefresh

Routers == {"a", "b"}
Peer(r) == IF r = "a" THEN "b" ELSE "a"
Report(g, v, p) == [gen |-> g, rev |-> v, peerGen |-> p]
Empty == Report(0, 0, 0)
LastRevision == 3
DeliveryModes == {Routers, {"a"}, {"b"}}
NoRetired == [lane |-> "none", report |-> Empty]

VARIABLES origin, view, reachable, lane, sent, pending, retired, timely,
          watermark, advanced
vars == <<origin, view, reachable, lane, sent, pending, retired, timely,
          watermark, advanced>>

Init ==
    /\ origin = [r \in Routers |-> Report(1, 1, 1)]
    /\ view = [r \in Routers |-> [report |-> Empty, live |-> FALSE]]
    /\ reachable = Routers
    /\ lane = "initial"
    /\ sent = [r \in Routers |-> FALSE]
    /\ pending = [r \in Routers |-> Empty]
    /\ retired = NoRetired
    /\ timely = FALSE
    /\ watermark = [r \in Routers |-> 0]
    /\ advanced = TRUE

SetDelivery(up) ==
    /\ ~timely /\ up # reachable
    /\ reachable' = up
    /\ UNCHANGED <<origin, view, lane, sent, pending, retired, timely,
                   watermark, advanced>>

Publish(r) ==
    /\ lane # "closed"
    /\ origin[r].rev < (IF timely THEN LastRevision ELSE IF origin[r].gen = 2 THEN 1 ELSE 2)
    /\ LET v == IF timely THEN LastRevision ELSE origin[r].rev + 1
           p == IF r \in reachable THEN origin[Peer(r)].gen ELSE 0
       IN origin' = [origin EXCEPT ![r] = Report(@.gen, v, p)]
    /\ sent' = [sent EXCEPT ![r] = FALSE]
    /\ UNCHANGED <<view, reachable, lane, pending, retired, timely,
                   watermark, advanced>>

\* One active-lane queue slot per direction. Advance the lane's send cursor
\* only on enqueue, not when a publication is blocked by a full slot.
Flush(r) ==
    /\ lane # "closed" /\ origin[r].rev > 0 /\ ~sent[r]
    /\ pending[r] = Empty
    /\ pending' = [pending EXCEPT ![r] = origin[r]]
    /\ sent' = [sent EXCEPT ![r] = TRUE]
    /\ UNCHANGED <<origin, view, reachable, lane, retired, timely,
                   watermark, advanced>>

Newer(report, prior) ==
    \/ report.gen > prior.gen
    \/ report.gen = prior.gen /\ report.rev > prior.rev

CanEnroll(r) ==
    LET prior == view[Peer(r)]
        report == pending[r]
    IN /\ report.gen = origin[r].gen
       /\ \/ Newer(report, prior.report)
          \/ /\ AllowStaleRefresh /\ ~prior.live
             /\ report.gen = prior.report.gen /\ report.rev = prior.report.rev

Deliverable(r) == lane # "closed" /\ r \in reachable /\ pending[r] # Empty

\* Proof-only enrollment monitor, independent of the retained protocol record.
Rank(report) == (LastRevision + 1) * report.gen + report.rev

Accept(r) ==
    /\ Deliverable(r) /\ CanEnroll(r)
    /\ view' = [view EXCEPT ![Peer(r)] = [report |-> pending[r], live |-> TRUE]]
    /\ pending' = [pending EXCEPT ![r] = Empty]
    /\ LET rank == Rank(pending[r])
           prior == watermark[Peer(r)]
       IN /\ advanced' = (rank > prior)
          /\ watermark' = [watermark EXCEPT ![Peer(r)] = IF rank > prior THEN rank ELSE prior]
    /\ UNCHANGED <<origin, reachable, lane, sent, retired, timely>>

Refuse(r) ==
    /\ Deliverable(r) /\ ~CanEnroll(r)
    /\ pending' = [pending EXCEPT ![r] = Empty]
    /\ UNCHANGED <<origin, view, reachable, lane, sent, retired, timely,
                   watermark, advanced>>

Serve(r) == Accept(r) \/ Refuse(r)

Expire(r) ==
    /\ ~timely /\ view[r].live
    /\ view' = [view EXCEPT ![r].live = FALSE]
    /\ UNCHANGED <<origin, reachable, lane, sent, pending, retired, timely,
                   watermark, advanced>>

ExpireQueued(r) ==
    /\ ~timely /\ lane # "closed" /\ pending[r] # Empty
    /\ pending' = [pending EXCEPT ![r] = Empty]
    /\ UNCHANGED <<origin, view, reachable, lane, sent, retired, timely,
                   watermark, advanced>>

\* One reboot, at a representative endpoint, resets that process's own view.
\* Its neighbor's records and in-flight work are independent of that reset.
Reboot ==
    /\ ~timely /\ lane = "initial"
    /\ lane' = "closed"
    /\ origin' = [origin EXCEPT !["a"] = Report(2, 0, 0)]
    /\ view' = [view EXCEPT !["a"] = [report |-> Empty, live |-> FALSE]]
    /\ watermark' = [watermark EXCEPT !["a"] = 0]
    /\ pending' = [pending EXCEPT !["a"] = Empty]
    /\ UNCHANGED <<reachable, sent, retired, timely, advanced>>

\* Preserve one possible late completion from b, whose generation did not
\* change. The active lane gets independent slots and a fresh send cursor.
OpenLane ==
    /\ ~timely /\ lane # "fresh"
    /\ lane' = "fresh"
    /\ retired' = IF pending["b"] = Empty THEN NoRetired
                  ELSE [lane |-> "initial", report |-> pending["b"]]
    /\ pending' = [p \in Routers |-> Empty]
    /\ sent' = [p \in Routers |-> FALSE]
    /\ UNCHANGED <<origin, view, reachable, timely, watermark, advanced>>

RefuseRetired ==
    /\ retired.report # Empty /\ retired.lane # lane
    /\ LET freshFirst == view["a"].live /\ view["a"].report.rev > retired.report.rev
       IN retired' = [lane |-> IF freshFirst THEN "refused-after-renewal" ELSE "refused",
                      report |-> Empty]
    /\ UNCHANGED <<origin, view, reachable, lane, sent, pending, timely,
                   watermark, advanced>>

\* The finite liveness suffix is a bounded renewal round: the network heals,
\* no further reboot or rollover occurs, and service beats report deadlines.
StartTimelyRound ==
    /\ ~timely /\ lane # "closed"
    /\ timely' = TRUE
    /\ reachable' = Routers
    /\ UNCHANGED <<origin, view, lane, sent, pending, retired, watermark, advanced>>

Next ==
    \/ \E up \in DeliveryModes : SetDelivery(up)
    \/ \E r \in Routers : Publish(r) \/ Flush(r) \/ Serve(r) \/ Expire(r) \/ ExpireQueued(r)
    \/ Reboot \/ OpenLane \/ RefuseRetired \/ StartTimelyRound

Spec == Init /\ [][Next]_vars
FairSpec == Spec /\ \A r \in Routers : WF_vars(Publish(r)) /\ WF_vars(Flush(r)) /\ WF_vars(Serve(r))

ReportType == [gen : 0..2, rev : 0..LastRevision, peerGen : 0..2]
TypeOK ==
    /\ origin \in [Routers -> ReportType]
    /\ view \in [Routers -> [report : ReportType, live : BOOLEAN]]
    /\ reachable \in DeliveryModes
    /\ lane \in {"initial", "closed", "fresh"}
    /\ pending \in [Routers -> ReportType]
    /\ sent \in [Routers -> BOOLEAN]
    /\ timely \in BOOLEAN
    /\ retired \in [lane : {"none", "initial", "refused", "refused-after-renewal"}, report : ReportType]
    /\ watermark \in [Routers -> 0..(2 * (LastRevision + 1) + LastRevision)]
    /\ advanced \in BOOLEAN

MonotoneEnrollment ==
    /\ advanced
    /\ \A r \in Routers : watermark[r] = Rank(view[r].report)

\* Each observer projects a graph from its own report and its own live remote
\* record, not the remote router's current state or the delivery switch.
ReportsAt(r) ==
    (IF origin[r].rev > 0 THEN {<<r, origin[r]>>} ELSE {})
    \union (IF view[r].live THEN {<<Peer(r), view[r].report>>} ELSE {})

ClaimsAt(r) ==
    {<< <<item[1], item[2].gen>>, <<Peer(item[1]), item[2].peerGen>> >>
        : item \in {p \in ReportsAt(r) : p[2].peerGen > 0}}

EdgesAt(r) == {e \in ClaimsAt(r) : <<e[2], e[1]>> \in ClaimsAt(r)}

BilateralEdgeAdmission ==
    \A r \in Routers :
        LET local == origin[r]
            remote == view[r].report
            here == <<r, local.gen>>
            there == <<Peer(r), remote.gen>>
        IN EdgesAt(r) =
            IF local.rev > 0 /\ view[r].live /\ local.peerGen = remote.gen /\ remote.peerGen = local.gen
            THEN {<<here, there>>, <<there, here>>}
            ELSE {}

BothCurrent ==
    \A r \in Routers :
        /\ origin[r].rev = LastRevision
        /\ view[r].live /\ view[r].report = origin[Peer(r)]
        /\ EdgesAt(r) # {}

ConditionalConvergence == timely ~> []BothCurrent
NoRecoveredLaneWitness ==
    ~(origin["a"].gen = 2 /\ BothCurrent /\ retired.lane = "refused-after-renewal")
=============================================================================
