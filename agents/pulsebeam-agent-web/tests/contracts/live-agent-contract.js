(async () => {
  const endpoint = "__DESTINATION_ENDPOINT__";
  // Test-only observation of the browser's real receivers, without a public Agent seam.
  const peers = new Set();
  const appliedAnswers = new WeakMap();
  const warnings = [];
  const mediaDiagnostics = [];
  const originalDebug = console.debug;
  console.debug = (...args) => {
    const message = args.map(String).join(" ");
    if (/Native |RTP allocation/.test(message)) {
      mediaDiagnostics.push(message.slice(0, 4096));
      if (mediaDiagnostics.length > 256) mediaDiagnostics.shift();
    }
    originalDebug.apply(console, args);
  };
  const originalWarn = console.warn;
  console.warn = (...args) => {
    warnings.push(args.map(String).join(" ").slice(0, 600));
    if (warnings.length > 16) warnings.shift();
    originalWarn.apply(console, args);
  };
  const mediaLines = (description) =>
    description?.sdp
      .split(/\r?\n/)
      .filter((line) =>
        /^(m=|a=(mid:|send|recv|inactive|rtpmap:|fmtp:|extmap:|ssrc:|rid:|simulcast:))/.test(
          line,
        ),
      );
  const transportValues = new Map();
  const transportLines = (description) =>
    description?.sdp
      .split(/\r?\n/)
      .filter((line) =>
        /^(m=|a=(mid:|group:|inactive|bundle-only|ice-ufrag:|ice-pwd:|fingerprint:|setup:|sctp-port:))/.test(
          line,
        ),
      )
      .map((line) => {
        if (!/^a=(ice-ufrag|ice-pwd|fingerprint):/.test(line)) return line;
        if (!transportValues.has(line))
          transportValues.set(line, transportValues.size);
        return `${line.slice(0, line.indexOf(":") + 1)}<${transportValues.get(line)}>`;
      });
  const localOffers = new WeakMap();
  const originalSetLocalDescription =
    RTCPeerConnection.prototype.setLocalDescription;
  RTCPeerConnection.prototype.setLocalDescription = async function (...args) {
    const result = await originalSetLocalDescription.apply(this, args);
    const offers = localOffers.get(this) ?? [];
    offers.push(transportLines(this.localDescription));
    localOffers.set(this, offers);
    return result;
  };
  const transceivers = (peer) =>
    peer.getTransceivers().map((transceiver) => ({
      mid: transceiver.mid,
      direction: transceiver.direction,
      currentDirection: transceiver.currentDirection,
      encodings: transceiver.sender.getParameters().encodings,
      rtcp: transceiver.sender.getParameters().rtcp,
    }));
  const controlConfigurations = [];
  const payloadChannels = [];
  let orderedRead;
  let observeByteRecord;
  let receivedDataPacket;
  const originalGetStats = RTCPeerConnection.prototype.getStats;
  RTCPeerConnection.prototype.getStats = () =>
    Promise.reject(new Error("connection statistics unavailable"));
  const originalCreateDataChannel =
    RTCPeerConnection.prototype.createDataChannel;
  RTCPeerConnection.prototype.createDataChannel = function (...args) {
    const channel = originalCreateDataChannel.apply(this, args);
    if (channel.label.startsWith("webrtc/payload/")) {
      const observed = { peer: this, channel, messages: 0, records: [] };
      payloadChannels.push(observed);
      channel.addEventListener("message", ({ data }) => {
        observed.messages++;
        if (!(data instanceof ArrayBuffer)) return;
        const packet = new DataView(data);
        if (
          packet.byteLength < 21 ||
          packet.getUint8(0) !== 0x90 ||
          (packet.getUint8(1) & 0x7f) !== 110 ||
          packet.getUint32(8) === 0 ||
          packet.getUint16(12) !== 0x1000 ||
          packet.getUint8(16) !== 1 ||
          packet.getUint8(17) < 3
        )
          return;
        // Wire sequence, DD record and start/end bits, never message bytes.
        const boundaries = packet.getUint8(18) >> 6;
        observed.records.push([
          packet.getUint16(2),
          packet.getUint16(19),
          boundaries,
        ]);
        if (observed.records.length > 8) observed.records.shift();
        if (
          !observeByteRecord ||
          boundaries !== 3 ||
          !(packet.getUint8(1) & 0x80)
        )
          return;
        const payload = 16 + 4 * packet.getUint16(14);
        if (
          packet.byteLength !== payload + observeByteRecord.length ||
          !observeByteRecord.every(
            (byte, i) => byte === packet.getUint8(payload + i),
          )
        )
          return;
        receivedDataPacket = { channel, record: BigInt(packet.getUint16(19)) };
      });
    }
    if (channel.label.startsWith("v1/sys/")) {
      controlConfigurations.push({
        label: channel.label,
        id: channel.id,
        negotiated: channel.negotiated,
        ordered: channel.ordered,
        maxRetransmits: channel.maxRetransmits,
        maxPacketLifeTime: channel.maxPacketLifeTime,
      });
    }
    return channel;
  };
  const originalAddTransceiver = RTCPeerConnection.prototype.addTransceiver;
  RTCPeerConnection.prototype.addTransceiver = function (...args) {
    peers.add(this);
    return originalAddTransceiver.apply(this, args);
  };
  const relays = new WeakMap();
  const relayFailures = [];
  const originalSetRemoteDescription =
    RTCPeerConnection.prototype.setRemoteDescription;
  RTCPeerConnection.prototype.setRemoteDescription = async function (
    description,
  ) {
    try {
      // Remove TCP alternatives so ICE cannot bypass the UDP observation path.
      const lines = description.sdp
        .split(/\r?\n/)
        .filter(
          (line) =>
            !line.startsWith("a=candidate:") ||
            line.split(/\s+/)[2]?.toLowerCase() !== "tcp",
        );
      const candidates = lines.filter((line) =>
        line.startsWith("a=candidate:"),
      );
      if (description.type !== "answer" || !lines.includes("a=ice-lite")) {
        throw new Error("packet observation requires an ICE-lite answer");
      }
      let relay = relays.get(this);
      if (!relay) {
        if (candidates.length === 0)
          throw new Error("initial answer requires server candidates");
        const destinations = candidates
          .map((line) => {
            const fields = line.split(/\s+/);
            if (
              fields[1] !== "1" ||
              fields[2].toLowerCase() !== "udp" ||
              !/^(?:\d+\.\d+\.\d+\.\d+|[a-f0-9]*:[a-f0-9:]+)$/i.test(
                fields[4],
              ) ||
              fields[7] !== "host"
            ) {
              throw new Error(`unsupported relay candidate: ${line}`);
            }
            return fields[4].includes(":") ? null : `${fields[4]}:${fields[5]}`;
          })
          .filter(Boolean);
        const destination =
          destinations.find((value) => value.startsWith("127.0.0.1:")) ??
          destinations[0];
        if (!destination)
          throw new Error("packet relay requires an IPv4 server candidate");
        // Rewrite every route, including IPv6 candidates, to the same local relay.
        const response = await fetch(
          `/__test/rtp-relay?destination=${destination}`,
        );
        if (!response.ok) throw new Error(await response.text());
        relay = await response.json();
        relays.set(this, relay);
      }
      const sdp = lines
        .map((line) => {
          if (!line.startsWith("a=candidate:")) return line;
          const fields = line.split(/\s+/);
          fields[4] = relay.address;
          fields[5] = String(relay.port);
          return fields.join(" ");
        })
        .join("\r\n");
      const result = await originalSetRemoteDescription.call(this, {
        type: description.type,
        sdp,
      });
      const history = appliedAnswers.get(this) ?? [];
      history.push({
        media: mediaLines(this.remoteDescription),
        transport: transportLines(this.localDescription),
        transceivers: transceivers(this),
      });
      appliedAnswers.set(this, history);
      return result;
    } catch (error) {
      relayFailures.push(String(error));
      throw error;
    }
  };
  const receiverSsrc = async (peer, receiver) => {
    if (peer.remoteDescription.sdp.includes("/playout-delay"))
      throw new Error("receiver negotiated a removed RTP extension");
    const stats = await receiver.getStats();
    const inbound = [...stats.values()].filter(
      (entry) => entry.type === "inbound-rtp" && entry.kind === "video",
    );
    if (inbound.length !== 1 || inbound[0].packetsReceived < 1)
      throw new Error("expected a live inbound video SSRC");
    return inbound[0].ssrc;
  };
  const rtpPeak = async (peer, direction) => {
    const relay = relays.get(peer);
    if (!relay) throw new Error("media peer has no packet relay");
    const response = await fetch(`/__test/rtp-relay/${relay.id}/peaks`);
    if (!response.ok) throw new Error(await response.text());
    const bytes = (await response.json())[direction];
    assert(
      Number.isInteger(bytes) && bytes > 0 && bytes <= 1232,
      `observed protected RTP ${direction} UDP peak must fit 1232 bytes, got ${bytes}`,
    );
  };
  const peerForTrack = (track) =>
    [...peers].find((peer) =>
      peer.getReceivers().some((receiver) => receiver.track === track),
    );
  const { attachMedia } = await import("/sdk/dist/internal/react.js");
  const { Agent, AgentStatus, VideoSource, AudioSource, DataEvent } = pulsebeam;
  const presentationFailures = [];
  const present = (subscription, element) =>
    attachMedia(
      subscription,
      element.localName,
      element,
      true,
      (error) => presentationFailures.push(String(error)),
      (error) => presentationFailures.push(String(error)),
    );
  const videoOptions = (priority = 100, minHeight = 1) => ({
    visible: true,
    height: 240,
    minHeight,
    minFps: 1,
    priority,
  });
  const sender = new Agent({
    endpoint,
    token: "__SENDER_TOKEN__",
  });
  const receiver = new Agent({
    endpoint,
    token: "__RECEIVER_TOKEN__",
  });
  const assert = (condition, label) => {
    if (!condition) throw new Error(label);
  };
  const until = async (predicate, label) => {
    const deadline = Date.now() + 20000;
    while (!(await predicate())) {
      if (Date.now() > deadline) {
        const agents = [sender.state(), receiver.state()];
        const physical = await Promise.all(
          [...peers].map(async (peer) => ({
            connection: peer.connectionState,
            signaling: peer.signalingState,
            sctp: peer.sctp?.state,
            channels: [...(await originalGetStats.call(peer)).values()].filter(
              (entry) =>
                entry.type === "data-channel" ||
                entry.type === "outbound-rtp" ||
                entry.type === "inbound-rtp" ||
                entry.type === "media-source" ||
                (entry.type === "candidate-pair" && entry.nominated) ||
                entry.type === "codec",
            ),
            senders: peer.getSenders().map((sender) => ({
              kind: sender.track?.kind,
              state: sender.track?.readyState,
              enabled: sender.track?.enabled,
              muted: sender.track?.muted,
              settings: sender.track?.getSettings(),
              parameters: sender.getParameters(),
            })),
            media: mediaLines(peer.localDescription),
            answers: appliedAnswers.get(peer),
            transceivers: transceivers(peer),
          })),
        );
        throw new Error(
          `live media: ${label}; relay failures: ${relayFailures}; state: ${JSON.stringify(
            {
              agents,
              ordered: orderedRead?.(),
              warnings,
              mediaDiagnostics,
              presentationFailures,
              render: {
                width: video.videoWidth,
                height: video.videoHeight,
                paused: video.paused,
              },
              physical,
            },
            (_key, value) =>
              typeof value === "bigint" ? value.toString() : value,
          )}`,
        );
      }
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
  };
  const canvas = document.createElement("canvas");
  canvas.width = canvas.height = 16;
  const paint = canvas.getContext("2d");
  let color = false;
  const painting = setInterval(() => {
    paint.fillStyle = (color = !color) ? "#20a0ff" : "#ff8020";
    paint.fillRect(0, 0, 16, 16);
  }, 100);
  const videoTrack = canvas.captureStream(10).getVideoTracks()[0];
  const source = new AudioContext();
  const audio = source.createMediaStreamDestination();
  const oscillator = source.createOscillator();
  oscillator.frequency.value = 700;
  oscillator.connect(audio);
  oscillator.start();
  const audioTrack = audio.stream.getAudioTracks()[0];
  const audioElement = document.createElement("audio");
  document.body.append(audioElement);
  const currentAudio = () => audioElement.srcObject?.getAudioTracks()[0];
  const analyser = source.createAnalyser();
  const silent = source.createGain();
  silent.gain.value = 0;
  analyser.connect(silent).connect(source.destination);
  let monitoredAudio;
  let monitor;
  const video = document.createElement("video");
  video.muted = true;
  video.playsInline = true;
  video.style.cssText = "width:160px;height:120px";
  document.body.append(video);
  const originalReplaceTrack = RTCRtpSender.prototype.replaceTrack;
  const originalClone = MediaStreamTrack.prototype.clone;
  const cloneSources = new WeakMap();
  const observeClone = function () {
    const clone = originalClone.call(this);
    cloneSources.set(clone, this);
    return clone;
  };
  const presentedTrack = (element = video) =>
    cloneSources.get(element.srcObject?.getVideoTracks()[0]);
  const presentedFrom = (source, element = video) =>
    presentedTrack(element) === source;
  const receivingTrack = (peer, kind) => {
    const tracks = peer
      .getTransceivers()
      .filter(
        (transceiver) =>
          transceiver.mid !== null &&
          ["recvonly", "sendrecv"].includes(transceiver.currentDirection),
      )
      .map((transceiver) => transceiver.receiver.track)
      .filter((track) => track.kind === kind && track.readyState === "live");
    return tracks.length === 1 ? tracks[0] : undefined;
  };
  const handoffClones = [];
  let releaseReplacement;
  let attachment;
  let discoveryWatch;
  const discoveredPublications = () =>
    discoveryWatch
      ?.state()
      .page?.participants()
      .find((participant) => participant.id === "web-sender")?.publications ??
    [];
  let handoffAttachment;
  let handoffVideo;
  let videoPublication;
  let audioPublication;
  let videoPipe;
  let audioPipe;
  let replacementVideoTrack;
  let steadyIterator;
  let cyclingIterator;
  let audioSubscription;
  let videoSubscription;
  let audioPlayback;
  let retiringPublication;
  const pendingReplacements = [];
  try {
    MediaStreamTrack.prototype.clone = observeClone;
    await source.resume();
    audioSubscription = receiver
      .room("public-web-contract")
      .participant("web-sender")
      .audio("voice")
      .subscribe();
    audioPlayback = present(audioSubscription, audioElement);
    videoPublication = sender.video("camera").publish({ enabled: true });
    videoPipe = VideoSource.fromTrack(videoTrack).pipeTo(videoPublication);
    audioPublication = sender.audio("voice").publish({ enabled: true });
    audioPipe = AudioSource.fromTrack(audioTrack).pipeTo(audioPublication);
    sender.join("public-web-contract");
    receiver.join("public-web-contract");
    await until(
      () =>
        sender.state().status === AgentStatus.Joined &&
        receiver.state().status === AgentStatus.Joined,
      "public connection",
    );
    assert(
      sender.state().participantId === "web-sender" &&
        receiver.state().participantId === "web-receiver",
      "admission identity",
    );
    assert(receiver.state().room === "public-web-contract", "room identity");
    assert(
      controlConfigurations.length === 2 &&
        controlConfigurations.every(
          (channel) =>
            channel.label === "v1/sys/resource" &&
            channel.id === 1 &&
            channel.negotiated &&
            !channel.ordered &&
            channel.maxRetransmits === 0 &&
            channel.maxPacketLifeTime === null,
        ),
      "each peer negotiates only the unordered zero-retransmit control channel",
    );
    const senderConnection = sender.state().connectionId;
    const receiverConnection = receiver.state().connectionId;
    const credentialRevision = sender.state().desiredCredentialRevision + 1n;
    sender.renew("__RENEWED_SENDER_TOKEN__");
    await until(() => {
      const state = sender.state();
      return (
        state.desiredCredentialRevision === credentialRevision &&
        state.evaluatedCredentialRevision === credentialRevision &&
        state.error === undefined
      );
    }, "browser fetch renewal acknowledgement and protected grant observation");
    assert(
      sender.state().connectionId === senderConnection,
      "renewal preserves the admitted connection",
    );
    const lastSequence = new WeakMap();
    const receiveValue = async (publisher, iterator, expected) => {
      let received;
      let failure;
      const maximum = expected instanceof Uint8Array;
      orderedRead = () => ({
        expected: maximum ? { bytes: expected.length } : expected,
        lastSequence: lastSequence.get(iterator),
        publisher: publisher.state(),
        subscriber: iterator.state(),
        // RTCStats no longer includes the retired occupants of a reused SID.
        channels: payloadChannels.map(({ channel, messages, records }) => ({
          label: channel.label,
          id: channel.id,
          state: channel.readyState,
          messages,
          records,
        })),
      });
      const reading = (async () => {
        while (true) {
          const event = await iterator.next();
          assert(
            event && DataEvent.Message.instanceOf(event),
            "ordered data stays live without gaps",
          );
          lastSequence.set(iterator, event.inner.sequence);
          const { data } = event.inner;
          if (maximum) {
            assert(
              data.length === expected.length &&
                expected.every((byte, index) => byte === data[index]),
              "stock SCTP delivers one complete 65,536-byte SDK record",
            );
            received = event;
            return;
          }
          assert(
            data.length === 1 && data[0] <= expected,
            "data from a future lifetime",
          );
          if (data[0] === expected) {
            received = event;
            return;
          }
        }
      })().catch((error) => {
        failure = error;
      });
      await until(
        () => {
          if (failure) throw failure;
          return received;
        },
        maximum
          ? "maximum byte record delivered over SCTP"
          : "current ordered payload delivery",
      );
      await reading;
      orderedRead = undefined;
      return received;
    };
    const sendOrdered = async (publisher, iterator, value) => {
      await publisher.send(Uint8Array.of(value));
      await receiveValue(publisher, iterator, value);
    };
    const warmOrdered = async (publisher, iterator, value) => {
      const installed = pulsebeam.PublicationExecution.Installed;
      await until(
        () =>
          publisher.state().execution === installed &&
          iterator.state().execution === installed,
        "ordered publisher and subscriber installation",
      );
      let received = false;
      let failure;
      const delivery = receiveValue(publisher, iterator, value).then(
        () => {
          received = true;
        },
        (error) => {
          failure = error;
        },
      );
      // Connected bindings can precede the initial live frontier. Only the warmup
      // is retried; the assertion payload below is sent once on a witnessed route.
      await until(async () => {
        if (failure) throw failure;
        if (!received) await publisher.send(Uint8Array.of(value));
        return received;
      }, "ordered live-frontier rendezvous");
      await delivery;
    };
    const steadyPublisher = sender.data("reuse-steady").publish();
    steadyIterator = receiver
      .room(receiver.state().room)
      .data({
        participantId: "web-sender",
        trackId: "reuse-steady",
      })
      .subscribe();
    await warmOrdered(steadyPublisher, steadyIterator, 0);
    observeByteRecord = Uint8Array.of(1);
    await steadyPublisher.send(observeByteRecord);
    const entry = await receiveValue(steadyPublisher, steadyIterator, 1);
    await until(
      () => receivedDataPacket,
      "actual inbound SCTP byte-record RTP",
    );
    assert(
      !receivedDataPacket.channel.ordered &&
        receivedDataPacket.channel.maxRetransmits === 0 &&
        receivedDataPacket.record === (entry.inner.sequence & 0xffffn),
      "unordered zero-retransmit SCTP carries the same RTP record delivered by the SDK",
    );
    observeByteRecord = undefined;
    const steadyChannels = payloadChannels.filter(
      ({ channel }) => channel.readyState === "open",
    );
    assert(
      steadyChannels.length === 2,
      "one continuing data route on the two peers",
    );
    const cyclingPublisher = sender.data("reuse-cycle").publish();
    let retiredPayload;
    for (let lifetime = 0; lifetime < 3; lifetime++) {
      cyclingIterator = receiver
        .room(receiver.state().room)
        .participant("web-sender")
        .data("reuse-cycle")
        .subscribe();
      // Witness each fresh subscription's live frontier before the assertion send.
      await warmOrdered(cyclingPublisher, cyclingIterator, lifetime * 2);
      await sendOrdered(cyclingPublisher, cyclingIterator, lifetime * 2 + 1);
      const live = payloadChannels.filter(
        ({ channel }) => channel.readyState === "open",
      );
      assert(live.length === 4, "only two live payload channels per peer");
      if (retiredPayload) {
        const replacement = live.filter(
          ({ peer, channel }) =>
            peer === retiredPayload.peer &&
            channel.id === retiredPayload.channel.id,
        );
        assert(
          replacement.length === 1 &&
            replacement[0].channel !== retiredPayload.channel,
          "same SID has a fresh real browser channel object",
        );
        assert(
          retiredPayload.peer.sctp === retiredPayload.association &&
            retiredPayload.association.state === "connected",
          "reuse keeps the original connected SCTP association",
        );
      }
      await cyclingIterator.close();
      await until(
        () =>
          live.filter(({ channel }) => channel.readyState === "closed")
            .length === 1,
        "authoritative subscription cutoff and real browser close",
      );
      const ended = live.find(({ channel }) => channel.readyState === "closed");
      retiredPayload = { ...ended, association: ended.peer.sctp };
      await until(
        () =>
          ended.channel.onmessage === null &&
          ended.channel.onopen === null &&
          ended.channel.onclose === null,
        "retired browser callbacks detached",
      );
      assert(
        live
          .filter(({ channel }) => channel !== ended.channel)
          .every(({ channel }) => channel.readyState === "open"),
        "unrelated real payload channels survive retirement",
      );
      assert(
        steadyChannels.every(({ channel }) => channel.readyState === "open"),
        "continuing ordered bindings are not replaced",
      );
      assert(
        sender.state().connectionId === senderConnection &&
          receiver.state().connectionId === receiverConnection,
        "payload reuse does not reconnect either peer",
      );
      await sendOrdered(steadyPublisher, steadyIterator, lifetime + 2);
    }
    const maximumRecord = Uint8Array.from(
      { length: 65_536 },
      (_, i) => (i ^ (i >> 8)) & 255,
    );
    await steadyPublisher.send(maximumRecord);
    await receiveValue(steadyPublisher, steadyIterator, maximumRecord);
    if (__BYTES_ONLY__) return true;
    discoveryWatch = receiver.room("public-web-contract").watch();
    await until(
      () => discoveredPublications().some((p) => p.kind.tag === "Video"),
      "bounded watch video discovery",
    );
    assert(
      discoveryWatch.state().page?.hasMore() === false,
      "fixture fits one bounded page",
    );
    const publication = discoveredPublications().find(
      (p) => p.kind.tag === "Video",
    );
    const pinnedPublisher = receiver
      .room(receiver.state().room)
      .participant("web-sender");
    const remoteVideo = pinnedPublisher.video("camera");
    videoSubscription = remoteVideo.subscribe({
      ...videoOptions(),
      jitterBufferTarget: 100,
    });
    attachment = present(videoSubscription, video);
    await until(
      () => presentedTrack()?.readyState === "live",
      "mapped fixed-delay track",
    );
    const fixedTrack = presentedTrack();
    const fixedPeer = peerForTrack(fixedTrack);
    const fixedReceiver = fixedPeer
      .getReceivers()
      .find((r) => r.track === fixedTrack);
    assert(
      fixedReceiver && "jitterBufferTarget" in fixedReceiver,
      "pinned Chromium exposes jitterBufferTarget on the selected video receiver",
    );
    const witnessJitterTarget = (expected) =>
      until(
        () =>
          fixedReceiver.jitterBufferTarget === expected &&
          fixedReceiver.track === fixedTrack &&
          fixedTrack.readyState === "live" &&
          fixedPeer.getReceivers().includes(fixedReceiver),
        `same live video receiver has jitterBufferTarget ${expected}`,
      );
    await witnessJitterTarget(100);
    const decoded = async (rtpReceiver) =>
      [...(await rtpReceiver.getStats()).values()]
        .filter((r) => r.type === "inbound-rtp" && r.kind === "video")
        .reduce((n, r) => n + (r.framesDecoded ?? 0), 0);
    const frames = await decoded(fixedReceiver);
    await until(
      async () =>
        (await decoded(fixedReceiver)) > frames + 1 &&
        video.videoWidth > 0 &&
        !video.paused,
      "fresh fixed-delay decoded/renderable frames",
    );
    const inbound = await fixedReceiver.getStats();
    const liveVideo = [...inbound.values()].find(
      (entry) =>
        entry.type === "inbound-rtp" &&
        entry.kind === "video" &&
        entry.framesDecoded > 1,
    );
    const selectedVideoCodec = inbound.get(liveVideo?.codecId)?.mimeType;
    assert(
      selectedVideoCodec === "video/H264",
      `expected decoded video/H264 from the native browser binding, got ${selectedVideoCodec}`,
    );
    let encodedVideo;
    await until(async () => {
      for (const peer of peers) {
        const stats = await originalGetStats.call(peer);
        encodedVideo = [...stats.values()].find(
          (entry) =>
            entry.type === "outbound-rtp" &&
            entry.kind === "video" &&
            entry.framesEncoded > 1 &&
            stats.get(entry.codecId)?.mimeType === selectedVideoCodec,
        );
        if (encodedVideo) return true;
      }
      return false;
    }, `browser sends encoded ${selectedVideoCodec} frames`);
    const videoSenders = [...peers]
      .flatMap((peer) => peer.getSenders())
      .filter((sender) => sender.track?.kind === "video");
    assert(
      videoSenders.length === 1 &&
        videoSenders[0].getParameters().encodings.length === 1,
      "the decoded video publication uses one browser sender encoding",
    );
    let fixedPresentation = video.srcObject.getVideoTracks()[0];
    assert(
      presentedFrom(fixedTrack) &&
        fixedPresentation !== fixedTrack &&
        fixedPresentation.readyState === "live",
      "element uses an owned observation clone of the current native receiver",
    );
    // Keep one committed view throughout each handoff. A final release below is
    // deliberately different: it may retire the physical receiver lifetime.
    const witnessView = async (element, label) => {
      const before = await decoded(fixedReceiver);
      await until(
        async () =>
          presentedTrack(element) === fixedTrack &&
          fixedTrack.readyState === "live" &&
          peerForTrack(fixedTrack) === fixedPeer &&
          (await decoded(fixedReceiver)) > before + 1 &&
          presentedFrom(fixedTrack, element) &&
          element.videoWidth > 0 &&
          !element.paused,
        label,
      );
      assert(
        sender.state().connectionId === senderConnection &&
          receiver.state().connectionId === receiverConnection &&
          fixedPeer.connectionState === "connected" &&
          peers.size === 2 &&
          remoteVideo.selector().room === "public-web-contract" &&
          pinnedPublisher.video("camera") === remoteVideo,
        `${label}: same agents, connection and remote handle`,
      );
    };
    const deliverDuringView = async (value) => {
      await sendOrdered(steadyPublisher, steadyIterator, value);
    };
    video.style.cssText =
      "position:fixed;left:30px;top:20px;width:220px;height:160px";
    videoSubscription.configure({
      ...videoOptions(90, 2),
      height: 320,
      jitterBufferTarget: 150,
    });
    await witnessJitterTarget(150);
    await deliverDuringView(5);
    await witnessView(video, "moved and resized view");

    handoffVideo = document.createElement("video");
    handoffVideo.muted = true;
    handoffVideo.playsInline = true;
    handoffVideo.style.cssText =
      "position:fixed;left:10px;top:10px;width:160px;height:120px";
    document.body.append(handoffVideo);
    handoffAttachment = present(videoSubscription, handoffVideo);
    await witnessView(handoffVideo, "overlapping presentation");
    await attachment.close();
    assert(
      video.srcObject === null && fixedPresentation.readyState === "ended",
      "old presentation releases its element and owned observation",
    );
    await deliverDuringView(6);
    await witnessView(handoffVideo, "handoff retains live receiver");

    attachment = present(videoSubscription, video);
    await witnessView(video, "remounted presentation");
    const handoffPresentation = handoffVideo.srcObject.getVideoTracks()[0];
    await handoffAttachment.close();
    handoffAttachment = undefined;
    assert(
      handoffVideo.srcObject === null &&
        handoffPresentation.readyState === "ended",
      "handoff element and owned observation released",
    );
    handoffVideo.remove();
    handoffVideo = undefined;
    await deliverDuringView(7);
    await witnessView(video, "remount retains live receiver");
    fixedPresentation = video.srcObject.getVideoTracks()[0];
    const pendingDataRead = steadyIterator.next();
    await steadyIterator.close();
    assert(
      (await pendingDataRead) === undefined,
      "data set close ends an in-flight read",
    );
    steadyIterator = undefined;

    const previousSsrc = await receiverSsrc(fixedPeer, fixedReceiver);
    const spectrum = new Float32Array(1024);
    const audible = () => {
      const track = currentAudio();
      if (!track || track.readyState !== "live" || audioElement.paused)
        return false;
      if (track !== monitoredAudio) {
        monitor?.disconnect();
        monitoredAudio = track;
        monitor = source.createMediaStreamSource(new MediaStream([track]));
        monitor.connect(analyser);
      }
      analyser.getFloatFrequencyData(spectrum);
      const bin = Math.round((700 * 2048) / source.sampleRate);
      return Math.max(...spectrum.slice(bin - 2, bin + 3)) > -40;
    };
    let opusSamples;
    await until(async () => {
      if (!audible()) return false;
      const track = receivingTrack(fixedPeer, "audio");
      const rtp = fixedPeer.getReceivers().find((r) => r.track === track);
      if (!rtp) return false;
      const stats = await rtp.getStats();
      const opus = [...stats.values()].find((entry) => {
        if (entry.type !== "inbound-rtp" || !(entry.totalSamplesReceived > 0))
          return false;
        const codec = stats.get(entry.codecId);
        return (
          codec?.mimeType?.toLowerCase() === "audio/opus" &&
          codec.clockRate === 48000
        );
      });
      opusSamples = opus?.totalSamplesReceived;
      return opusSamples > 0;
    }, "explicit audio output plays the real decoded Opus tone");
    const previousAudioOutput = currentAudio();
    videoSubscription.configure(videoOptions());
    await witnessJitterTarget(null);
    assert(
      presentedTrack() === fixedTrack && fixedTrack.readyState === "live",
      "mutable video settings preserve the installed receiver",
    );
    const retired = fixedPeer
      .getTransceivers()
      .find((transceiver) => transceiver.receiver.track === fixedTrack);
    assert(
      retired?.mid !== null && retired?.mid !== undefined,
      "installed receiver MID",
    );
    replacementVideoTrack = canvas.captureStream(10).getVideoTracks()[0];
    await videoPipe.close();
    videoPipe = VideoSource.fromTrack(replacementVideoTrack).pipeTo(
      videoPublication,
    );
    await until(
      () => videoPipe.state().status === pulsebeam.PipeStatus.Available,
      "replacement pipe is available",
    );
    videoTrack.stop();
    await attachment.close();
    assert(
      fixedPresentation.readyState === "ended",
      "attachment close ends its owned observation track",
    );
    await videoSubscription.close();
    await until(
      () => fixedTrack.readyState === "ended" && retired.mid === null,
      "retired receiver ends and its actual browser MID clears",
    );
    videoSubscription = remoteVideo.subscribe(videoOptions());
    attachment = present(videoSubscription, video);
    await until(() => {
      const track = presentedTrack();
      return (
        track &&
        track !== fixedTrack &&
        track.readyState === "live" &&
        fixedTrack.readyState === "ended"
      );
    }, "released slot receives a fresh native receiver");
    const current = presentedTrack();
    const peer = peerForTrack(current);
    const rtpReceiver = peer.getReceivers().find((r) => r.track === current);
    assert(
      peer === fixedPeer && fixedPeer.signalingState !== "closed",
      `physical receiver retirement preserves the connection; warnings: ${warnings.join("; ")}; sender connection: ${sender.state().connectionId}; receiver connection: ${receiver.state().connectionId}; old peer: ${fixedPeer.connectionState}/${fixedPeer.signalingState}; new peer: ${peer.connectionState}/${peer.signalingState}; transport: ${JSON.stringify({ actual: transportLines(fixedPeer.localDescription), offers: localOffers.get(fixedPeer), applied: appliedAnswers.get(fixedPeer)?.map((answer) => answer.transport) })}`,
    );
    const baseline = await decoded(rtpReceiver);
    await until(
      async () =>
        (await decoded(rtpReceiver)) > baseline + 1 &&
        presentedFrom(current) &&
        audible(),
      "fresh current-incarnation video and decoded audio",
    );
    const currentPresentation = video.srcObject.getVideoTracks()[0];
    const currentSsrc = await receiverSsrc(peer, rtpReceiver);
    assert(currentSsrc !== previousSsrc, "fresh receiver uses a fresh SSRC");
    const allocatedSender = [...peers]
      .flatMap((observedPeer) => observedPeer.getSenders())
      .find(
        (rtpSender) =>
          rtpSender.track?.kind === "video" &&
          rtpSender.track.readyState === "live",
      );
    assert(allocatedSender?.track, "connected publication has a native sender");
    const publishingPeer = [...peers].find((peer) =>
      peer.getSenders().includes(allocatedSender),
    );
    await Promise.all([
      rtpPeak(publishingPeer, "browserToSfu"),
      rtpPeak(peer, "sfuToBrowser"),
    ]);
    const previousVideoTransceiver = fixedPeer
      .getTransceivers()
      .find((transceiver) => transceiver.receiver.track === current);
    const previousOwnedTrack = allocatedSender.track;
    let pendingTrack;
    MediaStreamTrack.prototype.clone = function () {
      const clone = observeClone.call(this);
      if (this === replacementVideoTrack) handoffClones.push(clone);
      return clone;
    };
    RTCRtpSender.prototype.replaceTrack = function (next) {
      if (this !== allocatedSender || !next || pendingTrack)
        return originalReplaceTrack.call(this, next);
      pendingTrack = next;
      return new Promise((resolve, reject) => {
        releaseReplacement = () =>
          originalReplaceTrack.call(this, next).then(resolve, reject);
      });
    };
    pendingReplacements.push(videoPipe.close());
    videoPipe = VideoSource.fromTrack(replacementVideoTrack).pipeTo(
      videoPublication,
    );
    await until(() => pendingTrack, "native sender replacement is in flight");
    assert(
      previousOwnedTrack.readyState === "ended" &&
        pendingTrack.readyState === "live",
      "replacement stops the previous owned capture before native completion",
    );
    await videoPublication.configure({ enabled: false });
    await until(
      () => !pendingTrack.enabled,
      "in-flight owned capture is muted",
    );
    assert(
      replacementVideoTrack.enabled,
      "mute does not change caller capture",
    );
    pendingReplacements.push(videoPipe.close());
    videoPipe = VideoSource.fromTrack(replacementVideoTrack).pipeTo(
      videoPublication,
    );
    await Promise.resolve();
    retiringPublication = videoPublication.close();
    await until(
      () => pendingTrack.readyState === "ended",
      "release retires in-flight owned capture",
    );
    assert(
      pendingTrack.readyState === "ended" &&
        replacementVideoTrack.readyState === "live" &&
        handoffClones.length === 1,
      "release immediately stops only owned capture and fences queued cloning",
    );
    videoPublication = sender.video("camera").publish({ enabled: true });
    videoPipe = VideoSource.fromTrack(replacementVideoTrack).pipeTo(
      videoPublication,
    );
    assert(
      handoffClones.length === 1,
      "reused slot waits for the old operation",
    );
    RTCRtpSender.prototype.replaceTrack = originalReplaceTrack;
    const release = releaseReplacement;
    releaseReplacement = undefined;
    await release();
    await retiringPublication;
    retiringPublication = undefined;
    await Promise.all(pendingReplacements);
    await until(
      () =>
        handoffClones.length === 2 &&
        handoffClones[1].readyState === "live" &&
        handoffClones[1].enabled &&
        [...peers].some((observedPeer) =>
          observedPeer
            .getSenders()
            .some((rtpSender) => rtpSender.track === handoffClones[1]),
        ),
      "fresh owner installs its capture after the stale native completion",
    );
    MediaStreamTrack.prototype.clone = observeClone;
    const previousAudio = discoveredPublications().find(
      (publication) => publication.kind.tag === "Audio",
    );
    const previousAudioTrack = receivingTrack(fixedPeer, "audio");
    assert(previousAudioTrack, "one actual live audio receiver");
    const previousAudioTransceiver = fixedPeer
      .getTransceivers()
      .find((transceiver) => transceiver.receiver.track === previousAudioTrack);
    await audioPublication.close();
    await until(
      () =>
        !discoveredPublications().some(
          (publication) => publication.id === previousAudio.id,
        ) &&
        previousAudioTrack.readyState === "ended" &&
        previousAudioTransceiver.mid === null &&
        currentAudio() === undefined &&
        previousAudioOutput.readyState === "ended",
      "retired audio source ends its receiver and owned playback route",
    );
    audioPublication = sender.audio("voice").publish({ enabled: true });
    audioPipe = AudioSource.fromTrack(audioTrack).pipeTo(audioPublication);
    await until(() => {
      const fresh = (source, kind, oldId, oldTrack) => {
        const id = source.state().admission.publicationId;
        const publication = discoveredPublications().find(
          (item) => item.kind.tag === kind && item.id === id && id !== oldId,
        );
        const track =
          kind === "Video"
            ? presentedTrack()
            : receivingTrack(fixedPeer, "audio");
        return (
          publication &&
          track &&
          track !== oldTrack &&
          track.readyState === "live"
        );
      };
      return (
        fresh(videoPublication, "Video", publication.id, current) &&
        fresh(audioPublication, "Audio", previousAudio.id, previousAudioTrack)
      );
    }, "both re-added named publications have fresh actual receivers");
    const freshVideo = videoPublication.state().admission.publicationId;
    const freshAudio = audioPublication.state().admission.publicationId;
    const freshVideoTrack = presentedTrack();
    const freshAudioTrack = receivingTrack(fixedPeer, "audio");
    assert(
      freshVideoTrack !== current &&
        freshAudioTrack !== previousAudioTrack &&
        peerForTrack(freshVideoTrack) === fixedPeer &&
        peerForTrack(freshAudioTrack) === fixedPeer &&
        [...peers].find((peer) =>
          peer.getSenders().some((sender) => sender.track === handoffClones[1]),
        ) === publishingPeer &&
        peers.size === 2 &&
        sender.state().connectionId === senderConnection &&
        receiver.state().connectionId === receiverConnection,
      "publication churn creates fresh source-bound objects on the same two actual peers",
    );
    const freshReceiver = fixedPeer
      .getReceivers()
      .find((receiver) => receiver.track === freshVideoTrack);
    const freshFrames = await decoded(freshReceiver);
    await until(
      async () =>
        (await decoded(freshReceiver)) > freshFrames + 1 &&
        audible() &&
        presentedFrom(freshVideoTrack) &&
        video.videoWidth > 0 &&
        !video.paused,
      "re-added sources deliver fresh decoded/renderable video and real decoded tone",
    );
    const freshSsrc = await receiverSsrc(fixedPeer, freshReceiver);
    assert(
      freshSsrc !== currentSsrc &&
        current.readyState === "ended" &&
        previousVideoTransceiver.mid === null &&
        previousAudioTrack.readyState === "ended" &&
        previousAudioTransceiver.mid === null &&
        fixedPresentation.readyState === "ended" &&
        currentPresentation.readyState === "ended" &&
        video.srcObject.getVideoTracks()[0] !== currentPresentation &&
        currentAudio()?.readyState === "live" &&
        currentAudio() !== previousAudioOutput,
      "old source observations remain terminal while replacement media flows",
    );
    for (const observedPeer of peers) {
      const offers = localOffers.get(observedPeer);
      const initial = offers?.[0];
      const audio = initial
        ?.join("\n")
        .split(/^m=/m)
        .filter((section) => section.startsWith("audio "));
      assert(
        initial?.some((line) => line.startsWith("m=application ")) &&
          initial.filter((line) => line.startsWith("m=video ")).length <= 5 &&
          audio.length === 1 &&
          /^a=inactive$/m.test(audio[0]),
        "bootstrap uses SCTP, bounded video reservations and one inactive audio template",
      );
      const transport = (offer) =>
        JSON.stringify(
          [
            ...new Set(
              offer.filter((line) =>
                /^a=(ice-ufrag:|ice-pwd:|fingerprint:|setup:)/.test(line),
              ),
            ),
          ].sort(),
        );
      assert(
        offers.every((offer) => transport(offer) === transport(initial)),
        "media allocation and retirement preserve the bootstrap ICE/DTLS transport",
      );
    }
    assert(
      controlConfigurations.length === 2,
      "receiver replacement adds no control channel",
    );
    // Keep the existing H264 witness and exercise one explicit AV1 publication
    // with the same shipping SDK and real browser decoder.
    const screens = receiver
      .room(receiver.state().room)
      .video({
        participantId: "web-sender",
        trackId: "av1-screen",
      })
      .subscribe();
    await until(() => {
      const state = screens.state();
      return (
        state.status === pulsebeam.CollectionStatus.Live &&
        state.tracks.length === 0
      );
    }, "video collection live before its source exists");
    const screen = sender.video("av1-screen").publish({
      enabled: true,
      codec: pulsebeam.VideoCodec.Av1,
    });
    const screenSource = VideoSource.fromTrack(replacementVideoTrack);
    const screenElement = document.createElement("video");
    screenElement.muted = true;
    screenElement.playsInline = true;
    document.body.append(screenElement);
    let screenSubscription;
    let screenAttachment;
    let screenPipe;
    let av1FramesDecoded;
    try {
      screenPipe = screenSource.pipeTo(screen);
      screenSubscription = receiver
        .room(receiver.state().room)
        .participant("web-sender")
        .video("av1-screen")
        .subscribe();
      let admittedScreen;
      await until(() => {
        admittedScreen = screens.state().tracks[0];
        return admittedScreen?.trackId === "av1-screen";
      }, "future AV1 publication enters the collection");
      screenAttachment = await admittedScreen.track.playbackOutput();
      const outputTrack = screenAttachment.track();
      assert(
        outputTrack?.kind === "video",
        "borrowed capability exposes a browser video track",
      );
      screenElement.srcObject = new MediaStream([outputTrack]);
      await screenElement.play();
      await until(async () => {
        const track = presentedTrack(screenElement);
        const rtpReceiver =
          track &&
          peerForTrack(track)
            ?.getReceivers()
            .find((candidate) => candidate.track === track);
        if (!rtpReceiver) return false;
        const stats = await rtpReceiver.getStats();
        av1FramesDecoded = [...stats.values()].find(
          (entry) =>
            entry.type === "inbound-rtp" &&
            entry.framesDecoded > 1 &&
            stats.get(entry.codecId)?.mimeType?.toLowerCase() === "video/av1",
        )?.framesDecoded;
        return (
          av1FramesDecoded > 1 &&
          screenElement.videoWidth > 0 &&
          !screenElement.paused
        );
      }, "rendered AV1 from public VideoCodec.Av1 publication");
      assert(
        screen.state().admission.effectiveFormat?.mimeType === "video/av1" &&
          screenSubscription.state().sourceFormat?.mimeType === "video/av1",
        "public AV1 endpoints report the applied source format",
      );
      await screens.close();
      await until(
        () => outputTrack.readyState === "ended",
        "collection close retires its playback observation",
      );
    } finally {
      await screens.close();
      await screenAttachment?.close();
      await screenSubscription?.close();
      await screenPipe?.close();
      await screen.close();
      await screenSource.close();
      screenElement.remove();
    }
    const { catalogContract } = await import("/tests/contracts/catalog.js");
    await catalogContract({
      endpoint,
      catalogToken: "__CATALOG_TOKEN__",
      sender,
      receiver,
      room: "public-web-contract",
      hasInitialPublications: (rows) =>
        rows.some((row) => row.trackId === "camera" && row.id === freshVideo) &&
        rows.some((row) => row.trackId === "voice" && row.id === freshAudio) &&
        rows.every(
          (row) => row.id !== publication.id && row.id !== previousAudio.id,
        ),
      until,
      assert,
    });
    await attachment.close();
    assert(video.srcObject === null, "element cleanup");
    await receiver.close();
    await until(
      () => currentAudio() === undefined,
      "owned audio output released",
    );
    await sender.close();
    assert(
      replacementVideoTrack.readyState === "live" &&
        audioTrack.readyState === "live" &&
        handoffClones.every((clone) => clone.readyState === "ended"),
      "SDK stops owned media, not caller capture",
    );
    return {
      opusSamples,
      av1FramesDecoded,
      videoCodec: selectedVideoCodec,
      scalabilityMode: encodedVideo.scalabilityMode ?? null,
      framesEncoded: encodedVideo.framesEncoded,
      framesDecoded: liveVideo.framesDecoded,
    };
  } catch (error) {
    const info = error?.inner?.info;
    if (info) {
      const { code, message } = info;
      const details = orderedRead
        ? JSON.stringify(orderedRead(), (_key, value) =>
            typeof value === "bigint" ? value.toString() : value,
          )
        : "";
      throw new Error(
        `Web Agent operation failed (${code}): ${message} ${details}`,
        { cause: error },
      );
    }
    throw error;
  } finally {
    RTCRtpSender.prototype.replaceTrack = originalReplaceTrack;
    MediaStreamTrack.prototype.clone = originalClone;
    await releaseReplacement?.();
    await Promise.allSettled([
      steadyIterator?.close(),
      cyclingIterator?.close(),
      attachment?.close(),
      discoveryWatch?.close(),
      handoffAttachment?.close(),
      videoPublication?.close(),
      audioPublication?.close(),
      audioPlayback?.close(),
      audioSubscription?.close(),
      videoSubscription?.close(),
      retiringPublication,
      ...pendingReplacements,
      sender.close(),
      receiver.close(),
    ]);
    handoffVideo?.remove();
    video.remove();
    monitor?.disconnect();
    audioElement.remove();
    clearInterval(painting);
    videoTrack.stop();
    replacementVideoTrack?.stop();
    audioTrack.stop();
    await source.close();
    console.warn = originalWarn;
    console.debug = originalDebug;
    RTCPeerConnection.prototype.getStats = originalGetStats;
    RTCPeerConnection.prototype.createDataChannel = originalCreateDataChannel;
    RTCPeerConnection.prototype.addTransceiver = originalAddTransceiver;
    RTCPeerConnection.prototype.setRemoteDescription =
      originalSetRemoteDescription;
  }
})();
