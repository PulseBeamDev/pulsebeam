import { Component, type ReactNode } from "react";
import { flushSync } from "react-dom";
import { createRoot } from "react-dom/client";
import {
  Agent,
  AudioSource,
  PublicationExecution,
  VideoCodec,
  VideoSource,
  type VideoCollection,
  type VideoCollectionEntry,
} from "@pulsebeam/web";
import { Video, useSubscribe } from "../../src/index.js";
import {
  publishWithSwap,
  rejectCodecChange,
} from "../../../pulsebeam-agent-web/tests/application-contract/publisher.js";

function canvasTrack(color: string, width = 320, height = 180) {
  const canvas = document.createElement("canvas");
  canvas.width = width;
  canvas.height = height;
  const ctx = canvas.getContext("2d")!;
  let marker = false;
  const paint = () => {
    ctx.fillStyle = color;
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    ctx.fillStyle = (marker = !marker) ? "white" : "black";
    ctx.fillRect(0, 0, 16, 16);
  };
  paint();
  const stream = canvas.captureStream(15);
  const track = stream.getVideoTracks()[0]!;
  const timer = setInterval(paint, 66);
  return {
    track,
    close: () => {
      clearInterval(timer);
      track.stop();
    },
  };
}

function until<T>(
  sample: () => T | undefined,
  detail: string | (() => string),
): Promise<T> {
  return new Promise((resolve, reject) => {
    const deadline = performance.now() + 8_000;
    const timer = setInterval(() => {
      try {
        const value = sample();
        if (value !== undefined) {
          clearInterval(timer);
          resolve(value);
        } else if (performance.now() >= deadline) {
          throw new Error(typeof detail === "function" ? detail() : detail);
        }
      } catch (error) {
        clearInterval(timer);
        reject(error);
      }
    }, 25);
  });
}

export function observeMediaPeers(protocol: "udp" | "tcp") {
  const peers = new Set<RTCPeerConnection>();
  const rtc = RTCPeerConnection.prototype;
  const setLocalDescription = rtc.setLocalDescription;
  rtc.setLocalDescription = function (
    this: RTCPeerConnection,
    ...args: unknown[]
  ) {
    peers.add(this);
    return Reflect.apply(setLocalDescription, this, args);
  };
  // React borrows a clone, not the receiver's own track.
  const sources = new WeakMap<MediaStreamTrack, MediaStreamTrack>();
  const clone = MediaStreamTrack.prototype.clone;
  MediaStreamTrack.prototype.clone = function () {
    const copy = clone.call(this);
    sources.set(copy, sources.get(this) ?? this);
    return copy;
  };
  return {
    peers,
    restore() {
      rtc.setLocalDescription = setLocalDescription;
      MediaStreamTrack.prototype.clone = clone;
    },
    async checkCodec(
      direction: "sender" | "receiver",
      track: MediaStreamTrack,
      mime: "video/h264" | "video/av1" | "audio/opus",
    ) {
      const source = sources.get(track) ?? track;
      const legs = [...peers]
        .flatMap((peer) =>
          peer
            .getTransceivers()
            .map((pair) => ({ peer, pair, leg: pair[direction] })),
        )
        .filter(
          ({ leg: { track } }) =>
            track && (sources.get(track) ?? track) === source,
        );
      if (legs.length !== 1)
        throw new Error(
          `Expected one RTC ${direction} for ${track.id}, got ${legs.length}`,
        );
      const { peer, pair: transceiver, leg } = legs[0]!;
      const audio = mime === "audio/opus";
      const receive = direction === "receiver";
      const counter = audio
        ? { receiver: "totalSamplesReceived", sender: "packetsSent" }
        : { receiver: "framesDecoded", sender: "framesEncoded" };
      const required = {
        "video/h264": "packetization-mode=1",
        "video/av1": "profile=0",
        "audio/opus": undefined,
      }[mime];
      const deadline = performance.now() + 1_000;
      let selected: string | undefined;
      for (;;) {
        const stats = await leg.getStats();
        if (!leg.track || (sources.get(leg.track) ?? leg.track) !== source)
          throw new Error(`Changed ${mime} ${direction} during observation`);
        const active = [...stats.values()].filter(
          (row) =>
            row.kind === track.kind &&
            row.type === (receive ? "inbound-rtp" : "outbound-rtp") &&
            row[counter[direction]] > 0,
        );
        // Playback and getStats update independently. Allow the first receiver
        // counter to catch up, never a disappearing stream or a different leg.
        if (
          receive &&
          selected === undefined &&
          active.length === 0 &&
          performance.now() < deadline
        ) {
          await new Promise((resolve) => setTimeout(resolve, 25));
          continue;
        }
        const codec = stats.get(active[0]?.codecId);
        // Firefox negotiates the AV1 defaults without an FMTP line. Verify
        // the live PT on this MID in both descriptions before accepting it.
        const implicitAv1 =
          mime === "video/av1" &&
          codec &&
          codec.sdpFmtpLine === undefined &&
          [peer.localDescription, peer.remoteDescription].every(
            (description) => {
              const lines = description?.sdp
                .split(/\r?\nm=/)
                .map((section) => section.split(/\r?\n/))
                .find((lines) => lines.includes(`a=mid:${transceiver.mid}`));
              return (
                lines?.includes(`a=rtpmap:${codec.payloadType} AV1/90000`) &&
                !lines.some((line) =>
                  line.startsWith(`a=fmtp:${codec.payloadType} `),
                )
              );
            },
          );
        if (
          active.length !== 1 ||
          codec?.mimeType?.toLowerCase() !== mime ||
          codec.clockRate !== (audio ? 48_000 : 90_000) ||
          (required &&
            !implicitAv1 &&
            !codec.sdpFmtpLine
              ?.split(";")
              .some((field: string) => field.trim() === required))
        )
          throw new Error(
            `Expected active ${mime} ${direction}: ${JSON.stringify({ active, codec })}`,
          );
        const transport = stats.get(active[0].transportId);
        const pair = stats.get(transport?.selectedCandidatePairId);
        const local = stats.get(pair?.localCandidateId);
        const remote = stats.get(pair?.remoteCandidateId);
        // Qualify the selected transport of this active RTP stream, not an
        // offered cipher or another peer's successful candidate pair.
        if (
          transport?.dtlsState !== "connected" ||
          transport.tlsVersion !== "FEFC" ||
          transport.dtlsCipher !== "TLS_AES_128_GCM_SHA256" ||
          transport.srtpCipher !== "SRTP_AEAD_AES_256_GCM" ||
          !pair ||
          (selected !== undefined && pair.id !== selected) ||
          local?.protocol !== protocol ||
          remote?.protocol !== protocol
        )
          throw new Error(
            `Expected ${protocol} ${mime} ${direction} transport: ${JSON.stringify({ transport, pair, local, remote })}`,
          );
        if (pair.state === "succeeded") return;
        // Chromium can report an outstanding consent check on the selected
        // pair. Require success on that same pair, not a replacement.
        if (
          pair.state !== "in-progress" ||
          !pair.nominated ||
          performance.now() >= deadline
        )
          throw new Error(
            `Unconfirmed ${mime} ${direction} pair: ${JSON.stringify(pair)}`,
          );
        selected = pair.id;
        await new Promise((resolve) => setTimeout(resolve, 25));
      }
    },
  };
}

export function recoveryFixture(config: {
  endpoint: string;
  room: string;
  publisher: string;
  viewer: string;
  protocol: "udp" | "tcp";
  cameraMime: "video/h264" | "video/av1";
}) {
  const { peers, restore, checkCodec } = observeMediaPeers(config.protocol);
  const videoStats = async () =>
    Promise.all(
      [...peers].map(async (peer) =>
        Promise.all(
          peer
            .getTransceivers()
            .filter(({ receiver }) => receiver.track.kind === "video")
            .map(async ({ mid, sender, receiver }) => {
              const [sent, received] = await Promise.all([
                sender.getStats(),
                receiver.getStats(),
              ]);
              const video = (stats: RTCStatsReport, type: string) =>
                [...stats.values()]
                  .filter(
                    (entry) => entry.type === type && entry.kind === "video",
                  )
                  .map(
                    ({
                      ssrc,
                      packetsSent,
                      packetsReceived,
                      framesEncoded,
                      framesDecoded,
                      keyFramesEncoded,
                      keyFramesDecoded,
                      pliCount,
                    }) => ({
                      ssrc,
                      packetsSent,
                      packetsReceived,
                      framesEncoded,
                      framesDecoded,
                      keyFramesEncoded,
                      keyFramesDecoded,
                      pliCount,
                    }),
                  );
              return {
                mid,
                sender: sender.track?.id,
                receiver: receiver.track.id,
                outbound: video(sent, "outbound-rtp"),
                inbound: video(received, "inbound-rtp"),
              };
            }),
        ),
      ),
    );
  const publisher = new Agent({
    endpoint: config.endpoint,
    token: config.publisher,
  });
  const viewer = new Agent({ endpoint: config.endpoint, token: config.viewer });
  const room = viewer.room(config.room);
  const host = document.createElement("div");
  document.body.append(host);
  const root = createRoot(host);
  const dark = canvasTrack("#303030");
  const bright = canvasTrack("#d0d0d0");
  const sample = document.createElement("canvas");
  sample.width = 32;
  sample.height = 18;
  const pixels = sample.getContext("2d", { willReadFrequently: true })!;
  let collection: VideoCollection | null = null;
  let retained: VideoCollectionEntry | undefined;
  let failure: unknown;
  let admission: string | undefined;
  let published:
    (() => { id?: string; mime?: string; detail: string }) | undefined;
  let exchange!: () => void;
  let finish!: () => void;
  const swap = new Promise<void>((resolve) => {
    exchange = resolve;
  });
  const stop = new Promise<void>((resolve) => {
    finish = resolve;
  });
  const publishing = publishWithSwap(
    publisher,
    dark.track,
    bright.track,
    config.cameraMime === "video/av1" ? VideoCodec.Av1 : VideoCodec.H264,
    async (publication, input, pipe) => {
      published = () => {
        const state = publication.state();
        return {
          id: state.admission.publicationId,
          mime: state.admission.effectiveFormat?.mimeType,
          detail: `${state.admission.publicationId}/${state.admission.execution}/enabled:${state.configuration.enabled}/pipe:${pipe.state().status}`,
        };
      };
      if (input === "first") {
        await swap;
        rejectCodecChange(publication);
      } else await stop;
    },
  ).catch((error: unknown) => {
    failure = error;
  });
  const screen = canvasTrack("#808080", 192, 128);
  const slides = publisher
    .video("screen")
    .publish({ enabled: true, codec: VideoCodec.Av1 });
  const source = VideoSource.fromTrack(screen.track);
  const pipe = source.pipeTo(slides);
  const context = new AudioContext();
  const destination = context.createMediaStreamDestination();
  const tone = context.createOscillator();
  tone.frequency.value = 800;
  tone.connect(destination);
  tone.start();
  const audioTrack = destination.stream.getAudioTracks()[0]!;
  const microphone = publisher.audio("microphone").publish({ enabled: true });
  const sound = AudioSource.fromTrack(audioTrack);
  const audioPipe = sound.pipeTo(microphone);
  const events = publisher.data("frame-events").publish();
  let warmup: Promise<void> | undefined;
  let announcing = false;
  const stopAnnouncements = async () => {
    announcing = false;
    await warmup;
  };
  publisher.join(config.room);
  viewer.join(config.room);

  function Grid({ paused }: { paused: boolean }) {
    const owner = useSubscribe(room.video({ trackId: "camera" }));
    collection = owner;
    const entries = paused && retained ? [retained] : owner?.state().tracks;
    return entries?.map(({ publicationId, participantId, track }) => (
      <Video
        key={publicationId}
        source={track}
        aria-label={participantId}
        onPlaybackError={({ error }) => {
          failure = error.message;
        }}
      />
    ));
  }
  class Boundary extends Component<{ children: ReactNode }> {
    componentDidCatch(error: unknown) {
      failure = error;
    }
    render() {
      return this.props.children;
    }
  }
  const render = (paused: boolean) =>
    root.render(
      <Boundary>
        <Grid paused={paused} />
      </Boundary>,
    );
  render(false);
  let tile: HTMLVideoElement | undefined;
  let retired: MediaStreamTrack | undefined;
  const picture = (bright: boolean) => {
    let luma: number | undefined;
    return until(
      () => {
        if (failure) {
          const info = (failure as { inner?: { info?: { message?: string } } })
            .inner?.info;
          throw new Error(`recovery fixture: ${info?.message ?? failure}`);
        }
        const element = host.querySelector("video");
        if (!element || element.readyState < 2) return;
        if (tile && tile !== element)
          throw new Error("publication tile was remounted");
        const output = (
          element.srcObject as MediaStream | null
        )?.getVideoTracks()[0];
        if (!output || output === retired || output.readyState !== "live")
          return;
        pixels.drawImage(element, 0, 0, sample.width, sample.height);
        luma = pixels.getImageData(sample.width >> 1, sample.height >> 1, 1, 1)
          .data[0]!;
        if (bright ? luma < 160 : luma > 110 || luma < 15) return;
        tile = element;
        return true;
      },
      () => {
        const current = collection?.state();
        const element = host.querySelector("video");
        return `viewer did not decode ${bright ? "bright" : "dark"}: collected=${current?.status}/${current?.tracks.length} error=${current?.error?.message}, published=${published?.().detail}, sender=${publisher.state().status}, viewer=${viewer.state().status}, ready=${element?.readyState}/${element?.currentTime}/${element?.videoWidth}, attached=${(element?.srcObject as MediaStream | null)?.getTracks().length}, luma=${luma}`;
      },
    );
  };
  const entry = () =>
    collection?.state().tracks.find(({ trackId }) => trackId === "camera");
  const admissionDetail = () => {
    const state = viewer.state();
    const current = collection?.state();
    const camera = entry();
    const same =
      camera && retained && camera.track.sameAdmission(retained.track);
    return `viewer=${state.status}/${state.error?.message}, credentials=${state.evaluatedCredentialRevision}/${state.desiredCredentialRevision}, collection=${current?.status}/${current?.tracks.length}/${current?.error?.message}, camera=${camera?.publicationId}/${admission}, sameAdmission=${same}, retired=${retired?.readyState}, published=${published?.().detail}`;
  };
  return {
    async first() {
      try {
        await picture(false);
        await checkCodec("sender", dark.track, config.cameraMime);
      } finally {
        restore();
      }
      retained = entry();
      const camera = published?.();
      if (
        !retained ||
        retained.participantId !== "collection-publisher" ||
        retained.publicationId !== camera?.id ||
        camera?.mime !== config.cameraMime
      )
        throw new Error(
          "collection did not receive the admitted camera publication",
        );
      admission = retained.publicationId;
      const screenId = await until(
        () => slides.state().admission.publicationId,
        "missing AV1 publication",
      );
      if (slides.state().admission.effectiveFormat?.mimeType !== "video/av1")
        throw new Error("Expected an AV1 screen publication");
      const audioId = await until(
        () => microphone.state().admission.publicationId,
        "missing microphone publication",
      );
      if (
        microphone.state().admission.effectiveFormat?.mimeType !== "audio/opus"
      )
        throw new Error("Expected an Opus publication");
      await until(
        () =>
          events.state().execution === PublicationExecution.Installed ||
          undefined,
        "missing DATA publication",
      );
      // Installation can precede the live frontier. Only repeat the camera
      // announcement until the recorder has actually received one.
      const announcement = new TextEncoder().encode(admission);
      announcing = true;
      warmup = (async () => {
        const deadline = performance.now() + 8_000;
        while (announcing && performance.now() < deadline) {
          await events.send(announcement);
          await new Promise((resolve) => setTimeout(resolve, 100));
        }
      })().catch((error: unknown) => {
        failure = error;
      });
      return [admission, screenId, audioId];
    },
    async swap() {
      // Only the Native recorder receives the screen and microphone.
      // Wait for its decoded segment before inspecting their active codecs.
      await checkCodec("sender", screen.track, "video/av1");
      await checkCodec("sender", audioTrack, "audio/opus");
      await stopAnnouncements();
      if (failure) throw failure;
      await events.send(
        Uint8Array.from({ length: 65_536 }, (_, i) => (i ^ (i >> 8)) & 255),
      );
      exchange();
      await picture(true);
      if (!retained || !entry()?.track.sameAdmission(retained.track))
        throw new Error("input swap changed admission");
      return true;
    },
    async withdraw(token: string) {
      if (!retained || !tile) throw new Error("missing prior tile");
      retired = (tile.srcObject as MediaStream | null)?.getVideoTracks()[0];
      if (!retired) throw new Error("missing track before withdrawal");
      flushSync(() => render(true));
      viewer.renew(token);
      return until(
        () => {
          if (
            collection?.state().tracks.length === 0 &&
            retired?.readyState === "ended"
          )
            return true;
        },
        () => `viewer did not withdraw old admission: ${admissionDetail()}`,
      );
    },
    async readmit() {
      viewer.renew(config.viewer);
      await until(
        () => {
          const current = entry();
          if (
            current?.publicationId === admission &&
            current &&
            retained &&
            !current.track.sameAdmission(retained.track)
          )
            return true;
        },
        () =>
          `viewer did not readmit the same publication with fresh authority: ${admissionDetail()}`,
      );
      render(false);
      try {
        return await picture(true);
      } catch (error) {
        const stats = await videoStats().then(JSON.stringify, String);
        throw new Error(
          `readmitted viewer: ${error}; video RTP stats=${stats}`,
        );
      }
    },
    async close() {
      exchange();
      finish();
      root.unmount();
      await stopAnnouncements();
      await events.close();
      await publishing;
      await audioPipe.close();
      await microphone.close();
      await sound.close();
      audioTrack.stop();
      tone.stop();
      await context.close();
      await pipe.close();
      await slides.close();
      await source.close();
      screen.close();
      dark.close();
      bright.close();
      await Promise.all([publisher.close(), viewer.close()]);
      if (failure) throw failure;
      return true;
    },
  };
}
