(async () => {
  const { Agent, AudioSource, DataEvent, PublicationExecution, VideoSource } =
    pulsebeam;
  const { attachMedia } = await import("/sdk/dist/internal/react.js");
  const room = "native-browser-smoke";
  const av1 = __NATIVE_AV1__;
  const protocol = "__PROTOCOL__";
  const videoMime = av1 ? "video/AV1" : "video/H264";
  const { PacketEvent } = pulsebeam;
  const peers = new Set();
  const originalFetch = globalThis.fetch;
  const requests = [];
  globalThis.fetch = function (input, ...args) {
    const url = new URL(
      input instanceof Request ? input.url : input,
      location.href,
    );
    if (url.origin === new URL("__ENDPOINT__").origin)
      requests.push(args[0]?.method ?? input.method ?? "GET");
    return originalFetch.call(this, input, ...args);
  };
  // Native needs UDP on this same SFU. Limit only the browser's ICE choices.
  const rtc = RTCPeerConnection.prototype;
  // Browser stats count messages below the SDK. Keep timing and sequence
  // evidence for the fragmented reply, without retaining application bytes.
  const reply = { fragments: 0, jumps: 0, maxGapMs: 0 };
  const createDataChannel = rtc.createDataChannel;
  rtc.createDataChannel = function (...args) {
    const channel = createDataChannel.apply(this, args);
    if (channel.label.startsWith("webrtc/payload/")) {
      channel.addEventListener("message", ({ data }) => {
        if (!(data instanceof ArrayBuffer) || data.byteLength < 21) return;
        const packet = new DataView(data);
        if (packet.getUint8(0) !== 0x90 || (packet.getUint8(1) & 127) !== 110)
          return;
        const flags = packet.getUint8(18) >> 6;
        if (flags === 3) {
          reply.lastProbe = packet.getUint16(19);
          return;
        }
        const now = performance.now();
        const sequence = packet.getUint16(2);
        if (!reply.fragments) {
          reply.firstMs = now;
          reply.firstSequence = sequence;
          reply.record = packet.getUint16(19);
        } else {
          if (sequence !== ((reply.lastSequence + 1) & 65535)) reply.jumps++;
          reply.maxGapMs = Math.max(reply.maxGapMs, now - reply.lastMs);
        }
        reply.fragments++;
        reply.lastSequence = sequence;
        reply.lastMs = now;
        reply.spanMs = now - reply.firstMs;
        if (flags & 2) reply.start = sequence;
        if (flags & 1) reply.end = sequence;
      });
    }
    return channel;
  };
  const setRemoteDescription = rtc.setRemoteDescription;
  if (protocol === "tcp") {
    rtc.setRemoteDescription = function ({ type, sdp }) {
      return setRemoteDescription.call(this, {
        type,
        sdp: sdp
          .split(/\r?\n/)
          .filter((line) => !/^a=candidate:\S+\s+\d+\s+udp\s/i.test(line))
          .join("\r\n"),
      });
    };
  }
  const setLocalDescription = rtc.setLocalDescription;
  rtc.setLocalDescription = function (...args) {
    peers.add(this);
    return setLocalDescription.apply(this, args);
  };
  const agent = new Agent({
    endpoint: "__ENDPOINT__",
    token: "__TOKEN__",
  });
  const canvas = document.createElement("canvas");
  canvas.width = 320;
  canvas.height = 180;
  const paint = canvas.getContext("2d");
  let light = false;
  const draw = () => {
    paint.fillStyle = (light = !light) ? "#20a0ff" : "#ff8020";
    paint.fillRect(0, 0, canvas.width, canvas.height);
    if (av1) {
      // Stable bars identify the returned entry. Texture forces fragmentation.
      paint.fillStyle = "#2040ff";
      paint.fillRect(0, 0, 80, 180);
      paint.fillStyle = "#ff8020";
      paint.fillRect(240, 0, 80, 180);
      for (let y = 0; y < 160; y += 4) {
        for (let x = 80; x < 240; x += 4) {
          const luma = ((17 * x + 31 * y) / 4) % 256;
          paint.fillStyle = `rgb(${luma},${luma},${luma})`;
          paint.fillRect(x, y, 4, 4);
        }
      }
    }
  };
  draw();
  const painting = setInterval(draw, 100);
  const outgoingVideo = canvas.captureStream(10).getVideoTracks()[0];
  const context = new AudioContext();
  const audioDestination = context.createMediaStreamDestination();
  const oscillator = context.createOscillator();
  oscillator.frequency.value = 700;
  oscillator.connect(audioDestination);
  oscillator.start();
  const outgoingAudio = audioDestination.stream.getAudioTracks()[0];
  const video = document.createElement("video");
  const audio = document.createElement("audio");
  video.muted = true;
  video.playsInline = true;
  audio.muted = true;
  document.body.append(video, audio);
  const analyser = context.createAnalyser();
  analyser.smoothingTimeConstant = 0;
  const spectrum = new Float32Array(analyser.frequencyBinCount);
  const binHz = context.sampleRate / analyser.fftSize;
  const checkCamera = () => {
    if (video.videoWidth !== 320 || video.videoHeight !== 180)
      throw new Error(
        `wrong Native camera: ${video.videoWidth}x${video.videoHeight}`,
      );
    // Returned browser entry or the repeated quality_s0_180p picture.
    const frame = document.createElement("canvas");
    frame.width = 320;
    frame.height = 180;
    const pixels = frame.getContext("2d");
    pixels.drawImage(video, 0, 0);
    for (const [x, expected] of [
      [40, av1 ? [32, 64, 255] : [255, 0, 0]],
      [280, av1 ? [255, 128, 32] : [0, 255, 255]],
    ]) {
      const rgb = pixels.getImageData(x, 90, 1, 1).data;
      console.debug(
        `Native ${opaqueStep} pixel=${x},90 rgba=${rgb} peakHz=${peakHz}`,
      );
      if (expected.some((value, i) => Math.abs(rgb[i] - value) > 40))
        throw new Error(`wrong Native camera at ${x},90: ${rgb}`);
    }
  };
  const muted = context.createGain();
  muted.gain.value = 0;
  analyser.connect(muted).connect(context.destination);
  let monitor;
  let failure;
  const fail = (lane) => (error) => {
    failure ??= new Error(`${lane}: ${error?.inner?.info?.message ?? error}`);
  };
  const native = agent.room(room).participant("linux-native");
  const videoSubscription = native.video("camera").subscribe({
    visible: true,
    ...(av1 ? {} : { height: 180 }),
    priority: 1,
  });
  const audioSubscription = native.audio("voice").subscribe();
  const incoming = native.data("native-bytes").subscribe();
  const outgoing = agent.data("browser-bytes").publish();
  const videoPublication = agent.video("browser-camera").publish({
    enabled: true,
    ...(av1 ? { codec: pulsebeam.VideoCodec.Av1 } : {}),
  });
  const audioPublication = agent
    .audio("browser-voice")
    .publish({ enabled: true });
  const videoPipe =
    VideoSource.fromTrack(outgoingVideo).pipeTo(videoPublication);
  const audioPipe =
    AudioSource.fromTrack(outgoingAudio).pipeTo(audioPublication);
  const videoView = attachMedia(
    videoSubscription,
    "video",
    video,
    true,
    fail("video attachment"),
    fail("video playback"),
  );
  const audioView = attachMedia(
    audioSubscription,
    "audio",
    audio,
    true,
    fail("audio attachment"),
    fail("audio playback"),
  );
  const mediaStats = async () => {
    const rtp = [];
    const channels = [];
    for (const peer of peers) {
      const stats = await peer.getStats();
      for (const entry of stats.values()) {
        if (entry.type === "data-channel") {
          channels.push({
            id: entry.dataChannelIdentifier,
            state: entry.state,
            sent: entry.messagesSent,
            received: entry.messagesReceived,
            bytesSent: entry.bytesSent,
            bytesReceived: entry.bytesReceived,
          });
        }
        if (entry.type === "inbound-rtp" || entry.type === "outbound-rtp") {
          const transport = stats.get(entry.transportId);
          const pair = stats.get(transport?.selectedCandidatePairId);
          const local = stats.get(pair?.localCandidateId);
          const remote = stats.get(pair?.remoteCandidateId);
          rtp.push({
            type: entry.type,
            kind: entry.kind,
            transport: entry.transportId,
            codec: stats.get(entry.codecId)?.mimeType,
            local: local?.protocol,
            remote: remote?.protocol,
            localType: local?.tcpType,
            remoteType: remote?.tcpType,
            sctp: peer.sctp?.state,
            ice: pair?.state,
            dtls: transport?.dtlsState,
            srtp: transport?.srtpCipher,
            sent: entry.packetsSent,
            received: entry.packetsReceived,
            decoded: entry.framesDecoded,
            encoded: entry.framesEncoded,
            mode: entry.scalabilityMode,
            keys: entry.keyFramesEncoded,
            pli: entry.pliCount,
            width: entry.frameWidth,
          });
        }
      }
    }
    return { rtp, channels };
  };
  let packetTask;
  let exchanged = false;
  let opaqueStep = "waiting for media";
  const opaqueBudgetMs = {};
  const exchange = async (until) => {
    opaqueBudgetMs.start = until - Date.now();
    const before = requests.length;
    const [peer] = peers;
    if (peers.size !== 1 || peer.connectionState !== "connected")
      throw new Error(
        `expected one connected WebRTC session before allocation: peers=${peers.size} HTTP=${requests}`,
      );
    const started = performance.now();
    const rx = native.data("Radar").subscribePackets();
    const next = async (handle, type) => {
      for (;;) {
        const event = await handle.next();
        if (!event) throw new Error("packet handle closed");
        if (type.instanceOf(event)) return event.inner;
      }
    };
    const checkReady = async (handle) => {
      const ready = await next(handle, PacketEvent.Ready);
      if (
        ready.clockRate !== 90000 ||
        !ready.refreshable ||
        !ready.requireCaptureTime
      )
        throw new Error("wrong opaque profile");
    };
    // Native may send its first packet as soon as it sees the return track.
    opaqueStep = "subscriber ready";
    await checkReady(rx);
    opaqueBudgetMs.subscriberReady = until - Date.now();
    opaqueStep = "subscriber refresh write";
    rx.requestRefresh();
    if (!(await next(rx, PacketEvent.Write)).accepted)
      throw new Error("opaque refresh was not submitted");
    const tx = agent.data("radar").publishPackets({
      refreshable: true,
      requireCaptureTime: true,
    });
    opaqueStep = "publisher ready";
    await checkReady(tx);
    opaqueBudgetMs.publisherReady = until - Date.now();
    opaqueStep = "publisher refresh";
    await next(tx, PacketEvent.Refresh);
    opaqueBudgetMs.refresh = until - Date.now();
    let origin;
    let previous = 0;
    for (let index = 0; index < 3; index++) {
      opaqueStep = `primary ${index}`;
      const { packet } = await next(rx, PacketEvent.Primary);
      // Undescribed datagrams use 90 kHz admission time, not Native's sample deltas.
      origin ??= packet.timestamp;
      const ticks = (packet.timestamp - origin) >>> 0;
      const windowTicks = Math.ceil((performance.now() - started) * 90);
      if (ticks < previous || ticks > windowTicks)
        throw new Error(
          `opaque admission clock outside exchange: ${previous} -> ${ticks} (limit ${windowTicks})`,
        );
      previous = ticks;
      if (
        !packet.marker ||
        packet.payload.join() !== `255,${index},128,7` ||
        packet.captureTime?.join() !== "232,254,111,128,0,0,0,1"
      )
        throw new Error("opaque bytes or sampling metadata changed");
      if (index === 2) break;
      const payload = Uint8Array.of(254, index + 1, 128, 7);
      opaqueStep = `reply ${index + 1}`;
      const rejected = tx.submit({ ...packet, payload });
      payload.fill(0);
      if (rejected || !(await next(tx, PacketEvent.Write)).accepted)
        throw new Error("opaque packet was not submitted");
    }
    opaqueStep = "close";
    await Promise.all([tx.close(), rx.close()]);
    if (
      peers.size !== 1 ||
      peer.connectionState !== "connected" ||
      before !== requests.length
    )
      throw new Error(
        `opaque allocation changed the WebRTC session: peers=${peers.size} state=${peer.connectionState} HTTP=${requests.slice(before)}`,
      );
    decodedFrame = false;
    heard = false;
    peakHz = undefined;
    listenAfter = context.currentTime + analyser.fftSize / context.sampleRate;
    video.requestVideoFrameCallback(() => (decodedFrame = true));
    opaqueStep = "post-exchange playback";
    exchanged = true;
  };
  let decodedFrame = false;
  let receivedData = false;
  let heard = false;
  let listenAfter = 0;
  let peakHz;
  video.requestVideoFrameCallback(() => (decodedFrame = true));
  try {
    await context.resume();
    agent.join(room);
    let probeReceived = false;
    const receive = (async () => {
      // Ascending big-endian u16 counters, complemented on return.
      const maximum = Uint8Array.from({ length: 65_536 }, (_, i) =>
        i % 2 === 0 ? i >> 9 : (i >> 1) & 255,
      );
      while (!receivedData) {
        const event = await incoming.next();
        if (!event || !DataEvent.Message.instanceOf(event)) {
          throw new Error("browser did not receive Native binary DATA");
        }
        reply.lastDelivered = String(event.inner.sequence);
        const data = event.inner.data;
        if (data.length === 3 && Array.from(data).join(",") === "0,255,9") {
          if (!probeReceived) {
            probeReceived = true;
            await outgoing.send(maximum);
          }
          continue;
        }
        if (
          !probeReceived ||
          data.length !== maximum.length ||
          maximum.some((byte, i) => data[i] !== (byte ^ 255))
        ) {
          throw new Error(`unexpected Native DATA (${data.length} bytes)`);
        }
        console.debug("Chromium verified 65536 Native DATA bytes");
        receivedData = true;
      }
    })().catch(fail("DATA receive"));
    const until = Date.now() + 12000;
    let nextData = 0;
    while (Date.now() < until) {
      if (!monitor && audio.srcObject?.getAudioTracks().length) {
        monitor = context.createMediaStreamSource(audio.srcObject);
        monitor.connect(analyser);
      }
      if (monitor && !heard && context.currentTime >= listenAfter) {
        analyser.getFloatFrequencyData(spectrum);
        const peak = Math.max(...spectrum);
        if (peak > -55) {
          peakHz = spectrum.indexOf(peak) * binHz;
          heard = [941, 1209].some((hz) => Math.abs(peakHz - hz) <= binHz);
        }
      }
      if (
        outgoing.state().execution === PublicationExecution.Installed &&
        !probeReceived &&
        Date.now() > nextData
      ) {
        nextData = Date.now() + 200;
        await outgoing.send(Uint8Array.of(255, 0, 7));
      }
      if (failure) break;
      if (receivedData && decodedFrame && heard && (!packetTask || exchanged)) {
        checkCamera();
        if (exchanged) {
          await Promise.all([receive, packetTask]);
          const { rtp } = await mediaStats();
          const live = [];
          const source = videoPublication.state().admission;
          const sink = videoSubscription.state();
          if (
            !source.publicationId ||
            !sink.sourceTrackId ||
            source.publicationId === sink.sourceTrackId ||
            source.effectiveFormat?.mimeType !== videoMime.toLowerCase() ||
            sink.sourceFormat?.mimeType !== videoMime.toLowerCase()
          )
            throw new Error(
              "Native return must be a distinct matching publication",
            );
          for (const type of ["inbound-rtp", "outbound-rtp"]) {
            for (const codec of ["audio/opus", videoMime]) {
              const active = rtp.find(
                (row) =>
                  row.type === type &&
                  row.codec === codec &&
                  (row.sent ?? row.received) > 0 &&
                  (row.kind !== "video" || (row.encoded ?? row.decoded) > 0) &&
                  row.local === protocol &&
                  row.remote === protocol &&
                  (protocol !== "tcp" ||
                    (row.localType === "active" &&
                      row.remoteType === "passive")) &&
                  row.sctp === "connected" &&
                  row.ice === "succeeded" &&
                  row.dtls === "connected" &&
                  row.srtp,
              );
              if (!active)
                throw new Error(
                  `missing protected ${protocol} ${type} ${codec}: ${JSON.stringify(rtp)}`,
                );
              live.push(active);
            }
          }
          if (new Set(live.map((row) => row.transport)).size !== 1)
            throw new Error(
              "expected one BUNDLE transport for Native exchange",
            );
          return live;
        }
        packetTask = exchange(until).catch(fail("opaque exchange"));
      }
      await new Promise((resolve) => setTimeout(resolve, 20));
    }
    opaqueBudgetMs.exit = until - Date.now();
    const stats = await mediaStats();
    stats.reply = reply;
    stats.opaqueBudgetMs = opaqueBudgetMs;
    stats.publisher =
      videoPublication.state().admission.effectiveFormat?.mimeType;
    stats.receiver = videoSubscription.state().sourceFormat?.mimeType;
    throw new Error(
      `Native browser proof missing: opaque=${opaqueStep} probe=${probeReceived} data=${receivedData} video=${decodedFrame} audio=${heard} peakHz=${peakHz}; error=${failure}; stats=${JSON.stringify(stats)}`,
    );
  } finally {
    globalThis.fetch = originalFetch;
    rtc.setRemoteDescription = setRemoteDescription;
    rtc.setLocalDescription = setLocalDescription;
    rtc.createDataChannel = createDataChannel;
    clearInterval(painting);
    outgoingVideo.stop();
    outgoingAudio.stop();
    oscillator.stop();
    await Promise.allSettled([
      videoView.close(),
      audioView.close(),
      videoPipe.close(),
      audioPipe.close(),
      incoming.close(),
      agent.close(),
      context.close(),
    ]);
    video.remove();
    audio.remove();
  }
})();
