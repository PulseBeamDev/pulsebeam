import { UniffiAbstractObject, uniffiTypeNameSymbol } from "@ubjs/core";

type Observation = { observationRevision: bigint };

function immutable(value: unknown): unknown {
  if (value instanceof UniffiAbstractObject) return handle(value);
  if (value === null || typeof value !== "object" || ArrayBuffer.isView(value))
    return value;
  // Only traverse records, arrays and generated variants lifted for this observation.
  if (
    !Array.isArray(value) &&
    Object.getPrototypeOf(value) !== Object.prototype &&
    !(uniffiTypeNameSymbol in value)
  )
    return value;
  for (const [key, item] of Object.entries(value)) {
    if (item instanceof Uint8Array) {
      // Typed arrays cannot be frozen. Keep the lifted bytes private.
      Object.defineProperty(value, key, { get: () => Uint8Array.from(item) });
      continue;
    }
    const child = immutable(item);
    if (child !== item) Reflect.set(value, key, child);
  }
  return Object.freeze(value);
}

type Children = Map<string, WeakRef<UniffiAbstractObject>>;
type Entry = {
  children: Children;
  key: string;
  ref: WeakRef<UniffiAbstractObject>;
};

function prune({ children, key, ref }: Entry) {
  if (children.get(key) === ref) children.delete(key);
}

const cleanup = new FinalizationRegistry<Entry>(prune);
const parents = new WeakMap<
  UniffiAbstractObject,
  { parent: UniffiAbstractObject; entry: Entry }
>();

function isLookup(type: unknown, method: string) {
  if (method === "participant") return type === "RoomRef";
  if (method === "room") return type === "Agent";
  return (
    (method === "audio" || method === "video" || method === "data") &&
    (type === "Agent" || type === "Participant")
  );
}

function handle(
  raw: UniffiAbstractObject,
  updates = false,
): UniffiAbstractObject {
  const type: unknown = Reflect.get(raw, uniffiTypeNameSymbol);
  let children: Children | undefined;
  let current: Observation | undefined;
  let participants: unknown;
  const wrapped = new Proxy(raw, {
    get(target, key, receiver) {
      const method: unknown = Reflect.get(target, key, receiver);
      if (typeof method !== "function" || Object.hasOwn(target, key))
        return method;
      if (key === "participants" && type === "CatalogPage") {
        return () => (participants ??= immutable(method.call(target)));
      }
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
          participants = undefined;
          children?.clear();
          const owner = parents.get(wrapped);
          if (owner) {
            prune(owner.entry);
            cleanup.unregister(wrapped);
            parents.delete(wrapped);
          }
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
      if (typeof key === "string" && isLookup(type, key)) {
        return (label: string) => {
          if (typeof label !== "string")
            throw new TypeError("Expected a literal string");
          const id = key + ":" + label;
          const live = children?.get(id)?.deref();
          if (live) return live;
          const child = handle(method.call(target, label));
          const ref = new WeakRef(child);
          children ??= new Map();
          const entry = { children, key: id, ref };
          children.set(id, ref);
          parents.set(child, { parent: wrapped, entry });
          cleanup.register(child, entry, child);
          return child;
        };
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
