import { useLayoutEffect, useRef, useState } from "react";
import { useCommittedRef } from "./committed-ref.js";
import { useObservation, type ObservableHandle } from "./observation.js";

interface Resource extends ObservableHandle {
  close(): Promise<void>;
}

export async function releaseResource(resource: { close(): Promise<void> }) {
  try {
    await resource.close();
  } catch (error) {
    console.error("PulseBeam resource cleanup failed", error);
  }
}

interface Lifetime<T> {
  readonly target: object;
  value?: T;
  active: boolean;
  failed: boolean;
}

export function useResource<T extends Resource>(
  target: object | null,
  create: () => T,
): { value: T | null; reportFailure(error: unknown): void } {
  const committed = useCommittedRef(create);
  const context = useRef<Lifetime<T> | null>(null);
  const cleanup = useRef<Promise<void>>(Promise.resolve());
  const [owned, setOwned] = useState<Lifetime<T> | null>(null);
  const [failure, setFailure] = useState<{
    lifetime: Lifetime<T>;
    error: unknown;
  } | null>(null);
  const retire = (lifetime: Lifetime<T>) => {
    const value = lifetime.value;
    lifetime.value = undefined;
    if (value) {
      cleanup.current = Promise.all([
        cleanup.current,
        releaseResource(value),
      ]).then(() => {});
    }
  };
  const fail = (lifetime: Lifetime<T>, error: unknown) => {
    if (context.current !== lifetime || !lifetime.active || lifetime.failed)
      return;
    lifetime.failed = true;
    setFailure({ lifetime, error });
  };
  useLayoutEffect(() => {
    if (!target) {
      context.current = null;
      return;
    }
    const lifetime: Lifetime<T> = { target, active: true, failed: false };
    context.current = lifetime;
    void cleanup.current.then(() => {
      if (!lifetime.active || context.current !== lifetime) return;
      try {
        const value = committed.current();
        if (!lifetime.active || context.current !== lifetime) {
          void releaseResource(value);
          return;
        }
        lifetime.value = value;
        setOwned(lifetime);
      } catch (error) {
        fail(lifetime, error);
      }
    });
    return () => {
      lifetime.active = false;
      retire(lifetime);
    };
  }, [target]);
  const current =
    owned?.target === target && owned.active && !owned.failed ? owned : null;
  const value = current?.value ?? null;
  useObservation(value, (observed, error) => {
    const lifetime = context.current;
    if (lifetime?.value === observed) fail(lifetime, error);
  });
  if (failure?.lifetime.active && failure.lifetime.target === target)
    throw failure.error;
  return {
    value,
    reportFailure: (error: unknown) => {
      if (current) fail(current, error);
    },
  };
}
