import { useState } from "react";
import {
  AgentError,
  AgentStatus,
  Audio,
  Video,
  useAgent,
  useCapture,
  usePublish,
  useSubscribe,
  type AgentConfig,
} from "@pulsebeam/react";

export function Room({ config, room }: { config: AgentConfig; room: string }) {
  const agent = useAgent(config);
  const state = agent.state();
  const connection =
    state.status === AgentStatus.Joined ? "connected" : "disconnected";
  const capture = useCapture("device", { video: true, audio: true });
  const [peer, setPeer] = useState<string | null>(null);
  const participant = peer === null ? null : agent.room(room).participant(peer);

  usePublish(agent.video("camera"), capture.video);
  usePublish(agent.audio("microphone"), capture.audio);
  const video = useSubscribe(participant?.video("camera") ?? null);
  const audio = useSubscribe(participant?.audio("microphone") ?? null);

  async function enableDevices() {
    try {
      await capture.request();
    } catch (error) {
      // Current capture failures are already displayed below.
      if (!AgentError.Operation.instanceOf(error)) {
        console.error("Unexpected capture failure", error);
      }
    }
  }

  return (
    <main>
      <h1>PulseBeam React room</h1>
      <button onClick={() => agent.join(room)}>Join room</button>
      <button onClick={() => agent.leave()}>Leave room</button>
      <button onClick={enableDevices}>Enable camera and microphone</button>
      <p role="status">Connection: {connection}</p>
      {state.error && <p role="alert">{state.error.message}</p>}
      <p>Capture: {capture.status}</p>
      {capture.error && <p role="alert">{capture.error.message}</p>}
      <h2>Local preview</h2>
      <Video
        source={capture.video}
        mirror
        style={{ width: "100%", maxWidth: 320 }}
      />
      <h2>Remote media</h2>
      <form
        onSubmit={(event) => {
          event.preventDefault();
          const id = String(
            new FormData(event.currentTarget).get("peer") ?? "",
          );
          setPeer(id.trim() || null);
        }}
      >
        <label>
          Other participant ID <input name="peer" />
        </label>
        <button>Show participant</button>
      </form>
      <Video source={video} style={{ width: "100%", maxWidth: 320 }} />
      <Audio source={audio} />
    </main>
  );
}
