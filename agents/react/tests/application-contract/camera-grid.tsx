import { Audio, Video, useSubscribe, type RoomRef } from "@pulsebeam/react";

export function CameraGrid({
  room,
  audio = false,
}: {
  room: RoomRef;
  audio?: boolean;
}) {
  const cameras = useSubscribe(room.video({ trackId: "camera" }));
  const microphones = useSubscribe(
    audio ? room.audio({ trackId: "microphone" }) : null,
  );
  return (
    <>
      {cameras
        ?.state()
        .tracks.map(({ publicationId, participantId, track }) => (
          <Video
            key={publicationId}
            source={track}
            aria-label={participantId}
          />
        ))}
      {microphones?.state().tracks.map(({ publicationId, track }) => (
        <Audio key={publicationId} source={track} />
      ))}
    </>
  );
}
