import { useLayoutEffect, useMemo, useRef } from "react";
import {
  AudioCollectionRef,
  AudioPublication,
  AudioSource,
  AudioSubscription,
  DataDelivery,
  DataSetRef,
  LocalAudioTrack,
  LocalDataTrack,
  LocalVideoTrack,
  RemoteAudioTrack,
  RemoteDataTrack,
  RemoteVideoTrack,
  VideoCodec,
  VideoCollectionRef,
  VideoPublication,
  VideoSource,
  VideoSubscription,
  type AudioCollection,
  type AudioSubscriptionOptions,
  type Catalog,
  type VideoCollection,
  type DataPublication,
  type DataPublishOptions,
  type DataSubscription,
  type Pipe,
  type PublicationConfig,
  type RoomRef,
  type VideoPublishOptions,
  type VideoSubscriptionOptions,
  type WatchConfig,
} from "@pulsebeam/web";
import { releaseResource, useResource } from "./resource.js";
import { useStableTarget } from "./stable-target.js";
import {
  publicationTrack,
  type PublishableAudioSource,
  type PublishableVideoSource,
} from "./sources.js";

type Local = LocalVideoTrack | LocalAudioTrack | LocalDataTrack;
type Source =
  | VideoSource
  | AudioSource
  | PublishableVideoSource
  | PublishableAudioSource;
type Publication = VideoPublication | AudioPublication | DataPublication;
type AudioPublishOptions = PublicationConfig & { codec?: never };
type TopicPublishOptions = DataPublishOptions & { codec?: never };
type PublishOptions =
  | VideoPublishOptions
  | AudioPublishOptions
  | TopicPublishOptions;
type Remote =
  | RemoteVideoTrack
  | RemoteAudioTrack
  | RemoteDataTrack
  | VideoCollectionRef
  | AudioCollectionRef
  | DataSetRef;
type Subscription =
  | VideoSubscription
  | AudioSubscription
  | DataSubscription
  | VideoCollection
  | AudioCollection;

function sameSelection(previous: Remote | null, current: Remote | null) {
  if (
    previous instanceof VideoCollectionRef &&
    current instanceof VideoCollectionRef
  )
    return previous.sameSelection(current);
  if (
    previous instanceof AudioCollectionRef &&
    current instanceof AudioCollectionRef
  )
    return previous.sameSelection(current);
  if (previous instanceof DataSetRef && current instanceof DataSetRef)
    return previous.sameSelection(current);
  return false;
}

export function useWatch(
  room: RoomRef | null,
  options?: Partial<WatchConfig>,
): Catalog | null {
  const target = useStableTarget(
    room
      ? {
          room,
          config: {
            limit: options?.limit ?? 100,
            cursor: options?.cursor?.slice() ?? new Uint8Array(),
          },
        }
      : null,
    (previous, current) =>
      previous !== null &&
      current !== null &&
      previous.room === current.room &&
      previous.config.limit === current.config.limit &&
      previous.config.cursor.length === current.config.cursor.length &&
      previous.config.cursor.every(
        (value, index) => value === current.config.cursor[index],
      ),
  );
  return useResource(target, () => target!.room.watch(target!.config)).value;
}

function usePublication(
  track: Local | null,
  source?: Source | null,
  options?: PublishOptions,
) {
  const mode =
    track instanceof LocalDataTrack
      ? ((options as DataPublishOptions | undefined)?.delivery ??
        DataDelivery.Reliable)
      : undefined;
  const codec =
    track instanceof LocalVideoTrack
      ? (options?.codec ?? VideoCodec.H264)
      : undefined;
  const enabled = (options as PublicationConfig | undefined)?.enabled ?? true;
  const target = useMemo(
    () => track && { track, mode, codec },
    [track, mode, codec],
  );
  const publication = useResource<Publication>(target, () => {
    if (track instanceof LocalDataTrack)
      return track.publish(options as DataPublishOptions | undefined);
    if (track instanceof LocalVideoTrack)
      return track.publish({ enabled, codec: codec ?? VideoCodec.H264 });
    if (track instanceof LocalAudioTrack) return track.publish({ enabled });
    throw new TypeError("Expected an SDK local track");
  });
  const owner = publication.value;
  useLayoutEffect(() => {
    if (
      !(owner instanceof VideoPublication) &&
      !(owner instanceof AudioPublication)
    )
      return;
    if (owner.state().configuration.enabled !== enabled)
      owner.configure({ enabled });
  }, [owner, enabled]);

  const cleanup = useRef(Promise.resolve());
  useLayoutEffect(() => {
    if (!owner || !source) return;
    let active = true;
    let pipe: Pipe | undefined;
    void cleanup.current.then(() => {
      if (!active) return;
      try {
        const input =
          "pipeTo" in source ? source : publicationTrack(source, source.kind);
        if (input instanceof VideoSource && owner instanceof VideoPublication)
          pipe = input.pipeTo(owner);
        else if (
          input instanceof AudioSource &&
          owner instanceof AudioPublication
        )
          pipe = input.pipeTo(owner);
        else
          throw new TypeError(
            "Source and publication media kinds do not match",
          );
        if (!active && pipe) void releaseResource(pipe);
      } catch (error) {
        if (active) publication.reportFailure(error);
      }
    });
    return () => {
      active = false;
      const prior = pipe;
      if (prior)
        cleanup.current = cleanup.current.then(() => releaseResource(prior));
    };
  }, [owner, source]);
  return owner;
}

export function usePublish(
  track: LocalVideoTrack | null,
  source?: VideoSource | PublishableVideoSource | null,
  options?: VideoPublishOptions,
): VideoPublication | null;
export function usePublish(
  track: LocalAudioTrack | null,
  source?: AudioSource | PublishableAudioSource | null,
  options?: AudioPublishOptions,
): AudioPublication | null;
export function usePublish(
  track: LocalDataTrack | null,
  source?: null,
  options?: TopicPublishOptions,
): DataPublication | null;
export function usePublish(
  track: Local | null,
  source?: Source | null,
  options?: PublishOptions,
): Publication | null {
  return usePublication(track, source, options);
}

export function useSubscribe(
  track: VideoCollectionRef | null,
): VideoCollection | null;
export function useSubscribe(
  track: AudioCollectionRef | null,
): AudioCollection | null;
export function useSubscribe(
  track: RemoteVideoTrack | null,
  options?: VideoSubscriptionOptions,
): VideoSubscription | null;
export function useSubscribe(
  track: RemoteAudioTrack | null,
  options?: AudioSubscriptionOptions,
): AudioSubscription | null;
export function useSubscribe(
  track: RemoteDataTrack | DataSetRef | null,
): DataSubscription | null;
export function useSubscribe(
  selection: Remote | null,
  options?: VideoSubscriptionOptions,
): Subscription | null {
  const track = useStableTarget(selection, sameSelection);
  const video = track instanceof RemoteVideoTrack;
  const { visible, height, minHeight, minFps, priority } =
    (video ? options : undefined) ?? {};
  const jitterBufferTarget = options?.jitterBufferTarget;
  const requested = useMemo<VideoSubscriptionOptions>(
    () =>
      video
        ? { visible, height, minHeight, minFps, priority, jitterBufferTarget }
        : { jitterBufferTarget },
    [video, visible, height, minHeight, minFps, priority, jitterBufferTarget],
  );
  const applied = useRef<
    { owner: Subscription; options: VideoSubscriptionOptions } | undefined
  >(undefined);
  const subscription = useResource<Subscription>(track, () => {
    const owner =
      track instanceof RemoteVideoTrack || track instanceof RemoteAudioTrack
        ? track.subscribe(requested)
        : track?.subscribe();
    if (!owner) throw new TypeError("Expected an SDK remote track");
    applied.current = { owner, options: requested };
    return owner;
  });
  const owner = subscription.value;
  useLayoutEffect(() => {
    const prior = applied.current;
    if (prior && prior.owner === owner && prior.options === requested) return;
    if (
      owner instanceof VideoSubscription ||
      owner instanceof AudioSubscription
    ) {
      owner.configure(requested);
      applied.current = { owner, options: requested };
    }
  }, [owner, requested]);
  return owner;
}
