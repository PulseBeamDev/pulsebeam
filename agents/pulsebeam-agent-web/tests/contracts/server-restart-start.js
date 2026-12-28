((start) => {
  const button = document.createElement("button");
  button.id = "enable-audio";
  button.textContent = "Enable audio";
  button.onclick = () => {
    button.remove();
    globalThis.__restartReady = start();
  };
  document.body.append(button);
})(async () => {
  const endpoint = "__DESTINATION_ENDPOINT__";
  const create = (token) =>
    new window.pulsebeam.Agent({
      endpoint,
      token,
    });
  const sender = create("__SENDER_TOKEN__");
  const receiver = create("__RECEIVER_TOKEN__");
  const options = { delivery: window.pulsebeam.DataDelivery.Unreliable };
  const publisher = sender.data("chat").publish(options);
  const room = receiver.room("web-adapter-restart");
  const publisherId = "__PUBLISHER__";
  const chromium = publisherId === "chromium";
  const subscribeVoice = (id) =>
    room.participant(id).audio("voice").subscribe();
  const voice = subscribeVoice(publisherId);
  const context = new AudioContext();
  const destination = context.createMediaStreamDestination();
  const tone = context.createOscillator();
  const frequency = (id) =>
    (__RECORD_MASK__ === 0 ? 700 : 1100) + (id === "chromium" ? 0 : 200);
  tone.frequency.value = frequency(publisherId);
  tone.connect(destination);
  tone.start();
  const capture = destination.stream.getAudioTracks()[0];
  const publication = sender.audio("voice").publish({ enabled: true });
  const pipe =
    window.pulsebeam.AudioSource.fromTrack(capture).pipeTo(publication);
  // Both viewers receive the same send. Distinguish the publisher and generation.
  const maskFor = (id) => __RECORD_MASK__ ^ (id === "chromium" ? 0 : 0x55);
  const maximum = (mask) =>
    Uint8Array.from(
      { length: 65_536 },
      (_, i) => (i % 2 === 0 ? i >> 9 : i >> 1) ^ mask,
    );
  function receive(id) {
    const stream = room.participant(id).data("chat").subscribe();
    const mask = maskFor(id);
    const initial = Promise.withResolvers();
    const complete = Promise.withResolvers();
    const reader = { id, stream, ready: false, stage: "initial" };
    reader.pumping = (async () => {
      while (true) {
        const event = await stream.next();
        if (event === undefined) return;
        if (!window.pulsebeam.DataEvent.Message.instanceOf(event)) continue;
        const { data } = event.inner;
        if (data.length === 2 && data[0] === 0 && data[1] === mask) {
          reader.ready = true;
          continue;
        }
        if (
          reader.stage === "initial" &&
          data.length === 1 &&
          data[0] === (1 ^ mask)
        ) {
          reader.stage = "maximum";
          initial.resolve();
          continue;
        }
        if (
          reader.stage !== "maximum" ||
          data.length !== 65_536 ||
          maximum(mask).some((byte, i) => data[i] !== byte)
        )
          throw new Error(
            `unexpected ${id} restart DATA (${data.length} bytes) at ${reader.stage}`,
          );
        reader.stage = "done";
        complete.resolve(data.length);
      }
    })().then(
      () => null,
      (error) => error,
    );
    reader.wait = (step) =>
      Promise.race([
        step === "initial" ? initial.promise : complete.promise,
        reader.pumping.then((error) => {
          throw error ?? new Error(`${id} restart data subscription closed`);
        }),
      ]);
    return reader;
  }
  const readers = [publisherId, "__OTHER__"].map(receive);
  const mask = maskFor(publisherId);
  const wait = async (agent, predicate, label) => {
    const updates = agent.updates();
    let timeout;
    try {
      return await new Promise((resolve, reject) => {
        timeout = setTimeout(() => {
          updates.close();
          reject(
            new Error(
              `timeout waiting for ${label}: ${JSON.stringify(agent.state(), (_, value) => (typeof value === "bigint" ? value.toString() : value))}`,
            ),
          );
        }, 60000);
        void (async () => {
          while (true) {
            const state = await updates.next();
            if (!state) throw new Error(`closed while waiting for ${label}`);
            if (predicate(state)) {
              resolve(state);
              return;
            }
          }
        })().catch(reject);
      });
    } finally {
      clearTimeout(timeout);
      updates.close();
    }
  };
  const bounded = async (work, label, timeout = 5000) => {
    let timer;
    try {
      return await Promise.race([
        work,
        new Promise((_, reject) => {
          timer = setTimeout(
            () => reject(new Error(`Timed out: ${label}`)),
            timeout,
          );
        }),
      ]);
    } finally {
      clearTimeout(timer);
    }
  };
  const parameters = (format) =>
    format.parameters
      .map(({ name, value }) => `${name}=${value}`)
      .sort()
      .join(";");
  const canonical = (line) =>
    line
      .split(";")
      .map((s) => s.trim())
      .sort()
      .join(";");
  const screen = (publisher) => ({
    publisher,
    id: "screen",
    name: "AV1",
    colors:
      publisher === "chromium"
        ? ["#2040ff", "#ff4020"]
        : ["#ff20ff", "#20ffff"],
    codec: pulsebeam.VideoCodec.Av1,
    stock: "level-idx=5;profile=0;tier=0",
  });
  const profiles = [screen(publisherId)];
  // Chromium also carries a camera over the same protected transport.
  if (chromium)
    profiles.push({
      publisher: publisherId,
      id: "camera",
      name: "H264",
      colors: ["#20ff40", "#ffff20"],
      codec: pulsebeam.VideoCodec.H264,
      stock:
        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
    });
  const cloneSources = new WeakMap();
  const receiverMid = (peer, track) =>
    peer
      .getTransceivers()
      .find((t) => t.receiver.track === cloneSources.get(track))?.mid;
  function videoLeg(peer, stats, rtp, { name, stock, videoTrack }) {
    const mime = `video/${name.toLowerCase()}`;
    const receiving = rtp.type === "inbound-rtp";
    const mid = receiving ? receiverMid(peer, videoTrack) : undefined;
    const implicit = name === "AV1" ? stock : "";
    const video = [...stats.values()].find(
      (row) =>
        row.type === rtp.type &&
        row.kind === "video" &&
        (!receiving || (mid !== undefined && row.mid === mid)) &&
        stats.get(row.codecId)?.mimeType.toLowerCase() === mime &&
        (receiving ? row.framesDecoded : row.framesEncoded) > 1,
    );
    const profile = stats.get(video?.codecId);
    if (
      video?.transportId !== rtp.transportId ||
      !profile ||
      profile.clockRate !== 90000 ||
      canonical(profile.sdpFmtpLine ?? implicit) !== stock
    )
      throw new Error(
        `expected active ${name} on __PROTOCOL__ ${rtp.type} mid=${mid}: ${JSON.stringify(profile)}`,
      );
    // A successful decode alone does not prove the applied profile. Firefox
    // can report the wrong profile in an answer but still render the stream.
    const pt = profile.payloadType;
    for (const description of [peer.localDescription, peer.remoteDescription]) {
      const lines = description.sdp
        .split(/\r?\nm=/)
        .map((section) => section.split(/\r?\n/))
        .find((lines) => lines.includes(`a=mid:${video.mid}`));
      const fmtp =
        lines?.filter((line) => line.startsWith(`a=fmtp:${pt} `)) ?? [];
      if (
        !lines?.includes(`a=rtpmap:${pt} ${name}/90000`) ||
        fmtp.length > 1 ||
        (!fmtp.length && !implicit) ||
        (fmtp.length &&
          canonical(fmtp[0].slice(fmtp[0].indexOf(" ") + 1)) !== stock)
      )
        throw new Error(
          `unexpected ${name} ${description.type} on ${video.mid}: ${fmtp}`,
        );
    }
    return {
      pt,
      fmtp: profile.sdpFmtpLine,
      frames: receiving ? video.framesDecoded : video.framesEncoded,
      mid: video.mid,
      freezes: video.freezeCount,
      freezeSeconds: video.totalFreezesDuration,
      dropped: video.framesDropped,
      nack: video.nackCount,
      pli: video.pliCount,
    };
  }
  function publishVideo({ id, codec }, color) {
    const canvas = document.createElement("canvas");
    canvas.width = 320;
    canvas.height = 180;
    const paint = canvas.getContext("2d");
    let tick = 0;
    const draw = () => {
      paint.fillStyle = color;
      paint.fillRect(0, 0, 320, 180);
      paint.fillStyle = "#eee";
      paint.fillRect((tick++ * 8) % 320, 0, 16, 64);
    };
    draw();
    const painting = setInterval(draw, 100);
    const camera = canvas.captureStream(10).getVideoTracks()[0];
    const published = sender.video(id).publish({ enabled: true, codec });
    const input = pulsebeam.VideoSource.fromTrack(camera);
    const videoPipe = input.pipeTo(published);
    return {
      published,
      close: async () => {
        clearInterval(painting);
        camera.stop();
        await Promise.all([videoPipe.close(), published.close()]);
        await input.close();
      },
    };
  }
  // Source discovery and the publisher's admission arrive on different connections.
  const admission = async (track, name) =>
    (await wait(track, (s) => !!s.admission.publicationId, `${name} admission`))
      .admission;
  async function playVideo(profile) {
    const { id, name, colors, stock, publisher } = profile;
    const mime = `video/${name.toLowerCase()}`;
    const color = colors[__RECORD_MASK__ === 0 ? 0 : 1];
    const start = performance.now();
    const local =
      publisher === publisherId ? publishVideo(profile, color) : undefined;
    const view = room
      .participant(publisher)
      .video(id)
      .subscribe({ visible: true });
    const video = document.createElement("video");
    video.muted = true;
    video.playsInline = true;
    document.body.append(video);
    const videoSource = await wait(
      view,
      (s) => s.sourceTrackId !== undefined,
      `restart ${name} source`,
    );
    const sourceMs = Math.round(performance.now() - start);
    const admitted = local && (await admission(local.published, name));
    if (
      videoSource.sourceFormat?.mimeType !== mime ||
      parameters(videoSource.sourceFormat) !== stock ||
      (local &&
        (admitted.effectiveFormat?.mimeType !== mime ||
          videoSource.sourceTrackId !== admitted.publicationId ||
          parameters(admitted.effectiveFormat) !== stock))
    )
      throw new Error(
        `restart video must match the admitted ${name} publication`,
      );
    const videoOutput = await bounded(
      view.playbackOutput(),
      `${name} playback`,
    );
    const videoTrack = videoOutput.track();
    const outputMs = Math.round(performance.now() - start);
    video.srcObject = new MediaStream([videoTrack]);
    await bounded(video.play(), `play ${name}`);
    // Firefox reports mediaTime=0 for live tracks. Count presented frames,
    // independently of the decoder counters in the RTP stats.
    const frame = () =>
      new Promise((resolve) =>
        video.requestVideoFrameCallback((_, metadata) =>
          resolve(metadata.presentedFrames),
        ),
      );
    const first = await bounded(frame(), `first ${name} playback`);
    const presentedMs = Math.round(performance.now() - start);
    return {
      name,
      stock,
      publisher,
      publication: videoSource.sourceTrackId,
      videoOutput,
      videoTrack,
      startup: { sourceMs, outputMs, presentedMs },
      check: async () => {
        const [before, after] = await bounded(
          (async () => [await frame(), await frame()])(),
          `advancing ${name} playback`,
        );
        if (!(after > before && before > first))
          throw new Error(
            `stalled ${name} playback: ${first}, ${before}, ${after}`,
          );
        const pixels = document.createElement("canvas").getContext("2d");
        pixels.drawImage(
          video,
          video.videoWidth / 2,
          video.videoHeight / 2,
          1,
          1,
          0,
          0,
          1,
          1,
        );
        const actual = pixels.getImageData(0, 0, 1, 1).data;
        const expected = [1, 3, 5].map((i) =>
          parseInt(color.slice(i, i + 2), 16),
        );
        if (expected.some((value, i) => Math.abs(actual[i] - value) > 60))
          throw new Error(
            `unexpected ${name} picture: ${actual}, expected ${color}`,
          );
      },
      close: async () => {
        video.srcObject = null;
        video.remove();
        await Promise.all([videoOutput.close(), view.close(), local?.close()]);
      },
    };
  }
  const opusFmtp = (id) =>
    id === "chromium"
      ? "minptime=10;useinbandfec=1"
      : "maxplaybackrate=48000;stereo=1;useinbandfec=1";
  async function playVoice(id, voice) {
    const source = await wait(
      voice,
      (state) => state.sourceTrackId !== undefined,
      `${id} Opus source`,
    );
    const admitted =
      id === publisherId && (await admission(publication, "Opus"));
    if (
      source.sourceFormat?.mimeType !== "audio/opus" ||
      parameters(source.sourceFormat) !== opusFmtp(id) ||
      (admitted && source.sourceTrackId !== admitted.publicationId)
    )
      throw new Error(
        `unexpected ${id} Opus publication: ${source.sourceTrackId} / ${admitted?.publicationId} / ${parameters(source.sourceFormat)}`,
      );
    const output = await bounded(voice.playbackOutput(), `${id} Opus playback`);
    const track = output.track();
    const audio = document.createElement("audio");
    audio.muted = true;
    audio.srcObject = new MediaStream([track]);
    document.body.append(audio);
    await bounded(audio.play(), "play remote audio");
    const monitor = context.createMediaStreamSource(audio.srcObject);
    const analyser = context.createAnalyser();
    const muted = context.createGain();
    muted.gain.value = 0;
    monitor.connect(analyser).connect(muted).connect(context.destination);
    const bins = new Float32Array(analyser.frequencyBinCount);
    const hz = frequency(id);
    const bin = Math.round((hz * analyser.fftSize) / context.sampleRate);
    return {
      id,
      output,
      track,
      hz,
      publication: source.sourceTrackId,
      async check() {
        const end = performance.now() + 5000;
        while (true) {
          analyser.getFloatFrequencyData(bins);
          const peak = Math.max(...bins);
          if (peak > -40 && Math.abs(bins.indexOf(peak) - bin) <= 2) return;
          if (performance.now() > end)
            throw new Error(
              `${id} Opus tone missing: ${hz} Hz, ${track.readyState}, muted=${track.muted}, ${context.state} at ${context.currentTime}, peak ${peak} dB`,
            );
          await new Promise((resolve) => setTimeout(resolve, 25));
        }
      },
      async close() {
        monitor.disconnect();
        audio.srcObject = null;
        audio.remove();
        await Promise.all([output.close(), voice.close()]);
      },
    };
  }
  async function mediaLeg(peer, voices, videos) {
    const protocol = "__PROTOCOL__";
    const stats = await peer.getStats();
    const rows = [...stats.values()];
    const active = rows.filter(
      (row) =>
        row.kind === "audio" &&
        ((row.type === "inbound-rtp" && row.packetsReceived > 0) ||
          (row.type === "outbound-rtp" && row.packetsSent > 0)),
    );
    const [rtp] = active;
    const receiving = rtp?.type === "inbound-rtp";
    if (active.length !== (receiving ? voices.length : 1))
      throw new Error(`unexpected live Opus count: ${active.length}`);
    const codec = stats.get(rtp.codecId);
    const transport = stats.get(rtp.transportId);
    const pair = stats.get(transport?.selectedCandidatePairId);
    const local = stats.get(pair?.localCandidateId);
    const remote = stats.get(pair?.remoteCandidateId);
    const fmtp = opusFmtp(publisherId);
    if (
      !receiving &&
      parameters(publication.state().admission.effectiveFormat) !== fmtp
    )
      throw new Error("unexpected Opus sender format");
    const leg = {
      type: rtp.type,
      packets: rtp.packetsSent,
      codec: codec?.mimeType,
      clock: codec?.clockRate,
      fmtp: codec?.sdpFmtpLine,
      srtp: transport?.srtpCipher,
      local: local?.protocol,
      remote: remote?.protocol,
      dtls: transport?.dtlsState,
      sctp: peer.sctp?.state,
    };
    // Audio, video and DATA must use this peer's one BUNDLE transport.
    if (
      rows.filter((row) => row.type === "transport").length !== 1 ||
      pair?.state !== "succeeded" ||
      leg.local !== protocol ||
      leg.remote !== protocol ||
      (protocol === "tcp" &&
        (local.tcpType !== "active" || remote.tcpType !== "passive")) ||
      leg.dtls !== "connected" ||
      leg.sctp !== "connected" ||
      !leg.srtp ||
      active.some((row) => {
        const profile = stats.get(row.codecId);
        return (
          row.type !== rtp.type ||
          row.transportId !== rtp.transportId ||
          profile?.mimeType !== "audio/opus" ||
          profile.clockRate !== 48000 ||
          canonical(profile.sdpFmtpLine ?? "") !== fmtp
        );
      })
    )
      throw new Error(
        `expected ${protocol} Opus ${fmtp}: ${JSON.stringify(leg)}`,
      );
    if (receiving) {
      // The source format identifies the publication. Stats describe the local decoder.
      const byMid = new Map(active.map((row) => [row.mid, row]));
      for (const { id, track, hz } of voices) {
        const mid = receiverMid(peer, track);
        const row = byMid.get(mid);
        if (mid == null || !row)
          throw new Error(`missing distinct Opus receiver ${id} on MID ${mid}`);
        byMid.delete(mid);
        leg[`${id}/Opus`] = {
          mid,
          hz,
          packets: row.packetsReceived,
          lost: row.packetsLost,
          jitter: row.jitter,
        };
      }
    }
    for (const video of videos) {
      if (!receiving && video.publisher !== publisherId) continue;
      const key = `${video.publisher}/${video.name}`;
      leg[key] = videoLeg(peer, stats, rtp, video);
      if (receiving) leg[key].startup = video.startup;
    }
    return leg;
  }
  await bounded(context.resume(), "restart audio resume");
  const peers = new Set();
  const original = RTCPeerConnection.prototype.setLocalDescription;
  RTCPeerConnection.prototype.setLocalDescription = function (...args) {
    peers.add(this);
    return original.apply(this, args);
  };
  try {
    sender.join("web-adapter-restart");
    receiver.join("web-adapter-restart");
    await wait(
      receiver,
      (state) => state.status === window.pulsebeam.AgentStatus.Joined,
      "subscriber",
    );
    await wait(
      publisher,
      (state) =>
        state.trackId === "chat" &&
        state.execution === window.pulsebeam.PublicationExecution.Installed,
      "installed lossy publisher",
    );
    const voices = [];
    const videos = [];
    // Playback borrows a clone. Match each output to its own receiver stats.
    const clone = MediaStreamTrack.prototype.clone;
    MediaStreamTrack.prototype.clone = function () {
      const track = clone.call(this);
      cloneSources.set(track, this);
      return track;
    };
    let mixed;
    try {
      voices.push(await playVoice(publisherId, voice));
      voices.push(await playVoice("__OTHER__", subscribeVoice("__OTHER__")));
      for (const profile of profiles) videos.push(await playVideo(profile));
      mixed = await playVideo(screen("__OTHER__"));
      videos.push(mixed);
    } finally {
      MediaStreamTrack.prototype.clone = clone;
    }
    globalThis.__serverRestart = {
      previous: [sender, receiver].map((agent) => agent.state().connectionId),
      voices,
      videos,
      async probe() {
        await publisher.send(Uint8Array.of(0, mask));
        return readers.every((reader) => reader.ready);
      },
      async observe() {
        const sizes = await bounded(
          (async () => {
            await publisher.send(Uint8Array.of(1 ^ mask));
            await Promise.all(readers.map((reader) => reader.wait("initial")));
            await publisher.send(maximum(mask));
            return Promise.all(readers.map((reader) => reader.wait("maximum")));
          })(),
          "restart DATA fanout",
          20000,
        ).catch((error) => {
          const stages = readers.map(({ id, stage }) => `${id}:${stage}`);
          throw new Error(`${publisherId} viewer (${stages}): ${error}`);
        });
        await Promise.all([...voices, ...videos].map((view) => view.check()));
        const legs = await Promise.all(
          [...peers].map((peer) => mediaLeg(peer, voices, videos)),
        );
        if (legs.length !== 2 || legs[0].type === legs[1].type)
          throw new Error(
            `expected both restart legs: ${JSON.stringify(legs)}`,
          );
        return [sizes, legs];
      },
      async close() {
        try {
          await Promise.all(readers.map(({ stream }) => stream.close()));
          for (const { pumping } of readers) {
            const error = await pumping;
            if (error) throw error;
          }
          // Detach inputs while the reconnected peers can still settle them.
          await this.closeMedia();
        } finally {
          await Promise.all([sender.close(), receiver.close()]);
          delete globalThis.__serverRestart;
        }
        return true;
      },
      closeMedia: async () => {
        tone.stop();
        capture.stop();
        await Promise.all([
          ...voices.map((voice) => voice.close()),
          ...videos.map((video) => video.close()),
          publication.close(),
          bounded(context.close(), "restart audio close"),
        ]);
      },
      pipe,
      bounded,
      sender,
      receiver,
      publisher,
      readers,
      wait,
    };
    return [
      [videos[0].publication, voices[0].publication],
      [mixed.publication, voices[1].publication],
    ];
  } finally {
    RTCPeerConnection.prototype.setLocalDescription = original;
  }
});
