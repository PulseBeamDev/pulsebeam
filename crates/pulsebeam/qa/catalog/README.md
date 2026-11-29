# Catalog watch recovery model

`CatalogWatchRecovery.tla` is a TLC model, not an implementation or a proof of
production refinement. Its cut starts at the scoped read in
[`Responders::at_cut`](../../src/control/controller/catalog/responders.rs).
A valid cut accounts for every expected owner, including an owner that returns
fresh finalized-empty evidence. The model represents that contract with two
owners and a set of accounted-for owners on each page. The rows and the scope
and revision on an individual page are assumed authentic; the client still
has to check that the pages belong together.

| Model boundary | Labels and projection |
| --- | --- |
| Server cut and page output (`control/native/session/catalog.rs`) | `initial_page_1` stages page 1 of empty revision 1. `publish_first` creates revision 2 between pages. `initial_page_2` finishes the original cut, not the latest server revision. `query_page_1` and `query_page_2` carry the fresh cut. |
| Application notification and retry | `lose_wake` drops the one pending notification; `coalesce_wake` absorbs it into the in-flight initial read. `deliver_wake` can request a fresh read. `periodic_requery` starts a read independently of the wake and is not a page or a commit. |
| Client assembly (`agents/pulsebeam-agent-core/src/catalog.rs`) | `offer_mixed_revision`, `offer_partial_cut`, `offer_stale_generation` and `offer_stale_revision` exercise the input to replacement. A rejected candidate leaves both the visible view and pending read unchanged. Only a coherent, complete, non-regressing current-generation pair replaces `Live`. |
| Scope invalidation and recovery | `overflow`, `disconnect`, `lose_coverage` and `revoke` clear both `Live` and staging and fence old pages with a new logical generation. `reconnect` and `restore_coverage` mean permission and complete coverage are available again and a fresh read can start. Overflow represents discard and reopen while still permitted. |

A generation stands for a logical watch lifetime in the current connection and
permission scope, not a wire counter. Revisions identify cuts within that scope.
`Live` may hold a complete older snapshot while a new one is being read. A
publisher becomes visible only when the full replacement contains its row.

Safety permits arbitrary stuttering. Recovery assumes no further add or
withdrawal, at most three post-bootstrap invalidations, and a stable suffix
with current permission and complete coverage. Initial cut completion, service
of a surviving wake, periodic requery and both fresh query pages are weakly
fair when continuously enabled. This does not assume the add notification is
delivered or that reconnect eventually succeeds. Faults are application events
or stale observations, not reordered transport bytes. The model claims no
retry-time bound, wire compatibility, or receive entitlement.

```bash
./bazel test --config=local //crates/pulsebeam:catalog_watch_recovery_model --nocache_test_results --test_output=errors
```

The Bazel test retains the TLC configurations, results and proof receipt.
`catalog_watch_recovery.json` is the refinement handoff: its alphabet contains
stable action IDs, `init` marks the initial state, and each other action names
the transition into its accompanying state. `first` is the optional staged page;
`live` is empty or the committed page pair. The positive trace reaches the
publisher row via periodic requery after a missed wake. The temporal control
changes only `RequeryEnabled`. Its zero-based `cycle_start` and `closure`
identify the recurring suffix, which must stay covered, idle and alive at the
original empty cut with the publisher still absent from the client view.

## Replay the recovered cut at the owners

```bash
./bazel test --config=local //crates/pulsebeam:catalog_watch_contract //agents/pulsebeam-agent-core:unit_tests --nocache_test_results --test_output=errors
```

The contract extracts the same qualified TLC witness and feeds its action IDs
into the existing controller and native-agent witnesses. It sends the agent's
Open to the controller through the Native state codec and delivers the real
server frames to the agent's control-channel handler. Each small production cut
fits in one frame: model page 1 maps to staging that frame and page 2 to
committing it. The first publication is installed between initial staging and
commit. The original empty revision stays visible until the periodic reread
commits the exact publication ID from the current server cut at a newer
revision. Separate owner checks cover fragmented replacements and coverage,
which this small scoped replay does not model as a distributed run.

Use `catalog_watch_replay.json` and `proof_receipt.json` from the test outputs
as the missed-change input for regional fault discovery. The replay JSON
contains the concrete action order, both wire revisions, the recovered
publication ID, and digests of the retained Native frames. It does not cover
reconnect across projects or independently qualify a regional transport.
