import { useLayoutEffect, useRef } from "react";
import {
  Audio,
  Video,
  type AudioProps,
  type PlaybackError,
  type VideoProps,
} from "@pulsebeam/react";

export type PlaybackNotice = (
  view: string,
  failure: PlaybackError | null,
) => void;
type NoticeProps = { view: string; notify: PlaybackNotice };

type Source = VideoProps["source"] | AudioProps["source"];

function useNotice<T extends Source>(
  source: T,
  sameAdmission: (previous: T, next: T) => boolean,
  { view, notify }: NoticeProps,
) {
  const current = useRef(source);
  useLayoutEffect(() => {
    const previous = current.current;
    current.current = source;
    if (previous !== source && !sameAdmission(previous, source))
      notify(view, null);
  }, [source, sameAdmission, view, notify]);
  useLayoutEffect(() => () => notify(view, null), [view, notify]);
  return (failure: PlaybackError) => notify(view, failure);
}

function sameVideo(previous: VideoProps["source"], next: VideoProps["source"]) {
  return previous &&
    next &&
    "sameAdmission" in previous &&
    "sameAdmission" in next
    ? previous.sameAdmission(next)
    : false;
}

function sameAudio(previous: AudioProps["source"], next: AudioProps["source"]) {
  return previous &&
    next &&
    "sameAdmission" in previous &&
    "sameAdmission" in next
    ? previous.sameAdmission(next)
    : false;
}

export function RoomVideo({
  view,
  notify,
  source,
  ...props
}: VideoProps & NoticeProps) {
  const onPlaybackError = useNotice(source, sameVideo, { view, notify });
  return <Video {...props} source={source} onPlaybackError={onPlaybackError} />;
}

export function RoomAudio({
  view,
  notify,
  source,
  ...props
}: AudioProps & NoticeProps) {
  const onPlaybackError = useNotice(source, sameAudio, { view, notify });
  return <Audio {...props} source={source} onPlaybackError={onPlaybackError} />;
}
