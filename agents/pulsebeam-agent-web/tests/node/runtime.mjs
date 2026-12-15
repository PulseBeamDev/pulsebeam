import assert from "node:assert/strict";
import { Track } from "./platform.mjs";
import { retiredPeer } from "./retired-peer.mjs";

// Use the packaged entrypoint through a browser-targeted bundle. Only the
// external media input is modeled; ownership and cursors execute in real WASM.
const Instance = WebAssembly.Instance;
let instances = 0;
WebAssembly.Instance = new Proxy(Instance, {
  construct(target, args, newTarget) {
    instances++;
    return Reflect.construct(target, args, newTarget);
  },
});
const sdk = await import("../../node-sdk.mjs").finally(() => {
  WebAssembly.Instance = Instance;
});
const {
  Agent,
  AgentError,
  AgentStatus,
  CollectionStatus,
  ErrorCode,
  LogLevel,
  PipeStatus,
  VideoCodec,
  VideoSource,
  WatchStatus,
} = sdk;
const config = { endpoint: "http://localhost", token: "node-exact-owners" };
const rejectedWith = (code) => (error) =>
  AgentError.Operation.instanceOf(error) && error.inner.info.code === code;
const secret = "private-test-token";
assert.throws(
  () => new Agent({ endpoint: "invalid-endpoint", token: secret }),
  (error) =>
    rejectedWith(ErrorCode.InvalidArgument)(error) &&
    !String(error).includes(secret) &&
    !error.inner.info.message.includes(secret),
);

{
  const probes = [];
  const globals = new Map();
  const schedule = globalThis.queueMicrotask;
  let scheduled = 0;
  for (const name of ["Window", "RTCPeerConnection", "navigator"]) {
    globals.set(name, Object.getOwnPropertyDescriptor(globalThis, name));
    Object.defineProperty(globalThis, name, {
      configurable: true,
      get() {
        probes.push(name);
        return undefined;
      },
    });
  }
  globalThis.queueMicrotask = (callback) => {
    scheduled++;
    return schedule(callback);
  };
  try {
    const dormant = new Agent({ ...config, logLevel: LogLevel.Trace });
    const initial = dormant.state();
    const room = dormant.room("dormant-room");
    const remote = room.participant("peer").video("camera");
    assert.equal(dormant.state(), initial);
    assert.equal(dormant.room("dormant-room"), room);
    assert.equal(room.participant("peer").video("camera"), remote);
    assert.throws(
      () => dormant.join(""),
      rejectedWith(ErrorCode.InvalidArgument),
    );
    assert.throws(
      () => dormant.renew(""),
      rejectedWith(ErrorCode.InvalidArgument),
    );
    const cursor = dormant.updates();
    assert.equal(
      scheduled,
      0,
      "construction and observation never schedule the worker",
    );
    assert.deepEqual(probes, []);
    await dormant.close();
    const closed = dormant.state();
    assert.equal(closed.status, AgentStatus.Closed);
    assert.equal(dormant.state(), closed);
    assert.deepEqual(await cursor.next(), closed);
    assert.equal(await cursor.next(), undefined);
    assert.deepEqual(
      probes,
      [],
      "closing while dormant never queries the browser",
    );
  } finally {
    globalThis.queueMicrotask = schedule;
    for (const [name, descriptor] of globals) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor);
      else delete globalThis[name];
    }
  }
}

const agent = new Agent(config);
const independent = new Agent(config);
assert.equal(
  instances,
  1,
  "independent generated Agents share page-local WASM initialization",
);
assert.ok(agent instanceof Agent);
assert.equal(agent.state().status, AgentStatus.Idle);
assert.notEqual(
  agent.state(),
  independent.state(),
  "snapshots are scoped to their owners",
);
await independent.close();

const initial = agent.state();
assert.ok(Object.isFrozen(initial));
assert.throws(() => agent.renew(""), rejectedWith(ErrorCode.InvalidArgument));
assert.throws(
  () => agent.join("bad\0room"),
  rejectedWith(ErrorCode.InvalidArgument),
);
assert.equal(agent.state(), initial, "invalid intent does not change state");
const first = agent.updates();
const second = agent.updates();
assert.deepEqual(await first.next(), initial);
assert.deepEqual(await second.next(), initial);
const opening = first.next();
await assert.rejects(first.next(), rejectedWith(ErrorCode.Conflict));
agent.renew("replacement-token");
const renewed = agent.state();
assert.ok(
  renewed.desiredCredentialRevision > initial.desiredCredentialRevision,
);
assert.deepEqual(await opening, renewed);
assert.equal(agent.state(), renewed);
const interrupted = first.next();
first.close();
assert.equal(await interrupted, undefined);
assert.deepEqual(await second.next(), renewed);
const additional = Array.from({ length: 31 }, () => agent.updates());
assert.throws(() => agent.updates(), rejectedWith(ErrorCode.CapacityExceeded));
for (const cursor of additional) cursor.close();

const room = agent.room("pinned-room");
const peer = room.participant("peer");
assert.equal(agent.room("pinned-room"), room);
assert.notEqual(independent.room("pinned-room"), room);
assert.notEqual(agent.room("Pinned-room"), room);
const discarded = room.participant("temporary");
const child = discarded.data("value");
child.uniffiDestroy();
const renewedChild = discarded.data("value");
assert.notEqual(renewedChild, child);
discarded.uniffiDestroy();
assert.throws(() => discarded.data("value"));
const successor = room.participant("temporary");
assert.notEqual(successor, discarded);
assert.notEqual(successor.data("value"), renewedChild);
discarded.uniffiDestroy();
assert.equal(room.participant("temporary"), successor);
assert.equal(room.participant("peer"), peer);
assert.equal(peer.video("camera"), peer.video("camera"));
assert.notEqual(peer.video("camera"), peer.audio("camera"));
assert.notEqual(peer.video("camera"), agent.video("camera"));
assert.equal(peer.data("events").selector().room, "pinned-room");
assert.equal(
  agent.state().status,
  AgentStatus.Idle,
  "lookup never selects a room",
);

const remoteVideo = peer.video("camera");
const remoteAudio = peer.audio("microphone");
for (const remote of [remoteVideo, remoteAudio]) {
  assert.throws(
    () => remote.subscribe({ jitterBufferTarget: Number.NaN }),
    rejectedWith(ErrorCode.InvalidArgument),
  );
}
const videoSubscription = remoteVideo.subscribe({ jitterBufferTarget: 0 });
const audioSubscription = remoteAudio.subscribe({ jitterBufferTarget: 25.5 });
const videoBeforeInvalid = videoSubscription.state();
assert.equal(videoBeforeInvalid.localEnabled, true);
assert.throws(
  () => videoSubscription.configure({ visible: false, jitterBufferTarget: -1 }),
  rejectedWith(ErrorCode.InvalidArgument),
);
assert.deepEqual(videoSubscription.state(), videoBeforeInvalid);
assert.throws(
  () => audioSubscription.configure({ jitterBufferTarget: Infinity }),
  rejectedWith(ErrorCode.InvalidArgument),
);
videoSubscription.configure({ visible: false, jitterBufferTarget: 4000 });
assert.equal(videoSubscription.state().localEnabled, false);
videoSubscription.configure({});
assert.equal(videoSubscription.state().localEnabled, true);
audioSubscription.configure({ jitterBufferTarget: 0 });
audioSubscription.configure();
await videoSubscription.close();
await audioSubscription.close();
assert.equal(audioSubscription.state().closed, true);

const videos = room.video({ trackId: "camera" }).subscribe();
const audio = room.audio().subscribe();
assert.equal(audio.state().status, CollectionStatus.Waiting);
assert.deepEqual(audio.state().tracks, []);
assert.ok(Object.isFrozen(audio.state().tracks));
const membership = videos.updates();
assert.deepEqual(await membership.next(), videos.state());
const nextMembership = membership.next();
await videos.close();
assert.equal((await nextMembership).status, CollectionStatus.Closed);
assert.equal(await membership.next(), undefined);
assert.equal(audio.state().status, CollectionStatus.Waiting);
await audio.close();
assert.throws(
  () => room.video({ participantId: "" }).subscribe(),
  rejectedWith(ErrorCode.InvalidArgument),
);

const watch = room.watch();
assert.equal(watch.state().status, WatchStatus.Loading);
assert.equal(
  watch.state().page,
  undefined,
  "pending is not an empty admitted page",
);
const cursorBytes = Uint8Array.from({ length: 32 }, (_, index) => index);
const continuation = room.watch({ limit: 9, cursor: cursorBytes });
cursorBytes.fill(255);
assert.equal(
  continuation.state().cursor[1],
  1,
  "owner does not alias the caller's cursor",
);
continuation.state().cursor.fill(0);
assert.equal(
  continuation.state().cursor[1],
  1,
  "cached scope bytes are private",
);
const watchUpdates = watch.updates();
assert.equal((await watchUpdates.next()).status, WatchStatus.Loading);
const watching = watchUpdates.next();
watchUpdates.close();
assert.equal(await watching, undefined);
assert.equal(
  watch.state().status,
  WatchStatus.Loading,
  "closing a cursor leaves its watch open",
);
const watchCapacity = Array.from({ length: 6 }, () => room.watch());
assert.throws(() => room.watch(), rejectedWith(ErrorCode.CapacityExceeded));
await watch.close();
const reuse = room.watch();
assert.equal(watch.state().status, WatchStatus.Closed);
assert.equal(reuse.state().status, WatchStatus.Loading);
await Promise.all([
  reuse.close(),
  continuation.close(),
  ...watchCapacity.map((owner) => owner.close()),
]);

const local = agent.video("camera");
const borrowed = new Track("video");
const capture = VideoSource.fromTrack(borrowed);
const publication = local.publish();
assert.throws(() => local.publish(), rejectedWith(ErrorCode.Conflict));
const pipe = capture.pipeTo(publication);
const publicationUpdates = publication.updates();
const published = publication.state();
assert.throws(
  () => publication.configure({ enabled: false, codec: VideoCodec.Av1 }),
  rejectedWith(ErrorCode.Unsupported),
);
assert.equal(
  publication.state(),
  published,
  "rejected codec change preserves accepted settings",
);
assert.ok(Object.isFrozen(published.configuration));
assert.deepEqual(await publicationUpdates.next(), published);
const changing = publicationUpdates.next();
publication.configure({ enabled: false });
const configured = publication.state();
assert.equal(configured.configuration.enabled, false);
let changed = await changing;
if (changed.observationRevision < configured.observationRevision) {
  // Attaching the input can report demand before the configuration change.
  assert.equal(changed.forwardingRequested, true);
  assert.equal(
    changed.configuration.desiredRevision,
    published.configuration.desiredRevision,
  );
  assert.equal(publication.state(), configured);
  changed = await publicationUpdates.next();
}
assert.ok(Object.isFrozen(changed.configuration));
assert.equal(
  changed.configuration.desiredRevision,
  configured.configuration.desiredRevision,
);
assert.equal(changed.configuration.enabled, false);
assert.equal(
  borrowed.enabled,
  true,
  "muting a publication does not mute capture",
);
const releasing = publicationUpdates.next();
await publication.close();
assert.equal((await releasing).closed, true);
assert.equal(await publicationUpdates.next(), undefined);
assert.equal(pipe.state().status, PipeStatus.Closed);
assert.equal(pipe.state(), pipe.state());
assert.equal(capture.previewTrack(), borrowed);
const replacement = local.publish();
assert.notEqual(
  replacement,
  publication,
  "a closed label can acquire a fresh publication",
);
assert.equal(replacement.state().configuration.enabled, true);
const failureCursor = replacement.updates();
assert.equal((await failureCursor.next()).inputError, undefined);
const originalClone = borrowed.clone;
borrowed.clone = () => {
  throw new Error("private track details");
};
const brokenPipe = capture.pipeTo(replacement);
let failure;
do {
  failure = await failureCursor.next();
  assert.equal(failure.closed, false);
} while (!failure.inputError);
assert.equal(failure.inputError.code, ErrorCode.Internal);
assert(!failure.inputError.message.includes("private track details"));
assert.equal(failure.configuration.error, undefined);
assert.equal(failure.admission.error, undefined);
assert.equal(brokenPipe.state().status, PipeStatus.Unavailable);
assert.equal("error" in brokenPipe.state(), false);
await brokenPipe.close();
assert.equal((await failureCursor.next()).inputError, undefined);
borrowed.clone = originalClone;
const recoveredPipe = capture.pipeTo(replacement);
const recovered = recoveredPipe.updates();
while ((await recovered.next()).status === PipeStatus.Pending) {}
assert.equal(recoveredPipe.state().status, PipeStatus.Available);
assert.equal(replacement.state().inputError, undefined);
recovered.close();
failureCursor.close();
await replacement.close();
await capture.close();
assert.equal(
  capture.previewTrack(),
  undefined,
  "closed sources cannot produce preview input",
);
assert.equal(
  borrowed.readyState,
  "live",
  "closing the borrowed source never stops capture",
);

const packets = agent.data("Radar");
assert.throws(
  () => packets.publishPackets({ clockRate: 44100 }),
  rejectedWith(ErrorCode.InvalidArgument),
);
const publisher = packets.publishPackets({ clockRate: 48000 });
const listener = peer.data("Radar").subscribePackets();
const input = {
  payload: Uint8Array.of(0, 255, 191),
  timestamp: 0xfffffff0,
  marker: true,
  descriptor: undefined,
  captureTime: new Uint8Array(8).fill(3),
};
const rejected = publisher.submit(input);
assert.equal(rejected.reason, ErrorCode.NotReady);
assert.deepEqual(rejected.packet, input);
input.payload.fill(1);
input.captureTime.fill(0);
assert.deepEqual(rejected.packet.payload, Uint8Array.of(0, 255, 191));
assert.deepEqual(rejected.packet.captureTime, new Uint8Array(8).fill(3));
const reading = listener.next();
await assert.rejects(listener.next(), rejectedWith(ErrorCode.Conflict));
await listener.close();
assert.equal(await reading, undefined);
assert.equal(await listener.next(), undefined);
const feedback = publisher.next();
await publisher.close();
assert.equal(await feedback, undefined);
assert.equal(publisher.submit(input).reason, ErrorCode.Closed);
const pendingPacket = peer.data("radar").subscribePackets().next();

const stream = peer.data("events").subscribe();
const pendingData = stream.next();
await assert.rejects(stream.next(), rejectedWith(ErrorCode.Conflict));
const closing = second.next();
await agent.close();
assert.equal(await pendingData, undefined);
assert.equal(await pendingPacket, undefined);
assert.equal(stream.state().closed, true);
assert.equal((await closing).status, AgentStatus.Closed);
assert.equal(await second.next(), undefined);
assert.throws(() => agent.join("after-close"), rejectedWith(ErrorCode.Closed));
await agent.close();

await retiredPeer(sdk, config);

{
  const agent = new Agent(config);
  const subscription = agent
    .room("playback")
    .participant("peer")
    .video("camera")
    .subscribe();
  const state = subscription.state.bind(subscription);
  let available = false;
  subscription.state = () => ({
    ...state(),
    sourceStatus: available
      ? sdk.SubscriptionSourceStatus.Available
      : state().sourceStatus,
  });
  const observations = [];
  subscription.playbackOutput = ({ signal }) =>
    new Promise((resolve, reject) => {
      observations.push({ signal, resolve, reject });
    });
  const element = new EventTarget();
  let plays = 0;
  element.play = async () => {
    plays++;
  };
  const errors = [];
  let blocked;
  const attachment = sdk.attachMedia(
    subscription,
    "video",
    element,
    false,
    (info, retry) => {
      blocked = { info, retry };
    },
    (error) => errors.push(error),
  );
  const settle = async () => {
    for (let i = 0; i < 24; i++) await Promise.resolve();
  };
  try {
    await settle();
    assert.equal(observations.length, 1);
    await assert.rejects(
      attachment.retryPlayback(),
      rejectedWith(ErrorCode.NotReady),
    );
    assert.equal(plays, 0);
    const info = {
      code: ErrorCode.PlaybackFailed,
      message: "Unable to clone for playback",
    };
    available = true;
    observations[0].reject(AgentError.Operation.new({ info }));
    await settle();
    assert.equal(blocked.info, info);
    assert.equal(
      observations.length,
      1,
      "a rejected acquisition is not retried without a new decision",
    );
    const retry = blocked.retry();
    await settle();
    assert.equal(observations.length, 2);
    const track = new Track();
    const closeFailure = new Error("view lease cleanup failed");
    observations[1].resolve({
      track: () => track,
      close: async () => {
        track.stop();
        throw closeFailure;
      },
    });
    await retry;
    assert.equal(plays, 1);
    assert.deepEqual(element.srcObject.getTracks(), [track]);
    element.play = async () => {
      plays++;
      throw new DOMException("gesture required", "NotAllowedError");
    };
    await assert.rejects(
      attachment.retryPlayback(),
      rejectedWith(ErrorCode.PlaybackBlocked),
    );
    const retiredRetry = blocked.retry;
    // A remote lease can be stopped without dispatching an ended event.
    track.stop();
    await assert.rejects(retiredRetry(), rejectedWith(ErrorCode.Superseded));
    assert.equal(plays, 2);
    await assert.rejects(attachment.close(), (error) => error === closeFailure);
    assert.equal(track.readyState, "ended");
    assert.equal(element.srcObject, null);
    assert.deepEqual(errors, []);
    assert.equal(subscription.state().closed, false);
  } finally {
    for (const { resolve } of observations) resolve(undefined);
    await attachment.close().catch(() => {});
    await subscription.close();
    await agent.close();
  }
}
