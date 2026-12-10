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
  const requests = [];
  const cleanup = [];
  const originalAdd = RTCPeerConnection.prototype.addTransceiver;
  const originalRemote = RTCPeerConnection.prototype.setRemoteDescription;
  const originalFetch = globalThis.fetch;
  const originalSend = RTCDataChannel.prototype.send;
  const decoder = new TextDecoder();
  const unexpectedWire = [];
  RTCDataChannel.prototype.send = function (payload) {
    const text =
      typeof payload === "string" ? payload : decoder.decode(payload);
    if (this.id !== 0 || /v=0\r?\n|a=ice-ufrag:|a=fingerprint:/.test(text)) {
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
    if (!bootstrap.has(this)) bootstrap.set(this, this.localDescription.sdp);
    return result;
  };
  globalThis.fetch = function (input, ...args) {
    const url = new URL(
      input instanceof Request ? input.url : input,
      location.href,
    );
    if (url.origin === new URL(endpoint).origin) requests.push(url.pathname);
    return originalFetch.call(this, input, ...args);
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
    throw new Error(`cold media: ${label}`);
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
      assert(
        !sections(bootstrap.get(peer)).some((s) => s.startsWith("audio ")),
        "audio absent at bootstrap",
      );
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
        await play("video", codec, `${codec}-reserve-${i}`);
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
    RTCPeerConnection.prototype.setRemoteDescription = originalRemote;
    globalThis.fetch = originalFetch;
    RTCDataChannel.prototype.send = originalSend;
  }
}
