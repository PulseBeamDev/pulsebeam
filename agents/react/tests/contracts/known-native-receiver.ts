import { createElement, Fragment, useEffect } from "react";
import { createRoot } from "react-dom/client";
import {
  Data,
  Video,
  useAgent,
  useSubscribe,
  useWatch,
  WatchStatus,
  type Catalog,
  DataEvent,
  type Agent,
} from "@pulsebeam/react";

import { Agent as WebAgent, DataDelivery } from "@pulsebeam/web";
import { checkNativeFrame } from "./native-frame.js";

interface Config {
  endpoint: string;
  token: string;
  room: string;
  sourceRoom: string;
}

export async function observeCatalog(config: {
  endpoint: string;
  token: string;
  publisherToken: string;
  room: string;
}): Promise<boolean> {
  let ownedWatch: Catalog | undefined;
  function Catalog() {
    const agent = useAgent({ endpoint: config.endpoint, token: config.token });
    useEffect(() => {
      agent.join(config.room);
    }, [agent]);
    const watch = useWatch(agent.room(config.room), { limit: 7 });
    const state = watch?.state();
    useEffect(() => {
      if (watch) ownedWatch = watch;
    }, [watch]);
    return createElement(
      "output",
      { id: "catalog", "data-status": state?.status },
      state?.error?.message ??
        state?.page
          ?.participants()
          .flatMap((participant) =>
            participant.publications.map(
              (publication) => `${participant.id}/${publication.trackId}`,
            ),
          )
          .join(","),
    );
  }
  const container = document.getElementById("root");
  if (!container) throw new Error("missing React fixture root");
  const root = createRoot(container);
  const publisher = new WebAgent({
    endpoint: config.endpoint,
    token: config.publisherToken,
  });
  const rendered = () => document.getElementById("catalog");
  const until = async (predicate: () => boolean, label: string) => {
    for (let attempt = 0; attempt < 500; attempt++) {
      if (predicate()) return;
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    throw new Error(`${label}: ${rendered()?.outerHTML}`);
  };
  try {
    publisher.join(config.room);
    root.render(createElement(Catalog));
    await until(
      () =>
        rendered()?.dataset.status === String(WatchStatus.Live) &&
        Boolean(rendered()?.textContent?.includes("native-publisher/camera")) &&
        Boolean(
          rendered()?.textContent?.includes("native-publisher/frame-events"),
        ),
      "React useWatch renders the actual Native catalog",
    );
    const publication = publisher.data("catalog-change").publish();
    await until(
      () =>
        Boolean(
          rendered()?.textContent?.includes(
            "react-metadata-publisher/catalog-change",
          ),
        ),
      "React useWatch renders a real publication change",
    );
    if (!ownedWatch) throw new Error("React did not commit a Watch owner");
    await ownedWatch.close();
    await until(
      () =>
        rendered()?.dataset.status === String(WatchStatus.Closed) &&
        rendered()?.textContent === "",
      "React renders the Watch final closed state",
    );
    await publication.close();
    return true;
  } finally {
    root.unmount();
    await publisher.close();
  }
}

export async function receiveNative(config: Config): Promise<{
  video: boolean;
  data: boolean;
  wasm: boolean;
}> {
  let videoReady!: () => void;
  let dataReady!: () => void;
  let fail!: (reason: unknown) => void;
  let source: string | undefined;
  let previous: bigint | undefined;
  let maximum: bigint | undefined;
  let ordinary = 0;
  let generatedAgent = false;
  const video = new Promise<void>((resolve) => {
    videoReady = resolve;
  });
  const data = new Promise<void>((resolve) => {
    dataReady = resolve;
  });
  const failure = new Promise<never>((_, reject) => {
    fail = reject;
  });
  const timeout = window.setTimeout(
    () =>
      fail(
        new Error(
          `known native source incomplete: ordinary=${ordinary} maximum=${maximum} last=${previous}`,
        ),
      ),
    15_000,
  );

  function Receiver({ agent }: { agent: Agent }) {
    const participant = agent
      .room(config.sourceRoom)
      .participant("native-publisher");
    const reception = useSubscribe(participant.video("camera"), {
      jitterBufferTarget: 0,
    });
    return createElement(
      Fragment,
      null,
      createElement(Video, {
        source: reception,
        style: { width: 160, height: 96 },
        onPlaybackError: fail,
        onLoadedData: (event) => {
          try {
            const element = event.currentTarget;
            if (element.videoWidth !== 160 || element.videoHeight !== 96) {
              throw new Error("native video geometry changed");
            }
            const canvas = document.createElement("canvas");
            canvas.width = 160;
            canvas.height = 96;
            const context = canvas.getContext("2d");
            if (!context) throw new Error("missing canvas context");
            context.drawImage(element, 0, 0);
            const pixel = context.getImageData(80, 48, 1, 1).data;
            if (pixel[0] < 150 || pixel[1] < 50 || pixel[3] !== 255) {
              throw new Error("native decoded pixels missing");
            }
            videoReady();
          } catch (error) {
            fail(error);
          }
        },
      }),
      createElement(Data, {
        track: participant.data("frame-events"),
        onError: fail,
        onEvent: (event) => {
          if (!DataEvent.Message.instanceOf(event))
            throw new Error("Expected a known-source message");
          const { participantId, publicationId, delivery, data, sequence } =
            event.inner;
          source ??= publicationId;
          if (
            participantId !== "native-publisher" ||
            !publicationId ||
            publicationId !== source ||
            delivery !== DataDelivery.Reliable
          )
            throw new Error("wrong known-source data identity or delivery");
          checkNativeFrame(data, sequence);
          if (previous !== undefined && sequence !== previous + 1n) {
            throw new Error(`native DATA gap: ${previous} -> ${sequence}`);
          }
          previous = sequence;
          if (data.length === 65_536) maximum = sequence;
          else ordinary++;
          if (maximum !== undefined && ordinary >= 2 && sequence > maximum)
            dataReady();
        },
      }),
    );
  }

  function App() {
    const agent = useAgent({ endpoint: config.endpoint, token: config.token });
    useEffect(() => {
      generatedAgent = WebAgent.instanceOf(agent);
      agent.join(config.room);
    }, [agent]);
    return createElement(Receiver, { agent });
  }

  const container = document.getElementById("root");
  if (!container) throw new Error("missing React fixture root");
  const root = createRoot(container);
  try {
    root.render(createElement(App));
    await Promise.race([Promise.all([video, data]), failure]);
    return { video: true, data: true, wasm: generatedAgent };
  } finally {
    window.clearTimeout(timeout);
    root.unmount();
  }
}
