import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { useCommittedRef } from "./committed-ref.js";
import {
  AgentError,
  ErrorCode,
  AudioSource as WebAudioSource,
  VideoSource as WebVideoSource,
  type ErrorInfo,
} from "@pulsebeam/web";
import {
  publishableVideoSource,
  publishableAudioSource,
  releasePublicationSource,
  type PublishableVideoSource,
  type PublishableAudioSource,
} from "./sources.js";

function operationError(info: ErrorInfo) {
  return AgentError.Operation.new({ info });
}

function mediaFailure(error: unknown): ErrorInfo {
  if (!(error instanceof DOMException)) throw error;
  switch (error.name) {
    case "NotAllowedError":
    case "SecurityError":
      return {
        code: ErrorCode.PermissionDenied,
        message:
          "Media access was not granted. Check browser permissions and try again.",
      };
    case "NotFoundError":
      return missingDevice;
    case "NotReadableError":
      return {
        code: ErrorCode.DeviceBusy,
        message:
          "The media device could not be opened. Close other apps using it and try again.",
      };
    case "OverconstrainedError":
      return {
        code: ErrorCode.ConstraintUnsatisfied,
        message:
          "The device cannot meet the media constraints. Change the device or settings and try again.",
      };
    case "NotSupportedError":
      return unsupported;
    case "AbortError":
    case "InvalidStateError":
      return {
        code: ErrorCode.CaptureFailed,
        message:
          "The browser could not start media access. Return to the active tab and try again.",
      };
    default:
      throw error;
  }
}

const missingDevice: ErrorInfo = {
  code: ErrorCode.DeviceNotFound,
  message:
    "The requested media device is unavailable. Reconnect it or select another device.",
};
const unsupported: ErrorInfo = {
  code: ErrorCode.Unsupported,
  message:
    "Media access is unavailable here. Use a supported browser and a secure page.",
};
const deviceLost: ErrorInfo = {
  code: ErrorCode.DeviceLost,
  message:
    "A capture device stopped. Reconnect it or select another device and try again.",
};
const cancelled: ErrorInfo = {
  code: ErrorCode.Cancelled,
  message: "The capture request was stopped.",
};
const superseded: ErrorInfo = {
  code: ErrorCode.Superseded,
  message: "A newer capture request replaced this request.",
};

type MediaResult<T> = { value: T } | { error: ErrorInfo };

async function mediaOperation<T>(
  call: () => Promise<T> | undefined,
): Promise<MediaResult<T>> {
  try {
    const result = call();
    return result ? { value: await result } : { error: unsupported };
  } catch (error) {
    return { error: mediaFailure(error) };
  }
}

export interface CameraDevice {
  readonly kind: "camera";
  readonly id: string;
  readonly label: string;
}
export interface MicrophoneDevice {
  readonly kind: "microphone";
  readonly id: string;
  readonly label: string;
}
export interface DevicesResult {
  readonly cameras: readonly CameraDevice[];
  readonly microphones: readonly MicrophoneDevice[];
  readonly state: "loading" | "ready" | "error";
  readonly error: ErrorInfo | null;
}

const refreshers = new Set<() => void>();
const EMPTY_DEVICES: DevicesResult = {
  cameras: [],
  microphones: [],
  state: "loading",
  error: null,
};

export function useDevices(): DevicesResult {
  const [result, setResult] = useState(EMPTY_DEVICES);
  useEffect(() => {
    let live = true;
    let revision = 0;
    const permissions: PermissionStatus[] = [];
    const media = navigator.mediaDevices;
    const unexpected = (error: unknown) => {
      if (live)
        setResult(() => {
          throw error;
        });
    };
    const refresh = async () => {
      const requested = ++revision;
      try {
        const enumeration = await mediaOperation(() =>
          media?.enumerateDevices?.(),
        );
        if (!live || requested !== revision) return;
        if ("error" in enumeration) {
          setResult((before) => ({
            ...before,
            state: "error",
            error: enumeration.error,
          }));
          return;
        }
        setResult({
          cameras: enumeration.value
            .filter((d) => d.kind === "videoinput")
            .map((d) => ({ kind: "camera", id: d.deviceId, label: d.label })),
          microphones: enumeration.value
            .filter((d) => d.kind === "audioinput")
            .map((d) => ({
              kind: "microphone",
              id: d.deviceId,
              label: d.label,
            })),
          state: "ready",
          error: null,
        });
      } catch (error) {
        if (requested === revision) unexpected(error);
      }
    };
    const onChange = () => {
      void refresh();
    };
    refreshers.add(onChange);
    media?.addEventListener?.("devicechange", onChange);
    const observePermission = async (name: "camera" | "microphone") => {
      let status: PermissionStatus | undefined;
      try {
        status = await navigator.permissions?.query({
          name: name as PermissionName,
        });
      } catch (error) {
        // Some browsers expose query() but do not recognize these permission names.
        if (
          error instanceof TypeError ||
          (error instanceof DOMException && error.name === "NotSupportedError")
        )
          return;
        throw error;
      }
      if (!live || !status) return;
      permissions.push(status);
      status.addEventListener("change", onChange);
    };
    for (const name of ["camera", "microphone"] as const) {
      void observePermission(name).catch(unexpected);
    }
    onChange();
    return () => {
      live = false;
      refreshers.delete(onChange);
      media?.removeEventListener?.("devicechange", onChange);
      for (const status of permissions)
        status.removeEventListener("change", onChange);
    };
  }, []);
  return result;
}

export interface VideoCaptureSettings {
  readonly width?: number;
  readonly height?: number;
  readonly frameRate?: number;
}
export interface AudioCaptureSettings {
  readonly echoCancellation?: boolean;
  readonly noiseSuppression?: boolean;
  readonly autoGainControl?: boolean;
}
export interface CapturedVideo extends PublishableVideoSource {
  readonly device: CameraDevice | null;
  readonly settings: VideoCaptureSettings;
}
export interface CapturedAudio extends PublishableAudioSource {
  readonly device: MicrophoneDevice | null;
  readonly settings: AudioCaptureSettings;
}
export interface DeviceCapture {
  readonly video:
    boolean | (VideoCaptureSettings & { readonly device?: CameraDevice });
  readonly audio:
    boolean | (AudioCaptureSettings & { readonly device?: MicrophoneDevice });
}
export interface DisplayCapture {
  readonly video: true | VideoCaptureSettings;
  readonly audio: boolean;
}
export interface CaptureResult {
  readonly video: CapturedVideo | null;
  readonly audio: CapturedAudio | null;
  readonly status: "idle" | "requesting" | "active";
  readonly error: ErrorInfo | null;
  request(): Promise<void>;
  stop(): void;
}

const videoPreferences = ["width", "height", "frameRate"] as const;
const audioPreferences = [
  "echoCancellation",
  "noiseSuppression",
  "autoGainControl",
] as const;
type CaptureConstraints = {
  video: boolean | MediaTrackConstraints;
  audio: boolean | MediaTrackConstraints;
};
function constraints(
  options: DeviceCapture | DisplayCapture,
  display: boolean,
): CaptureConstraints {
  if (
    display &&
    (options.video === false || typeof options.audio !== "boolean")
  ) {
    throw new TypeError(
      "Display capture requires video and a boolean audio option.",
    );
  }
  const translate = (
    kind: "video" | "audio",
  ): boolean | MediaTrackConstraints => {
    const value = options[kind];
    if (typeof value === "boolean") return value;
    if (typeof value !== "object" || value === null || Array.isArray(value)) {
      throw new TypeError(`Invalid ${kind} capture options.`);
    }
    const result: MediaTrackConstraints = {};
    const keys: readonly string[] =
      kind === "video" ? videoPreferences : audioPreferences;
    for (const [key, preference] of Object.entries(value)) {
      if (key === "device" && !display) {
        if (preference === undefined) continue;
        const device = preference as CameraDevice | MicrophoneDevice | null;
        if (
          !device ||
          device.kind !== (kind === "video" ? "camera" : "microphone") ||
          typeof device.id !== "string" ||
          !device.id.trim()
        ) {
          throw new TypeError(`Invalid exact ${kind} capture device.`);
        }
        result.deviceId = { exact: device.id };
        continue;
      }
      if (!keys.includes(key))
        throw new TypeError(`Unsupported ${kind} capture option: ${key}.`);
      if (preference === undefined) continue;
      if (kind === "video") {
        if (typeof preference !== "number")
          throw new TypeError(`${key} must be a number.`);
        if (!Number.isFinite(preference) || preference <= 0)
          throw new RangeError(`${key} must be finite and positive.`);
      } else if (typeof preference !== "boolean") {
        throw new TypeError(`${key} must be a boolean.`);
      }
      Object.assign(result, { [key]: { ideal: preference } });
    }
    return result;
  };
  return { video: translate("video"), audio: translate("audio") };
}

type CaptureSources = Pick<CaptureResult, "video" | "audio">;
type Snapshot = Omit<CaptureResult, "request" | "stop">;
type Session = {
  stream: MediaStream;
  videoTrack?: MediaStreamTrack;
  audioTrack?: MediaStreamTrack;
  sources: CaptureSources;
  onEnded: () => void;
};
type Outcome = { session: Session | null; error: ErrorInfo | null };
type Attempt = {
  outcome?: Outcome;
  resolve(): void;
  reject(error: unknown): void;
};
type View = Snapshot & { outcome?: Outcome };
const EMPTY_SOURCES: CaptureSources = { video: null, audio: null };
const EMPTY_CAPTURE: View = { ...EMPTY_SOURCES, status: "idle", error: null };

function stopStream(stream: MediaStream) {
  for (const track of stream.getTracks())
    if (track.readyState === "live") track.stop();
}
function releaseSession(session: Session) {
  for (const track of session.stream.getTracks())
    track.removeEventListener("ended", session.onEnded);
  releasePublicationSource(session.sources.video);
  releasePublicationSource(session.sources.audio);
  stopStream(session.stream);
}

function createSession(
  stream: MediaStream,
  chosen: CaptureConstraints,
  display: boolean,
  onEnded: (session: Session) => void,
): MediaResult<Session> {
  const video = chosen.video ? stream.getVideoTracks()[0] : undefined;
  const audio = chosen.audio ? stream.getAudioTracks()[0] : undefined;
  const videoSettings =
    video?.readyState === "live" ? video.getSettings() : undefined;
  const audioSettings =
    audio?.readyState === "live" ? audio.getSettings() : undefined;
  const matches = (
    requested: boolean | MediaTrackConstraints,
    actual: MediaTrackSettings | undefined,
  ) => {
    if (!requested) return true;
    if (!actual) return false;
    const device =
      typeof requested === "boolean" ? undefined : requested.deviceId;
    const exact =
      typeof device === "object" && !Array.isArray(device)
        ? device.exact
        : undefined;
    return !exact || !actual.deviceId || actual.deviceId === exact;
  };
  if (
    !matches(chosen.video, videoSettings) ||
    (!display && !matches(chosen.audio, audioSettings))
  ) {
    return { error: missingDevice };
  }
  const device = (
    track: MediaStreamTrack,
    settings: MediaTrackSettings,
    kind: "camera" | "microphone",
  ) =>
    !display && settings.deviceId
      ? { kind, id: settings.deviceId, label: track.label }
      : null;
  const settings = <K extends keyof MediaTrackSettings, T>(
    keys: readonly K[],
    actual: MediaTrackSettings,
    accepts: (value: unknown) => value is T,
  ) => {
    const observed: Partial<Record<K, T>> = {};
    for (const key of keys) {
      const value = actual[key];
      if (accepts(value)) observed[key] = value;
    }
    return observed;
  };
  let capturedVideo: CapturedVideo | null = null;
  let capturedAudio: CapturedAudio | null = null;
  try {
    if (video && videoSettings) {
      if (display && "contentHint" in video) video.contentHint = "detail";
      const selected = device(
        video,
        videoSettings,
        "camera",
      ) as CameraDevice | null;
      capturedVideo = publishableVideoSource(
        {
          kind: "video",
          device: selected,
          settings: settings(
            videoPreferences,
            videoSettings,
            (value): value is number =>
              typeof value === "number" && Number.isFinite(value),
          ),
        },
        WebVideoSource.fromTrack(video),
      );
    }
    if (audio && audioSettings) {
      const selected = device(
        audio,
        audioSettings,
        "microphone",
      ) as MicrophoneDevice | null;
      capturedAudio = publishableAudioSource(
        {
          kind: "audio",
          device: selected,
          settings: settings(
            audioPreferences,
            audioSettings,
            (value) => typeof value === "boolean",
          ),
        },
        WebAudioSource.fromTrack(audio),
      );
    }
    const session: Session = {
      stream,
      videoTrack: capturedVideo ? video : undefined,
      audioTrack: capturedAudio ? audio : undefined,
      sources: { video: capturedVideo, audio: capturedAudio },
      onEnded: () => onEnded(session),
    };
    for (const track of stream.getTracks()) {
      if (track === session.videoTrack || track === session.audioTrack)
        track.addEventListener("ended", session.onEnded);
      else if (track.readyState === "live") track.stop();
    }
    return { value: session };
  } catch (error) {
    releasePublicationSource(capturedVideo);
    releasePublicationSource(capturedAudio);
    throw error;
  }
}

export function useCapture(
  source: "device",
  options: DeviceCapture,
): CaptureResult;
export function useCapture(
  source: "display",
  options: DisplayCapture,
): CaptureResult;
export function useCapture(
  source: "device" | "display",
  options: DeviceCapture | DisplayCapture,
): CaptureResult {
  const [view, setView] = useState(EMPTY_CAPTURE);
  const committed = useCommittedRef({ source, options });
  const mounted = useRef(false);
  const current = useRef<Session | null>(null);
  const pending = useRef<Attempt | null>(null);
  const diagnostic = useRef<ErrorInfo | null>(null);

  const publishView = useCallback(() => {
    const attempt = pending.current;
    const outcome = attempt?.outcome;
    const session =
      outcome && !outcome.error ? outcome.session : current.current;
    const sources = session?.sources ?? EMPTY_SOURCES;
    setView({
      ...sources,
      status:
        attempt && !outcome
          ? "requesting"
          : sources.video || sources.audio
            ? "active"
            : "idle",
      error: outcome ? outcome.error : diagnostic.current,
      outcome,
    });
  }, []);
  const interrupt = useCallback((error: ErrorInfo) => {
    const attempt = pending.current;
    pending.current = null;
    if (attempt?.outcome?.session) releaseSession(attempt.outcome.session);
    attempt?.reject(operationError(error));
  }, []);
  const stop = useCallback(() => {
    interrupt(cancelled);
    const session = current.current;
    current.current = null;
    diagnostic.current = null;
    if (session) releaseSession(session);
    if (mounted.current) setView(EMPTY_CAPTURE);
  }, [interrupt]);
  const onEnded = useCallback(
    (session: Session, display: boolean) => {
      const attempt = pending.current;
      if (attempt?.outcome?.session === session) {
        attempt.outcome = { session: null, error: deviceLost };
        releaseSession(session);
        publishView();
        return;
      }
      if (current.current !== session) return;
      let { video, audio } = session.sources;
      const videoEnded = video && session.videoTrack?.readyState === "ended";
      const audioEnded = audio && session.audioTrack?.readyState === "ended";
      if (!videoEnded && !audioEnded) return;
      if (!display) diagnostic.current = deviceLost;
      if (
        (videoEnded && display) ||
        ((!video || videoEnded) && (!audio || audioEnded))
      ) {
        current.current = null;
        releaseSession(session);
      } else {
        if (videoEnded) {
          releasePublicationSource(video);
          video = null;
        }
        if (audioEnded) {
          releasePublicationSource(audio);
          audio = null;
        }
        session.sources = { video, audio };
      }
      publishView();
    },
    [publishView],
  );

  const request = useCallback(async () => {
    const { source, options } = committed.current;
    if (!mounted.current) throw operationError(cancelled);
    const display = source === "display";
    const chosen = constraints(options, display);
    interrupt(superseded);
    return new Promise<void>((resolve, reject) => {
      const attempt: Attempt = { resolve, reject };
      pending.current = attempt;
      if (!chosen.video && !chosen.audio) {
        attempt.outcome = { session: null, error: null };
        publishView();
        return;
      }
      publishView();
      const acquire = async () => {
        const media = navigator.mediaDevices;
        const result = await mediaOperation(() =>
          display
            ? media?.getDisplayMedia?.(chosen)
            : media?.getUserMedia?.(chosen),
        );
        if ("error" in result) return { session: null, error: result.error };
        const stream = result.value;
        let session: Session | undefined;
        try {
          if (pending.current !== attempt) return;
          const prepared = createSession(stream, chosen, display, (owner) =>
            onEnded(owner, display),
          );
          if ("error" in prepared)
            return { session: null, error: prepared.error };
          session = prepared.value;
          return { session, error: null };
        } finally {
          if (!session) stopStream(stream);
        }
      };
      void acquire().then(
        (outcome) => {
          if (pending.current !== attempt) {
            if (outcome?.session) releaseSession(outcome.session);
            return;
          }
          attempt.outcome = outcome;
          publishView();
        },
        (error: unknown) => {
          if (pending.current !== attempt) return;
          pending.current = null;
          publishView();
          reject(error);
        },
      );
    });
  }, [committed, interrupt, onEnded, publishView]);

  useLayoutEffect(() => {
    mounted.current = true;
    setView(EMPTY_CAPTURE);
    return () => {
      mounted.current = false;
      stop();
    };
  }, [stop]);
  useLayoutEffect(() => {
    const attempt = pending.current;
    const outcome = attempt?.outcome;
    if (!attempt || !outcome || view.outcome !== outcome) return;
    const next = outcome.session;
    if (
      next &&
      (next.videoTrack?.readyState === "ended" ||
        next.audioTrack?.readyState === "ended")
    ) {
      attempt.outcome = { session: null, error: deviceLost };
      releaseSession(next);
      publishView();
      return;
    }
    pending.current = null;
    diagnostic.current = outcome.error;
    if (outcome.error) {
      attempt.reject(operationError(outcome.error));
      return;
    }
    // Keep the previous tracks until React has committed the replacement view.
    const previous = current.current;
    current.current = next;
    if (previous) releaseSession(previous);
    if (next) for (const refresh of refreshers) refresh();
    attempt.resolve();
  }, [view, publishView]);

  return useMemo(
    () => ({
      video: view.video,
      audio: view.audio,
      status: view.status,
      error: view.error,
      request,
      stop,
    }),
    [view, request, stop],
  );
}
