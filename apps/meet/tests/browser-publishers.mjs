async function startPublishers({ endpoint, room, tokens }) {
  const { Agent, PublicationExecution, VideoCodec, VideoSource } =
    await import("/sdk/dist/index.js");

  async function start(token, marker) {
    const agent = new Agent({ endpoint, token });
    const canvas = document.createElement("canvas");
    canvas.width = 320;
    canvas.height = 180;
    const context = canvas.getContext("2d");
    let tick = 0;
    function paint() {
      const phase = Math.floor(tick++ / 3) % 2 ? 180 : 70;
      context.fillStyle = `rgb(${marker} ${marker} ${marker})`;
      context.fillRect(0, 0, 160, 180);
      context.fillStyle = `rgb(${phase} ${phase} ${phase})`;
      context.fillRect(160, 0, 160, 180);
    }
    paint();
    const track = canvas.captureStream(24).getVideoTracks()[0];
    const source = VideoSource.fromTrack(track);
    const publication = agent
      .video("camera")
      .publish({ enabled: true, codec: VideoCodec.H264 });
    const pipe = source.pipeTo(publication);
    agent.join(room);
    const timer = setInterval(paint, 65);

    // join() records intent. Do not spend the viewer's playback deadline
    // negotiating the two independent publisher connections.
    const deadline = performance.now() + 20000;
    while (true) {
      const { inputAttached, inputError, admission } = publication.state();
      const failure = inputError ?? admission.error ?? admission.executionError;
      if (failure) throw new Error(failure.message);
      if (
        inputAttached &&
        admission.execution === PublicationExecution.Installed
      )
        break;
      if (performance.now() >= deadline)
        throw new Error(
          `Camera ${marker} not installed: agent=${agent.state().status}, execution=${admission.execution}, attached=${inputAttached}`,
        );
      await new Promise((resolve) => setTimeout(resolve, 50));
    }

    return async () => {
      try {
        await publication.close();
        await pipe.close();
        await source.close();
      } finally {
        clearInterval(timer);
        track.stop();
        await agent.close();
      }
    };
  }

  const [dark, bright] = await Promise.all([
    start(tokens.dark, 55),
    start(tokens.bright, 200),
  ]);
  globalThis.stopMeetPublishers = { dark, bright };
  return true;
}
