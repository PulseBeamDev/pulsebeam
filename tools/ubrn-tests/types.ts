import {
  Defaults,
  Explicit,
  Flags,
  ImplicitId,
  Nested,
  Payload,
  ReprOnly,
  Symbolic,
  Wide,
  echoNested,
  preferredCodec,
} from "./enum_fixture.js";
import { ImportedKind } from "./enum_imported.js";

const symbolic: Symbolic = "packet-ready";
const acronym: "http-ready" = Symbolic.HttpReady;
const codec: "h264" = Symbolic.H264;
const preferred: Symbolic = preferredCodec();
const isCodec: boolean = Symbolic.isCodec("h264");
const description: string = Symbolic.toDebugString(symbolic);

const explicit: Explicit = Explicit.AfterNegative;
const flags: Flags = 3;
const repr: ReprOnly = ReprOnly.Next;
const override: ImplicitId = ImplicitId.Read;
const wide: Wide = 9007199254740993n;
const exact: 9007199254740994n = Wide.Next;
const payload: Payload = new Payload.Busy({ count: 2 });

const imported: ImportedKind = "from-dependency";
const namedImported: ImportedKind = ImportedKind.AnotherChoice;
const defaults: Defaults = Defaults.create();
const nested: Nested = echoNested({
  fromDependency: imported,
  defaults: Defaults.create({ selection: "h264" }),
  items: ["h264", "packet-ready"],
  byId: new Map([[7, "http-ready"]]),
});

// @ts-expect-error Original Rust spellings are not API values.
const rustName: Symbolic = "PacketReady";
// @ts-expect-error Ordinals are not API values.
const ordinal: Symbolic = 3;
// @ts-expect-error Unknown string values must be rejected.
const unknown: Symbolic = "other";
// @ts-expect-error Utilities are on the value object, not in the value union.
const utility: Symbolic = Symbolic.isCodec;
// @ts-expect-error Symbolic enum members are readonly.
Symbolic.H264 = "h264";
// @ts-expect-error Bigint enum values must not be rounded numbers.
const rounded: Wide = 9007199254740992;
// @ts-expect-error Explicit numeric enums do not accept symbolic spellings.
const explicitString: Explicit = "after-negative";
// @ts-expect-error The imported enum is not widened to string.
const importedUnknown: ImportedKind = "other";
// @ts-expect-error A nested collection cannot bypass the symbolic enum type.
const badList: Nested["items"] = [42];
// @ts-expect-error A nested map cannot bypass the symbolic enum type.
const badMap: Nested["byId"] = new Map([[7, "typo"]]);
// @ts-expect-error The optional default does not widen the enum type.
Defaults.create({ selection: "typo" });
