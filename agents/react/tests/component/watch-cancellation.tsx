import assert from "node:assert/strict";
import * as fc from "fast-check";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { Agent, type Catalog, type RoomRef, WatchStatus } from "@pulsebeam/web";
import { useWatch, type WatchConfig } from "../../src/index.js";
import { deferred, flush } from "./platform.js";

const scopeArbitrary = fc.record({
  room: fc.constantFrom("alpha", "beta"),
  limit: fc.integer({ min: 1, max: 10 }),
  cursor: fc.integer({ min: 0, max: 255 }),
});
type Scope = { room: string; limit: number; cursor: number };

export async function watchCancellation() {
  await fc.assert(
    fc.asyncProperty(
      scopeArbitrary,
      fc.array(fc.option(scopeArbitrary, { nil: null }), { maxLength: 6 }),
      async (initial, subsequent) => {
        const agent = new Agent({
          endpoint: "http://localhost",
          token: "watch-cancellation",
        });
        const host = document.body.appendChild(document.createElement("div"));
        const root = createRoot(host);
        const gate = deferred<void>();
        const opened: Catalog[] = [];
        const liveCursors = new Set<object>();
        let rendered: Catalog | null = null;
        let closeEntered = false;
        const observed = new WeakSet<RoomRef>();
        function observe(room: RoomRef) {
          if (observed.has(room)) return room;
          observed.add(room);
          const watch = room.watch.bind(room);
          room.watch = (...args) => {
            const handle = watch(...args);
            opened.push(handle);
            const updates = handle.updates.bind(handle);
            handle.updates = () => {
              const cursor = updates();
              liveCursors.add(cursor);
              const close = cursor.close.bind(cursor);
              cursor.close = () => {
                liveCursors.delete(cursor);
                close();
              };
              return cursor;
            };
            return handle;
          };
          return room;
        }

        function Probe({ scope }: { scope: Scope | null }) {
          const config: WatchConfig | undefined =
            scope === null
              ? undefined
              : {
                  limit: scope.limit,
                  cursor: new Uint8Array(32).fill(scope.cursor),
                };
          const target =
            scope === null ? null : observe(agent.room(scope.room));
          rendered = useWatch(target, config);
          return <output>{rendered?.state().room ?? "idle"}</output>;
        }

        async function render(scope: Scope | null) {
          await flush(() =>
            root.render(
              <StrictMode>
                <Probe scope={scope} />
              </StrictMode>,
            ),
          );
          assert.equal(liveCursors.size, rendered === null ? 0 : 1);
          return rendered;
        }

        try {
          const old = await render(initial);
          assert.ok(old && opened.length === 1);
          const close = old.close.bind(old);
          old.close = async () => {
            closeEntered = true;
            await gate.promise;
            return close();
          };

          const canceled = { ...initial, limit: initial.limit + 1 };
          const final = { ...initial, limit: initial.limit + 2 };
          assert.equal(await render(canceled), null);
          assert.equal(
            closeEntered,
            true,
            "replacement must begin retiring a real owner",
          );
          assert.equal(await render(final), null);
          assert.equal(
            opened.length,
            1,
            "neither replacement may open while the predecessor close is pending",
          );
          assert.equal(host.textContent, "idle");
          await flush(() => gate.resolve());
          assert.equal(
            opened.length,
            2,
            "the canceled lifetime must not invoke the watch factory",
          );
          assert.equal(rendered, opened[1]);
          assert.equal(old.state().status, WatchStatus.Closed);
          assert.equal(opened[1].state().limit, final.limit);
          assert.equal(host.textContent, final.room);

          let expected: Scope | null = final;
          for (const next of [{ ...final }, ...subsequent, null]) {
            const old = rendered;
            const count = opened.length;
            const equal =
              next !== null &&
              expected !== null &&
              next.room === expected.room &&
              next.limit === expected.limit &&
              next.cursor === expected.cursor;
            const nextOwner = await render(next);
            if (next === null) {
              assert.equal(nextOwner, null);
              assert.equal(opened.length, count);
              assert.equal(host.textContent, "idle");
            } else if (equal) {
              assert.equal(nextOwner, old);
              assert.equal(opened.length, count);
            } else {
              assert.ok(nextOwner && nextOwner !== old);
              assert.equal(opened.length, count + 1);
              assert.equal(nextOwner.state().room, next.room);
              assert.equal(nextOwner.state().limit, next.limit);
              assert.equal(nextOwner.state().cursor[0], next.cursor);
            }
            if (!equal && old !== null)
              assert.equal(old.state().status, WatchStatus.Closed);
            expected = next;
          }
        } finally {
          gate.resolve();
          await flush(() => root.unmount());
          await agent.close();
          host.remove();
          assert.equal(liveCursors.size, 0);
        }
      },
    ),
    { seed: 891701, numRuns: 16 },
  );
}
