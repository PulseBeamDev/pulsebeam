# Native SDK and media composition

Proposed contract for [#324](https://github.com/PulseBeamDev/pulsebeam/issues/324). Pre-v1. Replace superseded interfaces and callers together. Rust signatures below describe the target API. They are not claims about current exports. [RTC](rtc.md) describes the current driver. Move its caller duties inside the SDK with the Agent change. [Packet rules](fabric-packet.md) and Fabric revision 01 remain authoritative.

## Start with the application

```rust
let agent = Agent::connect(config).await?;
let room = agent.room("warehouse");
let camera = room.video().track("front");
let published = camera.publish(source)?;
let videos = room.video().subscribe()?;
```

One Agent owns authentication, recovery, resource reconciliation and transport progress. A room is an inert scope. Only named room tracks publish. A subscription owns interest in current and future matches. On a second connection, take a video receiver from membership and attach consumers independently.

```rust
let inspect = receiver.packets()?.pipe_to(&inspector)?;
let archive = receiver.encoded_frames()?.pipe_to(&recorder)?;
```

Both pipes use one delivery. The second enables ordered assembly for a supported codec. Neither requires decoding. Removing the archive can free assembly state. Only the final subscription release withdraws subscription demand. A watch allocates no delivery. Exact publication references never follow replacements.

## Two traits describe the connection

Use concrete SDK ports. A third party can supply a port, implement a component around it, or accept another implementation through a trait object. Keep transport resources concrete. A transform is a sink and a source with independent types. No third processing protocol is necessary.

```rust
pub trait Media: Send + Sync + 'static {
    type Format: Clone + Send + Sync + 'static;
    type Guidance: Clone + Send + Sync + 'static;
    type Request: Send + 'static;
}

pub trait Source: Send + Sync {
    type Out: Media;
    fn output(&self) -> &Output<Self::Out>;
}

pub trait Sink: Send + Sync {
    type In: Media;
    fn input(&self) -> &Input<Self::In>;
}

pub trait SourceExt: Source {
    fn pipe_to<S: Sink<In = Self::Out> + ?Sized>(
        &self, sink: &S,
    ) -> Result<Pipe, AttachError> {
        self.output().connect(sink.input())
    }
}
impl<T: Source + ?Sized> SourceExt for T {}
```

The generic convenience method lives on an extension trait so the base traits remain dyn-compatible. Implement Source for Output and Sink for Input. Accessors return stable, side-effect-free ports. A Pipe retains attachment state independently of borrowed wrappers. The worker or device owner must remain alive. Never rely on a callback borrowing the application's stack.

| Component | Input | Output |
| --- | --- | --- |
| Capture | — | RawVideo |
| Encoder | RawVideo | EncodedVideo |
| Packetizer | EncodedVideo | VideoPacket |
| Packet publication | VideoPacket | — |
| Receiver packet tap | — | VideoPacket |
| Ordered assembler | VideoPacket | EncodedVideo |
| Decoder | EncodedVideo | RawVideo |
| Recorder | EncodedVideo | — |

Use distinct audio types and a complete DataMessage type. Reuse existing media units, packet budgets and recovery logic where compatible. A unit carries shared immutable storage, source timing and clock, duration where known, discontinuities and applicable dependency, marker and configuration facts. A transform preserves these or explicitly remaps them. Never silently invent capture time. Custom local units may implement Media. Only supported SDK formats may cross the network.

### What publish means

A video track accepts a Source with a supported video output. Bind the output type to the publication input, for example `publish_with_format::<EncodedVideo>(format)` returns a `Publication<EncodedVideo>` implementing Sink. A video-specific sealed admission trait restricts publishable units. Apply the same rule to audio. Plain data publishing returns a sender with `send(bytes)`. A message sink uses the same framing and admission checks.

`publish(source)` declares the format and retains the equivalent input Pipe. Accept a borrowed source or a value through forwarding implementations. Retain the owned source when passed by value. A separately owned device survives publication close. For encoded input insert the supported packetizer. For raw input require a selected compatible encoder, supplied explicitly or by a configured adapter. Return Unsupported if missing. No implicit transcoding. Packet input skips assembly, jitter buffering and codecs. Preserve a build without devices, codecs or UniFFI.

```rust
let publication = camera.publish_with_format::<EncodedVideo>(format)?;
let encode = raw.pipe_to(&encoder)?;
let stream = encoder.pipe_to(&publication)?;
let record = encoder.pipe_to(&recorder)?;
let analyze = raw.pipe_to(&detector)?;
```

One encoder instance does the work once. Pipe creation never clones a transform. A receiver offers shared typed output handles on demand. Compatible consumers reuse processing. Explicitly distinct conversions may require separate work. Removing the last downstream user releases optional work.

## Implementing a component outside the SDK

Port factories give the component the private side and expose the other side for wiring. The signatures below omit implementation bodies. All waits use the existing runtime wake mechanism. No application drives protocol progress.

```rust
pub fn output<M: Media>(format: M::Format, caps: Capabilities<M>)
    -> (Writer<M>, Output<M>);
pub fn input<M: Media>(accept: Accept<M>, limits: Limits)
    -> Result<(Input<M>, Reader<M>), ConfigError>;

// Output<M>
fn connect(&self, input: &Input<M>) -> Result<Pipe, AttachError>;

// Writer<M>
fn try_send(&self, unit: M) -> Result<Report, Refused<M>>;
async fn writable(&self) -> Result<(), Closed>;
fn resolve(&self, token: RequestId, result: Outcome) -> Result<(), ControlError>;
fn finish(self);
fn control(&self) -> Control<M>;
async fn changed(&self, after: Revision) -> Result<Control<M>, Closed>;

// Reader<M>
async fn recv(&mut self) -> Result<Event<M>, Closed>;
fn initial_reply(&self) -> Result<Reply<M>, ControlError>;

// Reply<M> scoped to one attachment, also supplied on each event
fn guide(&self, value: M::Guidance) -> Result<(), ControlError>;
fn request(&self, value: M::Request) -> Result<(), ControlError>;

// Pipe
fn close(&self);
async fn closed(&self);

// Publication<M> where M is an admitted network unit
fn replace_source<S: Source<Out = M> + ?Sized>(&self, src: &S)
    -> Result<(), AttachError>;
```

- Writer is the producer. Capabilities declare supported controls. Accept declares compatible formats, initial preferences and whether this branch adapts the producer. An Output has a fixed format and multiple attachments. For SDK media the SDK supplies the merge policy. For custom units, Capabilities must supply a bounded reducer over the active guidance values. Reader is the sole consumer of one input. Event carries a unit with attachment context, a gap, a format discontinuity or end. The reply handle scopes guidance and requests to the attachment being processed. Give asynchronous work a scoped reply handle from the event. Reject stale replies after replacement. Initial preferences belong to Accept so consumers can signal before the first frame.
- Control is an atomic snapshot of revision, active consumers, effective guidance and outstanding requests. Read once, then await a newer revision without missing an intervening change. The revision is local. Requests carry local tokens. Writer acknowledges a token on completion or reports unsupported/failed. Newer requests cannot be cleared by an old acknowledgement.
- Report exposes acceptance by attachment for pending requests and counts accepted and skipped branches with bounded per-branch diagnostics. Success means at least one local acceptance. Never retry the whole unit after partial success. Refused returns the original unit and reason when none accepted. Distinguish idle, full, expired, invalid and closed. Wait for writable only on transient refusal, then recheck freshness and constraints. Cancellation wakes blocked waits. No busy retries.
- Limits bound retained bytes, units and age including in-flight work. Reject unbounded configurations. An overloaded tap drops locally and reports a gap. A lossless local sink may refuse before acceptance, never stall live siblings. If every frame must be recorded, provision an independent path or fail the recording explicitly. After dependency loss suppress unusable output until recovery. Data readers receive complete messages only.
- These are observable semantics. Ports may fuse compatible stages and share buffers. A pipe need not allocate a queue, task, lock or copy per packet. Run blocking codecs and device I/O away from the connection loop. Keep wakeups bounded, never invoke user code under transport locks, and schedule idle work only on change or deadline.

A custom encoder can implement both traits without implementing any transport interface.

```rust
struct Encoder {
    raw: Input<RawVideo>,
    encoded: Output<EncodedVideo>,
}

impl Sink for Encoder {
    type In = RawVideo;
    fn input(&self) -> &Input<RawVideo> { &self.raw }
}
impl Source for Encoder {
    type Out = EncodedVideo;
    fn output(&self) -> &Output<EncodedVideo> { &self.encoded }
}

fn attach(
    src: &dyn Source<Out = EncodedVideo>,
    dst: &dyn Sink<In = EncodedVideo>,
) -> Result<Pipe, AttachError> {
    src.pipe_to(dst)
}
```

The constructor gives the corresponding Reader and Writer to the encoder worker. The worker observes control changes even while idle, applies the latest target before encoding, forces an eligible refresh on request, and acknowledges it after producing the requested output. It can reduce capture rate through the raw attachment’s Reply. It consumes each raw frame once and offers each resulting unit once. Buffer delayed codec output only within limits. On cancellation discard pending work. A packetizer can emit many units per frame and an assembler may consume many before emitting one. A synchronous one-in/one-out transform would exclude both.

## Feedback travels with the attachment

Connecting ports atomically installs both directions and seeds current control. Standard adapters perform the translations below. Custom transforms declare supported controls and own translation across their two ports. Never assume a codec can honor an arbitrary request.

| Signal | Owner and propagation |
| --- | --- |
| Hard payload budget in bytes | Transport computes current usable payload including required overhead. Packetizer consumes it, or packet source receives it directly. Recheck at submission even if the writer has stale guidance. |
| Target media bitrate in bits/s | Agent assigns the publication share. Packetizer passes it to the encoded source. Encoder adapts or reports a fixed-rate limitation. Keep pacing and congestion enforcement in transport. |
| Layer preference | Receiver combines active soft preferences under shared hard ceilings per #324. Forward only negotiated selection. Translate to source layer guidance where supported. |
| Picture refresh | Route eligible requests to the active video producer. An encoder consumes them. A relay component translates them only if advertised. Audio and ordinary messages expose no such request. |
| Capture rate or size | Optional encoder policy translates to supported raw-source guidance. A format change still requires validation. |
| Queue pressure | Local to the writer and affected input. Never convert recorder backlog into a network bitrate signal. |
| Packet loss and repair | RTC owns reports, NACK, retransmission and wire state. Keep immutable repair permission independent of local deadlines and eligible picture requests. |

Keep the latest state per live attachment. A refresh is an outstanding action, separate from state. Coalesce equivalent pending requests by target, bound their count and retry rate, report expiry or unsupported requests, and fulfill only with a qualifying output accepted for that branch, as identified by the producer when resolving the request. A slow callback cannot make an old bitrate overwrite a newer one. Use bounded request keys defined by the media type or a fixed capacity with explicit refusal. No raw RTCP or SDK control records enter the media API or extend the fabric.

### Shared producer policy

1. Distinguish passive taps from adapting destinations at attachment. A passive recorder contributes no rate or refresh control. It must still accept the declared format. Reject conflicting hard requirements before activation.
2. At a shared packet output use the smallest active required payload ceiling. Separate packetizers downstream of one encoder can use different ceilings. Never push a byte ceiling through an encoder as a bitrate.
3. For a single non-scalable rendition use the lowest finite active adapting target by default. Ignore absent guidance. Explicit pause suppresses that branch. With no adapting targets use the configured source policy while passive consumers remain. With no consumers suspend optional production. For scalable output combine compatible requested targets, subject to per-branch filtering and actual bandwidth. Refuse unsupported combinations. Never silently instantiate a second encoder.
4. Recompute on attach, change, pause, resume, detach and recovery. Remove stale contributions before notifying the producer. Apply hard reductions immediately. Only soft increases may be smoothed. Control updates never wait behind media.

Example test vector for a shared non-scalable encoder. With live targets of 2 Mbps and 600 kbps plus a stalled recorder, the target is 600 kbps. Removing the second live branch restores 2 Mbps before smoothing. A delayed 300 kbps update from that branch has no effect. Two eligible refresh requests before the next qualifying frame can share one encode. If one branch misses it, only that request remains outstanding.

## Binding and shutdown contract

| Operation | Required effect |
| --- | --- |
| Connect ports | Check kind statically. Validate codec, clock, configuration, dependencies, capabilities, size and capacity locally. Reject cycles in SDK-managed wiring and a second producer on an occupied input. No partial installation. |
| Admit network resources | Return validated handles immediately. Surface pending, denial and recovery separately. Gate media on current grants, binding and negotiated format. Never promise delivery from local acceptance. |
| Replace publication input | Use an explicit replacement operation on the publication. Prepare before switching. On failure keep the working input. On success atomically invalidate the old pipe and replies, discard queued old work and seed current control. Preserve publication identity only with verified continuity and immutable facts. Otherwise require republishing. |
| End of stream | Writer finish stops admission and lets accepted work drain to its deadline before End. A transform flushes delayed output within the same bound. End detaches the input. Publication lifetime stays explicit. |
| Cancel | Pipe close is idempotent, invalidates queued work and unregisters feedback immediately. Last handle drop requests cancellation. Expose an awaitable completion for workers already in flight. Never block a callback waiting for itself. |
| Recover or revoke | Preserve authorized intent across temporary loss. Fence late work by attachment and binding. Recheck expiry, path, grant and budget on retry. Report continuity loss before restarting without duplicate history. Access loss cuts off observation and delivery immediately. |
| Close owners | Closing a publication releases its pipes. Closing an Agent releases network-owned resources. Independently owned devices and local branches survive. No implicit reopen. |

Use typed errors at the failing boundary. Keep membership, lifecycle and incomplete coverage on subscription handles. A receiver exposes identity and consumption only. Surface gaps, refusal counts, queue depth and control failures per pipe without requiring per-unit callbacks.

## Integration and evidence

Reuse the Native session, RTC send commit, existing packetizers, ordered assembly and recovery. Move orchestration out of QA. Keep deterministic time, network, entropy and scheduling behind the production runtime. Browser negotiation remains in WebRTC. Generated Swift, Kotlin and Python expose concrete typed sources, outputs, sinks and cancellable pipes. Keep Rust generics and trait objects inside the native boundary. Document capabilities by platform. No mandatory per-packet language crossing.

Prove the following in the same public example and existing simulation harness where possible.

- Compile an external custom source, encoder and sink using only public ports. Exercise static and dynamic dispatch. Compile-fail audio into video and raw into encoded. Reject incompatible same-type formats without disturbing an active pipe.
- Run two Agents with packet-only dependencies. Add an encoded tap to one delivery, remove it, and verify zero decoder starts and no extra network allocation. Repeat through the production lifecycle under simulated time.
- Run the shared encoder vector above. Assert one encode per input, bounded retained bytes during a blocked recorder, continued live output, and no stale feedback. Shrink the packet budget during a blocked write. Verify exact-fit acceptance, oversize refusal and no duplicate commit.
- Force partial fan-out, every input full, cancellation during waits, refresh while idle, lost dependencies, delayed output, compatible replacement and revocation. Check wakeups, returned ownership, gaps, recovery, no post-close admissions and release of all attachment state.
- Measure copies, allocations, wakeups, control-to-encoder delay and queue high-water marks under sustained traffic and stalls. Compare packet-only and branched runs. Record actual limits with #324 qualification. This document supplies design criteria only.
