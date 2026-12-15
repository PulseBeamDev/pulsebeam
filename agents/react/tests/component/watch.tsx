import assert from "node:assert/strict";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { Agent, WatchStatus } from "@pulsebeam/web";
import { useWatch, type Catalog, type WatchConfig } from "../../src/index.js";
import { flush } from "./platform.js";
import { watchCancellation } from "./watch-cancellation.js";

export async function watchLifecycle() {
  const agent = new Agent({
    endpoint: "http://localhost",
    token: "watch-hook",
  });
  const room = agent.room("pinned-room");
  const independent = await room
    .participant("sender")
    .data("events")
    .subscribe();
  const host = document.createElement("div");
  document.body.append(host);
  const root = createRoot(host);
  let current: Catalog | null = null;
  let firstRender = true;
  function Probe({
    name,
    config,
  }: {
    name: string | null;
    config?: WatchConfig;
  }) {
    current = useWatch(name === null ? null : agent.room(name), config);
    if (firstRender) {
      assert.equal(
        current,
        null,
        "ownership is unavailable during initial render",
      );
      firstRender = false;
    }
    return (
      <output>
        {current?.state().page?.participants().length ?? "loading"}
      </output>
    );
  }
  const render = (name: string | null, config?: WatchConfig) =>
    flush(() =>
      root.render(
        <StrictMode>
          <Probe name={name} config={config} />
        </StrictMode>,
      ),
    );
  await render(null);
  assert.equal(current, null);
  await render("pinned-room");
  assert.equal(agent.room("pinned-room"), room);
  const initial = current!;
  assert.ok(initial);
  await render("pinned-room", { limit: 100, cursor: new Uint8Array() });
  assert.equal(
    current,
    initial,
    "equivalent config objects and bytes retain ownership",
  );
  const bytes = new Uint8Array(32);
  await render("pinned-room", { limit: 7, cursor: bytes });
  const second = current!;
  assert.notEqual(second, initial);
  assert.equal(initial.state().status, WatchStatus.Closed);
  bytes[0] = 9;
  assert.equal(
    second.state().cursor[0],
    0,
    "owned scope does not alias caller bytes",
  );
  await render("other-room", { limit: 7, cursor: new Uint8Array(32) });
  const third = current!;
  assert.notEqual(third, second);
  assert.equal(third.state().room, "other-room");
  assert.equal(second.state().status, WatchStatus.Closed);
  await render(null);
  assert.equal(current, null);
  assert.equal(third.state().status, WatchStatus.Closed);
  await flush(() => root.unmount());
  assert.equal(
    independent.state().closed,
    false,
    "watch replacement and unmount do not close independent subscriptions",
  );
  await independent.close();
  await agent.close();
  host.remove();
  await watchCancellation();
}
