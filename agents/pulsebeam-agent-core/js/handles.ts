import { UniffiAbstractObject } from "@ubjs/core";

type Observation = { observationRevision: bigint };

function immutable(value: unknown): unknown {
  if (value instanceof UniffiAbstractObject) return handle(value);
  if (value === null || typeof value !== "object" || ArrayBuffer.isView(value))
    return value;
  // Only traverse record and array storage lifted for this observation.
  if (
    !Array.isArray(value) &&
    Object.getPrototypeOf(value) !== Object.prototype
  )
    return value;
  for (const [key, item] of Object.entries(value)) {
    const child = immutable(item);
    if (child !== item) Reflect.set(value, key, child);
  }
  return Object.freeze(value);
}

const wrappers = new WeakMap<UniffiAbstractObject, UniffiAbstractObject>();

function handle(
  raw: UniffiAbstractObject,
  updates = false,
): UniffiAbstractObject {
  const existing = wrappers.get(raw);
  if (existing) return existing;
  let current: Observation | undefined;
  const wrapped = new Proxy(raw, {
    get(target, key, receiver) {
      const method: unknown = Reflect.get(target, key, receiver);
      if (typeof method !== "function" || Object.hasOwn(target, key))
        return method;
      if (key === "state") {
        return () => {
          const next: Observation = method.call(target);
          if (current?.observationRevision !== next.observationRevision) {
            immutable(next);
            current = next;
          }
          return current;
        };
      }
      if (key === "uniffiDestroy") {
        return () => {
          current = undefined;
          target.uniffiDestroy();
        };
      }
      if (key === "next" && updates) {
        // A slow cursor can return an older revision. Never roll back state().
        return (...args: unknown[]) =>
          method.apply(target, args).then(immutable);
      }
      if (key === "createVideoInput" || key === "createAudioInput") {
        return (...args: unknown[]) => method.apply(target, args).then(handle);
      }
      if (key === "constructor" || key === "uniffiUse") return method;
      return (...args: unknown[]) => {
        const result: unknown = method.apply(target, args);
        return result instanceof UniffiAbstractObject
          ? handle(result, key === "updates")
          : result;
      };
    },
  });
  wrappers.set(raw, wrapped);
  return wrapped;
}

export function publicClass<
  C extends Function & { prototype: UniffiAbstractObject },
>(binding: C): C {
  return new Proxy(binding, {
    construct(target, args) {
      return handle(Reflect.construct(target, args));
    },
    get(target, key, receiver) {
      const value: unknown = Reflect.get(target, key, receiver);
      if (
        typeof value === "function" &&
        (key === "createWithMedia" || key === "fromTrack")
      ) {
        return (...args: unknown[]) => handle(value.apply(target, args));
      }
      return value;
    },
  });
}
