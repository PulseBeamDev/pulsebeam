import { AgentStatus, ErrorCode, LogLevel, VideoCodec, type AgentConfig } from "@pulsebeam/agent/core";
import { Agent, InputFrame, NativeError, type AgentLike, type NativeAgentConfig } from "@pulsebeam/agent/native";

declare const config: AgentConfig;
declare const nativeConfig: NativeAgentConfig;
config.logLevel = LogLevel.Warn;
const agent: AgentLike = new Agent(config);
const nativeAgent: AgentLike = Agent.createWithMedia(nativeConfig);
const codec: VideoCodec = VideoCodec.H264;
const camera = nativeAgent.video("camera").publish({ codec, enabled: true });
const status: AgentStatus = nativeAgent.state().status;
const isIdle = status === AgentStatus.Idle;
void [camera, isIdle];
// @ts-expect-error The legacy asynchronous constructor is not public.
void Agent.create;
async function binaryInputs(agent: AgentLike) {
  const camera = await agent.createVideoInput({
    encodings: [{ rid: undefined, scaleDownBy: 1, maxBitrateBps: undefined, maxFramerate: undefined, temporalLayers: 1 }],
    dependencyDescriptor: true,
  });
  const data = new Uint8Array(160 * 96 + 2 * 80 * 48);
  await camera.submit(new InputFrame.I420({
    frame: { width: 160, height: 96, timestampUs: await camera.captureTimeUs(), data, rotationDegrees: 0 },
  }));
  const address = agent.data("foreign-exchange");
  // @ts-expect-error Sending requires a publication owner.
  address.send(data);
  const publication = address.publish();
  try {
    await publication.send(data);
  } catch (error) {
    if (!NativeError.Operation.instanceOf(error) || error.inner.info.code !== ErrorCode.NotReady) throw error;
  } finally {
    await publication.close();
  }
  const left: void = agent.leave();
  return left;
}
void [agent, nativeAgent, binaryInputs];
