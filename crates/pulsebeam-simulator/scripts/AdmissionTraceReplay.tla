----------------------- MODULE AdmissionTraceReplay -----------------------
EXTENDS AdmissionReplacement, Naturals, Sequences

CONSTANT Trace
VARIABLE cursor

ReplayInit == Init /\ cursor = 1

Apply(event) ==
    CASE event[1] = "peer-view" -> PeerView(event[2], event[3])
      [] event[1] = "offer" -> Offer(event[2], event[3])
      [] event[1] = "reserve" -> Reserve
      [] event[1] = "revoke-proof" -> RevokeProof
      [] event[1] = "request-cutoff" -> RequestPhysicalCutoff(event[2])
      [] event[1] = "observe-cutoff" -> ObservePhysicalCutoff(event[2])
      [] event[1] = "abort" -> Abort
      [] event[1] = "commit" -> Commit
      [] OTHER -> FALSE

ReplayNext ==
    IF cursor <= Len(Trace)
      THEN /\ Apply(Trace[cursor])
           /\ cursor' = cursor + 1
      ELSE FALSE

ReplaySpec == ReplayInit /\ [][ReplayNext]_<<vars, cursor>>
ReplayIncomplete == cursor <= Len(Trace)
=============================================================================
