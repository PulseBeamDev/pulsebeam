export async function catalogContract({
  endpoint,
  catalogToken,
  sender,
  receiver,
  room,
  hasInitialPublications,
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
  let secondPublication;
  let deniedWatch;
  try {
    secondPublication = receiver.data("catalog-second").publish();
    catalogAgent.join(room);
    // A live page is a completed view, not a barrier for another peer's
    // publication changes. Compare both cursors at the requested view.
    let initial;
    await until(() => {
      initial = catalogWatch.state();
      if (initial.status !== WatchStatus.Live) return false;
      const entries = initial.page.participants();
      const metadata = entries.find((entry) => entry.id === "web-sender");
      return (
        metadata &&
        hasInitialPublications(metadata.publications) &&
        entries.some(
          (entry) =>
            entry.id === "web-receiver" &&
            entry.publications.some((row) => row.trackId === "catalog-second"),
        )
      );
    }, "WASM catalog contains current publication metadata");
    const page = initial.page;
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
    const entries = page.participants();
    const metadata = entries.find((entry) => entry.id === "web-sender");
    assert(
      entries.every(
        (entry) =>
          entry.id !== "web-catalog-observer" && entry.publications.length > 0,
      ),
      "A Discover-only observer has no catalog entry",
    );
    assert(
      typeof page.revision() === "bigint" &&
        page.participants() === entries &&
        Object.isFrozen(initial) &&
        Object.isFrozen(entries) &&
        Object.isFrozen(metadata) &&
        Object.isFrozen(metadata.publications) &&
        Object.isFrozen(metadata.publications[0]) &&
        Object.isFrozen(metadata.publications[0].kind) &&
        !("video" in metadata),
      "one immutable metadata projection per page, without action handles",
    );
    const firstPage = catalogAgent
      .room(room)
      .watch({ limit: 1, cursor: new Uint8Array() });
    let continuation;
    try {
      await until(
        () => firstPage.state().status === WatchStatus.Live,
        "limited catalog page",
      );
      const limited = firstPage.state().page;
      const cursor = limited.nextCursor();
      assert(
        limited.hasMore() &&
          limited.participants().length === 1 &&
          cursor.length > 0 &&
          limited.cursorExpiresAtUnixSeconds() === 0n,
        "public watch returns a usable continuation",
      );
      const copy = limited.nextCursor();
      copy[0] ^= 1;
      assert(
        cursor[0] === limited.nextCursor()[0] && copy[0] !== cursor[0],
        "cursor returned by value",
      );
      continuation = catalogAgent.room(room).watch({ limit: 100, cursor });
      await until(
        () => continuation.state().status === WatchStatus.Live,
        "public catalog continuation",
      );
      const rest = continuation.state().page;
      assert(
        !rest.hasMore() &&
          [limited, rest]
            .flatMap((page) => page.participants().map((p) => p.id))
            .join() === entries.map((p) => p.id).join(),
        "continuation returns the exact remaining rows",
      );
    } finally {
      await continuation?.close();
      await firstPage.close();
    }
    const serializePage = (page) =>
      JSON.stringify(page.participants(), (_, value) =>
        typeof value === "bigint" ? String(value) : value,
      );
    const retained = serializePage(page);
    metadataPublication = sender.data("catalog-metadata").publish();
    await until(
      () =>
        catalogWatch
          .state()
          .page?.participants()
          .some((participant) =>
            participant.publications.some(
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
    await secondPublication?.close();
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
  receiverToken,
  catalogToken,
}) {
  const sender = new pulsebeam.Agent({ endpoint, token: senderToken });
  const receiver = new pulsebeam.Agent({ endpoint, token: receiverToken });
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
    receiver.join(room);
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
      receiver,
      room,
      hasInitialPublications: (publications) =>
        publications.some((item) => item.trackId === "catalog-initial"),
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
    await receiver.close();
    await sender.close();
  }
}
