import { publicClass } from "./handles.js";
import core from "./generated/bindings/pulsebeam_agent_core.js";
import web, * as bindings from "./generated/bindings/pulsebeam_agent_web.js";
import { initSync } from "./generated/bindings/wasm-bindgen/index.js";
import { wasmModule } from "./web/wasm-bytes.js";

initSync({ module: wasmModule() });
core.initialize();
web.initialize();

export type Agent = bindings.Agent;
export const Agent: typeof bindings.Agent = publicClass(bindings.Agent);
export type AudioSource = bindings.AudioSource;
export const AudioSource: typeof bindings.AudioSource = publicClass(
  bindings.AudioSource,
);
export type VideoSource = bindings.VideoSource;
export const VideoSource: typeof bindings.VideoSource = publicClass(
  bindings.VideoSource,
);

export {
  AgentUpdates,
  AudioCollection,
  AudioCollectionEntry,
  AudioCollectionRef,
  AudioCollectionState,
  AudioCollectionUpdates,
  AudioTrack,
  AudioPublication,
  AudioSubscription,
  AudioSubscriptionOptions,
  AudioSubscriptionUpdates,
  Catalog,
  CatalogUpdates,
  DataPublication,
  DataPublicationUpdates,
  DataSetRef,
  DataSubscription,
  DataSubscriptionUpdates,
  LocalAudioTrack,
  LocalDataTrack,
  LocalVideoTrack,
  PacketPublication,
  PacketSubscription,
  Participant,
  Pipe,
  PipeUpdates,
  PublicationUpdates,
  RemoteVideoTrack,
  RemoteAudioTrack,
  RemoteDataTrack,
  RoomRef,
  VideoCollection,
  VideoCollectionEntry,
  VideoCollectionRef,
  VideoCollectionState,
  VideoCollectionUpdates,
  VideoTrack,
  VideoPublication,
  VideoSubscription,
  VideoSubscriptionOptions,
  VideoSubscriptionUpdates,
  WebAgentConfig as AgentConfig,
  WebAgentError as AgentError,
  WebAudioOutput,
  WebVideoOutput,
} from "./generated/bindings/pulsebeam_agent_web.js";
export {
  AgentState,
  AgentStatus,
  AudioSubscriptionState,
  type CatalogPageLike as CatalogPage,
  CatalogParticipantInfo,
  CatalogPublicationInfo,
  CatalogPublicationKind,
  CollectionStatus,
  DataDelivery,
  DataEvent,
  DataPublicationState,
  DataPublishOptions,
  DataSubscriptionState,
  EffectiveMediaFormat,
  ErrorCode,
  ErrorInfo,
  MediaFormatParameter,
  LogLevel,
  PacketEvent,
  PacketPayload,
  PacketPublishOptions,
  RejectedPacket,
  PipeState,
  PipeStatus,
  PublicationAdmissionStatus,
  PublicationExecution,
  SubscriptionSourceStatus,
  PublicationConfig,
  PublicationState,
  TrackFilter,
  TrackSelector,
  VideoCodec,
  VideoObservation,
  VideoPublishOptions,
  VideoSubscriptionState,
  WatchConfig,
  WatchState,
  WatchStatus,
} from "./generated/bindings/pulsebeam_agent_core.js";
