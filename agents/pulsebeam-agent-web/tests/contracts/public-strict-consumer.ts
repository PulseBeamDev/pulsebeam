import {
  Agent,
  AgentStatus,
  Catalog,
  DataDelivery,
  DataEvent,
  PacketEvent,
  PacketPublishOptions,
  LogLevel,
  VideoCodec,
  VideoSource,
  WatchStatus,
  type AgentConfig,
  type CatalogPage,
  type CatalogParticipantInfo,
  type AudioSubscriptionOptions,
  type VideoCollectionEntry,
  type VideoObservation,
  type VideoSubscriptionOptions,
} from "@pulsebeam/web";

const config: AgentConfig = {
  endpoint: "https://media.example",
  token: "opaque",
  logLevel: LogLevel.Info,
};
const agent = new Agent(config);
const status: AgentStatus = agent.state().status;
const connected = status === AgentStatus.Joined;
const observationRevision: bigint = agent.state().observationRevision;
const admittedParticipant: string | undefined = agent.state().participantId;
agent.join("demo");
agent.leave();
agent.renew("renewed");

const room = agent.room("demo");
const grid = room.video({ trackId: "camera" }).subscribe();
const entries: VideoCollectionEntry[] = grid.state().tracks;
for (const { publicationId, participantId, trackId, track } of entries) {
  const output = await track.playbackOutput();
  const media: MediaStreamTrack | undefined = output.track();
  void [publicationId, participantId, trackId, media];
  await output.close();
  // @ts-expect-error a borrowed track cannot close collection membership
  track.close();
}
const gridUpdates = grid.updates();
await gridUpdates.next();
gridUpdates.close();
await grid.close();
await room.audio().subscribe().close();

const watch: Catalog = room.watch({ limit: 10, cursor: new Uint8Array() });
const state = watch.state();
const page: CatalogPage | undefined =
  state.status === WatchStatus.Live ? state.page : undefined;
const participants: CatalogParticipantInfo[] | undefined = page?.participants();
const cursor: Uint8Array | undefined = page?.nextCursor();
if (page) {
  const revision: bigint = page.revision();
  const expires: bigint = page.cursorExpiresAtUnixSeconds();
  void [revision, expires];
}
for (const entry of participants ?? []) {
  room.participant(entry.id).video("camera");
  // @ts-expect-error Catalog rows are metadata, not participant handles.
  entry.video("camera");
}
const local = agent.video("camera");
declare const media: MediaStreamTrack;
const source = VideoSource.fromTrack(media);
const publication = local.publish({
  enabled: true,
  codec: VideoCodec.H264,
});
const input = source.pipeTo(publication);
publication.configure({ enabled: false });
const remote = room.participant("peer");
const videoOptions: VideoObservation = {
  visible: true,
  height: 360,
  minHeight: 0,
  minFps: 15,
  priority: 10,
};
const reception = remote.video("camera").subscribe(videoOptions);
reception.configure(videoOptions);
const videoHint: VideoSubscriptionOptions = { jitterBufferTarget: 100 };
reception.configure(videoHint);
reception.configure();
await remote.video("camera").subscribe(videoHint).close();
const audioHint: AudioSubscriptionOptions = { jitterBufferTarget: 0 };
const audioReception = remote.audio("microphone").subscribe(audioHint);
audioReception.configure({ jitterBufferTarget: 25.5 });
audioReception.configure({});
await audioReception.close();
await remote.audio("microphone").subscribe().close();
const output = await reception.playbackOutput();
const received: MediaStreamTrack | undefined = output.track();
const sender = agent
  .data("Radar")
  .publishPackets(PacketPublishOptions.create({ clockRate: 48000 }));
const reader = remote.data("Radar").subscribePackets();
const packetEvent = await reader.next();
if (packetEvent && PacketEvent.Primary.instanceOf(packetEvent)) {
  const rejected = sender.submit(packetEvent.inner.packet);
  if (rejected) rejected.packet.payload.slice();
}
await reader.close();
await sender.close();

const dataSet = room.data({ trackId: "data" }).subscribe();
const setEvent = await dataSet.next();
if (setEvent && DataEvent.SourceFailed.instanceOf(setEvent)) {
  const publicationId: string = setEvent.inner.publicationId;
  const trackId: string = setEvent.inner.trackId;
  void [publicationId, trackId, setEvent.inner.error];
}
await dataSet.close();
const data = agent.data("data").publish({ delivery: DataDelivery.Reliable });
await data.send(Uint8Array.of(0, 255));
// @ts-expect-error Message framing accepts application bytes only.
await data.send(Uint8Array.of(1), { capturedAt: 1 });
const messages = remote.data("data").subscribe();
const event = await messages.next();
if (event && DataEvent.Message.instanceOf(event)) {
  const bytes: Uint8Array = event.inner.data;
  const sequence: bigint = event.inner.sequence;
  const publication: string = event.inner.publicationId;
  const participant: string = event.inner.participantId;
  // @ts-expect-error no parallel publisher identity
  event.inner.publisherId;
  // @ts-expect-error no stream incarnation identity
  event.inner.streamId;
  void [bytes, sequence, publication, participant];
}
const updates = agent.updates();
await updates.next();
updates.close();
await Promise.all([
  input.close(),
  output.close(),
  reception.close(),
  publication.close(),
  watch.close(),
  source.close(),
  messages.close(),
  data.close(),
]);
await agent.close();
void [
  connected,
  observationRevision,
  admittedParticipant,
  participants,
  cursor,
  received,
];

// @ts-expect-error No handwritten factory.
import { createAgent } from "@pulsebeam/web";
// @ts-expect-error Low-level transport runtime is not public.
import { BrowserRuntime } from "@pulsebeam/web";
// @ts-expect-error Removed descriptor factory.
import { track } from "@pulsebeam/web";
// @ts-expect-error No handwritten Watch alias.
import type { Watch } from "@pulsebeam/web";
// @ts-expect-error No implicit reconnect without explicit join intent.
agent.reconnect();
// @ts-expect-error No unpinned participant lookup.
agent.participant("peer");
// @ts-expect-error Use state().status.
agent.connection;
// @ts-expect-error Session config has no room.
new Agent({ ...config, roomId: "demo" });
// @ts-expect-error Catalog metadata is only available through watch ownership.
agent.state().catalog;
// @ts-expect-error Physical receiver mapping is private.
agent.state().mapping;
// @ts-expect-error Publish owns input association through a separate pipe.
local.publish(source);
// @ts-expect-error Source replacement belongs to pipes.
publication.setSource(source);
// @ts-expect-error Browser sender settings are not publication options.
publication.configureSender({ contentHint: "text" });
// @ts-expect-error Playback output acquisition belongs to an owned subscription.
remote.video("camera").playbackOutput();
// @ts-expect-error Remote endpoints cannot publish.
remote.data("data").publish();
// @ts-expect-error Local endpoints cannot subscribe.
agent.data("data").subscribe();
// @ts-expect-error Data must be bytes, not an implicit JSON codec.
await data.send({ test: true });

// @ts-expect-error Rows and continuation belong to one optional page.
watch.state().participants;
