---------------------- MODULE AdmissionReplacement ----------------------
EXTENDS FiniteSets, Naturals, TLC

CONSTANTS Peers, CutoffParts, Candidates, Incumbent, None,
          MaxAttempts, MaxRevision, MaxGeneration, TrackWitnesses,
          AllowPriorGeneration, AllowPrematureCommit
ASSUME /\ Peers # {} /\ CutoffParts # {} /\ Candidates # {}
       /\ Incumbent \notin Candidates /\ None \notin Candidates \cup {Incumbent}
       /\ MaxAttempts \in Nat /\ MaxRevision \in Nat /\ MaxGeneration \in Nat
       /\ TrackWitnesses \in BOOLEAN
       /\ AllowPriorGeneration \in BOOLEAN /\ AllowPrematureCommit \in BOOLEAN

VARIABLES current, live, attempt, pending, reserved, authorityCurrent,
          fresh, revisions, generation, batch, issued, retirement, installedFrom, installedRetirement, witnessed

vars == <<current, live, attempt, pending, reserved, authorityCurrent,
          fresh, revisions, generation, batch, issued, retirement, installedFrom, installedRetirement, witnessed>>
\* A completed cutoff survives Abort; Commit consumes and records its exact stamp.
cutoffEvidence == <<retirement, installedFrom, installedRetirement>>
Owners == Candidates \cup {Incumbent}
Revisions == [Peers -> 0..MaxRevision]
Reservations == Candidates \X (1..MaxAttempts)
Attempts == [candidate: Candidates, predecessor: Owners, pin: Revisions]
Stamps == [attempt: 1..MaxAttempts, predecessor: Owners, generation: 1..MaxGeneration]
Retirements == [stamp: Stamps, observed: SUBSET CutoffParts]
FullWitness == {"stale refusal", "unauthorized refusal", "stale release", "complete replacement"}
Witnesses == FullWitness \cup {"abort after retirement"}
Seen(events) == IF TrackWitnesses THEN witnessed \cup events ELSE witnessed

EmptyBatch == [stamp |-> None, requested |-> {}, observed |-> [s \in CutoffParts |-> None],
               failed |-> {}, retired |-> FALSE]

Init == /\ current = Incumbent
        /\ live = {Incumbent}
        /\ attempt = 0
        /\ pending = None
        /\ reserved = None
        /\ authorityCurrent = FALSE
        /\ fresh = Peers
        /\ revisions = [p \in Peers |-> 0]
        /\ generation = 0
        /\ batch = EmptyBatch
        /\ issued = {}
        /\ retirement = None /\ installedFrom = None /\ installedRetirement = None
        /\ witnessed = {}

TypeOK == /\ current \in Owners /\ live \subseteq Owners
          /\ attempt \in 0..MaxAttempts /\ pending \in Attempts \cup {None}
          /\ reserved \in Reservations \cup {None} /\ authorityCurrent \in BOOLEAN
          /\ fresh \subseteq Peers /\ revisions \in Revisions
          /\ generation \in 0..MaxGeneration
          /\ batch.stamp \in Stamps \cup {None}
          /\ batch.requested \subseteq CutoffParts /\ batch.failed \subseteq batch.requested
          /\ batch.observed \in [CutoffParts -> Stamps \cup {None}]
          /\ batch.retired \in BOOLEAN
          /\ \A request \in issued : request \in CutoffParts \X Stamps
          /\ retirement \in Retirements \cup {None}
          /\ installedFrom \in Reservations \cup {None}
          /\ installedRetirement \in Retirements \cup {None}
          /\ witnessed \subseteq Witnesses

PeerView(peer, isFresh, revision) ==
    /\ revision >= revisions[peer]
    /\ revisions' = [revisions EXCEPT ![peer] = revision]
    /\ fresh' = IF isFresh THEN fresh \cup {peer} ELSE fresh \ {peer}
    /\ UNCHANGED <<current, live, attempt, pending, reserved, authorityCurrent,
                   generation, batch, issued, cutoffEvidence, witnessed>>

Offer(candidate, authorized) ==
    /\ pending = None
    /\ candidate # current
    /\ IF authorized /\ fresh = Peers
          THEN /\ attempt < MaxAttempts
               /\ attempt' = attempt + 1
               /\ pending' = [candidate |-> candidate, predecessor |-> current, pin |-> revisions]
               /\ authorityCurrent' = TRUE
               /\ UNCHANGED witnessed
          ELSE /\ witnessed' = Seen({IF authorized THEN "stale refusal" ELSE "unauthorized refusal"})
               /\ UNCHANGED <<attempt, pending, authorityCurrent>>
    /\ UNCHANGED <<current, live, reserved, fresh, revisions, generation, batch, issued, cutoffEvidence>>

Revalidated == IF pending = None THEN FALSE
               ELSE authorityCurrent /\ fresh = Peers /\ revisions = pending.pin /\ current = pending.predecessor

Reserve == /\ Revalidated
           /\ reserved = None
           /\ reserved' = <<pending.candidate, attempt>>
           /\ UNCHANGED <<current, live, attempt, pending, authorityCurrent, fresh, revisions,
                          generation, batch, issued, cutoffEvidence, witnessed>>

RevokeAuthority == /\ pending # None
               /\ authorityCurrent
               /\ authorityCurrent' = FALSE
               /\ UNCHANGED <<current, live, attempt, pending, reserved, fresh, revisions,
                              generation, batch, issued, cutoffEvidence, witnessed>>

CutoffStamp(attemptId, predecessor, cutoffGeneration) ==
    [attempt |-> attemptId, predecessor |-> predecessor, generation |-> cutoffGeneration]
NextCutoffGeneration == IF batch = EmptyBatch THEN generation + 1 ELSE generation

RequestPhysicalCutoff(part, cutoffGeneration) ==
    /\ pending # None /\ reserved # None /\ ~batch.retired
    /\ IF batch = EmptyBatch THEN Revalidated ELSE TRUE
    /\ part \notin batch.requested
    /\ cutoffGeneration = NextCutoffGeneration /\ cutoffGeneration <= MaxGeneration
    /\ generation' = cutoffGeneration
    /\ LET stamp == CutoffStamp(attempt, pending.predecessor, cutoffGeneration)
       IN /\ batch' = [batch EXCEPT !.stamp = stamp, !.requested = @ \cup {part}]
          /\ issued' = issued \cup {<<part, stamp>>}
    /\ UNCHANGED <<current, live, attempt, pending, reserved, authorityCurrent,
                   fresh, revisions, cutoffEvidence, witnessed>>

OpenRequest(part) == /\ part \in batch.requested \ batch.failed
                      /\ batch.observed[part] = None /\ ~batch.retired

ObservePhysicalCutoff(part, stamp, accepted) ==
    /\ <<part, stamp>> \in issued
    /\ IF OpenRequest(part) /\ (stamp = batch.stamp \/
              (AllowPriorGeneration /\ accepted /\ stamp.attempt < attempt /\ stamp.generation < generation))
          THEN /\ batch' = IF accepted THEN [batch EXCEPT !.observed[part] = stamp]
                          ELSE [batch EXCEPT !.failed = @ \cup {part}]
               /\ UNCHANGED <<current, live, attempt, pending, reserved, authorityCurrent,
                              fresh, revisions, generation, issued, cutoffEvidence, witnessed>>
          ELSE UNCHANGED vars

RetirementReported == \A s \in CutoffParts : batch.observed[s] # None \/ s \in batch.failed
RetryCutoff == /\ pending # None /\ ~batch.retired /\ batch.failed # {} /\ RetirementReported
               /\ batch' = EmptyBatch
               /\ UNCHANGED <<current, live, attempt, pending, reserved, authorityCurrent,
                              fresh, revisions, generation, issued, cutoffEvidence, witnessed>>

RetirePredecessor == /\ pending # None /\ ~batch.retired /\ batch.failed = {} /\ RetirementReported
                     /\ live' = live \ {pending.predecessor}
                     /\ batch' = [batch EXCEPT !.retired = TRUE]
                     /\ retirement' = [stamp |-> batch.stamp,
                                        observed |-> {s \in CutoffParts : batch.observed[s] # None}]
                     /\ UNCHANGED <<current, attempt, pending, reserved, authorityCurrent,
                                    fresh, revisions, generation, issued, installedFrom,
                                     installedRetirement, witnessed>>

ClearCandidate == /\ pending' = None /\ reserved' = None /\ authorityCurrent' = FALSE
                  /\ batch' = EmptyBatch

Abort == /\ pending # None /\ ~Revalidated
         /\ ClearCandidate
         /\ witnessed' = Seen((IF reserved # None /\ (fresh # Peers \/ revisions # pending.pin)
                               THEN {"stale release"} ELSE {})
                              \cup (IF batch.retired /\ live = {} THEN {"abort after retirement"} ELSE {}))
         /\ UNCHANGED <<current, live, attempt, fresh, revisions, generation, issued, cutoffEvidence>>

Commit == /\ Revalidated /\ reserved = <<pending.candidate, attempt>>
          /\ (AllowPrematureCommit \/ retirement # None)
          /\ current' = pending.candidate
          /\ retirement' = None
          /\ installedFrom' = reserved
          /\ installedRetirement' = retirement
          /\ live' = live \cup {pending.candidate}
          /\ ClearCandidate
          /\ witnessed' = Seen({"complete replacement"})
          /\ UNCHANGED <<attempt, fresh, revisions, generation, issued>>

\* The export config overrides the capture switch and value encodings.
\* MarkEdge is always true and runs after the selected action binds every variable.
CaptureEdges == FALSE
CapturedState == vars
CapturedLabel(label) == label
MarkEdge(label) == IF CaptureEdges
                   THEN PrintT(<<"edge", CapturedState, CapturedLabel(label), CapturedState'>>)
                   ELSE TRUE

Next == \/ \E p \in Peers, f \in BOOLEAN, r \in 0..MaxRevision :
               PeerView(p, f, r) /\ MarkEdge(<<"PeerView", p, f, r>>)
        \/ \E c \in Candidates, v \in BOOLEAN : Offer(c, v) /\ MarkEdge(<<"Offer", c, v>>)
        \/ Reserve /\ MarkEdge(<<"Reserve">>)
        \/ RevokeAuthority /\ MarkEdge(<<"RevokeAuthority">>)
        \/ \E s \in CutoffParts : RequestPhysicalCutoff(s, NextCutoffGeneration)
                                  /\ MarkEdge(<<"RequestCutoff", s, NextCutoffGeneration>>)
        \/ \E request \in issued, accepted \in BOOLEAN :
               ObservePhysicalCutoff(request[1], request[2], accepted)
               /\ MarkEdge(<<"ObserveCutoff", request[1], request[2], accepted>>)
        \/ RetryCutoff /\ MarkEdge(<<"RetryCutoff">>)
        \/ RetirePredecessor /\ MarkEdge(<<"RetirePredecessor">>)
        \/ Abort /\ MarkEdge(<<"Abort">>)
        \/ Commit /\ MarkEdge(<<"Commit">>)

Spec == Init /\ [][Next]_vars
ExclusivePhysicalOwner == live \subseteq {current}
ReservationMatchesSelected ==
    IF reserved = None THEN TRUE ELSE pending # None /\ reserved = <<pending.candidate, attempt>>
CommittedWithReservation ==
    IF current = Incumbent THEN installedFrom = None ELSE installedFrom # None /\ installedFrom[1] = current
ObservedCutoffMatchesAttempt ==
    \A s \in CutoffParts : batch.observed[s] # None =>
        /\ s \in batch.requested /\ s \notin batch.failed
        /\ batch.observed[s] = batch.stamp
        /\ pending # None
        /\ batch.stamp = CutoffStamp(attempt, pending.predecessor, generation)
FullWitnessNotReached == ~ (FullWitness \subseteq witnessed)
AbortAfterRetirementNotReached == "abort after retirement" \notin witnessed
=============================================================================
