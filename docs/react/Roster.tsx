import { useState } from "react";
import { useWatch, WatchStatus, type Agent } from "@pulsebeam/react";

export function Roster({
  agent,
  roomName,
}: {
  agent: Agent;
  roomName: string;
}) {
  const [cursor, setCursor] = useState<Uint8Array>();
  const watch = useWatch(agent.room(roomName), { limit: 100, cursor });
  const state = watch?.state();
  const first = () => setCursor(undefined);
  if (!state || state.status === WatchStatus.Loading)
    return <p>Loading roster…</p>;
  if (
    state.status === WatchStatus.Failed ||
    state.status === WatchStatus.ResetRequired
  ) {
    return (
      <section>
        <p role="alert">{state.error?.message ?? "Roster unavailable"}</p>
        {cursor && <button onClick={first}>First page</button>}
      </section>
    );
  }
  const { page } = state;
  if (!page || state.status !== WatchStatus.Live)
    return <p>Roster unavailable</p>;
  const participants = page.participants();
  return (
    <section>
      {participants.length === 0 && <p>No participants on this page.</p>}
      <ul>
        {participants.map(({ id, publications }) => (
          <li key={id}>
            {id}
            {publications.length === 0
              ? " · present, no publications"
              : ` · ${publications.map((track) => track.trackId).join(", ")}`}
          </li>
        ))}
      </ul>
      <button onClick={first} disabled={!cursor}>
        First page
      </button>
      <button
        disabled={!page.hasMore()}
        onClick={() => setCursor(page.nextCursor())}
      >
        Next page
      </button>
    </section>
  );
}
