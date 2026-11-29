------------------------- MODULE AdmissionProgress --------------------------
EXTENDS AdmissionReplacement

CONSTANT DropCommitFairness
VARIABLE available

progressVars == <<vars, available>>
Resources == {"placement", "capacity", "matching responses"}

ProgressInit == Init /\ available = Resources

NamedPending == attempt = 1 /\ pending # None
Committed == attempt = 1 /\ current \in Candidates /\ installedFrom = <<current, 1>>
Refused == attempt = 1 /\ pending = None /\ reserved = None /\ batch = EmptyBatch /\ ~Committed
Quiescent == Committed \/ Refused

\* Reserve abstracts admitted create/materialization. ControllerActor's
\* advance_incarnation_cutoffs services the individual shard update writers;
\* drain_cutoffs_reporting consumes the resulting matching shard responses.
OwnerReserve == /\ {"placement", "capacity"} \subseteq available /\ Reserve
OwnerDispatch(shard) == RequestPhysicalCutoff(shard, NextCutoffGeneration)

\* Response fairness is for the matching open request on each shard. It is
\* not fairness of an arbitrary acknowledgement or of the whole Next action.
MatchingResponse(shard) == /\ "matching responses" \in available
                          /\ OpenRequest(shard)
                          /\ ObservePhysicalCutoff(shard, batch.stamp, TRUE)
InterruptedResponse(shard) == /\ "matching responses" \notin available
                             /\ OpenRequest(shard)
                             /\ ObservePhysicalCutoff(shard, batch.stamp, FALSE)

ChangeResources == /\ available' \in SUBSET Resources
                   /\ available' # available
                   /\ UNCHANGED vars

AdmissionService == \/ \E p \in Peers, f \in BOOLEAN, r \in 0..MaxRevision : PeerView(p, f, r)
                    \/ \E c \in Candidates : Offer(c, TRUE)
                    \/ OwnerReserve
                    \/ RevokeProof
                    \/ \E s \in CutoffShards : OwnerDispatch(s) \/ MatchingResponse(s) \/ InterruptedResponse(s)
                    \/ RetryCutoff
                    \/ RetirePredecessor
                    \/ Abort
                    \/ Commit

ProgressNext == IF Quiescent THEN UNCHANGED progressVars
                ELSE ChangeResources \/ (AdmissionService /\ UNCHANGED available)

\* The controller must keep servicing pending materializations and retirement,
\* and each shard must keep applying enabled cutoff work. No scheduler or
\* wall-clock bound follows from these assumptions.
ServiceFairness == /\ WF_progressVars(OwnerReserve /\ UNCHANGED available)
                   /\ \A s \in CutoffShards :
                         /\ WF_progressVars(OwnerDispatch(s) /\ UNCHANGED available)
                         /\ WF_progressVars(MatchingResponse(s) /\ UNCHANGED available)
                   /\ WF_progressVars(RetryCutoff /\ UNCHANGED available)
                   /\ WF_progressVars(RetirePredecessor /\ UNCHANGED available)
                   /\ WF_progressVars(Abort /\ UNCHANGED available)
                   /\ (DropCommitFairness \/ WF_progressVars(Commit /\ UNCHANGED available))

FairSpec == ProgressInit /\ [][ProgressNext]_progressVars /\ ServiceFairness

\* Sustained capacity includes enough cutoff-generation credit to finish the
\* current clean batch or to retry after a fully answered failed one.
CutoffCredit == generation < MaxGeneration \/ batch.retired \/ (batch # EmptyBatch /\ batch.failed = {})
Ready == NamedPending /\ Revalidated /\ available = Resources /\ CutoffCredit
StableUntilSettled == NamedPending => Ready

\* From a reached eligible suffix, no more invalidation, capacity loss or
\* interference. This does not require the environment to become stable.
EligibleCommits == []((Ready /\ []StableUntilSettled) => <>Committed)
IrreversiblyInvalid == NamedPending /\ (~proofCurrent \/ \E p \in Peers : revisions[p] > pending.pin[p])
InvalidReleases == IrreversiblyInvalid ~> Refused
ProgressAndRelease == EligibleCommits /\ InvalidReleases

NoEligibleCommitWitness == ~(Ready /\ ENABLED Commit)
NoInvalidReservedWitness == ~(IrreversiblyInvalid /\ reserved # None)
=============================================================================
