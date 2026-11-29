------------------------ MODULE DeclarationAssociation ------------------------
EXTENDS Naturals, Sequences

CONSTANTS RefreshSeconds, FreshSeconds, DropFinalFairness
VARIABLES phase, now, requestQ, responseQ, requester, publisher, local, filled, recovered
vars == <<phase, now, requestQ, responseQ, requester, publisher, local, filled, recovered>>

(* The exact-room CurrentFuture wire projection. One tracked interest is enough
   to exercise the two directions; id 2 represents independent scoped traffic.
   Bound the horizon, refresh attempts and revisions, not the service order. *)
LaneSlots == 2
MaxSends == 2
MaxRev == 3
(* Deadlines beyond the finite clock horizon are indistinguishable here. *)
Deadline(seconds) == IF now + seconds <= FreshSeconds THEN now + seconds ELSE FreshSeconds + 1
Live == phase \in {"first", "again"}
Req0 == [sends |-> 0, live |-> FALSE, refresh |-> 0, replace |-> 0,
         rev |-> 0, present |-> FALSE, until |-> 0, origin |-> "none"]
Pub0 == [seen |-> FALSE, expires |-> 0, finalNeeded |-> FALSE, rev |-> 0, present |-> FALSE]
Reset == /\ now' = 0 /\ requestQ' = <<>> /\ responseQ' = <<>>
         /\ requester' = Req0 /\ publisher' = Pub0
         /\ filled' = FALSE /\ recovered' = FALSE
Init == /\ phase = "down" /\ now = 0 /\ requestQ = <<>> /\ responseQ = <<>>
        /\ requester = Req0 /\ publisher = Pub0 /\ local = FALSE
        /\ filled = FALSE /\ recovered = FALSE
Open == /\ phase = "down" /\ phase' = "first"
        /\ Reset /\ UNCHANGED local
Disconnect == /\ phase = "first" /\ requester.live /\ requester.rev = 0
              /\ \E i \in 1..Len(responseQ): responseQ[i].op = "final"
              /\ phase' = "gap" /\ Reset /\ UNCHANGED local
Reconnect == /\ phase = "gap" /\ phase' = "again"
             /\ Reset /\ UNCHANGED local

Request(op, id) == [op |-> op, id |-> id, association |-> phase]
Answer(op, base, rev, present) ==
    [op |-> op, id |-> 1, base |-> base, rev |-> rev, present |-> present,
     association |-> phase]
SendInterest ==
    /\ Live /\ Len(requestQ) < LaneSlots /\ requester.sends < MaxSends
    /\ requester.sends = 0 \/ (requester.live /\ now < requester.replace /\ now >= requester.refresh)
    /\ requestQ' = Append(requestQ, Request("interest", 1))
    /\ requester' = [requester EXCEPT !.sends = @ + 1, !.live = TRUE,
                       !.refresh = Deadline(RefreshSeconds),
                       !.replace = IF requester.sends = 0 THEN Deadline(FreshSeconds) ELSE @]
    /\ UNCHANGED <<phase, now, responseQ, publisher, local, filled, recovered>>
SendWithdraw ==
    /\ Live /\ requester.live /\ Len(requestQ) < LaneSlots
    /\ requestQ' = Append(requestQ, Request("withdraw", 1))
    /\ requester' = [Req0 EXCEPT !.sends = requester.sends]
    /\ UNCHANGED <<phase, now, responseQ, publisher, local, filled, recovered>>
SendOtherWithdraw ==
    /\ Live /\ requestQ = <<>>
    /\ requestQ' = Append(requestQ, Request("withdraw", 2))
    /\ UNCHANGED <<phase, now, responseQ, requester, publisher, local, filled, recovered>>
WithdrawFor(p, id) == IF id = 1 THEN [Pub0 EXCEPT !.seen = p.seen] ELSE p
ReceiveRequest ==
    /\ Live /\ requestQ # <<>>
    /\ LET m == Head(requestQ)
       IN publisher' = CASE m.op = "withdraw" -> WithdrawFor(publisher, m.id)
                         [] publisher.expires # 0 \/ ~publisher.seen ->
                              [publisher EXCEPT !.seen = TRUE, !.expires = Deadline(FreshSeconds),
                                                !.finalNeeded = TRUE]
                         [] OTHER -> publisher
    /\ requestQ' = Tail(requestQ)
    /\ UNCHANGED <<phase, now, responseQ, requester, local, filled, recovered>>
ExpirePublication ==
    /\ Live /\ publisher.expires # 0 /\ now >= publisher.expires
    /\ publisher' = WithdrawFor(publisher, 1)
    /\ UNCHANGED <<phase, now, requestQ, responseQ, requester, local, filled, recovered>>

(* One episode of unrelated control traffic occupying the response lane. *)
Fill ==
    /\ Live /\ ~filled /\ responseQ = <<>> /\ publisher.rev = 0
    /\ filled' = TRUE
    /\ responseQ' = <<Answer("other", 0, 0, FALSE), Answer("other", 0, 0, FALSE)>>
    /\ UNCHANGED <<phase, now, requestQ, requester, publisher, local, recovered>>
CanAnswer == Live /\ now < publisher.expires /\ publisher.rev < MaxRev
AnswerStep(op) ==
    /\ responseQ' = Append(responseQ, Answer(op, publisher.rev, publisher.rev + 1, local))
    /\ publisher' = [publisher EXCEPT !.rev = @ + 1, !.present = local, !.finalNeeded = FALSE]
    /\ UNCHANGED <<phase, now, requestQ, requester, local, filled, recovered>>
SendFinal == /\ CanAnswer /\ publisher.finalNeeded /\ Len(responseQ) < LaneSlots
             /\ AnswerStep("final")
SendDelta == /\ CanAnswer /\ ~publisher.finalNeeded /\ publisher.rev > 0
             /\ publisher.present # local /\ Len(responseQ) < LaneSlots /\ AnswerStep("delta")
Visible == requester.live /\ requester.rev > 0 /\ now < requester.until
AcceptFinal(m) == requester.live /\ m.op = "final" /\ m.rev > requester.rev
AcceptDelta(m) == /\ Visible /\ m.op = "delta"
                  /\ m.base = requester.rev /\ m.rev = requester.rev + 1
ReceiveAnswer ==
    /\ Live /\ responseQ # <<>>
    /\ LET m == Head(responseQ)
           final == AcceptFinal(m)
       IN /\ requester' = IF final \/ AcceptDelta(m)
                          THEN [requester EXCEPT !.rev = m.rev, !.present = m.present,
                                   !.until = Deadline(FreshSeconds), !.replace = Deadline(FreshSeconds),
                                   !.origin = IF final THEN m.association ELSE @]
                          ELSE requester
          /\ recovered' = (recovered \/ (phase = "again" /\ final))
    /\ responseQ' = Tail(responseQ)
    /\ UNCHANGED <<phase, now, requestQ, publisher, local, filled>>
Tick == /\ Live /\ now < FreshSeconds /\ now' = now + 1
        /\ UNCHANGED <<phase, requestQ, responseQ, requester, publisher, local, filled, recovered>>
Toggle == /\ Live /\ local' = ~local
          /\ UNCHANGED <<phase, now, requestQ, responseQ, requester, publisher, filled, recovered>>

Next == Open \/ Disconnect \/ Reconnect \/ SendInterest \/ SendWithdraw \/ SendOtherWithdraw
        \/ ReceiveRequest \/ ExpirePublication \/ Fill \/ SendFinal \/ SendDelta \/ ReceiveAnswer
        \/ Tick \/ Toggle
Spec == Init /\ [][Next]_vars
FairSpec == Spec /\ WF_vars(SendInterest) /\ WF_vars(ReceiveRequest)
                 /\ (DropFinalFairness \/ WF_vars(SendFinal)) /\ WF_vars(ReceiveAnswer)

TypeOK == /\ phase \in {"down", "first", "gap", "again"}
          /\ now \in 0..FreshSeconds
          /\ Len(requestQ) <= LaneSlots /\ Len(responseQ) <= LaneSlots
          /\ requester.sends \in 0..MaxSends /\ requester.rev \in 0..MaxRev
          /\ publisher.rev \in 0..MaxRev
AssociationAgreement ==
    /\ IF Live THEN /\ \A i \in 1..Len(requestQ): requestQ[i].association = phase
                    /\ \A i \in 1..Len(responseQ): responseQ[i].association = phase
               ELSE /\ requestQ = <<>> /\ responseQ = <<>>
                    /\ requester = Req0 /\ publisher = Pub0
    /\ requester.rev > 0 => requester.live /\ requester.origin = phase /\ Live
    /\ Visible => requester.origin = phase /\ now < requester.replace
    /\ recovered => phase = "again"
FifoOrder == \A i, j \in 1..Len(responseQ):
    i < j /\ responseQ[i].rev > 0 /\ responseQ[j].rev > 0 => responseQ[i].rev < responseQ[j].rev
ScopedWithdraw == WithdrawFor(publisher, 2) = publisher /\ WithdrawFor(publisher, 1).expires = 0

(* Progress is conditional on a continuing service window: authenticated lane,
   still wanted, no expiry in that window. It does not assert an eventual link
   after arbitrary failures or a final before an elapsed real-time deadline. *)
Window == phase = "again" /\ now < FreshSeconds /\ (requester.sends = 0 \/ requester.live)
Recovery == (Window /\ ~recovered) ~> (recovered \/ ~Window)

NoBlockedFinal == ~(CanAnswer /\ publisher.finalNeeded /\ Len(responseQ) = LaneSlots)
NoFinalThenDelta == ~(Len(responseQ) = 2 /\ responseQ[1].op = "final" /\ responseQ[2].op = "delta")
NoRecovered == ~recovered
NoRefresh == ~(requester.sends = 2 /\ now = RefreshSeconds /\ publisher.finalNeeded /\ requester.rev > 0)
NoExpiry == ~(requester.rev > 0 /\ now = requester.until /\ ~Visible)
=============================================================================
