import assert from "node:assert/strict";
import { copyFileSync, cpSync, mkdtempSync, readFileSync, rmSync, symlinkSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [library, packageManifest] = process.argv.slice(2);
const stage = mkdtempSync(join(process.env.TEST_TMPDIR, "enum-runtime-"));

try {
  // Reuse the SDK's pinned Node addon and its transitive native package, without
  // creating a fixture lockfile or moving the asset tree into the SDK package.
  cpSync(new URL("./runtime_assets/", import.meta.url), stage, { recursive: true, dereference: true });
  symlinkSync(resolve(dirname(packageManifest), "node_modules"), join(stage, "node_modules"), "dir");
  const name = basename(library);
  for (const flavor of ["napi", "legacy"]) {
    copyFileSync(library, join(stage, flavor, name));
    // Both namespaces' colocated resolvers must find the same real cdylib.
    symlinkSync(name, join(stage, flavor, name.replace("enum_fixture", "enum_imported")));
  }
  // The browser variant emits extensionless cross-namespace imports.
  symlinkSync("enum_imported.js", join(stage, "web", "enum_imported"));

  const url = (path) => pathToFileURL(join(stage, path)).href;
  const { Cursor, UniffiInternalError } = await import(url("runtime-deps.mjs"));
  const getNative = (await import(url("napi/enum_fixture-ffi.js"))).default;
  const wasm = await import(url("web/wasm-bindgen/index.js"));
  await wasm.default({ module_or_path: readFileSync(join(stage, "web/wasm-bindgen/index_bg.wasm")) });

  function fixedBytes(converter, value, bytes) {
    const input = Uint8Array.from(bytes);
    const reader = Cursor.fromUint8Array(input);
    assert.deepEqual(converter.readFromCursor(reader), value);
    assert.equal(reader.remaining(), 0);
    assert.equal(converter.allocationSize(value), input.length);

    const output = new Uint8Array(input.length);
    const writer = Cursor.fromUint8Array(output);
    converter.writeIntoCursor(value, writer);
    assert.equal(writer.remaining(), 0);
    assert.deepEqual(output, input);
    assert.deepEqual(converter.lift(input), value);
    assert.deepEqual(converter.lower(value, (size) => new Uint8Array(size)), input);
  }

  function invalidLower(converter, value, alloc) {
    let allocations = 0;
    assert.throws(() => converter.lower(value, (size) => {
      allocations += 1;
      return alloc(size);
    }), TypeError);
    assert.equal(allocations, 0, "invalid value reached the buffer allocator");
  }

  for (const flavor of ["napi", "web"]) {
    const api = await import(url(`${flavor}/enum_fixture.js`));
    const imported = await import(url(`${flavor}/enum_imported.js`));
    imported.default.initialize();
    api.default.initialize();
    const { Defaults, Explicit, ExplicitZero, Flags, FlatFault, ImplicitId, Payload, ReprOnly, Symbolic, Wide } = api;
    const { ImportedKind } = imported;
    const converters = api.default.converters;
    const symbolic = converters.FfiConverterTypeSymbolic;
    const nested = converters.FfiConverterTypeNested;
    const ord = (n) => [0, 0, 0, n];

    // Use both the local and imported generated converters plus the real Rust roundtrip.
    fixedBytes(symbolic, Symbolic.H264, ord(1));
    assert.equal(api.preferredCodec(), Symbolic.H264);
    fixedBytes(imported.default.converters.FfiConverterTypeImportedKind,
      ImportedKind.AnotherChoice, ord(2));
    fixedBytes(converters.FfiConverterTypeExplicit, Explicit.Negative, ord(4));
    fixedBytes(converters.FfiConverterTypeFlags, Flags.All, ord(3));
    fixedBytes(converters.FfiConverterTypeReprOnly, ReprOnly.Next, ord(2));
    assert.throws(() => symbolic.lift(Uint8Array.of(255, 255, 255, 255)),
      UniffiInternalError.UnexpectedEnumCase);

    const value = {
      fromDependency: ImportedKind.AnotherChoice,
      defaults: Defaults.create(),
      items: [Symbolic.PacketReady, Symbolic.H264],
      byId: new Map([[8, Symbolic.HttpReady]]),
    };
    assert.deepEqual(value.defaults, { selection: undefined });
    fixedBytes(nested, value, [
      ...ord(2), // imported AnotherChoice
      0, // Option::None
      ...ord(2), ...ord(3), ...ord(1), // two items
      ...ord(1), ...ord(8), ...ord(2), // one map entry, key 8
    ]);
    assert.deepEqual(api.echoNested(value), value);
    assert.equal(api.echoPayload(new Payload.Busy({ count: 42 })).inner.count, 42);
    assert.throws(() => api.failFlat(), (error) => FlatFault.NotReady.instanceOf(error));

    assert(Object.isFrozen(Symbolic));
    assert.deepEqual([Symbolic.H264, Symbolic.HttpReady, Symbolic.PacketReady],
      ["h264", "http-ready", "packet-ready"]);
    assert.equal(Symbolic.isCodec("packet-ready"), false);
    assert.equal(Symbolic.isCodec("h264"), true);
    assert.equal(Symbolic.toDebugString("packet-ready"), "PacketReady");
    assert.equal(ImportedKind.AnotherChoice, "another-choice");
    assert.deepEqual([Explicit.Zero, Explicit.Next, Explicit.Sparse, Explicit.Negative, Explicit.AfterNegative],
      [0, 1, 10, -3, -2]);
    assert.deepEqual([ExplicitZero.Start, ExplicitZero.Next], [0, 1]);
    assert.deepEqual([ReprOnly.Zero, ReprOnly.Next], [0, 1]);
    assert.deepEqual([Flags.Read, Flags.Write, Flags.All], [1, 2, 3]);
    assert.deepEqual([ImplicitId.None, ImplicitId.Read, ImplicitId.Write], [0, 1, 2]);
    assert(Object.isFrozen(Wide));
    assert.deepEqual([Wide.Small, Wide.Big, Wide.Next], [7n, 9007199254740993n, 9007199254740994n]);
    fixedBytes(converters.FfiConverterTypeExplicit, -2, ord(5));
    fixedBytes(converters.FfiConverterTypeExplicit, 0, ord(1));
    fixedBytes(converters.FfiConverterTypeImplicitID, ImplicitId.Write, ord(3));
    fixedBytes(converters.FfiConverterTypeWide, 9007199254740993n, ord(2));
    fixedBytes(converters.FfiConverterTypeWide, 7n, ord(1));
    fixedBytes(converters.FfiConverterTypeDefaults, Defaults.create({ selection: "h264" }),
      [1, ...ord(1)]);

    const alloc = flavor === "napi"
      ? (size) => getNative().rustbuffer_alloc(size)
      : (size) => new Uint8Array(size);
    invalidLower(symbolic, "typo", alloc);
    invalidLower(converters.FfiConverterTypeExplicit, 4, alloc);
    invalidLower(converters.FfiConverterTypeWide, 9007199254740993, alloc);
    invalidLower(converters.FfiConverterTypeWide, 8n, alloc);
    invalidLower(nested, { ...value, defaults: { selection: "typo" } }, alloc);
    invalidLower(nested, { ...value, items: ["typo"] }, alloc);
    invalidLower(nested, { ...value, byId: new Map([[8, "typo"]]) }, alloc);
    const output = new Uint8Array(4);
    assert.throws(() => symbolic.writeIntoCursor("typo", Cursor.fromUint8Array(output)), TypeError);
    assert.deepEqual([...output], [0, 0, 0, 0]);
  }

  const legacy = await import(url("legacy/enum_fixture.js"));
  legacy.default.initialize();
  assert.equal(legacy.Symbolic.H264, 0);
  const defaultStyle = await import(url("legacy/enum_imported.js"));
  defaultStyle.default.initialize();
  assert.equal(defaultStyle.ImportedKind.AnotherChoice, 1);
} finally {
  rmSync(stage, { recursive: true, force: true });
}
