---
title: React guides
description: Add capture, publication, playback, data, renewal, and recovery to a PulseBeam React application.
---

# Add one feature

These guides build on the [quickstart](/react/quickstart). Look up logical
tracks directly from the Agent. Labels should remain stable; repeating a lookup
during rendering does not acquire resources or replace a committed owner.

## Pre-join preview and device selection

Use the capture button from the [quickstart](/react/quickstart) before joining
to preview camera and microphone selection. Opening a session or changing the
selected device does not prompt for permission. Call `request()` from the button
or another user gesture. `capture.stop()` ends the owned tracks independently
of the Agent.

Use `useDevices()` to list typed cameras and microphones. Labels may be empty
until you have permission. Pass the selected devices into `useCapture` and use
a separate **Apply devices** button to request the selection after it commits.
For example, within the component that renders the device selectors:

```tsx
const capture = useCapture("device", {
  video: { device: selectedCamera, width: 1280, height: 720 },
  audio: { device: selectedMicrophone, echoCancellation: true },
});

async function applyDevices() {
  try {
    await capture.request();
  } catch (error) {
    if (!AgentError.Operation.instanceOf(error)) reportUnexpected(error);
  }
}

return (
  <>
    <button onClick={applyDevices}>Apply devices</button>
    <Video source={capture.video} mirror />
    {capture.error && <p role="alert">{capture.error.message}</p>}
  </>
);
```

Import `AgentError`, `Video`, and `useCapture` from `@pulsebeam/react`.
`reportUnexpected` is your application's exception reporter. If replacement
fails, the old capture stays active. When replacement succeeds, publication
follows the new source without replacing the publication owner.

## Enablement, withdrawal, and release

Look up a local handle, then call `usePublish` to own publication.

```tsx
const publication = usePublish(agent.video("camera"), capture.video, {
  enabled: cameraOn,
});
```

`enabled: false` disables media while retaining ownership. A null source keeps
the declaration without a source; unmounting the hook owner releases it. The capture
remains owned by `useCapture` until `stop()` or unmount. Lookup alone has no
publication side effect.

## Screen sharing

Display capture uses the same hook with a different source kind.

```tsx
const display = useCapture("display", {
  video: { width: 1920, height: 1080, frameRate: 30 },
  audio: false,
});

usePublish(agent.video("screen"), display.video);

async function shareScreen() {
  try {
    await display.request();
  } catch (error) {
    if (!AgentError.Operation.instanceOf(error)) reportUnexpected(error);
  }
}

return (
  <>
    <button onClick={shareScreen}>Share screen</button>
    <button onClick={display.stop}>Stop sharing</button>
    {display.error && <p role="alert">{display.error.message}</p>}
  </>
);
```

Handle acquisition just like device capture. Do not put a network request
before `display.request()`: browsers require transient user activation.
When the user ends screen sharing in the browser, the display source is
withdrawn without closing the publication.

## Remote discovery and video receive policy

Own one bounded catalog page. Give the observer Discover permission for the
literal room; that does not grant Subscribe or start media reception. Render
loading, failure and continuation separately. This roster deliberately does not
fetch every page or receive every publication:

<<< ./Roster.tsx

Mount this roster with a key containing `roomName` when changing rooms, so its
continuation resets. A cursor is short-lived and bound to the room and limit.
If a continuation expires, First page creates a fresh first-page watch. For an
initial permission failure, correct authorization and remount the roster rather
than treating failure as an empty page. Old application-retained pages stay
stable; the SDK retains only its current page.

Select publications only from the displayed page. A `Video` metadata entry maps
to `room.participant(info.id()).video(publication.trackId)`; use `.audio` or
`.data` for the other kinds. Skip `info.id() === agent.state().participantId` before
creating receive owners. Presence-only entries still belong in the roster.
Equivalent lookups already preserve ownership across renders.

For a selected pinned `remote` video handle, create reception explicitly with
`useSubscribe`. Unmounting `Video` releases only its playback output. Unmounting the
component that called `useSubscribe` closes that subscription. Replacing a Watch
page does not close subscriptions held independently outside those UI mounts.

```tsx
const subscription = useSubscribe(remote, {
  visible: true,
  height: 360,
  minHeight: 180,
  priority: pinned ? 200 : 10,
  minFps: 15,
});

<Video source={subscription} />
```

Track handles follow the participant and track ID across temporary absence and
replacement. Use participant ID and track ID for keys on views of logical
subscriptions.

For a room-wide camera grid, declare the collection from the desired room even
before admission. Filter self tracks when rendering admitted entries, not by
replacing the collection when participant state changes:

```tsx
const cameras = useSubscribe(agent.room(room).video({ trackId: "camera" }));
const self = agent.state().participantId;

return cameras?.state().tracks
  .filter(({ participantId }) => participantId !== self)
  .map(({ publicationId, participantId, track }) => (
    <Video key={publicationId} source={track} aria-label={participantId} />
  ));
```

Unavailability of one camera does not invalidate the collection. Unmount the
hook owner to release the collection, or pass a null target when no room is
selected.

## Remote audio and autoplay

Mount this component for an already-owned audio subscription. Key its mount
by the room, participant and track selection, and unmount it when there is no
source. Give each element its own failure and retry action.

```tsx
import { useState } from "react";
import {
  AgentError, Audio, ErrorCode,
  type AudioSubscription, type PlaybackError,
} from "@pulsebeam/react";

function RemoteAudio({ source }: { source: AudioSubscription }) {
  const [failure, setFailure] = useState<PlaybackError | null>(null);

  async function enableAudio() {
    if (!failure) return;
    try {
      await failure.retry();
      setFailure((current) => current === failure ? null : current);
    } catch (error) {
      if (!AgentError.Operation.instanceOf(error)) {
        console.error("Unexpected playback failure", error);
        return;
      }
      const { code, message } = error.inner.info;
      if (code === ErrorCode.Cancelled || code === ErrorCode.Superseded) return;
      // Keep the existing retry unless the element already reported a newer one.
      setFailure((current) =>
        current === failure ? { ...failure, error: { code, message } } : current,
      );
    }
  }

  return (
    <>
      <Audio source={source} onPlaybackError={setFailure} />
      {failure && (
        <>
          <p role="alert">{failure.error.message}</p>
          <button onClick={enableAudio}>Enable remote audio</button>
        </>
      )}
    </>
  );
}
```

Await the retry started in the click, and clear only that failure on success.
If it fails, the diagnostic remains visible. A cancellation or supersession
does not update the replacement. The same pattern works for `Video`.

## Connection, renewal, and errors

`join(room)` records the desired room. Read `agent.state()` to distinguish that
intent from the admitted room. The Agent retries transient transport failures
while join intent remains. After correcting a join denial, call `join(room)`
again. See [operation outcomes](/react/reference#operation-outcomes) for the
difference between admission and completion.

`useAgent` renews authorization when `config.token` changes. Do not also renew
the same token imperatively. Key the owner for a different participant session
or endpoint. For a room chosen by application state, join on commit:

```tsx
const agent = useAgent(config);
useEffect(() => {
  agent.join(room);
}, [agent, room]);
```

Use this effect **instead of** the quickstart's Join button, not in addition
to it. Call `agent.leave()` explicitly to leave while mounted. If no room is
selected, model that as a null room and leave rather than joining it. Unmount
already closes the Agent. Pin receive lookups to the desired room so they can
be declared before admission without following a previous admitted room.

## Data tracks

PulseBeam data tracks carry bytes. The application owns its wire format,
validation, versioning, and malformed-payload policy.

Await a send before an application action that depends on its completion.
Reading a React render's captured state after calling `send` cannot tell you
how that particular send settled.

```tsx
import { AgentError, Data, DataEvent, usePublish, type Agent } from "@pulsebeam/react";
import { useState } from "react";

const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });

function Chat({ agent, room, peer }: { agent: Agent; room: string; peer: string }) {
  const publication = usePublish(agent.data("chat"));
  const incoming = agent.room(room).participant(peer).data("chat");
  const [draft, setDraft] = useState("");
  const [received, setReceived] = useState("");
  const [sendError, setSendError] = useState("");
  const [receiveError, setReceiveError] = useState("");

  async function send() {
    if (!publication) return;
    const submitted = draft;
    try {
      await publication.send(encoder.encode(submitted));
      setDraft((current) => current === submitted ? "" : current);
      setSendError("");
    } catch (error) {
      setSendError(AgentError.Operation.instanceOf(error)
        ? error.inner.info.message
        : "Could not submit message.");
    }
  }

  return (
    <>
      <input aria-label="Message" value={draft} onChange={(event) => setDraft(event.target.value)} />
      <button disabled={!publication} onClick={send}>Send</button>
      {sendError && <p role="alert">{sendError}</p>}
      {receiveError && <p role="alert">{receiveError}</p>}
      <p>{received}</p>
      <Data
        track={incoming}
        onEvent={(event) => {
          if (!DataEvent.Message.instanceOf(event)) return;
          try {
            setReceived(decoder.decode(event.inner.data));
          } catch {
            // Ignore malformed UTF-8 without ending reception.
          }
        }}
        onError={(error) => setReceiveError(AgentError.Operation.instanceOf(error)
          ? error.inner.info.message
          : "Message reception stopped.")}
      />
    </>
  );
}
```

Mounting `Data` owns one subscription and unmounting releases it. The example
uses Reliable delivery. If recovery cannot preserve continuity, only that
subscription ends and `onError` receives the failure.
`onEvent` may return a promise. Each mount awaits its current handler before
taking the next event, using the latest committed callback. Other mounts keep
processing independently. Buffering is bounded, so awaiting does not provide
transport backpressure or guarantee against overload loss. If a handler throws
or rejects, or reception fails, that mount releases its subscription and reports
the error through `onError` (or a diagnostic when absent). Callback changes do
not restart it; remount to restart. Catch processing errors inside `onEvent` to
continue deliberately. Unmount and target changes release receive ownership
without waiting for application work, and suppress late callbacks. Already
running application side effects cannot be cancelled or undone.

Data is live transport, not durable storage. Use application storage when late
joiners need complete history.

## Adapt the room to your application

| Application | What to own |
| --- | --- |
| Conference | Capture independently of join. Choose exact subscriptions for selected peers or room collections for a grid. Layout and playback are optional views. |
| Teleoperation | Declare exact, room-pinned media and data for the known peer. Use a receive buffering hint if useful, without blocking join on remote availability. Handle each send rejection before taking dependent application actions. |
| Broadcast | Declare outgoing media without receive owners. Keep the publication through source loss or replacement; release capture and the publication separately. |
| Data only | Publish and subscribe to data without a camera, microphone, or `MediaStream`. Close terminal receivers and create new owners when you want to resume. |
| Nonvisual receive | Own a subscription directly. Use Web `playbackOutput()` to obtain a track without a DOM player, or Native frame cursors without React. Release the output or cursor separately from its subscription. |
