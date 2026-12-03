import {
  ErrorCode,
  type ErrorInfo,
} from "../generated/bindings/pulsebeam_agent_core.js";
import { WebAgentError } from "../generated/bindings/pulsebeam_agent_web.js";

export interface PlaybackLease {
  track(): MediaStreamTrack | null;
  isClosed(): boolean;
  close(): Promise<void>;
}

export interface PlaybackReceiver {
  observe(signal: AbortSignal): Promise<PlaybackLease | undefined>;
  isClosed(): boolean;
  canRetryObservation?(): boolean;
  updates?(): {
    next(): Promise<unknown | undefined>;
    close(): void;
  };
}

export type PlaybackInput =
  | PlaybackReceiver
  | {
      track(): MediaStreamTrack | null;
      watch?(listener: () => void): () => void;
    };

export interface BorrowedMediaAttachment {
  setAutoPlay(value: boolean): void;
  retryPlayback(): Promise<void>;
  close(): Promise<void>;
}

export interface PlaybackTarget {
  source: PlaybackInput;
  kind: "video" | "audio";
  element: HTMLMediaElement;
  autoPlay: boolean;
  onPlaybackError(info: ErrorInfo, retry: () => Promise<void>): void;
  failed(error: unknown): void;
}

const unavailable = (): ErrorInfo => ({
  code: ErrorCode.NotReady,
  message: "No media is ready to play yet.",
});
const cancelled = (): ErrorInfo => ({
  code: ErrorCode.Cancelled,
  message: "The media view was closed.",
});
const superseded = (): ErrorInfo => ({
  code: ErrorCode.Superseded,
  message: "This playback attempt is no longer current.",
});
const unsupported = (): ErrorInfo => ({
  code: ErrorCode.Unsupported,
  message: "This browser cannot play the media format.",
});
const playbackFailed = (): ErrorInfo => ({
  code: ErrorCode.PlaybackFailed,
  message: "The browser could not play the media. Try playing it again.",
});
const operation = (info: ErrorInfo) => WebAgentError.Operation.new({ info });

function playError(error: unknown): ErrorInfo {
  if (!(error instanceof DOMException)) throw error;
  switch (error.name) {
    case "NotAllowedError":
      return {
        code: ErrorCode.PlaybackBlocked,
        message: "The browser blocked playback. Select Play to try again.",
      };
    case "NotSupportedError":
      return unsupported();
    case "AbortError":
    case "NotReadableError":
    case "NetworkError":
    case "EncodingError":
      return playbackFailed();
    default:
      throw error;
  }
}

export function attachPlayback({
  source,
  kind,
  element,
  autoPlay,
  onPlaybackError,
  failed,
}: PlaybackTarget): BorrowedMediaAttachment {
  let live = true;
  let autoplay = autoPlay;
  let sourceEpoch = 0;
  let playTicket = 0;
  let decoderFailure: { ticket: number; info: ErrorInfo } | undefined;
  let readiness = 0;
  let failure: { info: ErrorInfo; retry(): Promise<void> } | undefined;
  const stream = new MediaStream();
  element.srcObject = stream;
  let track: MediaStreamTrack | undefined;
  let observation: PlaybackLease | undefined;
  let pending: Promise<boolean | undefined> | undefined;
  let controller: AbortController | undefined;
  let cursor: ReturnType<NonNullable<PlaybackReceiver["updates"]>> | undefined;
  let unwatch: (() => void) | undefined;
  let unlisten: (() => void) | undefined;
  const releases = new Set<Promise<void>>();
  let releaseFailure: { error: unknown } | undefined;
  const release = (output: PlaybackLease) => {
    // Defer the call so a synchronous throw is covered by the same cleanup path.
    const closing = Promise.resolve().then(() => output.close());
    releases.add(closing);
    void closing.then(
      () => releases.delete(closing),
      (error: unknown) => {
        releases.delete(closing);
        releaseFailure ??= { error };
        if (live) failed(error);
      },
    );
    return closing;
  };
  const activeTrack = () =>
    track?.readyState === "live" &&
    element.srcObject === stream &&
    !observation?.isClosed();
  const report = (
    info: ErrorInfo,
    ownsFailure: () => boolean,
    attempt: () => Promise<void>,
  ) => {
    const current = {
      info,
      retry: async () => {
        if (!live) throw operation(cancelled());
        if (failure !== current || !ownsFailure())
          throw operation(superseded());
        await attempt();
      },
    };
    failure = current;
    onPlaybackError(current.info, current.retry);
  };
  const play = async (explicit: boolean) => {
    if (!live || !activeTrack()) {
      if (explicit) throw operation(live ? unavailable() : cancelled());
      return;
    }
    const ticket = ++playTicket;
    const stillCurrent = () => live && ticket === playTicket && activeTrack();
    const decoder = () =>
      decoderFailure?.ticket === ticket ? decoderFailure.info : undefined;
    try {
      await element.play();
    } catch (error) {
      if (stillCurrent()) {
        const priorFailure = decoder();
        const info = priorFailure ?? playError(error);
        if (!priorFailure) report(info, activeTrack, () => play(true));
        if (explicit) throw operation(info);
        return;
      }
    }
    if (!stillCurrent()) {
      if (explicit) throw operation(live ? superseded() : cancelled());
      return;
    }
    const decodeError = decoder();
    if (decodeError) {
      if (explicit) throw operation(decodeError);
      return;
    }
    failure = undefined;
  };
  const autoPlayCurrent = () => {
    void play(false).catch(failed);
  };
  const detach = () => {
    ++sourceEpoch;
    ++playTicket;
    failure = undefined;
    decoderFailure = undefined;
    unlisten?.();
    unlisten = undefined;
    if (track) stream.removeTrack(track);
    track = undefined;
    if (element.srcObject === stream) element.srcObject = null;
  };
  const retire = () => {
    const old = observation;
    observation = undefined;
    try {
      detach();
    } finally {
      if (old) void release(old);
    }
  };
  const present = (next: MediaStreamTrack, automatic: boolean) => {
    track = next;
    const ended = () => {
      retire();
      reconcile();
    };
    const decoderError = () => {
      if (!live || !activeTrack() || !element.error || element.error.code === 1)
        return;
      const info = element.error.code === 4 ? unsupported() : playbackFailed();
      decoderFailure = { ticket: playTicket, info };
      report(info, activeTrack, () => play(true));
    };
    next.addEventListener("ended", ended);
    element.addEventListener("error", decoderError);
    unlisten = () => {
      next.removeEventListener("ended", ended);
      element.removeEventListener("error", decoderError);
    };
    stream.addTrack(next);
    element.srcObject = stream;
    if (automatic && autoplay) autoPlayCurrent();
  };
  const acquire = async (explicit: boolean) => {
    if (
      !("observe" in source) ||
      source.isClosed() ||
      !live ||
      pending ||
      (explicit && source.canRetryObservation?.() === false)
    ) {
      if (explicit) throw operation(live ? unavailable() : cancelled());
      return;
    }
    const acquisition = new AbortController();
    controller = acquisition;
    const start = readiness;
    const epoch = sourceEpoch;
    const current = () =>
      live &&
      epoch === sourceEpoch &&
      !acquisition.signal.aborted &&
      !source.isClosed();
    const work = async () => {
      if (!current()) {
        if (explicit) throw operation(live ? superseded() : cancelled());
        return;
      }
      let output: PlaybackLease | undefined;
      try {
        output = await source.observe(acquisition.signal);
      } catch (error) {
        if (!current()) {
          if (explicit) throw operation(live ? superseded() : cancelled());
          return;
        }
        if (!WebAgentError.Operation.instanceOf(error)) throw error;
        const info = error.inner.info;
        switch (info.code) {
          case ErrorCode.Closed:
          case ErrorCode.Replaced:
          case ErrorCode.NotReady:
            if (explicit) throw error;
            return;
          case ErrorCode.PlaybackFailed:
          case ErrorCode.Unsupported:
            report(info, current, () => acquire(true));
            if (explicit) throw error;
            return;
          default:
            throw error;
        }
      }
      let next: MediaStreamTrack | null | undefined;
      try {
        if (current() && output && !output.isClosed()) next = output.track();
      } catch (error) {
        if (output) void release(output);
        throw error;
      }
      if (
        !current() ||
        !output ||
        !next ||
        next.readyState !== "live" ||
        next.kind !== kind
      ) {
        if (output) await release(output);
        if (explicit)
          throw operation(
            !live ? cancelled() : current() ? unavailable() : superseded(),
          );
        return;
      }
      observation = output;
      failure = undefined;
      try {
        present(next, !explicit);
      } catch (error) {
        retire();
        throw error;
      }
      return true;
    };
    // A synchronous observer failure follows the same settlement path as rejection.
    const settling = Promise.resolve().then(work);
    pending = settling;
    let attached: boolean | undefined;
    try {
      attached = await settling;
    } finally {
      pending = undefined;
      controller = undefined;
      if (live && readiness !== start) reconcile();
    }
    if (explicit && attached) await play(true);
  };
  function reconcile() {
    if (!live || !("observe" in source)) return;
    if (source.isClosed()) {
      retire();
      controller?.abort();
      return;
    }
    if (activeTrack()) return;
    if (observation) retire();
    if (!pending)
      void acquire(false).catch((error: unknown) => {
        if (live) failed(error);
      });
  }
  try {
    if ("observe" in source) {
      cursor = source.updates?.();
      if (!cursor) reconcile();
      else
        void (async () => {
          while (live) {
            const state = await cursor!.next();
            if (!live || state === undefined) return;
            ++readiness;
            reconcile();
          }
        })().catch((error: unknown) => {
          if (live) failed(error);
        });
    } else {
      const update = () => {
        retire();
        const next = source.track();
        if (next?.kind === kind && next.readyState === "live")
          present(next, true);
      };
      unwatch = source.watch?.(update);
      update();
    }
  } catch (error) {
    failed(error);
  }

  let closing: Promise<void> | undefined;
  return {
    setAutoPlay(value) {
      if (!live || autoplay === value) return;
      autoplay = value;
      ++playTicket;
      if (autoplay) autoPlayCurrent();
    },
    retryPlayback: () => (failure ? failure.retry() : play(true)),
    close() {
      if (closing) return closing;
      live = false;
      controller?.abort();
      const cleanup = [() => cursor?.close(), unwatch, retire];
      for (const run of cleanup) {
        try {
          run?.();
        } catch (error) {
          releaseFailure ??= { error };
        }
      }
      return (closing = Promise.allSettled([pending, ...releases]).then(() => {
        if (releaseFailure) throw releaseFailure.error;
      }));
    },
  };
}
