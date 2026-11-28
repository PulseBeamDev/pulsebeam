---------------------- MODULE AdmissionReplacement ----------------------
EXTENDS FiniteSets

CONSTANTS Peers, CutoffShards, Candidates, Incumbent, None, AllowPrematureCommit
ASSUME /\ Peers # {}
       /\ CutoffShards # {}
       /\ Peers \cap CutoffShards = {}
       /\ Candidates # {}
       /\ Incumbent \notin Candidates
       /\ None \notin Candidates \cup {Incumbent}
       /\ AllowPrematureCommit \in BOOLEAN

VARIABLES current, live, pending, reserved, proofCurrent,
          fresh, requested, cutoffs, installedFrom, witnessed

vars == <<current, live, pending, reserved, proofCurrent, fresh,
          requested, cutoffs, installedFrom, witnessed>>
Owners == Candidates \cup {Incumbent}
Witnesses == {"stale refusal", "invalid proof refusal", "stale release", "complete replacement"}

Init == /\ current = Incumbent
        /\ live = {Incumbent}
        /\ pending = None
        /\ reserved = None
        /\ proofCurrent = FALSE
        /\ fresh = Peers
        /\ requested = {}
        /\ cutoffs = {}
        /\ installedFrom = None
        /\ witnessed = {}

TypeOK == /\ current \in Owners
          /\ live \subseteq Owners
          /\ pending \in Candidates \cup {None}
          /\ reserved \in Candidates \cup {None}
          /\ proofCurrent \in BOOLEAN
          /\ fresh \subseteq Peers
          /\ requested \subseteq CutoffShards
          /\ cutoffs \subseteq requested
          /\ installedFrom \in Candidates \cup {None}
          /\ witnessed \subseteq Witnesses

PeerView(peer, isFresh) ==
    /\ fresh' = IF isFresh THEN fresh \cup {peer} ELSE fresh \ {peer}
    /\ UNCHANGED <<current, live, pending, reserved, proofCurrent,
                   requested, cutoffs, installedFrom, witnessed>>

Offer(candidate, proofValid) ==
    /\ pending = None
    /\ candidate # current
    /\ IF proofValid /\ fresh = Peers
          THEN /\ pending' = candidate
               /\ proofCurrent' = TRUE
               /\ UNCHANGED witnessed
          ELSE /\ witnessed' = witnessed \cup
                    {IF proofValid THEN "stale refusal" ELSE "invalid proof refusal"}
               /\ UNCHANGED <<pending, proofCurrent>>
    /\ UNCHANGED <<current, live, reserved, fresh, requested, cutoffs, installedFrom>>

Revalidated == pending # None /\ proofCurrent /\ fresh = Peers

Reserve == /\ Revalidated
           /\ reserved = None
           /\ reserved' = pending
           /\ UNCHANGED <<current, live, pending, proofCurrent, fresh,
                           requested, cutoffs, installedFrom, witnessed>>

RevokeProof == /\ pending # None
               /\ proofCurrent
               /\ proofCurrent' = FALSE
               /\ UNCHANGED <<current, live, pending, reserved, fresh,
                               requested, cutoffs, installedFrom, witnessed>>

RequestPhysicalCutoff(shard) ==
    /\ Revalidated
    /\ reserved = pending
    /\ shard \notin requested
    /\ requested' = requested \cup {shard}
    /\ UNCHANGED <<current, live, pending, reserved, proofCurrent,
                   fresh, cutoffs, installedFrom, witnessed>>

ObservePhysicalCutoff(shard) ==
    /\ shard \in requested \ cutoffs
    /\ cutoffs' = cutoffs \cup {shard}
    /\ live' = IF cutoffs' = CutoffShards THEN live \ {current} ELSE live
    /\ UNCHANGED <<current, pending, reserved, proofCurrent,
                   fresh, requested, installedFrom, witnessed>>

ClearCandidate == /\ pending' = None
                  /\ reserved' = None
                  /\ proofCurrent' = FALSE
                  /\ requested' = {}
                  /\ cutoffs' = {}

Abort == /\ pending # None
         /\ ~Revalidated
         /\ ClearCandidate
         /\ witnessed' = IF fresh # Peers /\ reserved # None
                           THEN witnessed \cup {"stale release"}
                           ELSE witnessed
         /\ UNCHANGED <<current, live, fresh, installedFrom>>

Commit == /\ Revalidated
          /\ reserved = pending
          /\ (AllowPrematureCommit \/ (cutoffs = CutoffShards /\ current \notin live))
          /\ current' = pending
          /\ installedFrom' = reserved
          /\ live' = live \cup {pending}
          /\ ClearCandidate
          /\ witnessed' = witnessed \cup {"complete replacement"}
          /\ UNCHANGED fresh

Next == \/ \E p \in Peers, f \in BOOLEAN : PeerView(p, f)
        \/ \E c \in Candidates, v \in BOOLEAN : Offer(c, v)
        \/ Reserve
        \/ RevokeProof
        \/ \E s \in CutoffShards : RequestPhysicalCutoff(s)
        \/ \E s \in CutoffShards : ObservePhysicalCutoff(s)
        \/ Abort
        \/ Commit

Spec == Init /\ [][Next]_vars
ExclusivePhysicalOwner == live \subseteq {current}
ReservationMatchesSelected == reserved = None \/ reserved = pending
CommittedWithReservation == current = Incumbent \/ installedFrom = current
FullWitnessNotReached == witnessed # Witnesses
=============================================================================
