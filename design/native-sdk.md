# Native SDK media interfaces

Design candidate for [#324](https://github.com/PulseBeamDev/pulsebeam/issues/324) • pre-v1 • supersedes the earlier port proposal. This is an interface specification. Acceptance requires running an external implementation. [Fabric packet rules](fabric-packet.md) and revision 01 govern the network.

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

## Minimal processing surface

Two operations cover ownership transfer and synchronous demand into borrowed storage. They are implemented per port. A component can have any number of named ports, including several of the same type. No mandatory Source, Sink, Media, Processor, Transform, Feedback or scheduling base trait. A push producer holds a destination. A pull consumer holds a provider. A plain function or closure suffices inside a fused stage.

```rust
pub enum Refusal<T, E> {
    Full(T),
    Closed(T),
    Rejected(T, E),
}

pub trait Push<T> {
    type Error;
    fn try_push(&mut self, item: T) -> Result<(), Refusal<T, Self::Error>>;
}

pub trait Pull<Q, B: ?Sized> {
    type Report;
    type Error;
    fn pull(&mut self, request: Q, dst: &mut B)
        -> Result<Self::Report, Self::Error>;
}
```

- Push transfers exactly one item on success. Failure returns the original item with no acceptance. A component that accepted then discarded a late packet reports a disposition separately. Full is transient. Only a component that owns the unaccepted item can retry it.
- Pull makes one synchronous attempt. The report defines the initialized extent and metadata. An unavailable live audio input uses its declared concealment or silence policy. It never waits for the next packet. An offline reader can instead return a typed WouldBlock or End. Use a preallocated block or slice. A buffer lease can itself be a pushed item.
- Both are dyn-compatible once parameters and associated types are fixed. Require Send only for objects transferred between threads and Sync only for shared access. The engine has one mutable owner. No hidden mutex, scheduler, queue, heap allocation or callback thread follows from implementing the traits.
- A single generic call trait could encode both by putting a mutable borrow inside a lifetime-parameterized request. Keeping the borrow in Pull makes the buffer lifetime explicit and keeps ownership-on-refusal specific to Push. A third trait requires a demonstrated operation these two cannot express.

### A concrete ownership check

The following signatures are intended to compile together with the traits above. Domain structs here are deliberately reduced to exercise dispatch and borrowing. The table above defines the production fields.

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
    N: Pull<Tick, [i16], Report = Block, Error = E>,
{
    let provider: &mut dyn Pull<Tick, [i16], Report = Block, Error = E> = engine;
    provider.pull(tick, pcm)
}

pub fn insert<P, E>(
    port: &mut dyn Push<Arrival<P>, Error = E>,
    packet: Arrival<P>,
) -> Result<(), Refusal<Arrival<P>, E>> {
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

Use concrete typed handles for wiring. For example a push outlet attaches a destination implementing Push<T>. A pull inlet attaches a provider implementing Pull<Q, B>. A Pipe owns the successful attachment, its lifetime fence and any paired reverse path. These handles are SDK conveniences. Components can also directly own their neighbors. Two components that both only consume, both only produce or disagree on the clock need an explicit adapter.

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

Use the same transfer primitives in either direction. Give each port a concrete schema. For example a video encoder accepts Push<RawVideo> and Push<EncoderControl>, and owns an output destination for EncodedVideo. A packetizer consumes a payload ceiling and translates a target bitrate to the encoder. A packet source sees the byte budget directly. Audio playout never needs video requests.

| Semantics | Storage and wake rule |
| --- | --- |
| State such as target bps, capture preference or packet ceiling | Keep a versioned snapshot per active branch. Seed on attach. Coalesce obsolete versions. Read before producing and wake on change even with no media. |
| Actions such as video refresh, flush or reconfiguration | Bounded pending IDs scoped to the attachment. Explicitly reject overflow. Complete, expire, cancel or fail each. Merge equivalent refresh work while retaining the requesting branches. Only acknowledge branches that accepted the qualifying output. |
| Backpressure | Full returns the item. For a queued adapter provide a concrete readiness handle with a race-free check, register and recheck protocol. Wake on capacity, cancellation or deadline. No polling loop and no writable obligation on a permanently synchronous component. |
| Observations | Typed snapshots or bounded event streams. A stats consumer cannot block a media or control path. Report local gaps, queue age, drops and stale work. |

The adapter binds reverse controls to the exact connection, resource and attachment incarnation. Revalidate at apply time and on delayed completion. Do not retain a mutable borrow across asynchronous work. Never recursively call the producer while it is forwarding. Apply deferred controls at the next safe point. Hard cutoffs also gate the final submit or render.

Fan-out is a component. It owns a bounded set of destinations and forwards immutable shared units. If none accept, return the original with a reason. If any accept, consume the input once and report per-branch dispositions through a scoped report or completion path. Only a branch that retained its own unaccepted share can retry. No global retry after partial success. Limit retained units, bytes and age per branch. Drop with a gap or explicitly fail a recording that cannot keep up.

For a single non-scalable rendition use the lowest active finite adapting target by default. With live targets 2 Mbps and 600 kbps plus a passive recorder, select 600 kbps. Detaching the second target restores 2 Mbps before smoothing. Its late 300 kbps notification has no effect. A passive recorder never contributes network control. A shared packet output obeys the tightest applicable payload ceiling. Separate packetizers can have distinct ceilings. Use the existing receiver preference rules for layer selection. Refuse incompatible hard constraints before activation.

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

## Evidence required before freezing the interfaces

- Compile the two Rust interface blocks together, then compile a downstream crate with a single-owner engine, dyn-dispatched ports, two same-type mixer inputs and independently completed hardware output. Verify wrong kinds fail to type-check. No SDK-private access, host pump or production libwebrtc dependency.
- **Decisive NetEq comparison.** Run a pinned upstream engine directly and through an external adapter on identical deterministic packet, command and render traces. Use the same decoder, initialization, test clock and ordering. Compare insertion outcomes, exact engine input records, each 10 ms PCM block under deterministic settings, mute and metadata, playout timestamp, delay trajectory and statistics at identical reads. Compare before device conversion. Do not compare two independent codecs bit-for-bit. Record the first divergence.
- Cover startup without packets, prolonged loss, reordered and repaired packets, late duplicates, sequence and timestamp wrap, drift, burst delays, DTX, comfort noise, RED, FEC, telephone events, codec and channel changes, delay controls, flush, revocation and a parent change. Test auxiliary formats locally even when a transport profile cannot carry them. Publish separate local and end-to-end capability results.
- Verify real and virtual device demand at multiple callback sizes. Stall a recorder during playback. Assert one playout cursor, no callback waiting on network or worker, bounded retained memory and no stale PCM after reset. Measure callback duration, underruns, wakeups, copies, allocations and added delay.
- Test encoder targets and refresh acceptance under partial fan-out, loss of a keyframe branch, blocked writes, a shrinking budget and detach during hardware work. Prove no duplicate encodes, packet commits, subscriptions or stale control.
- Exercise no-codec packet builds, generated clients, browser interop and the existing qualification cases under #324. A missing required field, unresolved ordering difference or unsupported essential operation keeps that scope open. Add a new primitive only after demonstrating why a typed port, adapter or owner cannot express it.
