import { useEffect, useRef, useState } from "react";
import { Agent, ErrorCode, LogLevel, type AgentConfig } from "@pulsebeam/web";
import { useObservation } from "./observation.js";
import { releaseResource } from "./resource.js";

export { usePublish, useSubscribe, useWatch } from "./hooks.js";
export {
  AgentStatus,
  WatchStatus,
  CatalogDelivery,
  DataDelivery,
  DataEvent,
  ErrorCode,
  LogLevel,
  VideoCodec,
} from "@pulsebeam/web";
export type {
  Agent,
  AgentConfig,
  AgentState,
  AgentUpdates,
  AgentError,
  ErrorInfo,
  EffectiveMediaFormat,
  MediaFormatParameter,
  CatalogPublicationInfo,
  CatalogPublicationKind,
  DataPublishOptions,
  DataSendOptions,
  DataSetRef,
  AudioCollection,
  AudioCollectionEntry,
  AudioCollectionRef,
  AudioTrack,
  VideoCollection,
  VideoCollectionEntry,
  VideoCollectionRef,
  VideoTrack,
  PublicationConfig,
  PublicationState,
  TrackSelector,
  VideoObservation,
  VideoPublishOptions,
  VideoSubscriptionOptions,
  VideoSubscriptionState,
  AudioSubscriptionOptions,
  AudioSubscriptionState,
  DataPublicationState,
  DataSubscriptionState,
  LocalAudioTrack,
  LocalVideoTrack,
  LocalDataTrack,
  RemoteAudioTrack,
  RemoteVideoTrack,
  RemoteDataTrack,
  Participant as RemoteParticipant,
  RoomRef,
  Catalog,
  CatalogUpdates,
  CatalogParticipant,
  WatchConfig,
  WatchState,
  VideoPublication,
  AudioPublication,
  DataPublication,
  VideoSubscription,
  AudioSubscription,
  DataSubscription,
  PublicationUpdates,
  VideoSubscriptionUpdates,
  AudioSubscriptionUpdates,
  DataPublicationUpdates,
  DataSubscriptionUpdates,
} from "@pulsebeam/web";
export { Data } from "./ownership.js";
export type { DataProps, PublicationSource } from "./ownership.js";
export { Video, Audio } from "./playback.js";
export type { VideoProps, AudioProps, PlaybackError } from "./playback.js";
export { useDevices, useCapture, MediaCaptureError } from "./capture.js";
export type {
  AudioCaptureSettings,
  CameraDevice,
  CapturedAudio,
  CapturedVideo,
  CaptureResult,
  DeviceCapture,
  DevicesResult,
  DisplayCapture,
  MediaCaptureErrorCode,
  MicrophoneDevice,
  VideoCaptureSettings,
} from "./capture.js";

/** Key the owning component to construct an Agent for a different endpoint. */
export function useAgent(config: AgentConfig): Agent {
  const logLevel = config.logLevel ?? LogLevel.Warn;
  const [owner] = useState(() => ({
    agent: new Agent(config),
    endpoint: config.endpoint,
    token: config.token,
    logLevel,
  }));
  const { agent } = owner;
  const applied = useRef({ token: owner.token, logLevel: owner.logLevel });
  const epoch = useRef(0);
  const [failure, setFailure] = useState<{ error: unknown }>();
  useObservation(agent, (_, error) => setFailure({ error }));

  useEffect(() => {
    const committed = ++epoch.current;
    return () => {
      queueMicrotask(() => {
        if (epoch.current === committed) void releaseResource(agent);
      });
    };
  }, [agent]);

  useEffect(() => {
    if (
      applied.current.token !== config.token &&
      agent.state().error?.code !== ErrorCode.Replaced
    ) {
      agent.renew(config.token);
      applied.current.token = config.token;
    }
    if (applied.current.logLevel !== logLevel) {
      agent.setLogging(logLevel);
      applied.current.logLevel = logLevel;
    }
  }, [agent, config.token, logLevel]);

  if (config.endpoint !== owner.endpoint) {
    throw new Error(
      "The Agent endpoint cannot change on an existing mount. Remount the owning component with a new key.",
    );
  }
  if (failure) throw failure.error;
  return agent;
}
