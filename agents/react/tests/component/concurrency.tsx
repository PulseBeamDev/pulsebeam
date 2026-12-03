import assert from "node:assert/strict";
import {
  startTransition,
  StrictMode,
  Suspense,
  useEffect,
  useLayoutEffect,
} from "react";
import { createRoot } from "react-dom/client";
import {
  Audio,
  Data,
  Video,
  useAgent,
  usePublish,
  useSubscribe,
} from "../../src/index.js";
import { useCapture, type CaptureResult } from "../../src/index.js";
import {
  Agent,
  AgentStatus,
  LocalVideoTrack,
  RemoteVideoTrack,
  RemoteAudioTrack,
  RemoteDataTrack,
  VideoSource,
} from "@pulsebeam/web";
import { publishableVideoSource } from "../../src/sources.js";
import { captures, deferred, flush, stream } from "./platform.js";

export async function concurrentRender() {
  const preview = stream();
  const acquired = stream();
  const publish = LocalVideoTrack.prototype.publish;
  const videoSubscribe = RemoteVideoTrack.prototype.subscribe;
  const audioSubscribe = RemoteAudioTrack.prototype.subscribe;
  const dataSubscribe = RemoteDataTrack.prototype.subscribe;
  let claims = 0;
  LocalVideoTrack.prototype.publish = function (...args) {
    claims++;
    return publish.call(this, ...args);
  };
  RemoteVideoTrack.prototype.subscribe = function (...args) {
    claims++;
    return videoSubscribe.call(this, ...args);
  };
  RemoteAudioTrack.prototype.subscribe = function (...args) {
    claims++;
    return audioSubscribe.call(this, ...args);
  };
  RemoteDataTrack.prototype.subscribe = function (...args) {
    claims++;
    return dataSubscribe.call(this, ...args);
  };
  const playback = deferred<void>();
  const never = new Promise<void>(() => {});
  const input = VideoSource.fromTrack(
    preview.getVideoTracks()[0] as unknown as MediaStreamTrack,
  );
  const source = publishableVideoSource({ kind: "video" }, input);
  let current: CaptureResult;
  let suspended = false;
  let committedFailures = 0;
  let abandonedFailures = 0;
  const originalPlay = HTMLMediaElement.prototype.play;
  HTMLMediaElement.prototype.play = () => playback.promise;
  function Suspend(): never {
    suspended = true;
    throw never;
  }
  function Probe({ speculative }: { speculative: boolean }) {
    const agent = useAgent({
      endpoint: "http://localhost",
      token: "abandoned",
    });
    return <CommittedProbe agent={agent} speculative={speculative} />;
  }
  function CommittedProbe({
    agent,
    speculative,
  }: {
    agent: Agent;
    speculative: boolean;
  }) {
    usePublish(speculative ? agent.video("camera") : null, source);
    const messages = agent
      .room("selected-room")
      .participant("alice")
      .data("messages");
    const remote = agent
      .room("selected-room")
      .participant("alice")
      .video("camera");
    const video = useSubscribe(speculative ? remote : null);
    const audio = useSubscribe(
      speculative
        ? agent.room("selected-room").participant("alice").audio("microphone")
        : null,
    );
    const capture = useCapture("device", {
      video: { width: speculative ? 1280 : 640 },
      audio: false,
    });
    useLayoutEffect(() => {
      current = capture;
    }, [capture]);
    return (
      <>
        <Video
          source={source}
          onPlaybackError={() => {
            if (speculative) abandonedFailures++;
            else committedFailures++;
          }}
        />
        {speculative && (
          <>
            <Audio source={audio} />
            <Data
              track={messages}
              onEvent={() => {
                abandonedFailures++;
              }}
            />
            <Video source={video} />
            <Suspend />
          </>
        )}
      </>
    );
  }
  const host = document.createElement("div");
  document.body.append(host);
  const root = createRoot(host);
  try {
    await flush(() =>
      root.render(
        <Suspense fallback={null}>
          <Probe speculative={false} />
        </Suspense>,
      ),
    );
    let request: Promise<void>;
    await flush(() => {
      request = current!.request();
    });
    const pending = captures.at(-1)!;
    await flush(() =>
      startTransition(() =>
        root.render(
          <Suspense fallback={null}>
            <Probe speculative />
          </Suspense>,
        ),
      ),
    );
    assert.equal(
      suspended,
      true,
      "speculative render actually reached suspension",
    );
    assert.equal(claims, 0, "lookup and abandoned owners acquire no resources");
    await flush(() => {
      pending.resolve(acquired);
      playback.reject(new DOMException("blocked", "NotAllowedError"));
    });
    await request!;
    assert.equal(
      current!.status,
      "active",
      "abandoned options do not cancel committed capture",
    );
    assert.equal(committedFailures, 1);
    assert.equal(
      abandonedFailures,
      0,
      "abandoned callback never handles committed playback",
    );
  } finally {
    await flush(() => root.unmount());
    await flush();
    acquired.getTracks().forEach((track) => track.stop());
    assert.ok(
      acquired.getTracks().every((track) => track.readyState === "ended"),
    );
    await input.close();
    LocalVideoTrack.prototype.publish = publish;
    RemoteVideoTrack.prototype.subscribe = videoSubscribe;
    RemoteAudioTrack.prototype.subscribe = audioSubscribe;
    RemoteDataTrack.prototype.subscribe = dataSubscribe;
    HTMLMediaElement.prototype.play = originalPlay;
    host.remove();
  }
}

export async function agentRenderOwnership() {
  const never = new Promise<never>(() => {});
  const rendered = new Map<string, Set<Agent>>();
  const opened = new Set<Agent>();
  const committed = new Set<Agent>();
  const updates = Agent.prototype.updates;
  Agent.prototype.updates = function () {
    opened.add(this);
    return updates.call(this);
  };
  let platformProbes = 0;
  const peer = Object.getOwnPropertyDescriptor(globalThis, "RTCPeerConnection");
  Object.defineProperty(globalThis, "RTCPeerConnection", {
    configurable: true,
    get() {
      platformProbes++;
      return undefined;
    },
  });
  function Probe({ token, suspend }: { token: string; suspend: boolean }) {
    const agent = useAgent({ endpoint: "http://localhost", token });
    const owners = rendered.get(token) ?? new Set<Agent>();
    owners.add(agent);
    rendered.set(token, owners);
    useEffect(() => {
      committed.add(agent);
      agent.join("room");
    }, [agent]);
    if (suspend) throw never;
    return <output>{token}</output>;
  }
  const host = document.createElement("div");
  const root = createRoot(host);
  const render = (token: string, suspend: boolean) =>
    root.render(
      <StrictMode>
        <Suspense fallback={<output>waiting</output>}>
          <Probe key={token} token={token} suspend={suspend} />
        </Suspense>
      </StrictMode>,
    );
  try {
    await flush(() => render("initially-suspended", true));
    assert.equal(host.textContent, "waiting");
    const discarded = rendered.get("initially-suspended");
    assert.ok(discarded?.size);
    assert.equal(opened.size, 0);
    assert.equal(committed.size, 0);
    assert.equal(platformProbes, 0);
    for (const agent of discarded)
      assert.equal(agent.state().status, AgentStatus.Idle);

    await flush(() => render("A", false));
    assert.equal(host.textContent, "A");
    const [first] = committed;
    assert.ok(first && rendered.get("A")?.has(first));
    assert.deepEqual([...opened], [first]);
    const originalState = first.state();
    const committedProbes = platformProbes;
    await flush(() => startTransition(() => render("B", true)));
    const abandoned = rendered.get("B");
    assert.ok(abandoned?.size, "B actually rendered before it was abandoned");
    await flush(() => render("A", false));
    assert.equal(host.textContent, "A");
    assert.deepEqual([...committed], [first]);
    assert.deepEqual([...opened], [first]);
    assert.equal(first.state(), originalState);
    assert.equal(platformProbes, committedProbes);
    for (const agent of abandoned) {
      assert.notEqual(agent, first);
      assert.equal(agent.state().status, AgentStatus.Idle);
    }
    await flush(() => root.unmount());
    assert.equal(first.state().status, AgentStatus.Closed);
  } finally {
    await flush(() => root.unmount());
    Agent.prototype.updates = updates;
    if (peer) Object.defineProperty(globalThis, "RTCPeerConnection", peer);
    else Reflect.deleteProperty(globalThis, "RTCPeerConnection");
  }
}
