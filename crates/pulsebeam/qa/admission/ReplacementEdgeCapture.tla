---------------------- MODULE ReplacementEdgeCapture ----------------------
EXTENDS AdmissionReplacement

CONSTANTS peerA, peerB, socketPart, endpointPart

CaptureEnabled == TRUE

StampValue(t) == IF t = None THEN None ELSE <<t.attempt, t.predecessor, t.generation>>
RetirementValue(r) == IF r = None THEN None ELSE <<StampValue(r.stamp), r.observed>>

EdgeState ==
    <<current, live, attempt,
      IF pending = None THEN None ELSE <<pending.candidate, pending.predecessor,
                                          <<pending.pin[peerA], pending.pin[peerB]>>>>,
      reserved, authorityCurrent, fresh, <<revisions[peerA], revisions[peerB]>>, generation,
      IF batch = EmptyBatch THEN None ELSE
          <<StampValue(batch.stamp), batch.requested,
            <<StampValue(batch.observed[socketPart]), StampValue(batch.observed[endpointPart])>>,
            batch.failed, batch.retired>>,
      {<<i[1], StampValue(i[2])>> : i \in issued}, RetirementValue(retirement),
      installedFrom, RetirementValue(installedRetirement), witnessed>>

EdgeLabel(label) == IF label[1] = "ObserveCutoff"
                   THEN <<label[1], label[2], StampValue(label[3]), label[4]>> ELSE label

CaptureInit == Init /\ PrintT(<<"init", EdgeState>>)
CaptureSpec == CaptureInit /\ [][Next]_vars
=============================================================================
