import assert from "node:assert/strict";
import { Component, StrictMode, useEffect, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import {
  Agent,
  AgentError,
  AgentStatus,
  ErrorCode,
  LogLevel,
} from "@pulsebeam/web";
import { useAgent } from "../../src/index.js";
import { flush } from "./platform.js";

class Boundary extends Component<
  { children: ReactNode; onError(error: Error): void },
  { failed: boolean }
> {
  state = { failed: false };
  static getDerivedStateFromError() {
    return { failed: true };
  }
  componentDidCatch(error: Error) {
    this.props.onError(error);
  }
  render() {
    return this.state.failed ? null : this.props.children;
  }
}

export async function agentCreationFailure() {
  let failure: Error | undefined;
  function InvalidAgent() {
    useAgent({ endpoint: "http://localhost", token: " " });
    return <output>unexpected Agent</output>;
  }
  const root = createRoot(document.createElement("div"));
  await flush(() =>
    root.render(
      <Boundary onError={(error) => (failure = error)}>
        <InvalidAgent />
      </Boundary>,
    ),
  );
  assert.ok(failure && AgentError.Operation.instanceOf(failure));
  assert.equal(failure.inner.info.code, ErrorCode.InvalidArgument);
  await flush(() => root.unmount());
}

export async function agentStartupFailureIsObservable() {
  const renders: { agent: Agent; status: AgentStatus }[] = [];
  const failures: Error[] = [];
  const descriptor = Object.getOwnPropertyDescriptor(
    globalThis,
    "RTCPeerConnection",
  );
  Object.defineProperty(globalThis, "RTCPeerConnection", {
    value: undefined,
    configurable: true,
  });
  function Join({ agent }: { agent: Agent }) {
    useEffect(() => agent.join("room"), [agent]);
    return null;
  }
  function Room() {
    const agent = useAgent({ endpoint: "http://localhost", token: "observer" });
    const state = agent.state();
    renders.push({ agent, status: state.status });
    return (
      <>
        <Join agent={agent} />
        <output>{state.error?.code}</output>
      </>
    );
  }
  const host = document.createElement("div");
  const root = createRoot(host);
  try {
    await flush(() =>
      root.render(
        <Boundary onError={(error) => failures.push(error)}>
          <Room />
        </Boundary>,
      ),
    );
    assert.deepEqual(failures, []);
    const first = renders[0];
    assert.ok(Agent.instanceOf(first.agent));
    assert.equal(first.status, AgentStatus.Idle);
    assert.equal(renders.at(-1)?.status, AgentStatus.Failed);
    assert.ok(renders.every(({ agent }) => agent === first.agent));
    assert.equal(host.textContent, String(ErrorCode.Unsupported));
    assert.equal(first.agent.state().error?.code, ErrorCode.Unsupported);
  } finally {
    await flush(() => root.unmount());
    if (descriptor)
      Object.defineProperty(globalThis, "RTCPeerConnection", descriptor);
    else Reflect.deleteProperty(globalThis, "RTCPeerConnection");
  }
}

export async function agentObservationSetupFailure() {
  const expected = AgentError.Operation.new({
    info: {
      code: ErrorCode.CapacityExceeded,
      message: "Agent observation capacity exhausted",
    },
  });
  let observed: Agent | undefined;
  let failure: { error: Error; closed: boolean } | undefined;
  const updates = Agent.prototype.updates;
  Agent.prototype.updates = function () {
    observed = this;
    throw expected;
  };
  function Room() {
    useAgent({ endpoint: "http://localhost", token: "observer" });
    return <output>Active Agent</output>;
  }
  const root = createRoot(document.createElement("div"));
  try {
    await flush(() =>
      root.render(
        <Boundary
          onError={(error) => {
            failure = {
              error,
              closed: observed?.state().status === AgentStatus.Closed,
            };
          }}
        >
          <Room />
        </Boundary>,
      ),
    );
    assert.deepEqual(failure, { error: expected, closed: false });
    assert.equal(
      observed?.state().status,
      AgentStatus.Closed,
      "actual unmount closes the Agent",
    );
  } finally {
    await flush(() => root.unmount());
    Agent.prototype.updates = updates;
  }
}

export async function strictAgentOwnership() {
  const close = Agent.prototype.close;
  const renew = Agent.prototype.renew;
  const setLogging = Agent.prototype.setLogging;
  const closed: Agent[] = [];
  const renewals: string[] = [];
  const levels: LogLevel[] = [];
  Agent.prototype.close = function (...args) {
    closed.push(this);
    return close.call(this, ...args);
  };
  Agent.prototype.renew = function (token) {
    renewals.push(token);
    return renew.call(this, token);
  };
  Agent.prototype.setLogging = function (level) {
    levels.push(level);
    return setLogging.call(this, level);
  };
  const failures: Error[] = [];
  let current!: Agent;
  let setups = 0;
  let cleanups = 0;
  function Owner({
    endpoint,
    token,
    logLevel,
  }: {
    endpoint: string;
    token: string;
    logLevel: LogLevel;
  }) {
    current = useAgent({ endpoint, token, logLevel });
    useEffect(() => {
      setups++;
      return () => {
        cleanups++;
      };
    }, []);
    return null;
  }
  const root = createRoot(document.createElement("div"));
  const render = (
    key: string,
    endpoint: string,
    token: string,
    logLevel: LogLevel,
  ) =>
    root.render(
      <StrictMode>
        <Boundary onError={(error) => failures.push(error)}>
          <Owner
            key={key}
            endpoint={endpoint}
            token={token}
            logLevel={logLevel}
          />
        </Boundary>
      </StrictMode>,
    );
  const firstEndpoint = "http://localhost/first";
  const secondEndpoint = "http://localhost/second";
  try {
    await flush(() => render("first", firstEndpoint, "token", LogLevel.Info));
    const first = current;
    const initial = first.state();
    assert.ok(Agent.instanceOf(first));
    assert.equal(setups, 2);
    assert.equal(cleanups, 1);
    assert.deepEqual(closed, []);
    assert.deepEqual(renewals, []);
    assert.deepEqual(levels, []);
    assert.equal(initial.status, AgentStatus.Idle);

    await flush(() =>
      render("first", firstEndpoint, "renewed", LogLevel.Trace),
    );
    await flush(() =>
      render("first", firstEndpoint, "renewed", LogLevel.Trace),
    );
    assert.equal(current, first);
    assert.deepEqual(renewals, ["renewed"]);
    assert.deepEqual(levels, [LogLevel.Trace]);
    assert.ok(
      first.state().desiredCredentialRevision >
        initial.desiredCredentialRevision,
    );

    await flush(() => render("second", secondEndpoint, "other", LogLevel.Warn));
    const second = current;
    assert.notEqual(second, first);
    assert.equal(first.state().status, AgentStatus.Closed);
    assert.equal(second.state().status, AgentStatus.Idle);
    assert.equal(
      second.state().desiredCredentialRevision,
      initial.desiredCredentialRevision,
    );
    assert.notEqual(second.state(), initial);
    assert.deepEqual(closed, [first]);
    assert.deepEqual(renewals, ["renewed"]);
    assert.deepEqual(levels, [LogLevel.Trace]);

    await flush(() => render("second", firstEndpoint, "other", LogLevel.Warn));
    assert.equal(failures.length, 1);
    assert.match(failures[0].message, /endpoint.*Remount.*key/i);
    assert.deepEqual(closed, [first, second]);
  } finally {
    await flush(() => root.unmount());
    Agent.prototype.close = close;
    Agent.prototype.renew = renew;
    Agent.prototype.setLogging = setLogging;
  }
}
