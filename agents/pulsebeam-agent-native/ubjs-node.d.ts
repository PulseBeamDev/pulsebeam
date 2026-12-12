// The pinned package declares its native addon but omits the helpers exported by lib.js.
declare module "@ubjs/node" {
  type Scalar = "UInt8" | "Int8" | "UInt16" | "Int16" | "UInt32" | "Int32" |
    "UInt64" | "Int64" | "Float32" | "Float64" | "Handle" | "RustBuffer" |
    "ForeignBytes" | "RustCallStatus" | "VoidPointer" | "Void";
  type Descriptor = { tag: string; name?: string; inner?: Descriptor };

  const addon: typeof import("@ubjs/node/index.js") & {
    FfiType: Record<Scalar, Descriptor> & {
      Callback(name: string): Descriptor;
      Struct(name: string): Descriptor;
      Reference(inner: Descriptor): Descriptor;
      MutReference(inner: Descriptor): Descriptor;
    };
    resolveLibPath(options: { crateName: string; callerUrl: string }): string;
  };
  export default addon;
}
