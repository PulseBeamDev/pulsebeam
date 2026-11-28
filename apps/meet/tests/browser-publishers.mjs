async function startPublishers({ endpoint, room, tokens }) {
  const { Agent, VideoCodec, VideoSource } = await import("/sdk/dist/index.js");

  function start(token, marker) {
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

  globalThis.stopMeetPublishers = {
    dark: start(tokens.dark, 55),
    bright: start(tokens.bright, 200),
  };
  return true;
}
