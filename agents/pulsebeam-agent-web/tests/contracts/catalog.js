export async function catalogContract({
  endpoint,
  catalogToken,
  sender,
  room,
  initialTrack,
  until,
  assert,
}) {
  const { Agent, WatchStatus } = pulsebeam;
  // Real Core pages exercise the WASM projection cache without a second transport fixture.
  const catalogAgent = new Agent({
    endpoint,
    token: catalogToken,
  });
  const catalogWatch = catalogAgent.room(room).watch();
  const catalogFirst = catalogWatch.updates();
  const catalogSecond = catalogWatch.updates();
  let metadataPublication;
  let deniedWatch;
  try {
    catalogAgent.join(room);
    await until(
      () => catalogWatch.state().status === WatchStatus.Live,
      "WASM catalog page",
    );
    const initial = catalogWatch.state();
    const page = initial;
    assert(
      (await catalogFirst.next()).observationRevision ===
        initial.observationRevision,
      "first cursor observes the current state revision",
    );
    assert(
      (await catalogSecond.next()).observationRevision ===
        initial.observationRevision,
      "second cursor observes the current page revision",
    );
    assert(
      catalogWatch.state() === initial,
      "state reads share page projection",
    );
    const metadata = page.participants.find(
      (participant) => participant.id() === "web-sender",
    );
    assert(
      metadata
        ?.tracks()
        .some((publication) => publication.trackId === initialTrack),
      "catalog contains real publication metadata",
    );
    const presence = page.participants.find(
      (participant) => participant.id() === "web-catalog-observer",
    );
    assert(
      presence?.tracks().length === 0,
      "Discover-only observer has presence without publication",
    );
    assert(Object.isFrozen(initial), "catalog state snapshot is immutable");
    const firstPage = catalogAgent
      .room(room)
      .watch({ limit: 1, cursor: new Uint8Array() });
    let continuation;
    try {
      await until(
        () => firstPage.state().status === WatchStatus.Live,
        "limited catalog page",
      );
      const limited = firstPage.state();
      assert(
        limited.hasMore &&
          limited.participants.length === 1 &&
          limited.nextCursor?.length > 0,
        "public watch returns a usable continuation",
      );
      continuation = catalogAgent
        .room(room)
        .watch({ limit: 100, cursor: limited.nextCursor });
      await until(
        () => continuation.state().status === WatchStatus.Live,
        "public catalog continuation",
      );
      const rest = continuation.state();
      assert(
        !rest.hasMore &&
          [limited, rest]
            .flatMap((page) => page.participants.map((p) => p.id()))
            .join() === initial.participants.map((p) => p.id()).join(),
        "continuation returns the exact remaining rows",
      );
    } finally {
      await continuation?.close();
      await firstPage.close();
    }
    const serializePage = (page) =>
      JSON.stringify(
        page.participants.map((p) => [p.id(), p.tracks()]),
        (_, value) => (typeof value === "bigint" ? String(value) : value),
      );
    const retained = serializePage(page);
    metadataPublication = sender.data("catalog-metadata").publish();
    await until(
      () =>
        catalogWatch
          .state()
          .participants?.some((participant) =>
            participant
              .tracks()
              .some(
                (publication) => publication.trackId === "catalog-metadata",
              ),
          ),
      "WASM catalog metadata replacement",
    );
    const updated = await catalogFirst.next();
    assert(
      updated.observationRevision !== initial.observationRevision,
      "new Core page replaces the current projection",
    );
    assert(
      (await catalogSecond.next()).observationRevision ===
        updated.observationRevision,
      "replacement page revision is shared across cursors",
    );
    assert(serializePage(page) === retained, "retained page stays stable");
    deniedWatch = catalogAgent.room("not-authorized").watch();
    await until(
      () => deniedWatch.state().status === WatchStatus.Failed,
      "WASM catalog authorization failure",
    );
    const failed = deniedWatch.state();
    assert(
      failed.error.code === pulsebeam.ErrorCode.PermissionDenied &&
        Object.isFrozen(failed.error),
      "terminal catalog failure is classified and immutable",
    );
    await deniedWatch.close();
    assert(
      deniedWatch.state().error.code === failed.error.code,
      "close preserves established terminal error projection",
    );
    await catalogWatch.close();
    assert(
      (await catalogFirst.next()).status === WatchStatus.Closed,
      "watch close transfers final state",
    );
    assert(
      (await catalogFirst.next()) === undefined,
      "watch cursor terminates",
    );
  } finally {
    await metadataPublication?.close();
    await deniedWatch?.close();
    catalogFirst.close();
    catalogSecond.close();
    await catalogWatch.close();
    await catalogAgent.close();
  }
}

export async function focusedCatalog({
  endpoint,
  room,
  senderToken,
  catalogToken,
}) {
  const sender = new pulsebeam.Agent({ endpoint, token: senderToken });
  const assert = (condition, label) => {
    if (!condition) throw new Error(label);
  };
  const until = async (predicate, label) => {
    const deadline = performance.now() + 20000;
    while (!(await predicate())) {
      assert(performance.now() < deadline, label);
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
  };
  const originalSend = RTCDataChannel.prototype.send;
  let catalogRequests = 0;
  RTCDataChannel.prototype.send = function (payload) {
    if (
      this.label === "v1/sys/resource" &&
      typeof payload !== "string" &&
      new TextDecoder().decode(payload).includes(room)
    ) {
      catalogRequests++;
    }
    return originalSend.call(this, payload);
  };
  let initial;
  try {
    sender.join(room);
    initial = sender.data("catalog-initial").publish();
    await until(
      () =>
        initial.state().admission ===
        pulsebeam.PublicationAdmissionStatus.Admitted,
      "initial publication ready",
    );
    await catalogContract({
      endpoint,
      catalogToken,
      sender,
      room,
      initialTrack: "catalog-initial",
      until,
      assert,
    });
    assert(
      catalogRequests >= 2,
      "catalog queries use the shared RTP control channel",
    );
    return true;
  } finally {
    RTCDataChannel.prototype.send = originalSend;
    await initial?.close();
    await sender.close();
  }
}
