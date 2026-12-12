export async function coldMedia({
  endpoint,
  room,
  senderToken,
  receiverToken,
}) {
  const { Agent, AgentStatus, AudioSource, VideoSource, VideoCodec } =
    pulsebeam;
  const { attachMedia } = await import("/sdk/dist/internal/react.js");
  const peers = new Set();
  const bootstrap = new Map();
  const bootstrapAnswer = new Map();
  const profileTables = new Map();
  const iceUfrag = (sdp) => sdp.match(/^a=ice-ufrag:(\S+)\r?$/m)?.[1];
  const requests = [];
  const cleanup = [];
  const originalAdd = RTCPeerConnection.prototype.addTransceiver;
  const originalCreateChannel = RTCPeerConnection.prototype.createDataChannel;
  const resourceChannels = new Map();
  const resourceRequests = new Map();
  const resourceResults = new Map();
  RTCPeerConnection.prototype.createDataChannel = function (...args) {
    const channel = originalCreateChannel.apply(this, args);
    if (channel.label === "v1/sys/resource") {
      resourceChannels.set(this, channel);
      resourceResults.set(channel, 0);
      channel.addEventListener("message", (event) => {
        if (event.data instanceof ArrayBuffer) {
          resourceResults.set(channel, resourceResults.get(channel) + 1);
        }
      });
    }
    return channel;
  };
  const originalRemote = RTCPeerConnection.prototype.setRemoteDescription;
  const originalFetch = globalThis.fetch;
  const originalSend = RTCDataChannel.prototype.send;
  const decoder = new TextDecoder();
  const unexpectedWire = [];
  RTCDataChannel.prototype.send = function (payload) {
    const text =
      typeof payload === "string" ? payload : decoder.decode(payload);
    if (this.label === "v1/sys/resource" && typeof payload !== "string") {
      const bytes = new Uint8Array(
        payload.buffer || payload,
        payload.byteOffset || 0,
        payload.byteLength,
      );
      const captures = resourceRequests.get(this) || [];
      captures.push(bytes.slice());
      resourceRequests.set(this, captures);
    } else if (
      this.id !== 0 ||
      /v=0\r?\n|a=ice-ufrag:|a=fingerprint:/.test(text)
    ) {
      unexpectedWire.push(this.id);
    }
    return originalSend.call(this, payload);
  };
  RTCPeerConnection.prototype.addTransceiver = function (...args) {
    peers.add(this);
    return originalAdd.apply(this, args);
  };
  RTCPeerConnection.prototype.setRemoteDescription = async function (...args) {
    const result = await originalRemote.apply(this, args);
    if (!bootstrap.has(this)) {
      bootstrap.set(this, this.localDescription.sdp);
      bootstrapAnswer.set(this, this.remoteDescription.sdp);
    }
    return result;
  };
  globalThis.fetch = async function (input, ...args) {
    const url = new URL(
      input instanceof Request ? input.url : input,
      location.href,
    );
    const localApi = url.origin === new URL(endpoint).origin;
    if (localApi) requests.push(url.pathname);
    const response = await originalFetch.call(this, input, ...args);
    if (
      localApi &&
      url.pathname === "/api/v1/native/webrtc" &&
      response.status === 201
    ) {
      const { answer, resources } = await response.clone().json();
      profileTables.set(iceUfrag(answer), resources?.profiles);
    }
    return response;
  };
  const assert = (value, label) => {
    if (!value) throw new Error(label);
  };
  const until = async (predicate, label) => {
    const deadline = performance.now() + 12000;
    while (performance.now() < deadline) {
      const value = await predicate();
      if (value) return value;
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
    const sent = [...resourceRequests.values()].map(
      (packets) => packets.length,
    );
    throw new Error(
      `cold media: ${label} (resource packets: sent ${sent}, received ${[...resourceResults.values()]})`,
    );
  };
  const sender = new Agent({ endpoint, token: senderToken });
  const receiver = new Agent({ endpoint, token: receiverToken });
  const canvas = document.createElement("canvas");
  canvas.width = 320;
  canvas.height = 240;
  const paint = canvas.getContext("2d");
  let color = 0;
  const timer = setInterval(() => {
    paint.fillStyle = `hsl(${color++ % 360} 80% 50%)`;
    paint.fillRect(0, 0, canvas.width, canvas.height);
  }, 80);
  const videoTrack = canvas.captureStream(12).getVideoTracks()[0];
  const audio = new AudioContext();
  const destination = audio.createMediaStreamDestination();
  const tone = audio.createOscillator();
  tone.connect(destination);
  tone.start();
  const audioTrack = destination.stream.getAudioTracks()[0];
  const sections = (sdp) => sdp.split(/\r?\nm=/).slice(1);
  const mid = (section) => section.match(/^a=mid:(\S+)/m)?.[1];
  const used = new Map();
  const identities = new Set();
  function fields(bytes) {
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const entries = new Map();
    let cursor = 0;
    function varint() {
      let value = 0n;
      for (let shift = 0n; shift < 70n && cursor < bytes.length; shift += 7n) {
        const byte = bytes[cursor++];
        value |= BigInt(byte & 127) << shift;
        if (byte < 128) return value;
      }
      throw new Error("truncated resource varint");
    }
    while (cursor < bytes.length) {
      const tag = Number(varint());
      let value;
      switch (tag & 7) {
        case 0:
          value = varint();
          break;
        case 2: {
          const length = Number(varint());
          assert(length <= bytes.length - cursor, "bounded resource field");
          value = bytes.subarray(cursor, (cursor += length));
          break;
        }
        case 5:
          value = view.getUint32(cursor, true);
          cursor += 4;
          break;
        default:
          throw new Error("unexpected resource field encoding");
      }
      if (!entries.has(tag >> 3)) entries.set(tag >> 3, []);
      entries.get(tag >> 3).push(value);
    }
    return entries;
  }
  function capturedIntent(peer, start, direction, format, leg) {
    const channel = resourceChannels.get(peer);
    const attempts = new Set();
    const actionTag = direction === "client_to_edge" ? 3 : 4;
    const profiles = profileTables.get(iceUfrag(bootstrapAnswer.get(peer)));
    for (const packet of (resourceRequests.get(channel) || []).slice(start)) {
      assert(
        packet.length > 12 &&
          packet.length <= 1036 &&
          packet[0] === 128 &&
          packet[1] === 239,
        "one bounded RTP packet per resource request",
      );
      const envelope = fields(packet.subarray(12));
      const attachment = envelope.get(25)?.[0];
      if (!attachment) continue;
      const instance = fields(attachment);
      if (decoder.decode(instance.get(1)[0]) !== leg.leg.mid) continue;
      assert(
        [...envelope.keys()].join() === "22,23,25" &&
          [...instance.keys()].join() === "1,2,3",
        "attached intent carries no redundant negotiation coordinates",
      );
      const intent = fields(envelope.get(23)[0]);
      const action = fields(intent.get(actionTag)[0]);
      const expectedFields = actionTag === 3 ? "1,2,3" : "1,2,3,4";
      assert(
        [...intent.keys()].join() === `1,2,${actionTag}` &&
          [...action.keys()].join() === expectedFields,
        "one complete desired value with only unknown instance facts",
      );
      const profile = profiles.find(
        (entry) => entry.id === Number(action.get(actionTag === 3 ? 2 : 3)[0]),
      );
      assert(
        profile?.direction === direction &&
          profile?.format.codec.mime_type === format,
        "intent selects the applied directional profile",
      );
      const encoding = instance
        .get(3)
        .map(fields)
        .find((entry) => entry.get(1)[0] === leg.ssrc);
      assert(encoding, "intent carries the live primary on the applied MID");
      const repair = encoding.get(2)?.[0];
      if (format === "audio/opus") {
        assert(
          profile.rtx_payload_type === undefined && repair === undefined,
          "Opus uses only its primary SSRC",
        );
      } else {
        const applied =
          direction === "client_to_edge"
            ? peer.localDescription
            : peer.remoteDescription;
        const section = sections(applied.sdp).find(
          (s) => mid(s) === leg.leg.mid,
        );
        assert(
          profile.rtx_payload_type !== undefined &&
            repair !== undefined &&
            repair !== leg.ssrc &&
            section
              ?.split(/\r?\n/)
              .includes(`a=ssrc-group:FID ${leg.ssrc} ${repair}`),
          `${direction} ${format}: intent matches the applied FID pair`,
        );
      }
      attempts.add(`${intent.get(1)[0]}/${intent.get(2)[0]}`);
    }
    assert(
      attempts.size === 1,
      `one resource intent for ${direction} ${format}, got ${attempts.size}`,
    );
  }
  async function findLive(peer, kind, codec, direction) {
    const outbound = direction === "sendonly";
    for (const leg of peer.getTransceivers()) {
      if (leg.currentDirection !== direction || used.get(peer).has(leg.mid))
        continue;
      const stats = await (outbound ? leg.sender : leg.receiver).getStats();
      const row = [...stats.values()].find(
        (row) =>
          row.type === (outbound ? "outbound-rtp" : "inbound-rtp") &&
          stats.get(row.codecId)?.mimeType.toLowerCase() ===
            `${kind}/${codec}` &&
          (outbound ? row.packetsSent : row.packetsReceived) > 1 &&
          (kind !== "video" ||
            (outbound ? row.framesEncoded : row.framesDecoded) > 1),
      );
      if (row) return { leg, ssrc: row.ssrc };
    }
  }
  try {
    await audio.resume();
    sender.join(room);
    await until(
      () => sender.state().status === AgentStatus.Joined,
      "sender joined",
    );
    const [tx] = peers;
    receiver.join(room);
    await until(
      () => receiver.state().status === AgentStatus.Joined,
      "receiver joined",
    );
    const rx = [...peers].find((peer) => peer !== tx);
    assert(
      tx && rx && peers.size === 2 && bootstrap.size === 2,
      "two bootstrap peers",
    );
    for (const peer of [tx, rx]) {
      const control = resourceChannels.get(peer);
      assert(
        control?.readyState === "open" &&
          control.negotiated &&
          control.id === 1 &&
          !control.ordered &&
          control.maxRetransmits === 0,
        "resource channel is open, negotiated, unordered and zero-retransmit",
      );
      for (const sdp of [bootstrap.get(peer), bootstrapAnswer.get(peer)]) {
        const audio = sections(sdp).filter((s) => s.startsWith("audio "));
        assert(
          audio.length === 1 &&
            /^a=inactive\r?$/m.test(audio[0]) &&
            /^a=rtpmap:\d+ opus\/48000\/2\r?$/im.test(audio[0]) &&
            /^a=rtcp-fb:\d+ transport-cc\r?$/m.test(audio[0]) &&
            /^a=extmap:\d+(?:\/\w+)? \S*transport-wide-cc(?:-extensions)?-01\r?$/m.test(
              audio[0],
            ) &&
            !/^a=ssrc:/m.test(audio[0]),
          "bootstrap audio is an inactive Opus template, not a reserve",
        );
      }
      const answer = bootstrapAnswer.get(peer);
      assert(
        !/^a=rtcp-fb:(?:\d+|\*)\s+ccm\s+tmmbr\b/im.test(answer),
        "answer does not advertise unsupported TMMBR",
      );
      const profiles = profileTables.get(iceUfrag(answer));
      assert(
        profiles?.length > 0,
        "bootstrap includes applied RTP profile table",
      );
      const layouts = sections(answer.toLowerCase()).map((s) =>
        s.split(/\r?\n/),
      );
      for (const [format, payload] of [
        ["audio/opus", "opus/48000/2"],
        ["video/h264", "h264/90000"],
        ["video/av1", "av1/90000"],
      ]) {
        for (const [direction, answerDirection] of [
          ["client_to_edge", "recvonly"],
          ["edge_to_client", "sendonly"],
        ]) {
          const profile = profiles.find(
            (entry) =>
              entry.direction === direction &&
              entry.format.codec?.mime_type === format,
          );
          assert(profile, `applied ${direction} profile for ${format}`);
          const expected =
            format === "audio/opus" ? "inactive" : answerDirection;
          const { payload_type: primary, rtx_payload_type: repair } = profile;
          assert(
            layouts.some(
              (lines) =>
                lines.includes(`a=${expected}`) &&
                lines.includes(`a=rtpmap:${primary} ${payload}`) &&
                (repair === undefined ||
                  lines.includes(`a=fmtp:${repair} apt=${primary}`)),
            ),
            `applied ${direction} ${format} PT ${primary}/${repair}`,
          );
        }
      }
      used.set(peer, new Set());
    }
    const connections = [
      sender.state().connectionId,
      receiver.state().connectionId,
    ];
    const before = requests.length;
    const remote = receiver.room(room).participant("web-sender");
    async function play(kind, codec, name) {
      const video = kind === "video";
      const sentBefore = (peer) =>
        resourceRequests.get(resourceChannels.get(peer))?.length || 0;
      const [txStart, rxStart] = [sentBefore(tx), sentBefore(rx)];
      const element = document.createElement(kind);
      element.muted = true;
      element.playsInline = true;
      document.body.append(element);
      cleanup.push(() => element.remove());
      const subscription = remote[kind](name).subscribe();
      cleanup.push(() => subscription.close());
      const playback = attachMedia(
        subscription,
        kind,
        element,
        true,
        (error) => {
          console.error(error);
        },
      );
      cleanup.push(() => playback.close());
      const publication = sender[kind](name).publish({
        enabled: true,
        ...(codec === "av1" ? { codec: VideoCodec.Av1 } : {}),
      });
      cleanup.push(() => publication.close());
      const source = (video ? VideoSource : AudioSource).fromTrack(
        video ? videoTrack : audioTrack,
      );
      cleanup.push(() => source.close());
      const pipe = source.pipeTo(publication);
      cleanup.push(() => pipe.close());
      const send = await until(
        () => findLive(tx, kind, codec, "sendonly"),
        `${name} live sender`,
      );
      const receive = await until(
        () => findLive(rx, kind, codec, "recvonly"),
        `${name} live receiver`,
      );
      const track = await until(() => {
        const track = element.srcObject?.getTracks()[0];
        return track && (!video || element.videoWidth > 0) ? track : undefined;
      }, `${name} playback`);
      capturedIntent(tx, txStart, "client_to_edge", `${kind}/${codec}`, send);
      capturedIntent(
        rx,
        rxStart,
        "edge_to_client",
        `${kind}/${codec}`,
        receive,
      );
      for (const [peer, leg] of [
        [tx, send],
        [rx, receive],
      ]) {
        assert(
          leg.leg.mid !== null && !identities.has(leg.ssrc),
          `${name}: new MID and SSRC`,
        );
        used.get(peer).add(leg.leg.mid);
        identities.add(leg.ssrc);
      }
      return { send, receive, track, subscription, playback };
    }
    function cold(peer, result) {
      return !sections(bootstrap.get(peer)).some(
        (s) => mid(s) === result.leg.mid,
      );
    }
    const voice = await play("audio", "opus", "cold-voice");
    assert(
      cold(tx, voice.send) && cold(rx, voice.receive),
      "Opus used cold MIDs in both directions",
    );
    for (const codec of ["h264", "av1"]) {
      const reserves = (peer, direction) =>
        sections(bootstrap.get(peer)).filter(
          (s) =>
            s.startsWith("video ") &&
            s.includes(`a=${direction}\r\n`) &&
            new RegExp(`^a=rtpmap:\\d+ ${codec}/90000`, "im").test(s),
        ).length;
      const sendReserves = reserves(tx, "sendonly");
      const receiveReserves = reserves(rx, "recvonly");
      assert(
        sendReserves > 0 && receiveReserves > 0,
        `${codec}: observed bootstrap reserves`,
      );
      for (let i = 0; i < Math.max(sendReserves, receiveReserves); i++) {
        const warm = await play("video", codec, `${codec}-reserve-${i}`);
        if (i === 0) {
          assert(
            !cold(tx, warm.send) && !cold(rx, warm.receive),
            `${codec}: used compatible bootstrap reserves`,
          );
        }
      }
      const result = await play("video", codec, `${codec}-cold`);
      assert(
        cold(tx, result.send) && cold(rx, result.receive),
        `${codec}: exhausted compatible bootstrap reserves`,
      );
      await result.playback.close();
      await result.subscription.close();
      await until(
        () =>
          result.track.readyState === "ended" &&
          result.receive.leg.receiver.track.readyState === "ended" &&
          result.receive.leg.mid === null,
        `${codec}: retired playback and physical receiver`,
      );
    }
    assert(
      unexpectedWire.length === 0,
      "only established control channel traffic, no wire SDP",
    );
    assert(
      before === requests.length,
      `unexpected HTTP during allocation: ${requests.slice(before)}`,
    );
    assert(
      peers.size === 2 &&
        sender.state().connectionId === connections[0] &&
        receiver.state().connectionId === connections[1],
      "same physical connections",
    );
    return true;
  } finally {
    for (const close of cleanup.reverse()) await close();
    await Promise.all([sender.close(), receiver.close()]);
    clearInterval(timer);
    videoTrack.stop();
    audioTrack.stop();
    await audio.close();
    RTCPeerConnection.prototype.addTransceiver = originalAdd;
    RTCPeerConnection.prototype.createDataChannel = originalCreateChannel;
    RTCPeerConnection.prototype.setRemoteDescription = originalRemote;
    globalThis.fetch = originalFetch;
    RTCDataChannel.prototype.send = originalSend;
  }
}
