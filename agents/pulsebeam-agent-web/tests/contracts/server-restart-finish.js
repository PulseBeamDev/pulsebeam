(async () => {
  const { AgentError, ErrorCode } = window.pulsebeam;
  const terminal = (failure) =>
    failure != null &&
    AgentError.Operation.instanceOf(failure) &&
    failure.inner.info.code === ErrorCode.ConnectionFailed;
  const {
    sender,
    receiver,
    readers,
    wait,
    voices,
    videos,
    closeMedia,
    bounded,
  } = globalThis.__serverRestart;
  try {
    await Promise.all(
      [sender, receiver].map((agent) =>
        wait(
          agent,
          (state) => state.status === window.pulsebeam.AgentStatus.Failed,
          "expired ownership after SFU restart",
        ),
      ),
    );
    for (const { id, output, track } of voices) {
      if (output.track() !== undefined || track.readyState !== "ended")
        throw new Error(
          `expired session retained its ${id} Opus playback track`,
        );
    }
    for (const { name, videoOutput, videoTrack } of videos) {
      if (
        videoOutput.track() !== undefined ||
        videoTrack.readyState !== "ended"
      )
        throw new Error(`expired session retained its ${name} playback track`);
    }
    for (const { stream, pumping } of readers) {
      const failure = await bounded(
        pumping,
        "pending data read after terminal Agent state",
      );
      if (!terminal(failure)) {
        throw new Error(
          "expired ownership did not terminate reception with its shared cause",
        );
      }
      await bounded(stream.close(), "terminal data subscription close");
      try {
        await bounded(stream.next(), "post-close terminal data read");
        throw new Error("close erased the terminal receive failure");
      } catch (error) {
        if (!terminal(error)) throw error;
      }
    }
    for (const agent of [sender, receiver]) {
      const state = agent.state();
      if (
        state.error?.code !== ErrorCode.ConnectionFailed ||
        state.room !== undefined ||
        state.connectionId !== undefined
      ) {
        throw new Error(
          `expired owner retained admission: code=${state.error?.code} room=${state.room} connection=${state.connectionId}`,
        );
      }
    }
    return true;
  } finally {
    try {
      await bounded(
        Promise.all([
          closeMedia(),
          sender.close(),
          receiver.close(),
          ...readers.map(({ stream }) => stream.close()),
        ]),
        "restart fixture cleanup",
      );
    } finally {
      delete globalThis.__serverRestart;
    }
  }
})();
