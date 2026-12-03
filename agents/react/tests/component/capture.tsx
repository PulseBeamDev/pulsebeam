import assert from "node:assert/strict";
import { startTransition, StrictMode, useLayoutEffect, useState } from "react";
import { createRoot } from "react-dom/client";
import { AudioSource, VideoSource } from "@pulsebeam/web";
import {
  AgentError,
  ErrorCode,
  useCapture,
  useDevices,
  type CaptureResult,
  type DeviceCapture,
  type DisplayCapture,
} from "../../src/index.js";
import {
  captures,
  captureOptions,
  devices,
  displays,
  displayOptions,
  deferred,
  flush,
  Stream,
  Track,
} from "./platform.js";

function info(error: unknown) {
  assert.ok(AgentError.Operation.instanceOf(error));
  return error.inner.info;
}

export async function captureLifecycle() {
  let capture!: CaptureResult;
  let display!: CaptureResult;
  let inventory!: ReturnType<typeof useDevices>;
  let change!: (options: DeviceCapture) => void;
  let changeDisplay!: (options: DisplayCapture) => void;
  let clickResult!: Promise<void>;
  let clickFailure: unknown;
  let cancelCommit = false;
  const enumerations: ReturnType<typeof deferred<MediaDeviceInfo[]>>[] = [];
  const media = devices as unknown as MediaDevices;
  const originalEnumeration = media.enumerateDevices;
  media.enumerateDevices = () => {
    const result = deferred<MediaDeviceInfo[]>();
    enumerations.push(result);
    return result.promise;
  };
  const host = document.createElement("div");
  const root = createRoot(host);
  function CommitProbe({ result }: { result: CaptureResult }) {
    useLayoutEffect(() => {
      if (cancelCommit && result.video) result.stop();
    }, [result]);
    return null;
  }
  function Capture() {
    const [options, setOptions] = useState<DeviceCapture>({
      video: true,
      audio: false,
    });
    const [screenOptions, setScreenOptions] = useState<DisplayCapture>({
      video: true,
      audio: true,
    });
    change = setOptions;
    changeDisplay = setScreenOptions;
    capture = useCapture("device", options);
    display = useCapture("display", screenOptions);
    inventory = useDevices();
    return (
      <>
        <CommitProbe result={capture} />
        <output>{capture.status}</output>
        <button
          onClick={() => {
            clickResult = (async () => {
              try {
                await capture.request();
              } catch (error) {
                clickFailure = error;
                assert.equal(
                  info(error),
                  capture.error,
                  "the diagnostic commits before rejection",
                );
              }
            })();
          }}
        >
          Capture
        </button>
      </>
    );
  }
  function start(result: CaptureResult) {
    return result.request().then(
      () => null,
      (error: unknown) => error,
    );
  }
  const permission = new EventTarget();
  const previousPermissions = Object.getOwnPropertyDescriptor(
    navigator,
    "permissions",
  );
  Object.defineProperty(navigator, "permissions", {
    configurable: true,
    value: { query: async () => permission },
  });
  const unhandled: unknown[] = [];
  const unhandledNode = (error: unknown) => unhandled.push(error);
  const unhandledWindow = (event: PromiseRejectionEvent) =>
    unhandled.push(event.reason);
  process.on("unhandledRejection", unhandledNode);
  window.addEventListener("unhandledrejection", unhandledWindow);
  let pending!: Promise<unknown>;
  try {
    const before = captures.length;
    await flush(() =>
      root.render(
        <StrictMode>
          <Capture />
        </StrictMode>,
      ),
    );
    assert.equal(
      captures.length,
      before,
      "render and Strict Mode do not acquire",
    );
    const firstEnumeration = enumerations.at(-1)!;
    const beforePermission = enumerations.length;
    await flush(() => permission.dispatchEvent(new Event("change")));
    assert.equal(enumerations.length, beforePermission + 1);
    await flush(() =>
      enumerations
        .at(-1)!
        .reject(new DOMException("private", "NotAllowedError")),
    );
    assert.equal(inventory.error?.code, ErrorCode.PermissionDenied);
    await flush(() => devices.dispatchEvent(new Event("devicechange")));
    await flush(() =>
      enumerations
        .at(-1)!
        .resolve([
          { kind: "videoinput", deviceId: "cam", label: "Camera" },
        ] as MediaDeviceInfo[]),
    );
    await flush(() => firstEnumeration.resolve([]));
    assert.equal(inventory.error, null);
    assert.deepEqual(inventory.cameras, [
      { kind: "camera", id: "cam", label: "Camera" },
    ]);

    await flush(() =>
      change({
        video: { device: { kind: "camera", id: "", label: "" } },
        audio: false,
      }),
    );
    await assert.rejects(capture.request(), TypeError);
    assert.equal(captures.length, before);
    assert.equal(capture.error, null);
    await flush(() => change({ video: true, audio: false }));
    await flush(() => {
      host.querySelector("button")!.click();
      assert.equal(
        captures.length,
        before + 1,
        "browser acquisition begins in the event",
      );
    });
    assert.deepEqual(captureOptions.at(-1), { video: true, audio: false });
    await flush(() =>
      captures.at(-1)!.reject(new DOMException("private", "NotAllowedError")),
    );
    await clickResult;
    assert.equal(info(clickFailure).code, ErrorCode.PermissionDenied);
    assert.doesNotMatch(capture.error!.message, /private/);
    assert.equal(capture.status, "idle");
    const initialFailure = capture.error;
    await flush(() => {
      pending = start(capture);
    });
    assert.equal(capture.status, "requesting");
    assert.equal(capture.error, initialFailure);
    const initial = new Track("video");
    initial.settings = { deviceId: "cam", width: 640, frameRate: 24 };
    initial.label = "Camera";
    await flush(() => captures.at(-1)!.resolve(new Stream([initial])));
    assert.equal(await pending, null);
    assert.equal(host.querySelector("output")!.textContent, "active");
    assert.equal(capture.error, null);
    assert.deepEqual(capture.video, {
      kind: "video",
      device: { kind: "camera", id: "cam", label: "Camera" },
      settings: { width: 640, frameRate: 24 },
    });
    const original = capture.video;
    const count = captures.length;
    const replacement = {
      video: {
        device: { kind: "camera", id: "next", label: "Next" } as const,
        width: 1280,
        height: 720,
      },
      audio: false,
    };
    await flush(() => change(replacement));
    assert.equal(captures.length, count, "new options do not reacquire");
    assert.equal(capture.video, original);
    await flush(() => {
      pending = start(capture);
    });
    assert.deepEqual(captureOptions.at(-1), {
      video: {
        deviceId: { exact: "next" },
        width: { ideal: 1280 },
        height: { ideal: 720 },
      },
      audio: false,
    });
    const wrong = new Track("video");
    wrong.settings = { deviceId: "wrong" };
    await flush(() => captures.at(-1)!.resolve(new Stream([wrong])));
    assert.equal(info(await pending), capture.error);
    assert.equal(capture.error?.code, ErrorCode.DeviceNotFound);
    assert.equal(capture.status, "active");
    assert.equal(wrong.readyState, "ended");
    assert.equal(capture.video, original);
    assert.equal(initial.readyState, "live");

    await flush(() =>
      change({
        ...replacement,
        video: { ...replacement.video, frameRate: Number.NaN },
      }),
    );
    await assert.rejects(capture.request(), RangeError);
    assert.equal(captures.length, count + 1);
    assert.equal(capture.video, original);
    let superseded!: Promise<unknown>;
    await flush(() => change(replacement));
    await flush(() => {
      superseded = start(capture);
    });
    const older = captures.at(-1)!;
    const stopInitial = initial.stop.bind(initial);
    initial.stop = () => {
      assert.notEqual(
        capture.video,
        original,
        "replacement commits before retirement",
      );
      stopInitial();
    };
    await flush(() =>
      change({
        video: true,
        audio: {
          echoCancellation: false,
          noiseSuppression: true,
          autoGainControl: false,
        },
      }),
    );
    await flush(() => {
      pending = start(capture);
    });
    assert.equal(
      info(await superseded).code,
      ErrorCode.Superseded,
      "old request rejects before permission completes",
    );
    assert.deepEqual(captureOptions.at(-1)!.audio, {
      echoCancellation: { ideal: false },
      noiseSuppression: { ideal: true },
      autoGainControl: { ideal: false },
    });
    const late = new Track("video");
    await flush(() => older.resolve(new Stream([late])));
    assert.equal(late.readyState, "ended");
    const camera = new Track("video");
    camera.settings = { width: 960 };
    const microphone = new Track("audio");
    microphone.settings = { echoCancellation: true, noiseSuppression: false };
    await flush(() =>
      captures.at(-1)!.resolve(new Stream([camera, microphone])),
    );
    assert.equal(await pending, null);
    assert.equal(initial.readyState, "ended");
    assert.equal(capture.error, null);
    assert.deepEqual(capture.video, {
      kind: "video",
      device: null,
      settings: { width: 960 },
    });
    assert.deepEqual(capture.audio?.settings, {
      echoCancellation: true,
      noiseSuppression: false,
    });
    await flush(() => camera.end());
    assert.equal(capture.status, "active");
    assert.equal(capture.video, null);
    assert.ok(capture.audio);
    assert.equal(capture.error?.code, ErrorCode.DeviceLost);

    const createAudio = AudioSource.fromTrack;
    const closeVideo = VideoSource.prototype.close;
    const defect = new TypeError("wrapper contract defect");
    let wrapperClosed = 0;
    AudioSource.fromTrack = () => {
      throw defect;
    };
    VideoSource.prototype.close = function () {
      wrapperClosed++;
      return closeVideo.call(this);
    };
    try {
      await flush(() => {
        pending = start(capture);
      });
      const provisional = new Stream([new Track("video"), new Track("audio")]);
      await flush(() => captures.at(-1)!.resolve(provisional));
      assert.equal(await pending, defect);
      assert.equal(wrapperClosed, 1);
      assert.ok(
        provisional.tracks.every((track) => track.readyState === "ended"),
      );
      assert.equal(
        capture.error?.code,
        ErrorCode.DeviceLost,
        "contract errors do not replace diagnostics",
      );
      assert.equal(microphone.readyState, "live");
    } finally {
      AudioSource.fromTrack = createAudio;
      VideoSource.prototype.close = closeVideo;
    }
    await flush(() => {
      pending = start(capture);
    });
    const outstanding = captures.at(-1)!;
    const priorCount = captures.length;
    await flush(() => change({ video: false, audio: false }));
    assert.equal(microphone.readyState, "live");
    let disabledAtCompletion!: Promise<string | null>;
    await flush(() =>
      startTransition(() => {
        disabledAtCompletion = capture
          .request()
          .then(() => host.querySelector("output")!.textContent);
      }),
    );
    const lateReplacement = new Track("video");
    await flush(() => outstanding.resolve(new Stream([lateReplacement])));
    assert.equal(lateReplacement.readyState, "ended");
    assert.equal(capture.status, "idle");
    assert.equal(capture.error, null);
    assert.equal(microphone.readyState, "ended");
    assert.equal(captures.length, priorCount);
    assert.deepEqual(
      {
        retiredRequest: info(await pending).code,
        committedStatus: await disabledAtCompletion,
      },
      { retiredRequest: ErrorCode.Superseded, committedStatus: "idle" },
      "an all-off request supersedes prior work and awaits the idle commit",
    );

    await flush(() => change({ video: true, audio: false }));
    await flush(() => {
      pending = start(capture);
    });
    cancelCommit = true;
    const tooLate = new Track("video");
    await flush(() => captures.at(-1)!.resolve(new Stream([tooLate])));
    cancelCommit = false;
    assert.equal(info(await pending).code, ErrorCode.Cancelled);
    assert.equal(capture.status, "idle");
    assert.equal(tooLate.readyState, "ended");

    await flush(() => {
      pending = start(display);
      assert.deepEqual(displayOptions.at(-1), { video: true, audio: true });
    });
    const shared = new Track("video");
    shared.settings = { deviceId: "screen-not-camera", height: 1080 };
    await flush(() => displays.at(-1)!.resolve(new Stream([shared])));
    assert.equal(await pending, null);
    assert.equal(display.audio, null, "display audio is optional");
    assert.deepEqual(display.video, {
      kind: "video",
      device: null,
      settings: { height: 1080 },
    });
    const displayCount = displays.length;
    await flush(() => changeDisplay({ video: { height: 720 }, audio: false }));
    assert.equal(displays.length, displayCount);
    await flush(() => shared.end());
    assert.equal(display.status, "idle");
    assert.equal(display.error, null, "ending a screen share is normal");
    await flush(() => {
      pending = start(display);
    });
    const staleFailure = displays.at(-1)!;
    await flush(() => display.stop());
    assert.equal(info(await pending).code, ErrorCode.Cancelled);
    await flush(() =>
      staleFailure.reject(new DOMException("stale", "NotReadableError")),
    );
    assert.equal(display.error, null);
    await flush(() => {
      pending = start(display);
    });
    await flush(() =>
      displays.at(-1)!.reject(new DOMException("busy", "NotReadableError")),
    );
    assert.equal(info(await pending).code, ErrorCode.DeviceBusy);
  } finally {
    await flush(() => root.unmount());
    process.off("unhandledRejection", unhandledNode);
    window.removeEventListener("unhandledrejection", unhandledWindow);
    if (previousPermissions)
      Object.defineProperty(navigator, "permissions", previousPermissions);
    else Reflect.deleteProperty(navigator, "permissions");
    media.enumerateDevices = originalEnumeration;
  }
  await assert.rejects(
    capture.request(),
    (error) => info(error).code === ErrorCode.Cancelled,
  );
  const afterUnmount = enumerations.length;
  await flush(() => {
    permission.dispatchEvent(new Event("change"));
    devices.dispatchEvent(new Event("devicechange"));
  });
  assert.equal(
    enumerations.length,
    afterUnmount,
    "inventory listeners are released",
  );
  assert.deepEqual(unhandled, []);
}
