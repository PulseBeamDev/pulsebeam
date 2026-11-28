function installSpotlightWitness() {
  const canvas = document.createElement("canvas");
  canvas.width = 2;
  canvas.height = 1;
  const pixels = canvas.getContext("2d", { willReadFrequently: true });
  const frames = [];
  let retiredTrack;
  let obscured;

  function until(read, detail) {
    return new Promise((resolve, reject) => {
      const deadline = performance.now() + 8000;
      function attempt() {
        try {
          const result = read();
          if (result) resolve(result);
          else if (performance.now() > deadline) reject(new Error(detail));
          else setTimeout(attempt, 25);
        } catch (error) {
          reject(error);
        }
      }
      attempt();
    });
  }

  function tile(participant) {
    return document.querySelector(
      `button[aria-label="Spotlight ${participant}"]`,
    );
  }

  const spotlight = () => document.querySelector("main video.object-contain");

  function samplePositions(element) {
    if (
      !element ||
      document.visibilityState !== "visible" ||
      element.readyState < HTMLMediaElement.HAVE_CURRENT_DATA ||
      !element.videoWidth ||
      !element.videoHeight
    )
      return null;
    const rect = element.getBoundingClientRect();
    if (rect.width < 64 || rect.height < 64) return null;
    const scale = Math.min(
      rect.width / element.videoWidth,
      rect.height / element.videoHeight,
    );
    const width = element.videoWidth * scale;
    const height = element.videoHeight * scale;
    const positions = [3 / 8, 5 / 8].map((column) => [
      rect.left + (rect.width - width) / 2 + column * width,
      rect.top + (rect.height - height) / 2 + height / 4,
    ]);
    return positions.every(
      ([x, y]) => document.elementFromPoint(x, y) === element,
    )
      ? positions
      : null;
  }

  async function frame(screenshot) {
    const positions = samplePositions(spotlight());
    if (!positions) return null;
    const bytes = Uint8Array.from(atob(screenshot), (value) =>
      value.charCodeAt(0),
    );
    const image = await createImageBitmap(
      new Blob([bytes], { type: "image/png" }),
    );
    try {
      for (const [column, [x, y]] of positions.entries()) {
        pixels.drawImage(
          image,
          Math.floor((x * image.width) / innerWidth),
          Math.floor((y * image.height) / innerHeight),
          1,
          1,
          column,
          0,
          1,
          1,
        );
      }
    } finally {
      image.close();
    }
    const rgba = pixels.getImageData(0, 0, canvas.width, canvas.height).data;
    const luma = (index) =>
      (rgba[index] + rgba[index + 1] + rgba[index + 2]) / 3;
    const band = (value, low, high, tolerance) =>
      Math.abs(value - low) < tolerance
        ? 0
        : Math.abs(value - high) < tolerance
          ? 1
          : -1;
    return {
      source: ["dark", "bright"][band(luma(0), 55, 200, 22)],
      phase: band(luma(4), 70, 180, 28),
    };
  }

  function classify(samples, source) {
    if (samples.some((sample) => sample.source !== source))
      return "wrong-source";
    if (
      samples.length < 3 ||
      !samples.some((sample) => sample.phase === 0) ||
      !samples.some((sample) => sample.phase === 1)
    )
      return "frozen-content";
    return "advancing";
  }

  globalThis.meetSpotlight = {
    reset() {
      frames.length = 0;
    },
    async sample(screenshot, source) {
      const sample = await frame(screenshot);
      if (!sample || sample.source !== source) {
        frames.length = 0;
        return sample ? "wrong-source" : "no-spotlight";
      }
      frames.push(sample);
      return classify(frames, source);
    },
    controls() {
      return {
        wrong: classify(frames, "bright"),
        frozen: classify(
          frames.map((sample) => ({ ...sample, phase: frames[0].phase })),
          "dark",
        ),
      };
    },
    async obscure() {
      const element = spotlight();
      if (!samplePositions(element)) throw new Error("missing live spotlight");
      const original = element.style.opacity;
      element.style.opacity = "0";
      obscured = () => (element.style.opacity = original);
      await new Promise((resolve) =>
        requestAnimationFrame(() => requestAnimationFrame(resolve)),
      );
    },
    restore() {
      obscured();
    },
    async observePredecessor(participant) {
      retiredTrack = await until(() => {
        const video = tile(participant)?.querySelector("video");
        const track = video?.srcObject?.getVideoTracks()[0];
        return track?.readyState === "live" && track;
      }, "first remote tile did not expose a live track after the switch");
      return retiredTrack.readyState === "live";
    },
    async awaitRetirement(participant) {
      await until(
        () => !tile(participant) && retiredTrack.readyState === "ended",
        `first remote tile or track survived publication close (track: ${retiredTrack.readyState})`,
      );
    },
  };
  return true;
}
