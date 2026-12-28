(async () => {
  const fixture = globalThis.__serverRestart;
  const { sender, receiver, previous, wait, voices, videos, bounded } = fixture;
  try {
    await Promise.all(
      [sender, receiver].map((agent, index) =>
        wait(
          agent,
          (state) =>
            state.status === window.pulsebeam.AgentStatus.Joined &&
            state.connectionId &&
            state.connectionId !== previous[index],
          "fresh connection after SFU restart",
        ),
      ),
    );
    for (const { id, output, track } of voices) {
      if (output.track() === track || track.readyState !== "ended")
        throw new Error(`retained the old ${id} Opus playback track`);
    }
    for (const { name, videoOutput, videoTrack } of videos) {
      if (
        videoOutput.track() === videoTrack ||
        videoTrack.readyState !== "ended"
      )
        throw new Error(`retained the old ${name} playback track`);
    }
    return true;
  } finally {
    await bounded(fixture.close(), "restart fixture cleanup");
  }
})();
