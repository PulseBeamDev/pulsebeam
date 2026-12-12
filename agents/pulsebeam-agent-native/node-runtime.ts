import addon from "@ubjs/node";

export default {
  UniffiNativeModule: addon.UniffiNativeModule,
  FfiType: addon.FfiType,
  resolveLibPath({ crateName }: { crateName: string; callerUrl: string }): string {
    if (crateName !== "pulsebeam_agent_core" && crateName !== "pulsebeam_agent_native") {
      throw new Error(`Unknown PulseBeam binding namespace: ${crateName}`);
    }
    return addon.resolveLibPath({ crateName: "pulsebeam_agent_native", callerUrl: import.meta.url });
  },
};
