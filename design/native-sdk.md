# Native SDK media interfaces

Proposed interface contract for [#324](https://github.com/PulseBeamDev/pulsebeam/issues/324) • pre-v1 • supersedes the earlier port proposal. This is an interface specification. Acceptance requires running an external implementation. [Fabric packet rules](fabric-packet.md) and revision 01 govern the network.

See [the Rust signatures](#low-level-rust-operations), [the composition rules](#composition-without-a-graph-runtime) and [the UniFFI exposure contract](#uniffi-exposure-contract). Treat this as a greenfield interface. Prior implementations impose no compatibility constraint.

## First test — can an external NetEq run unchanged?

A viable interface lets a downstream crate supply the complete receive engine. It must see individual admitted audio packets at arrival and produce one 10 ms block whenever its playout owner asks, including during silence. Insertion and playout are separate operations with different clocks. A transform that runs only when a packet arrives cannot do this. A queue of already decoded PCM loses the information needed to do it correctly.

Use the upstream [NetEq interface](https://webrtc.googlesource.com/src/+/refs/heads/main/api/neteq/neteq.h) (header blob da667b599183768a1a0de6c94e36005dccfb883b), [packet info](https://webrtc.googlesource.com/src/+/refs/heads/main/api/rtp_packet_info.h), [audio frame](https://webrtc.googlesource.com/src/+/refs/heads/main/api/audio/audio_frame.h) and [algorithm overview](https://webrtc.googlesource.com/src/+/refs/heads/main/modules/audio_coding/neteq/g3doc/index.md) as the reference. Pin one upstream revision for differential tests. No production dependency on libwebrtc.

### Required data and signals

| Boundary | Contract |
| --- | --- |
| Construction | Supply the engine with its environment, monotonic clock, decoder factory and initial configuration. Include initial sample rate, packet bound, delay bounds, fast acceleration, muted output, retransmission handling and test controls. The simulator supplies the same clock interface. |
| Stream setup | Supply a versioned map from admitted payload types to codec name, RTP clock, channels, parameters and supported auxiliary formats. Allow registration, prewarming, removal and replacement at a serialized boundary. The RTP clock and decoded sample rate may differ. Never reinterpret queued packets under a newer map. |
| Packet input | Deliver one immutable payload with the complete admitted primary RTP header, marker, PT, SSRC, CSRCs, sequence, wrapping sampling timestamp, clock rate and preserved extension values. Preserve packet info including original local monotonic ingress time, audio level, absolute capture time and local capture clock offset when available. Preserve header and padding facts separately from codec bytes. Unknown values stay absent. |
| Identity and repair | Include publication lifetime, continuity epoch, binding provenance and extended source position when available. Keep projected RTP numbering distinct from the 48-bit fabric position. Normalize RTX to its primary coordinates once. Preserve repair provenance, actual ingress time and optional recovery time. A route change alone must not reset a continuing source. If projection changes, supply a validated mapping or an explicit discontinuity. |
| Placement | Tap after authentication, grant and profile validation, transport repair normalization and required duplicate suppression, before optional ordering, jitter buffering, assembly, decoding or playout. Preserve actual admitted arrival order, including useful late and out-of-order arrivals. Never restamp packets when a worker drains them. Distinguish local overflow, network gaps, DTX, padding and confirmed end. Silence alone proves none of these. |
| Auxiliary payloads | Preserve encoded bytes needed by in-band FEC. Where negotiated, pass RED blocks, comfort noise and telephone events with their payload maps and timing. Exactly one component owns each unpacking or recovery step. Do not claim a profile can carry auxiliary PTs merely because a local engine accepts them. |
| Playout request | Supply a monotonic render instant, device sample position and rate, requested layout, device deadline and caller-owned destination. Allow an optional operation override in tests. Track the relative order of insertions and render calls even when timestamps tie. |
| Result | Return frames per channel, actual rate, channel count and layout, RTP timestamp when valid, muted flag, speech or concealment classification, VAD if available and contributing packet info. Preserve capture and elapsed time estimates with validity. A muted result must yield defined silence at the device even when the engine did not touch its buffer. Never expose partially written samples after an error. |
| Policy and commands | Accept minimum, maximum and base minimum delay, buffer limit, acceleration changes, codec updates, flush and reset. Return applied values or a typed refusal. A/V synchronization can adjust delay using valid source-time mappings. Changing device rate does not change the RTP clock. |
| Observations | Expose target, current and sync-buffer delays, last valid playout RTP timestamp, decoder format, last output rate, current and interval network stats, lifetime counters and operation state. Preserve reset-on-read versus cumulative semantics. A single sampler owns destructive reads. Observers share snapshots. |
| Upstream | Feed the receiver a scoped playout frontier or useful-until time when the mapping is known. Transport owns packet loss tracking, feedback, NACK and RTX. Keep repair permission independent of delay. No competing NACK loop. The current header deprecates the legacy NetEq NACK methods. |
| Lifecycle | Distinguish graceful drain, flush, continuity loss, reconfiguration, cancellation and revocation. Flush invalid media, decoder history as appropriate, pending PCM, provenance and stale clock anchors together. Never render data after access loss. |

**Completeness has two gates.** First prove that the public local interface can carry every operation and observation. Then verify which profiles actually supply them end to end. The current fabric packet model projects SSRC, sequence and PT and does not promise the sender's full original header. The tap promises the full admitted local view. Missing required information must cause a named unsupported capability. Do not synthesize sender facts, extend peer records or weaken admission for an adapter.

## Low-level Rust operations

Use **two transfer traits** and **one optional capability**. Name the operation at the processing boundary. Reserve `Source`, `Sink` and `Pipe` for application-facing composition roles. A camera may implement its source role by pushing into a destination. It need never support pulling. One transform may consume and produce through several independent ports, including multiple ports of the same type.

```rust
use core::task::{Context, Poll};

#[derive(Debug, PartialEq, Eq)]
pub enum PushError<T, E> {
    Full(T),
    Closed(T),
    Rejected(T, E),
}

pub trait Push<T> {
    type Error;
    fn try_push(&mut self, item: T) -> Result<(), PushError<T, Self::Error>>;
}

pub trait Pull<Q, B: ?Sized> {
    type Output;
    type Error;
    fn pull(&mut self, request: Q, dst: &mut B) -> Result<Self::Output, Self::Error>;
}

pub trait Writable<T>: Push<T> {
    fn poll_writable(&mut self, cx: &mut Context<'_>, item: &T) -> Poll<()>;
}
```

- `Push<T>::try_push` makes one nonblocking offer. Success transfers ownership once and means local acceptance. Every `PushError<T, E>` returns the original unconsumed input. Only `Full(T)` is transient. `Closed(T)` ends this attachment. `Rejected(T, E)` states why the offered input cannot proceed. A failure after acceptance belongs on the completion path. Never invite a retry after partial commit.
- `Pull<Q, B>::pull` makes one synchronous attempt into borrowed storage. `Output` describes the valid extent and metadata. Discard destination contents on error. A renderer must supply defined samples by its deadline, including concealment or silence. An offline reader can return WouldBlock or End.
- `Writable<T>::poll_writable` is optional per input type. Implement it when another owner can free capacity. After Full, retain the same item and poll with a reference. One waiter per endpoint. Register the current waker and recheck atomically or use register-then-recheck. Pending requires a wake on progress or termination. Ready is advisory and reserves nothing. Retry to observe the current result, including closure. Race the wait with cancellation and expiry. Recheck authorization, size, path and deadline before commit. A permanently impossible size must be rejected.
- Each port chooses its progress policy. A full codec may need its owner to drain output. An independent queue may wake its producer. A live tap may drop locally with a gap. Never wait for work only the blocked owner can perform. Never block urgent control behind frames. No busy polling.
- All three traits are dyn-compatible with parameters and associated types bound. Prefer static dispatch for fixed chains. Use ordinary borrows for synchronous access and owned leases for deferred work. Require Send only for thread transfers and Sync only for shared access. These interfaces require no universal `'static` bound, allocator, async runtime, mutex, task, queue or copy. A single generic call trait obscures ownership on refusal and requires a lifetime-parameterized request for borrowed output.

### A concrete ownership check

The following signatures compile together with the traits above. Domain structs here are deliberately reduced to exercise dispatch and borrowing. The table above defines the production fields.

```rust
pub struct Arrival<P> { pub at_ns: u64, pub packet: P }
pub struct Tick { pub at_ns: u64, pub device_frame: u64 }
pub struct Block { pub frames: usize, pub muted: bool }

pub fn render<E, N>(
    engine: &mut N,
    tick: Tick,
    pcm: &mut [i16],
) -> Result<Block, E>
where
    N: Pull<Tick, [i16], Output = Block, Error = E>,
{
    let provider: &mut dyn Pull<Tick, [i16], Output = Block, Error = E> = engine;
    provider.pull(tick, pcm)
}

pub fn insert<P, E>(
    port: &mut dyn Push<Arrival<P>, Error = E>,
    packet: Arrival<P>,
) -> Result<(), PushError<Arrival<P>, E>> {
    port.try_push(packet)
}
```

Implement Push for the external adapter by handing the reconstructed header, payload and packet info to InsertPacket. Implement Pull by calling GetAudio once per engine tick and translating the returned frame. Controls can be another Push per typed command or direct methods on the owner. Queries can be direct reads or typed snapshots. A bridge may need a preallocated native AudioFrame and one copy. No promise of zero-copy across an ABI.

### Scheduling test

1. Serialize admitted arrivals, configuration and playout on the engine owner. Stamp arrival at network ingress. If a worker queues calls, preserve ordering relative to render boundaries. Some estimators count render ticks between insertions. A receive timestamp alone cannot repair incorrect ordering.
2. An audio device or deterministic virtual device owns demand. At 48 kHz a 10 ms tick yields 480 frames per channel. For 128-frame callbacks, pull only when the residual buffer cannot satisfy demand. Four callbacks consume 512 frames, require two pulls and leave 448 frames. Never run a second independent 10 ms producer against the same state.
3. With mismatched device and codec rates use a bounded resampler and account for its delay. One advancing playout cursor feeds all playback taps. A recorder copies or retains the rendered block. It must never pull the same state a second time.
4. Use direct callback execution only for an audited realtime-safe chain. Otherwise let one worker own the engine and process timestamped arrivals and device demand with bounded lookahead. Feed the callback via preallocated storage. Charge lookahead to latency. On underrun fill silence, count it and skip stale output. Keep network progress independent.
5. For simulation replay the same ordered events, clock advances, device drift and deadlines. An independently scheduled pacer uses the runtime clock and writable wakeups. Neither a timer nor a simulated event loop is a universal media trait.

## Composition without a graph runtime

Use typed handles for wiring. A `Source` supplies media, a `Sink` consumes it and an owned `Pipe` connects them. A push outlet attaches a destination implementing `Push<T>`. A pull inlet attaches a provider implementing `Pull<Q, B>`. A `Pipe` owns the successful attachment, its lifetime fence and any paired reverse path. These handles are SDK conveniences. Components can also directly own their neighbors. Two components that both only consume, both only produce or disagree on the clock need an explicit adapter.

| Pipeline | Driving event | Composition and control |
| --- | --- | --- |
| Hardware encoder | Raw input and hardware completions | Push raw frame leases into the encoder. The encoder owns a Push destination for independent encoded completions. Accept zero or many outputs per input, reordering and delayed drain. A reverse input receives target state and refresh requests even while idle. |
| Packetizer and pacer | Frame arrival, deadline, writable event | Push a unit once. Retain a bounded packetization cursor on partial progress. Recheck current byte budget and expiry before each commit. Never replay a sent prefix. A packet source may bypass both codec and packetizer. |
| Receiver branches | Admitted packet | Fan out once to a packet inspector, optional ordered assembler and independent NetEq input as applicable. Install only selected work. No second network subscription or mandatory decode. |
| Mixer and echo cancellation | Device demand and capture | Pull each active source once for the same device interval. Mix into scratch storage with explicit clock conversion. Push a timestamped copy of actual rendered reference audio to the echo canceller. Capture is a separate input with its own timing. No recursive pull cycle. |
| A/V sync and video | Source mapping, audio cursor, display deadline | Pull selected video at a display instant or push decoded frames into a bounded selector. Use verified source anchors and clock uncertainty. Report loss of sync when anchors expire. Keep arrival time independent of capture time. |
| File, AI or recorder | Consumer capacity or completion | Pull file blocks on demand. Push shared frame leases into bounded workers. Worker completion or a writable event wakes the owning task. File EOF, transient Full and live drops are different outcomes. |
| Data | Message admission and completion | Push bytes through the existing PT 98 path. Offer only complete messages to local readers. Latest is an optional local view. No universal frame, clock, codec or keyframe fields on a data message. |

### Forward and reverse control

Use the same transfer primitives in either direction. Connect media and negotiated reverse control atomically. A video encoder can implement `Push<VideoFrame>`, optional `Writable<VideoFrame>`, `Push<BitrateTarget>` and `Push<KeyframeRequest>` independently. Its encoded output feeds a `Push<EncodedVideo>` destination. An exhausted frame slot cannot prevent a new rate or refresh action. Divide the connection estimate among publications before sending rate targets. Packetizers consume byte ceilings and forward bitrate guidance and eligible refresh requests. A packet source sees its byte budget directly.

| Semantics | Storage and wake rule |
| --- | --- |
| State such as target bps, capture preference or packet ceiling | Keep a versioned snapshot per active branch. Seed on attach. Coalesce obsolete versions. Read before producing and wake on change even with no media. |
| Actions such as video refresh | Bounded pending IDs scoped to the attachment. Explicitly reject overflow. Complete, expire, cancel or fail each. Merge equivalent refresh work while retaining the requesting branches. Only acknowledge requests covered when the job started and accepted by the relevant output branch. |
| Format, discontinuity, end | Order each boundary with its media. Drain accepted work on graceful end. |
| Flush, revocation, cancellation | Bypass saturated queues. Fence stale completions, residual audio and replies before further output. Hardware resources remain leased until their last user and completion fence release them. |
| Backpressure | Use `Writable<T>` only for externally driven progress. Keep congestion and local queue pressure separate. |
| Observations | Typed snapshots or bounded event streams. A stats consumer cannot block a media or control path. Report local gaps, queue age, drops and stale work. |

The adapter binds reverse controls to the exact connection, resource and attachment incarnation. Revalidate at apply time and on delayed completion. Do not retain a mutable borrow across asynchronous work. Never recursively call the producer while it is forwarding. Apply deferred controls at the next safe point. Hard cutoffs also gate the final submit or render.

Fan-out is a component. It owns a bounded set of destinations and forwards immutable shared units. If none accept, return the original with a reason. If any accept, consume the input once and report per-branch dispositions through a scoped report or completion path. Only a branch that retained its own unaccepted share can retry. No global retry after partial success. Limit retained units, bytes and age per branch. Drop with a gap or explicitly fail a recording that cannot keep up.

For a single non-scalable rendition use the lowest active finite adapting target by default. With live targets 2 Mbps and 600 kbps plus a passive recorder, select 600 kbps. Detaching the second target restores 2 Mbps before smoothing. Its late 300 kbps notification has no effect. A passive recorder never contributes network control. A shared packet output obeys the tightest applicable payload ceiling. Separate packetizers can have distinct ceilings. Use the existing receiver preference rules for layer selection. Refuse incompatible hard constraints before activation.

### Memory and timing at attachment

Agree on the memory domain, layout, alignment, strides, modifiers and pool bounds. If the sides cannot share storage, require an explicit compatible adapter or reject attachment before disrupting live work. Separate device completion from logical cancellation. A passive recorder cannot hold scarce capture surfaces indefinitely.

Keep sampling time, local arrival and device position distinct. Account for queue, resampler, lookahead and device delay once each. Intersect feasible presentation intervals only with valid clock mappings and uncertainty bounds. Report incompatible limits or lost anchors. The external synchronizer chooses playback policy. The audio engine consumes delay constraints.

## Agent boundary

Keep the existing high-level Agent, room, track, watch and subscription contract in #324. Move [RTC driver](rtc.md) duties inside Native. Use the same production runtime under simulation. No public pump. No mandatory media worker at every boundary.

```rust
let published = camera.publish(source)?;
let inspect = receiver.packets()?.pipe_to(&inspector)?;
let archive = receiver.encoded_frames()?.pipe_to(&recorder)?;
```

A convenience publication retains its input pipe. Explicit pipes detach independently. An owned SDK handle can register a concrete endpoint or a bounded proxy to an owner. A borrowed processing object must never escape its lifetime. Use a typed audio device attachment for pull and designate exactly one advancing owner. The syntax above is illustrative. Generated bindings expose concrete handles and errors. Keep raw generic dispatch and realtime callbacks within native code.

Validate kind at compile time and codec, clock, dependency, capacity, profile and control compatibility at attachment. Allow one producer per publication input. Prepare replacement before committing. On incompatibility preserve the old source. On success fence old work and replies. Keep identity only with verified continuity and immutable facts. Recheck current grant, budget, binding and deadline at network commit. Preserve logical intent on temporary loss. Distinguish explicit end from loss of coverage.

Closing a pipe cancels only its attachment. Closing a publication releases its input. Independent capture survives. Final subscription release removes demand even with a watch active. Closing the Agent cancels all network resources. Separate bounded finish and drain from immediate cancellation. Wake all blocked owners. Expose completion without waiting for the current callback to return from inside itself.

## UniFFI exposure contract

Swift, Kotlin and Python MUST share the full application resource model through one thin Rust facade. Applications MUST be able to compose supported native media components through opaque handles. Processing extensibility stays in Rust. The browser uses WebRTC with the same observable resource semantics. React owns its hook lifetimes on top of the web API.

### Application resources

- Generate `AgentConfig`, `Agent`, `Room` and `Participant`. Connect, renew and close asynchronously. Expose typed selectors for each of Audio, Video and Data. For video these are `RoomVideo`, `ParticipantVideo`, `VideoTrack` and `RemoteVideoTrack`. Only a named room track may publish. Participant-scoped selectors can subscribe or watch.
- For each kind generate concrete publication, subscription, receiver, watch and publication-reference types. A subscription owns a live collection. An exact reference follows one lifetime only. A watch adds no media demand. Preserve identity, allocation sharing, grant checks, coverage, paging, structured failures and cancellation across languages.
- Generate configuration records, options, enums, typed errors, statistics, lifecycle on owning handles and cancellable `Observation` handles. Observe receivers through the subscription. Keep receiver readiness and binding internals private. Preserve complete data messages, `send(bytes)`, aggregate listeners, async reads and optional receiver-local latest bytes. An empty byte string and an uninitialized view MUST remain distinguishable.

### Typed native composition

| Representation | Producer | Consumer |
| --- | --- | --- |
| Raw video | `VideoSource` | `VideoSink` |
| PCM audio | `AudioSource` | `AudioSink` |
| Encoded video | `EncodedVideoSource` | `EncodedVideoSink` |
| Encoded audio | `EncodedAudioSource` | `EncodedAudioSink` |

Each handle identifies a native endpoint. The handle alone never exposes a memory pointer or a stream of foreign byte arrays. Use concrete methods for each supported pair. For example, `publish` accepts a raw source and `publishEncoded` accepts an encoded source. Keep generic dispatch inside Rust. Use default methods and distinct options methods where needed. Enforce kind and representation statically where possible, then verify the actual format, device, capabilities and lifetime before attachment. Incompatible attachment MUST leave existing work intact.

A source connected to a compatible sink returns an owned `Pipe`. Retaining the pipe keeps that attachment active. Closing it releases only that attachment and fences late callbacks and feedback. A publication made from a source retains its own input pipe. Independent capture, publication, recorder and renderer lifetimes MUST remain separate. A shared encoder produces one encoded output that can feed publishing and recording independently. A stalled recording branch MUST NOT block live delivery.

### Platform and release scope

- Prioritize application resources, typed media handles, capture and playback for v1. Expose `Camera`, `Microphone`, `ScreenCapture`, `Speaker` and `VideoRenderer` on supported platforms. Expose `VideoEncoder`, `VideoDecoder`, `AudioEncoder`, `AudioDecoder` and `Recorder` as each is qualified. Platform availability is independent of language generation.
- Publish a capability matrix by binding and platform covering packet, encoded, raw, device and processing access. Distinguish connecting native endpoints from reading or supplying media bytes. Omit unsupported operations or return a typed unsupported error before allocation. Never silently switch backend or transcode.
- Keep `Push<T>`, `Pull<Q, B>`, `Writable<T>`, `PushError<T, E>`, custom Rust implementations, borrowed storage, device surfaces, buffer pools, leases, wakers, scheduling, raw RTP/RTCP, congestion control and generic feedback internal to Rust. No generated custom encoder, decoder or jitter-buffer interface. This restriction applies to the binding surface. Rust applications retain the processing interfaces.
- Defer direct injection and extraction of media units. A future encoded input could offer `send(frame)` and an explicit reader could offer `next()`. These require separate ownership and copy rules, bounded queues, backpressure, cancellation, timestamps, error behavior and measured cost per binding. They are independent of native endpoint composition and ordinary data messages.

### Execution and verification

The facade MUST delegate to the same Native Agent. Export thread-safe proxies over single-owner components where necessary. Do not propagate binding constraints to processing traits. No handwritten SDK per language, second transport, negotiation loop, resource policy or protocol driver. The generated API MUST support standard pipelines without a foreign call per packet or frame. Keep buffers, feedback, scheduling and device callbacks on native paths. Dispatch application observations and data callbacks away from realtime work. Define execution context, explicit close and cancellation, including cancellation from a callback. Release callback references on teardown and fence stale completions.

Verify the examples in #324 section C on each enabled binding. Exercise lifecycle parity, denial, revocation, observer cancellation and teardown. Verify type errors for wrong kinds and raw versus encoded connections where supported. Run capture, playback, watch-to-exact-subscription and data flows. For supported processing profiles prove one encode with a stalled recorder, independent detach and continued live progress. Confirm no mandatory packet or frame crossings, public low-level traits or production libwebrtc dependency in generated packages.

## Evidence required before freezing the interfaces

The standalone Rust 1.100.1 design exercise passed 20 model tests at both optimization levels 0 and 3 with these names. Three negative compilation cases rejected a media type mismatch, an escaping borrow and simultaneous mutable owners. These results support the design only. The NetEq stand-in exercises call ordering and ownership. It supplies no codec, hardware, production runtime or interoperability evidence.

- Compile the two Rust interface blocks together, then compile a downstream crate with a single-owner engine, dyn-dispatched ports, two same-type mixer inputs and independently completed hardware output. Verify wrong kinds fail to type-check. No SDK-private access, host pump or production libwebrtc dependency.
- **Decisive NetEq comparison.** Run a pinned upstream engine directly and through an external adapter on identical deterministic packet, command and render traces. Use the same decoder, initialization, test clock and ordering. Compare insertion outcomes, exact engine input records, each 10 ms PCM block under deterministic settings, mute and metadata, playout timestamp, delay trajectory and statistics at identical reads. Compare before device conversion. Do not compare two independent codecs bit-for-bit. Record the first divergence.
- Cover startup without packets, prolonged loss, reordered and repaired packets, late duplicates, sequence and timestamp wrap, drift, burst delays, DTX, comfort noise, RED, FEC, telephone events, codec and channel changes, delay controls, flush, revocation and a parent change. Test auxiliary formats locally even when a transport profile cannot carry them. Publish separate local and end-to-end capability results.
- Verify real and virtual device demand at multiple callback sizes. Stall a recorder during playback. Assert one playout cursor, no callback waiting on network or worker, bounded retained memory and no stale PCM after reset. Measure callback duration, underruns, wakeups, copies, allocations and added delay.
- Test encoder targets and refresh acceptance under partial fan-out, loss of a keyframe branch, blocked writes, a shrinking budget and detach during hardware work. Prove no duplicate encodes, packet commits, subscriptions or stale control.
- Exercise no-codec packet builds, generated clients, browser interop and the existing qualification cases under #324. A missing required field, unresolved ordering difference or unsupported essential operation keeps that scope open. Add a new primitive only after demonstrating why a typed port, adapter or owner cannot express it.
