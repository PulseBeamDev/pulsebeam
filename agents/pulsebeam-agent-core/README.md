# PulseBeam Agent Core

SANS-I/O PulseBeam client agent.

`agent-core` contains the platform-independent protocol and state machines shared by every environment. It performs no I/O itself.

## Owns

* Declarative client desired state
* Connection and reconnection state machines
* Signaling protocol
* Publication and subscription state
* Topic semantics
* Timers and retry decisions
* Effects describing required I/O
* Events representing completed I/O
* Snapshots and notifications
* Production diagnostics and per-agent filtering through the `log` facade
* Shared UniFFI-compatible domain types

## Reconciliation turns

Commands and observations synchronously validate and update current intent and
owner authority. Ordinary physical planning and signaling selection run at one
Core-owned reconciliation boundary, not once per intermediate edit. Core emits
at most one pending zero-duration timer; hosts service it at the next runnable
actor boundary without a wall-clock debounce or draining an unbounded mailbox.
A pass does not schedule itself. New intent, changed facts, matching completions
and bounded retry timers permit further progress.

Each pass compares current desire with applied and issued work. Returning to a
still-valid applied target before the boundary causes no physical or wire work.
Already-issued operations and payload retries retain their identities and
completion fences. Disconnect, owner release and local safety failures revoke
exposure promptly; an irreversibly retired lifetime cannot be recovered by
restoring desire. Topic registrations are reduced, but payload sends and their
completion/failure results remain ordered operations.

## Receive policy support

Core does not configure WebRTC buffering. Video quality and audio source
selection are independent of runtime buffering preferences.

Lite and both WebRTC hosts share `resource_control::ResourceControl`.
A cold track intent carries the prepared RTP or SCTP instance. A settings
edit names its live binding instead. Missing replies trigger a retry of the
same encoded request. A result for another generation, revision, binding or
source cannot advance the observation version or stop retries.

Source lookup and receiver installation are independent. A successful lookup
identifies a publication. Only a live receiver for that publication proves
installation. If installation fails, the subscription reports an execution
error without rejecting the lookup or interrupting other receivers.

A rejected target does not replace its previously accepted resource or roll back
unrelated resources. Application-owned desired state is not rewritten. Wire
representation alone does not establish a backend's support for a receive policy.

## RTC bootstrap

Web and Native use negotiated SCTP stream 1 for resource control. The channel
is unordered with zero retransmissions. Each message carries one RTP packet.
Only a correlated reply settles a request, not a local send completion.
Data bindings use separate negotiated streams. Each binary message carries
one RTP packet or one RTCP compound. SCTP owns congestion on this leg.
Reports and negotiated refresh do not enable NACK or RTX. Core can reuse a payload stream within the same
connection only after resource cutoff and a backend close completion proving
both reset directions on the original healthy association, settled sends, and
fenced old-lifetime delivery. A failed or unproven reset never permits reuse.
`DataChannelSpec.negotiated_id` is a physical stream ID, separate from the
logical `ChannelId` used for host callbacks.

## Packet and message delivery

Choose packet handles when the application owns encoding, loss handling and
framing. Choose topics to receive complete messages. Both use `TrackKind::Data`
permissions and literal, case-sensitive labels. Neither consumes a camera or
microphone slot. A catalog result describes admitted packet capabilities, not
a codec agreement or a grant to subscribe.

`PacketEvent::Ready` reports the negotiated clock, packet ceiling and required
metadata. `Primary` carries the extended position, arrival time and payload.
`Write` reports local host acceptance or refusal. Reports, refresh and BYE are
separate events. The portable ceiling includes the RTP header,
extensions and application bytes. See [Lite packet budgets](../pulsebeam-agent-lite/README.md#agree-on-an-application-format).

Only `message` interprets the ten-byte topic prefix: a network-order 64-bit
message sequence and 16-bit byte offset. Each message uses one 90 kHz
sampling timestamp and a final marker. Empty messages have offset zero and
the marker set. A message can contain up to 65,536 application bytes. Neither
a missing pre-join prefix nor silence after the last complete message proves
loss. A proven unrecoverable gap ends the affected Reliable reader, is
reported to Unreliable readers and can be superseded for Latest readers.
There is no whole-message retransmission or remote receipt.

## Prepared reception

Core owns receive policy and chooses within the exact source format and the
server's advertised support. Native and Web adapters prepare the local receiver
through the existing per-peer SDP executor before Core submits its complete RTP
binding. Bootstrap HTTP capabilities describe server support, not an installed
endpoint receiver.

Successful description completion establishes local configuration, correlated to
its generation, operation and owner. Core then requests admission. The server
validates source compatibility, authorization, identities and limits. On
`Waiting`, Core keeps the prepared receiver and its readers but suspends
delivery. A current `Live` result restores the same binding without preparing
it again. A lost route can return to `Waiting` without ending the publication.

Configured and receiving are distinct: packets, frames and track unmuting are
observations, not prerequisites for forwarding. Exhaustive parameter readback is
not a readiness gate. Later receiver failures remain scoped execution reports,
independent of application intent and desired settings evaluation.

Cancellation retains actual applied identity history. Hosts retain owned
transceivers and tracks until stop/description repair completes. New source
incarnations require fresh receiver lifetimes, never silent retargeting.
See the [wire receive contract](../../crates/pulsebeam-proto/README.md#prepared-media-reception-and-failure).

## Track resources

`TrackSpec` names a track by kind and literal label. For topics it also
specifies a local delivery policy. Constructing or comparing a specification
does not reserve transport capacity. `TrackResources` accounts for explicit publication, video presentation,
audio playback, named or policy-based audio interests, and data receive owners independently of
connection generations.
Give each declaration or stream lifetime a fresh `new_owner()` token, including
when replaying a committed declaration. Releasing an owner cannot release a
replacement owner's resource.

`Agent::resource` applies owned declarations through the existing reconciler,
independently of the revisioned slot-based desired state. Resource-owned sender
slots become reusable after retirement. Relabeling a publication replaces its
owned resource and physical binding rather than retaining a permanent
slot-to-label association. Slot-based intent cannot replace a live owned
publication or video presentation. Owned audio interests cannot be mixed with raw
audio desired state. Receive demand always names its sources. `ClaimAudio` remains the separate
global playback reservation, while `ClaimAudioSubscription` declares a named
source. Several owners of the same audio source share adaptive playout. A
non-adaptive delay requires exclusive ownership; shared owners must be released
before changing it. Delays are not merged.

`ClaimAudioPolicy` owns the existing `AudioSubscription` selection policy,
including pinned IDs and named selections. `ConfigureAudioPolicy`
replaces that owner's policy. Policy and named owners project a deduplicated
union into the same receiver reconciler. Non-adaptive policy delays require
exclusive audio ownership, since opaque IDs and names can overlap after
discovery. No observation contributes receive demand.

A policy owner uses `BeginAudioSourceObservation` with an exact opaque source ID,
not a receiver slot. Core checks that owner's selection authority and targets
only an installed receiver for that source. Removing the source from the owner's
policy closes its observations even if another owner still demands it. Confirmed
source end closes both pending and delivered exact-source requests; discovery
absence alone is not source end. The parent policy survives physical retirement.

A named video or audio owner can issue `BeginMediaObservation` requests independently of
its presentation settings. Core emits `MediaObservationControl` effects and
accepts authorized, once-only completions for the current request and target.
Pending acquisition can wait through absence. A completed physical observation
is terminal when its source or receiver scope retires; it never follows a
replacement. The parent owner remains available for a fresh request. Targets
carry the opaque publication TrackId, durable receiver-owned reference,
connection generation and actual slot binding, not the transient allocation
operation. Unconfirmed settings alone do not invalidate an installed target.
Hosts execute attachment, report completion or physical termination, and release
canceled requests. Frames and platform objects stay outside Core.

Video visibility is explicit: `visible: false` removes display demand. A visible
observation with height zero has no height ceiling. When same-name consumers
share video, an unbounded height request remains unbounded rather than taking
another consumer's finite ceiling.

An inherited topic reader waits for a discovery hint. An explicit reader
chooses its own delivery policy. Readers of the same publication share packet
assembly but retain independent delivery policies. Hosts own browser
objects, pending reads, and physical teardown.

`Agent::send_data` admits owned binary payloads and retains producer interest for
the Agent lifetime. Binding and dispatch wait is bounded to ten seconds, with at
most 256 pending sends per publisher and a 65,536-byte payload limit. Dispatch
cancels the admission deadline; host acceptance or failure then settles the
returned ticket through `Notification::DataSendFinished`. Success is not a remote
receipt acknowledgment. Latest
supersession, disconnect, terminal or channel failure, binding replacement,
timeout, and host rejection settle affected tickets without retargeting bytes.
`AgentCommand::SendTopic` reports local queue admission only.

Report host failures through `Agent::host_failed` rather than overriding a
snapshot. Core owns failure notification, pending-send rejection, and explicit
`connect` retry through the same connection state machine.

## Does not own

* HTTP execution
* WebRTC implementation
* Timers or async runtime
* Media devices
* Threads or executors
* Browser or native platform APIs
* Logger installation or output sinks

```text
desired state + events
        ↓
     agent-core
        ↓
 effects + snapshots
```

Environment runtimes execute effects and feed resulting events back into the core.

Core always emits UniFFI metadata for its portable records and enums so native
and web runtimes cannot compile against a reduced contract. Runtime crates
consume those types as external UniFFI types instead of defining platform
copies. TypeScript generation settings live in this crate's `uniffi.toml` so
core-owned byte arrays and strictness follow the core namespace.

## Reconcile local SDP without server renegotiation

`client_sdp` is an independent, sans-I/O local-offerer utility. Create one
`Context` from the successfully applied bootstrap offer/answer and an explicit
server `Capabilities` envelope. SCTP-only bootstrap is supported: capabilities
are never inferred from a data-only answer. Supply a connection-specific SSRC
seed and `Limits`; no randomness or identity set is required from the host.

The adapter serializes operations and applies answers to its PeerConnection.
This native-independent helper shows the prepare/apply/accept boundary used for
local reception preparation:

```rust
use pulsebeam_agent_core::client_sdp::{
    ApplyOutcome, Binding, Bindings, Capabilities, Context, Encoding, Error,
    Limits, Preparation, RtcpParameters,
};

fn prepare_media(
    bootstrap_offer: &str,
    applied_bootstrap_answer: &str,
    capabilities: Capabilities,
    seed: u32,
    current_offer: &str,
    requests: &[Preparation],
    apply_answer: impl FnOnce(&str) -> ApplyOutcome,
) -> Result<(Context, Option<Bindings>), Error> {
    let mut context = Context::new(
        bootstrap_offer, applied_bootstrap_answer, capabilities, seed,
        Limits::default(),
    )?;
    let candidate = context.prepare(current_offer, requests)?;
    let outcome = apply_answer(candidate.answer());
    context.finish(candidate.id(), outcome)?;
    let bindings = context.bindings().cloned();
    Ok((context, bindings))
}

fn finalize_sender(
    context: &mut Context,
    mid: &str,
    actual_encodings: &[Encoding],
    actual_rtcp: &RtcpParameters,
) -> Result<Option<Bindings>, Error> {
    let facts = context.observe_sender(mid, actual_encodings, actual_rtcp)?;
    let complete = facts.publications.iter().chain(&facts.receptions)
        .all(Binding::complete);
    Ok(complete.then(|| facts.clone()))
}
```

Keep the returned context for subsequent offers. `inspect` exposes offered
MID, codec/FMTP/PT/RTX, directional extension, SSRC/FID and RID facts; callers do
not need another SDP parser or MID map. A preparation correlates publication
and reception facts to opaque caller keys, with optional logical grouping.
If bootstrap already contains media, call `adopt_bootstrap_media(&requests)` once
before preparing subsequent offers to attach caller keys to its applied RTP
facts. This does not apply another answer. SCTP-only bootstrap needs no adoption.
Unchanged sections are reconciled automatically. Codec replacement requires an
explicitly prepared fresh compatible section. Inactivation retains identities;
stopped-MID reuse requires fresh identities. A stopped section can disappear
when the current offer recycles its m-line under a new MID; its reserved
identities remain unavailable. Receive identity allocation avoids collisions
across the context's bounded history, including cancelled candidates.

Individual descriptions and generated answers are limited to 1 MiB, with
additional line bounds. There is no separate whole-description section or
aggregate encoding count ceiling. Preparation/adoption requests must fit the
actual description's media count; sender observations must match the accepted
encoding count before copying. The executor allows at most 32 unfinished operations and 2 MiB of retained
request payloads. It charges per-work headers, actual request vector capacity
and owned string capacities. Backing is checked before building validation
indexes; allocation and retirement batches have no separate item-count ceiling.
Requests still lower against actual sections and slots in the bounded SDP.
Host staging, platform allocations and allocator overhead are outside this
payload allowance; it is not an RSS bound or proof of physical platform scale.

`Limits::max_identity_bytes` bounds retained identity payloads (1 MiB by default),
replacing the former identity count quota and validation maximum. It charges
issued-ID/retired-flag tuple payloads and sender MID/RID/primary-or-repair ownership
records, including owned string capacities. Allocator/tree-node overhead and
temporary staging are excluded; this is not a total-memory or RSS bound. The
retirement flag is prepaid at admission. Terminal retirement releases sender
ownership payloads but never forgets the issued ID or terminal veto. Sender
observation batches preflight incremental guard and ownership charges before
committing any reservations or accepted facts. Exhaustion rejects new work
without evicting safety history; failed/cancelled candidates retain issued IDs.

An RID-only publication is not ready for admission: `Binding::complete()` stays
false until the host passes actual sender encodings to
`context.observe_sender(mid, &encodings, &rtcp)` after successful application.
Absent runtime RIDs remain absent. Actual SSRC-only encodings can complete a
binding; slot names and encoding positions are not RIDs. MID, primary SSRC,
negotiated repair SSRC, and RTP/RTCP facts must still agree.
Supply actual sender RTCP observations with the encodings. An unexposed runtime
CNAME retains the value from applied SDP; if neither source supplies it, the
binding stays incomplete. Conflicting CNAME or mode observations fail atomically. CNAME is
limited to the SDES field's 255 bytes. A binding needs one common CNAME across its
primary and repair sources; unsupported mixed CNAMEs reject rather than merge.
For new media without a matching template, local answers select reduced-size
RTCP only when offered and supported. Matching templates and continuing
answers preserve the applied mode. Continuing answers also preserve the CNAME.
Submit only complete prepared publication and receiver bindings.
Runtime bitrate/framerate, activation and scalability observations remain
separate from negotiated identities. Mutable receive preferences do not retarget
a physical receiver: a replacement source incarnation requires a fresh receiver
and binding.

Report `NotApplied` for failure or cancellation before application.
`AppliedButCancelled` preserves actual SDP history while suppressing declaration;
the adapter owns physical cleanup and stale-completion fencing. Reconnect uses
a new context. Pending candidates are limited to one. Errors do not include SDP
or ICE credentials.

The supported subset is one bundled ICE/DTLS transport, RTCP mux, an existing
SCTP association, and explicitly selected offered codec/extension envelopes.
ICE restart, DTLS identity/role changes, SCTP replacement and simulcast RID
alternatives require higher-layer recovery or a different negotiator. This
utility neither executes PeerConnection operations nor integrates a production
signaling protocol or media-routing policy.

## Verification

Run `./bazel test //agents/pulsebeam-agent-core:unit_tests` while iterating.
The repository gates are `./bazel test //:check` and `./bazel test //:test`.

## Ordered subscription recovery

A temporary empty discovery view during reconnect does not establish
publication retirement. Transport replacement clears queued payloads while
retaining frontiers for still-owned logical subscriptions. Unsubscribe and
session close release frontiers. New source IDs start live without inheriting
another source's cursor; ordered gaps keep their bounded-history semantics.

A new transport must install a fresh receiver for the selected source. A
catalog page is neither required for installation nor proof of delivery.

Applications do not manage internal ownership generations or wire cursors.
