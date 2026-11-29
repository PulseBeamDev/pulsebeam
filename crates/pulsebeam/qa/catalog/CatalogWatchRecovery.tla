-------------------------- MODULE CatalogWatchRecovery --------------------------
EXTENDS Naturals, Sequences, FiniteSets

CONSTANT RequeryEnabled
VARIABLES generation, availability, revision, wake, request, first, live, lastAction

vars == <<generation, availability, revision, wake, request, first, live, lastAction>>
ExpectedOwners == {"local", "remote"}
Generations == 1..4
Revisions == 1..2
NoPage == <<>>
Losses == {"lost", "coalesced"}

\* A page carries generation, cut revision, position, owner evidence and rows.
\* An owner can be accounted for by a fresh finalized empty observation.
Page(g, r, i, owners) ==
    <<g, r, i, owners, IF r = 2 /\ i = 2 /\ "remote" \in owners THEN {"publisher"} ELSE {}>>
Pair(g, r, owners) == <<Page(g, r, 1, owners), Page(g, r, 2, owners)>>

Covered == availability = "covered"
PublisherCovered == Covered /\ revision = 2
Visible == IF live = <<>> THEN FALSE ELSE "publisher" \in live[2][5]

\* Commit a replacement at the client boundary, not on a wake or on page one.
Install(pages) ==
    LET a == pages[1]
        b == pages[2]
    IN IF /\ Covered
          /\ a[1] = generation /\ b[1] = a[1]
          /\ b[2] = a[2]
          /\ a[3] = 1 /\ b[3] = 2
          /\ a[4] = ExpectedOwners /\ b[4] = a[4]
          /\ IF live = <<>> THEN TRUE ELSE a[2] >= live[1][2]
       THEN pages ELSE live

Label(name) == lastAction' = name

Init ==
    /\ generation = 1 /\ availability = "covered"
    /\ revision = 1 /\ wake = "unraised"
    /\ request = "initial" /\ first = NoPage /\ live = <<>>
    /\ lastAction = "init"

InitialFirst ==
    /\ request = "initial" /\ first = NoPage
    /\ first' = Page(generation, revision, 1, ExpectedOwners)
    /\ Label("initial_page_1")
    /\ UNCHANGED <<generation, availability, revision, wake, request, live>>

PublishFirst ==
    /\ request = "initial" /\ first # NoPage /\ revision = 1
    /\ revision' = 2 /\ wake' = "pending"
    /\ Label("publish_first")
    /\ UNCHANGED <<generation, availability, request, first, live>>

LoseWake ==
    /\ wake = "pending"
    /\ wake' = "lost"
    /\ Label("lose_wake")
    /\ UNCHANGED <<generation, availability, revision, request, first, live>>

CoalesceWake ==
    /\ wake = "pending" /\ request = "initial"
    /\ wake' = "coalesced"
    /\ Label("coalesce_wake")
    /\ UNCHANGED <<generation, availability, revision, request, first, live>>

InitialSecond ==
    /\ request = "initial" /\ revision = 2
    /\ live' = Install(<<first, Page(generation, 1, 2, ExpectedOwners)>>)
    /\ request' = "none" /\ first' = NoPage
    /\ Label("initial_page_2")
    /\ UNCHANGED <<generation, availability, revision, wake>>

\* Candidate arrivals can be observed without completing the pending read.
Offer(pages) ==
    /\ live' = Install(pages)
    /\ UNCHANGED <<generation, availability, revision, wake, request, first>>

MixedPages ==
    /\ request = "initial" /\ revision = 2
    /\ Offer(<<first, Page(generation, 2, 2, ExpectedOwners)>>)
    /\ Label("offer_mixed_revision")

PartialCut ==
    /\ revision = 2
    /\ Offer(Pair(generation, revision, {"local"}))
    /\ Label("offer_partial_cut")

StaleGeneration ==
    /\ generation > 1
    /\ Offer(Pair(generation - 1, revision, ExpectedOwners))
    /\ Label("offer_stale_generation")

StaleRevision ==
    /\ generation = 1 /\ Visible
    /\ Offer(Pair(generation, 1, ExpectedOwners))
    /\ Label("offer_stale_revision")

DeliverWake ==
    /\ wake = "pending" /\ request # "initial"
    /\ wake' = "handled"
    /\ request' = IF request = "none" THEN "wake" ELSE request
    /\ Label("deliver_wake")
    /\ UNCHANGED <<generation, availability, revision, first, live>>

PeriodicRequery ==
    /\ RequeryEnabled /\ Covered /\ request = "none"
    /\ request' = "periodic"
    /\ Label("periodic_requery")
    /\ UNCHANGED <<generation, availability, revision, wake, first, live>>

Querying == request \in {"wake", "periodic", "reopen"}

QueryFirst ==
    /\ Covered /\ Querying /\ first = NoPage
    /\ first' = Page(generation, revision, 1, ExpectedOwners)
    /\ Label("query_page_1")
    /\ UNCHANGED <<generation, availability, revision, wake, request, live>>

QuerySecond ==
    /\ Covered /\ Querying /\ first # NoPage
    /\ live' = Install(<<first, Page(generation, revision, 2, ExpectedOwners)>>)
    /\ request' = "none" /\ first' = NoPage
    /\ Label("query_page_2")
    /\ UNCHANGED <<generation, availability, revision, wake>>

Invalidate(nextAvailability, nextRequest) ==
    /\ request # "initial" /\ generation < Cardinality(Generations)
    /\ generation' = generation + 1 /\ availability' = nextAvailability
    /\ request' = nextRequest /\ first' = NoPage /\ live' = <<>>
    /\ wake' = "invalidated"
    /\ UNCHANGED revision

Overflow ==
    /\ Covered /\ Invalidate("covered", "reopen")
    /\ Label("overflow")

Disconnect ==
    /\ availability # "disconnected" /\ Invalidate("disconnected", "none")
    /\ Label("disconnect")

LoseCoverage ==
    /\ Covered /\ Invalidate("uncovered", "none")
    /\ Label("lose_coverage")

Revoke ==
    /\ Covered /\ Invalidate("revoked", "none")
    /\ Label("revoke")

ResumeCovered ==
    /\ availability' = "covered" /\ request' = "reopen"
    /\ UNCHANGED <<generation, revision, wake, first, live>>

Reconnect ==
    /\ availability = "disconnected" /\ ResumeCovered
    /\ Label("reconnect")

RestoreCoverage ==
    /\ availability \in {"uncovered", "revoked"} /\ ResumeCovered
    /\ Label("restore_coverage")

Next ==
    \/ InitialFirst \/ PublishFirst \/ LoseWake \/ CoalesceWake \/ InitialSecond
    \/ MixedPages \/ PartialCut \/ StaleGeneration \/ StaleRevision
    \/ DeliverWake \/ PeriodicRequery \/ QueryFirst \/ QuerySecond
    \/ Overflow \/ Disconnect \/ LoseCoverage \/ Revoke \/ Reconnect \/ RestoreCoverage

Spec == Init /\ [][Next]_vars
FairSpec ==
    /\ Spec
    /\ WF_vars(InitialSecond)
    /\ WF_vars(DeliverWake)
    /\ WF_vars(PeriodicRequery)
    /\ WF_vars(QueryFirst) /\ WF_vars(QuerySecond)

TypeOK ==
    LET pages == {Page(g, r, i, owners) :
                      g \in Generations, r \in Revisions, i \in 1..2, owners \in SUBSET ExpectedOwners}
    IN /\ generation \in Generations /\ revision \in Revisions
       /\ availability \in {"covered", "uncovered", "revoked", "disconnected"}
       /\ wake \in {"unraised", "pending", "handled", "invalidated"} \cup Losses
       /\ request \in {"initial", "none", "wake", "periodic", "reopen"}
       /\ first \in pages \cup {NoPage}
       /\ live \in {<<>>} \cup (pages \X pages)
       /\ lastAction \in STRING

CoherentCompleteLive ==
    live # <<>> => \E r \in Revisions: live = Pair(generation, r, ExpectedOwners)

LiveHasCurrentPermission == live # <<>> => Covered

StaleRevisionCannotReplace == lastAction = "offer_stale_revision" => Visible

EventualVisibility == (<>[]PublisherCovered) => <>[]Visible

\* A model-specific positive witness of the same lost-notification premise.
NoMissedWakeRecovery ==
    ~(generation = 1 /\ wake \in Losses /\ lastAction = "query_page_2" /\ Visible)

================================================================================
