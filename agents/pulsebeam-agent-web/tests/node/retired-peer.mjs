import assert from "node:assert/strict";
import { setImmediate } from "node:timers/promises";
import { Track } from "./platform.mjs";

function deferred() {
  let resolve;
  const promise = new Promise((done) => (resolve = done));
  return { promise, resolve };
}

async function reached(step, promise) {
  let timer;
  try {
    return await Promise.race([
      promise,
      new Promise((_, reject) => {
        timer = setTimeout(
          () => reject(new Error(`not reached: ${step}`)),
          8000,
        );
      }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

class RemoteTrack extends Track {
  endedListeners = new Set();
  addEventListener(type, listener) {
    super.addEventListener(type, listener);
    if (type === "ended") this.endedListeners.add(listener);
  }
  removeEventListener(type, listener) {
    super.removeEventListener(type, listener);
    if (type === "ended") this.endedListeners.delete(listener);
  }
}

export async function retiredPeer({ Agent, AgentStatus, ErrorCode }, config) {
  const peers = [];
  const firstOffer = deferred();
  const replacementOffer = deferred();
  const request = deferred();
  const response = deferred();
  let requests = 0;
  const sdp = [
    "v=0",
    "m=audio 9 UDP/TLS/RTP/SAVPF 111",
    "a=mid:audio",
    "a=inactive",
    "a=rtpmap:111 opus/48000/2",
    "m=application 9 UDP/DTLS/SCTP webrtc-datachannel",
    "a=mid:data",
  ].join("\r\n");

  class Peer {
    connectionState = "new";
    localApplied = deferred();

    constructor() {
      peers.push(this);
    }
    createDataChannel(label, options) {
      return { label, ...options, close() {} };
    }
    addTransceiver(kind, { direction }) {
      assert.equal(kind, "audio");
      assert.equal(direction, "inactive");
      return new RTCRtpTransceiver();
    }
    async createOffer() {
      return { type: "offer", sdp };
    }
    setLocalDescription(offer) {
      this.offer = offer;
      (peers[0] === this ? firstOffer : replacementOffer).resolve(this);
      return this.localApplied.promise;
    }
    get localDescription() {
      return this.offer;
    }
    deliverTrack(track) {
      this.ontrack?.({ track, transceiver: { mid: "reused-mid" } });
    }
    fail() {
      this.connectionState = "failed";
      this.onconnectionstatechange(new Event("connectionstatechange"));
    }
    close() {
      this.connectionState = "closed";
    }
  }

  // Model only external browser I/O. The generated Agent and WASM decide
  // which attempt to retire, when to retry, and how to close pending owners.
  const originalFetch = globalThis.fetch;
  Object.assign(globalThis, {
    RTCRtpTransceiver: class {},
    Window: class {
      static [Symbol.hasInstance](value) {
        return value === globalThis;
      }
    },
    fetch(input) {
      ++requests;
      request.resolve({ method: input.method, signal: input.signal });
      return response.promise;
    },
  });

  const agent = new Agent(config);
  try {
    const owned = agent.video("camera").publish();
    const states = agent.updates();
    let observed = await states.next();
    assert.equal(observed.status, AgentStatus.Idle);
    async function failedWith(code) {
      for (;;) {
        const next = await reached("initialization outcome", states.next());
        assert(next.observationRevision > observed.observationRevision);
        observed = next;
        if (next.status === AgentStatus.Failed && next.error?.code === code) {
          return next;
        }
      }
    }

    agent.join("retry-room");
    const unsupported = await failedWith(ErrorCode.Unsupported);
    assert.equal(requests, 0);
    assert.equal(owned.state().closed, false);
    assert.equal(owned.state().error, undefined);

    globalThis.RTCPeerConnection = class {
      constructor() {
        throw new DOMException("untrusted peer details", "SecurityError");
      }
    };
    agent.join("retry-room");
    assert(agent.state().desiredJoinRevision > unsupported.desiredJoinRevision);
    assert.equal(agent.state().error.code, ErrorCode.Unsupported);
    const unavailable = await failedWith(ErrorCode.InitializationFailed);
    assert(!unavailable.error.message.includes("untrusted peer details"));
    assert.equal(owned.state().closed, false);

    globalThis.RTCPeerConnection = Peer;
    // An accepted join followed by a same-stack close must not poll its worker.
    const canceled = new Agent(config);
    canceled.join("retry-room");
    await canceled.close();
    await setImmediate();
    assert.equal(peers.length, 0);
    assert.equal(requests, 0);

    const remote = agent.room("retry-room").participant("peer").video("camera");
    const options = {
      visible: true,
      height: 360,
      minHeight: 0,
      minFps: 15,
      priority: 10,
    };
    const old = remote.subscribe(options);
    const oldOutput = old.playbackOutput().then(
      () => "unexpected output",
      (error) => error.inner?.info.code,
    );
    agent.join("retry-room");
    const first = await reached("first local description", firstOffer.promise);
    assert(agent.state().desiredJoinRevision > unavailable.desiredJoinRevision);
    assert.equal(owned.state().closed, false);
    assert.equal(owned.state().error, undefined);
    const original = new RemoteTrack();
    first.deliverTrack(original);
    assert.equal(
      original.endedListeners.size,
      1,
      "live peer owns its track listener",
    );

    first.fail();
    const replacement = await reached(
      "retry local description",
      replacementOffer.promise,
    );
    assert.notEqual(replacement, first);
    assert.equal(first.connectionState, "closed");
    assert.equal(
      original.endedListeners.size,
      0,
      "retirement releases the old track listener",
    );
    await old.close();
    assert.equal(await reached("closed output", oldOutput), ErrorCode.Closed);
    const current = remote.subscribe(options);
    let settled = false;
    const currentOutput = current.playbackOutput().then(
      () => ((settled = true), "unexpected output"),
      (error) => ((settled = true), error.inner?.info.code),
    );

    const stale = new RemoteTrack();
    first.deliverTrack(stale);
    first.localApplied.resolve();
    await setImmediate();
    const fresh = new RemoteTrack();
    replacement.deliverTrack(fresh);
    assert.equal(
      stale.endedListeners.size,
      0,
      "queued old-peer track is not retained",
    );
    assert.equal(
      fresh.endedListeners.size,
      1,
      "the live peer still receives track callbacks",
    );
    assert.equal(
      requests,
      0,
      "stale completion cannot start a browser request",
    );
    assert.equal(
      settled,
      false,
      "old browser work cannot settle the replacement output",
    );

    replacement.localApplied.resolve();
    const post = await reached("replacement browser request", request.promise);
    assert.equal(post.method, "POST");
    assert.equal(post.signal.aborted, false);
    agent.leave();
    assert.equal(agent.state().desiredRoom, undefined);
    assert.equal(agent.state().error, undefined);
    assert.equal(
      owned.state().closed,
      false,
      "leave preserves owned publication",
    );
    states.close();
    await agent.close();
    assert.equal(post.signal.aborted, true);
    assert.equal(fresh.endedListeners.size, 0);
    assert.equal(
      await reached("replacement output closes", currentOutput),
      ErrorCode.Closed,
    );
    replacement.deliverTrack(stale);
    response.resolve(new Response(null, { status: 403 }));
    await setImmediate();
    assert.equal(stale.endedListeners.size, 0);
    assert.equal(requests, 1, "no browser request can restart after close");
    assert.equal(agent.state().status, AgentStatus.Closed);
  } finally {
    await agent.close();
    for (const peer of peers) peer.localApplied.resolve();
    response.resolve(new Response(null, { status: 403 }));
    globalThis.fetch = originalFetch;
    delete globalThis.Window;
    delete globalThis.RTCPeerConnection;
    delete globalThis.RTCRtpTransceiver;
  }
}
