import {
  type AgentState,
  type AgentStatus,
  type ErrorCode,
  type ErrorInfo,
  type PublicationState,
  MediaKind,
  PublicationAdmissionStatus,
  PublicationDemand,
  PublicationExecution,
} from "../generated/bindings/pulsebeam_agent_core";
import type {
  AgentConfig,
  AgentError,
  DesiredState,
  MediaFrame,
  Notification,
  Snapshot,
  TopicMessage,
  TransportStatistics,
} from "../generated/bindings/pulsebeam_agent_core";
import type * as GeneratedWeb from "../generated/bindings/pulsebeam_agent_web";
import type {
  WebMediaStream,
  WebMediaTrack,
} from "../generated/bindings/pulsebeam_agent_web";

type Assert<T extends true> = T;
type IsAny<T> = 0 extends 1 & T ? true : false;
// Inspect data recursively, not generator implementation helpers or DOM methods.
type HasAny<T> =
  IsAny<T> extends true
    ? true
    : T extends Uint8Array
      ? false
      : T extends (...args: never[]) => unknown
        ? false
        : T extends readonly (infer Value)[]
          ? HasAny<Value>
          : T extends object
            ? true extends { [Key in keyof T]: HasAny<T[Key]> }[keyof T]
              ? true
              : false
            : false;
type NoAny<T> = true extends HasAny<T> ? false : true;
type Equal<A, B> =
  (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2
    ? true
    : false;

// Any in a boundary or nested data field must fail even when assignments compile.
export type StrictBoundaries = [
  Assert<NoAny<AgentState>>,
  Assert<NoAny<AgentStatus>>,
  Assert<"idle" extends AgentStatus ? true : false>,
  Assert<"permission-denied" extends ErrorCode ? true : false>,
  Assert<NoAny<ErrorInfo>>,
  Assert<NoAny<ErrorCode>>,
  Assert<NoAny<PublicationState>>,
  Assert<Equal<PublicationState["observationRevision"], bigint>>,
  Assert<Equal<PublicationState["kind"], MediaKind>>,
  Assert<
    Equal<PublicationState["admission"]["status"], PublicationAdmissionStatus>
  >,
  Assert<Equal<PublicationState["admission"]["demand"], PublicationDemand>>,
  Assert<
    Equal<PublicationState["admission"]["execution"], PublicationExecution>
  >,
  Assert<Equal<AgentState["observationRevision"], bigint>>,
  Assert<Equal<AgentState["desiredJoinRevision"], bigint>>,
  Assert<Equal<AgentState["room"], string | undefined>>,
  Assert<Equal<AgentState["desiredRoom"], string | undefined>>,
  Assert<Equal<AgentState["error"], ErrorInfo | undefined>>,
  Assert<Equal<ErrorInfo["code"], ErrorCode>>,
  Assert<Equal<ErrorInfo["message"], string>>,
  Assert<NoAny<AgentConfig>>,
  Assert<NoAny<GeneratedWeb.AudioSubscriptionOptions>>,
  Assert<NoAny<GeneratedWeb.VideoSubscriptionOptions>>,
  Assert<
    Equal<
      GeneratedWeb.AudioSubscriptionOptions["jitterBufferTarget"],
      number | undefined
    >
  >,
  Assert<
    Equal<
      GeneratedWeb.VideoSubscriptionOptions["jitterBufferTarget"],
      number | undefined
    >
  >,
  Assert<NoAny<DesiredState>>,
  Assert<NoAny<Snapshot>>,
  Assert<NoAny<Notification>>,
  Assert<NoAny<TopicMessage>>,
  Assert<NoAny<MediaFrame>>,
  Assert<NoAny<TransportStatistics>>,
  Assert<NoAny<AgentError>>,
  Assert<Equal<WebMediaTrack, MediaStreamTrack>>,
  Assert<Equal<WebMediaStream, MediaStream>>,
  Assert<Equal<MediaFrame["data"], Uint8Array>>,
  Assert<Equal<AgentConfig["token"], string>>,
  Assert<Equal<DesiredState["connected"], boolean>>,
  Assert<Equal<Snapshot["desiredRevision"], bigint>>,
  Assert<Equal<Snapshot["joinRevision"], bigint>>,
  Assert<Equal<Snapshot["desiredRoom"], string | undefined>>,
  Assert<Equal<AgentError["message"], string>>,
  Assert<Equal<TransportStatistics["bytesSent"], bigint>>,
  Assert<Equal<TopicMessage["sequence"], bigint>>,
  Assert<
    Equal<
      Extract<
        keyof Snapshot,
        | "participantExternalId"
        | "roomExternalId"
        | "canonicalParticipantId"
        | "canonicalRoomId"
        | "catalog"
        | "mapping"
      >,
      never
    >
  >,
  Assert<
    Equal<
      Extract<
        keyof AgentConfig,
        "roomId" | "requestHeaders" | "manualSubscriptions"
      >,
      never
    >
  >,
  Assert<
    Equal<
      Extract<
        keyof typeof import("../generated/bindings/pulsebeam_agent_web"),
        "MediaRegistryProof" | "normalizeAgentConfig"
      >,
      never
    >
  >,
];

// A removed type-only export must not evade the module value-key check.
// @ts-expect-error the proof type is no longer part of the generated boundary
export type RemovedProof = GeneratedWeb.MediaRegistryProof;

// @ts-expect-error Joined/global catalog metadata is not a generated public DTO.
export type RemovedCatalogSnapshot = GeneratedWeb.CatalogSnapshot;
// @ts-expect-error Receiver mappings are private reconciliation state.
export type RemovedMappingSnapshot = GeneratedWeb.MappingSnapshot;

// Prove the guard itself rejects both top-level and nested untyped data.
// @ts-expect-error any cannot stand in for a generated contract
export type RejectAny = Assert<NoAny<any>>;
// @ts-expect-error nested any must not escape through a record or collection
export type RejectNestedAny = Assert<NoAny<{ entries: { payload: any }[] }>>;

declare const config: AgentConfig;
declare const desired: DesiredState;
declare const snapshot: Snapshot;
declare const notification: Notification;
declare const topic: TopicMessage;
declare const frame: MediaFrame;
declare const statistics: TransportStatistics;
declare const error: AgentError;
declare const publication: GeneratedWeb.VideoPublication;
declare const track: MediaStreamTrack;
declare const stream: MediaStream;

const normalized: AgentConfig = config;
const sameTrack: WebMediaTrack = track;
const sameStream: WebMediaStream = stream;
const bytes: Uint8Array = frame.data;
const payload: Uint8Array = topic.payload;
const published: string = desired.publications[0].trackId;
const participantId: string | undefined = snapshot.participantId;
const publicationState: Readonly<PublicationState> = publication.state();
const publicationUpdates: GeneratedWeb.PublicationUpdates =
  publication.updates();
const publicationKind: MediaKind = publicationState.kind;
const admissionStatus: PublicationAdmissionStatus =
  publicationState.admission.status;
// @ts-expect-error Generated session snapshots cannot enumerate joined-room metadata.
snapshot.catalog;
// @ts-expect-error Physical receiver mappings stay private to reconciliation.
snapshot.mapping;
// @ts-expect-error no parallel publisher identity
topic.publisherId;
// @ts-expect-error no stream incarnation identity
topic.streamId;
// @ts-expect-error topic messages are records, not legacy variants
topic.inner;
// @ts-expect-error canonical room identity is not client configuration
config.roomId;
// @ts-expect-error arbitrary authentication headers are forbidden
config.requestHeaders;
// @ts-expect-error removed manual-subscription API must stay absent
config.manualSubscriptions;
// @ts-expect-error generated media tracks are native objects, not handles
const invalidTrack: WebMediaTrack = 1n;
void [
  desired,
  snapshot,
  notification,
  topic,
  statistics,
  error,
  normalized,
  sameTrack,
  sameStream,
  bytes,
  payload,
  published,
  participantId,
  publicationUpdates,
  publicationKind,
  admissionStatus,
  invalidTrack,
];
