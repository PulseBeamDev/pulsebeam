use super::*;
use crate::cluster::fabric::{
    edge::{Change, Grant},
    provision::{Event, Id},
    routing::{Input, Output},
    session::fixture::loopback_pair,
};
use pulsebeam_core::fabric::selector::Selector;
use pulsebeam_core::{
    auth::{
        DEVELOPMENT_API_KEY_ID, DEVELOPMENT_API_PUBLIC_KEY, DEVELOPMENT_PROJECT_ID,
        KeyRegistryEntry,
    },
    fabric::Profile,
    identity::{ConnectionId, PublicationId},
};
use std::num::{NonZeroU64, NonZeroUsize};
use webrtc_peer::agent_core::message;

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn node_registers_silent_sdk_publication_and_fences_it_on_shutdown() -> Result<()> {
    pulsebeam_runtime::task::LocalSet::new()
        .run_until(exercise())
        .await
}

async fn bind_sdk() -> Result<(
    String,
    SocketAddr,
    pulsebeam_runtime::sync::oneshot::Receiver<crate::link::Control>,
    NodeBuilder,
    ClientUdp,
)> {
    let http = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", http.local_addr()?);
    let builder = NodeBuilder::new()
        .local_addr("127.0.0.1:0".parse()?)
        .advertise_bound_udp()
        .workers(1)
        .rng(rand::os_rng())
        .udp_only()
        .with_http_api_listener(http)
        .with_key_registry(KeyRegistry::new(
            *DEVELOPMENT_PROJECT_ID,
            vec![KeyRegistryEntry {
                key_id: *DEVELOPMENT_API_KEY_ID,
                public_key: *DEVELOPMENT_API_PUBLIC_KEY,
            }],
        )?);
    let udp = builder.bind_client_udp().await?;
    let remote = udp.sockets.first().context("UDP listener")?.local_addr();
    let (tx, control) = pulsebeam_runtime::sync::oneshot::channel();
    Ok((
        endpoint,
        remote,
        control,
        builder.with_provisioned_link_control(tx),
        udp,
    ))
}

async fn agent(endpoint: &str, participant: &str) -> Result<Agent> {
    Ok(Agent::spawn(
        config(endpoint, participant)?,
        Host::new(Box::new(reqwest::Client::new())).with_loopback_interfaces(),
    )
    .await?)
}

async fn exercise() -> Result<()> {
    let namespace = format!("{}/{ROOM}", *DEVELOPMENT_PROJECT_ID);
    let dirs = [tempfile::tempdir()?, tempfile::tempdir()?];
    let [origin, leaf] = loopback_pair(
        dirs.each_ref().map(tempfile::TempDir::path),
        namespace.clone(),
        NonZeroUsize::try_from(2_usize)?,
        false,
    )
    .await?;
    let stop = CancellationToken::new();
    let (endpoint, remote, _control, builder, udp) = bind_sdk().await?;
    let node = Box::pin(builder.run_bound(
        udp,
        stop.clone(),
        Authority {
            member: Some(BoundMember {
                host: &origin,
                peers: vec![],
                enrollment: None,
            }),
            ..Authority::standalone()
        },
    ));
    let agent = agent(&endpoint, "member-publisher").await?;
    let observer = NonZeroU64::MIN;
    let subscriber = NonZeroU64::try_from(2_u64)?;
    let selector = Selector::new(namespace, "*/data/*".into(), None)
        .map_err(|e| anyhow!("DATA selector: {e:?}"))?;
    let (visible, mut matches) = pulsebeam_runtime::sync::mpsc::channel(1);
    let (tx, mut packets) = pulsebeam_runtime::sync::mpsc::channel(1);
    let (failure, mut errors) = pulsebeam_runtime::sync::mpsc::channel(1);
    let emit = |_, event: Event<'_>| match event {
        Event::Control(Output::Local(Change::Available(ticket))) if ticket.handle == observer => {
            assert!(visible.try_send(ticket).is_ok());
        }
        Event::Delivery(delivery, packet) => {
            assert!(tx.try_send((delivery, packet.clone())).is_ok());
        }
        Event::Control(Output::Local(_)) => (),
        other => {
            let _ = failure.try_send(format!("unexpected leaf event: {other:?}"));
        }
    };
    let low = Id(NonZeroU64::MIN);
    let high = Id(NonZeroU64::try_from(2_u64)?);
    let root = || origin.router(low).context("missing origin router");
    let child = || leaf.router(high).context("missing receiver router");
    let submit = |input| {
        leaf.submit(high.0.get(), input, emit)
            .map_err(|e| anyhow!("receiver input: {e:?}"))
    };
    let scenario = async {
        submit(Input::Acquire(
            observer,
            Grant::observe(selector.clone(), |_| true),
        ))?;
        agent.connect().await?;
        agent.join(ROOM.into())?;
        ready(&agent, remote, None, Protocol::Udp).await?;
        let publisher = agent.data(TOPIC.into(), DataDelivery::Latest)?.publish()?;
        publisher_ready(&publisher).await?;
        let ticket = matches.recv().await.context("remote discovery stopped")?;
        let publication = child()?
            .edge()
            .resolve(ticket)
            .cloned()
            .context("missing publication")?;
        ensure!(publication.profile == Profile::Opaque && publication.origin == 1);
        let id = ticket.publication;
        let registration = root()?
            .declarations()
            .publisher(id)
            .context("SDK publisher missing")?;
        ensure!(
            child()?.demands().upstream(id).is_none() && root()?.demands().upstream(id).is_none()
        );
        let grant = Grant::subscribe(selector, ConnectionId::new().into(), u32::MAX, move |p| {
            p.id == id
        });
        submit(Input::Acquire(subscriber, grant))?;
        while root()?.demands().upstream(id).is_none() {
            pulsebeam_runtime::task::yield_now().await;
        }
        publisher.send(A_TO_B.to_vec()).await?;
        let (delivery, packet) = packets.recv().await.context("protected delivery stopped")?;
        ensure!(delivery.selected.publication == id && packet.wan_received_bytes().is_some());
        let data = pulsebeam_core::packet::RtpPacket::parse(packet.payload())
            .map_err(|e| anyhow!("DATA RTP: {e:?}"))?;
        ensure!(
            packet.header().marker && packet.header().position.get() == u64::from(data.sequence())
        );
        let mut expected = message::Sender::default();
        expected
            .enqueue(A_TO_B.to_vec(), Duration::ZERO, DELIVERY)
            .map_err(|e| anyhow!("expected DATA message: {e:?}"))?;
        let step =
            expected.try_send(Duration::ZERO, usize::from(PROTECTED_UDP_CEILING), |sent| {
                ensure!(data.payload() == sent.payload && data.marker() == sent.marker);
                anyhow::Ok(())
            })?;
        ensure!(step == message::SendStep::Admitted { marker: true });
        submit(Input::Release(subscriber))?;
        while root()?.demands().upstream(id).is_some() {
            pulsebeam_runtime::task::yield_now().await;
        }
        ensure!(
            child()?.demands().upstream(id).is_none() && child()?.edge().resolve(ticket).is_some()
        );
        ensure!(registration.is_live() && root()?.region().session(2).is_some());
        ensure!(packets.try_recv().is_err() && matches.try_recv().is_err());
        anyhow::Ok((publisher, registration))
    };
    pulsebeam_runtime::pin!(node);
    let result = pulsebeam_runtime::select! {
        Some(error) = errors.recv() => Err(anyhow!(error)),
        result = &mut node => bail!("node exited before delivery: {result:?}"),
        result = leaf.run(stop.clone(), emit) => bail!("receiver exited before delivery: {result:?}"),
        result = pulsebeam_runtime::time::timeout(CONNECT, scenario) => result.context("SDK to Fabric deadline"),
    };
    stop.cancel();
    pulsebeam_runtime::time::timeout(CLEANUP, node)
        .await
        .context("node drain deadline")??;
    let (_publisher, registration) = result??;
    ensure!(!registration.is_live() && root()?.region().session(2).is_none());
    pulsebeam_runtime::time::timeout(CLEANUP, agent.close())
        .await
        .context("SDK close deadline")??;
    Ok(())
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn ownership_peers_admit_sdk_clients_and_exchange_fabric_data() -> Result<()> {
    pulsebeam_runtime::task::LocalSet::new()
        .run_until(exchange(false))
        .await
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn enrolled_ownership_survives_independent_fabric_replacement() -> Result<()> {
    pulsebeam_runtime::task::LocalSet::new()
        .run_until(exchange(true))
        .await
}

fn observed(
    router: &crate::cluster::fabric::routing::Routing,
    origin: u64,
) -> Option<PublicationId> {
    let record = router
        .declarations()
        .available()
        .find(|d| d.origin == origin)?;
    PublicationId::try_from_bytes(record.publication_id.as_slice().try_into().ok()?).ok()
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn a_rejected_ownership_roster_starts_no_neighbor_driver() -> Result<()> {
    use crate::cluster::{OwnershipChannel, ReceiptPeer};
    use crate::control::controller::peer_ownership::provisioned::tests::{
        actor, control_ports, issue_control_identities,
    };
    use pulsebeam_core::auth::ApiSigningKey;
    let root = tempfile::tempdir()?;
    let dirs = ["a", "b"].map(|name| root.path().join(name));
    let paths = dirs.each_ref().map(std::path::PathBuf::as_path);
    issue_control_identities(root.path(), paths);
    let [a, b] = loopback_pair(paths, "stage".into(), NonZeroUsize::MIN, false).await?;
    let (local, remote) = if a.boot().node_id() < b.boot().node_id() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    let spec = || ReceiptPeer {
        local: (
            local.boot().node_id(),
            NonZeroU64::try_from(local.boot().generation()).unwrap(),
        ),
        remote: (
            remote.boot().node_id(),
            NonZeroU64::try_from(remote.boot().generation()).unwrap(),
        ),
        authority_epoch: [4; 16],
        receipt_key: ApiSigningKey::from_seed([11; 32]),
        peer_receipt_key: ApiSigningKey::from_seed([12; 32]).public_key(),
    };
    let listener = bind_tcp_listener("[::1]:0".parse()?).await?;
    let remote_listener = bind_tcp_listener("[::1]:0".parse()?).await?;
    let [port, _] = control_ports(
        root.path(),
        paths,
        [listener.local_addr()?, remote_listener.local_addr()?],
    );
    let second_listener = bind_tcp_listener("[::1]:0".parse()?).await?;
    let second_remote = bind_tcp_listener("[::1]:0".parse()?).await?;
    let mut second = port.clone();
    second.listen = second_listener.local_addr()?;
    second.endpoint = second_remote.local_addr()?;
    let mut broken = second.clone();
    broken.peer_certificate_der = root.path().join("missing.der");
    assert!(OwnershipChannel::load(broken).is_err());
    let mut member = BoundMember {
        host: local,
        peers: vec![
            (spec(), OwnershipChannel::load(port)?),
            (spec(), OwnershipChannel::load(second)?),
        ],
        enrollment: None,
    };
    member.validate()?;
    let mut controller = actor(Some(local.registrar().unwrap()));
    let mut tasks = JoinSet::new();
    let result = member
        .start_ownership(
            &mut controller,
            &mut tasks,
            pulsebeam_runtime::time::Instant::now(),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "invalid additional receipt authority"
    );
    assert!(tasks.is_empty());
    Ok(())
}

async fn exchange(enrolled: bool) -> Result<()> {
    use crate::control::controller::peer_ownership::provisioned::tests::{
        control_ports, issue_control_identities, ownership_members,
    };
    let root = tempfile::tempdir_in("/tmp")?;
    let dirs = ["a", "b"].map(|name| root.path().join(name));
    let paths = dirs.each_ref().map(std::path::PathBuf::as_path);
    issue_control_identities(root.path(), paths);
    let loopback = "[::1]:0".parse()?;
    let reservations = [
        bind_tcp_listener(loopback).await?,
        bind_tcp_listener(loopback).await?,
    ];
    let ports = control_ports(
        root.path(),
        paths,
        [reservations[0].local_addr()?, reservations[1].local_addr()?],
    );
    use crate::cluster::{ActiveDeployment, Topology};
    let [
        ActiveDeployment {
            membership: first_service,
            host: first_host,
            peers: left,
        },
        ActiveDeployment {
            membership: second_service,
            host: second_host,
            peers: right,
        },
    ] = ownership_members(
        paths,
        format!("{}/{ROOM}", *DEVELOPMENT_PROJECT_ID),
        enrolled,
        ports,
    )
    .await?;
    // A file replacement after preflight must not alter either live identity.
    for path in paths {
        std::fs::remove_file(path.join("control-key.pem"))?;
    }
    let hosts = [first_host, second_host];
    let stop = CancellationToken::new();
    let (first, addr_a, control_a, builder_a, udp_a) = bind_sdk().await?;
    let (second, addr_b, control_b, builder_b, udp_b) = bind_sdk().await?;
    let node_a = builder_a.with_operator_socket(true).run_joined(
        udp_a,
        stop.clone(),
        first_service,
        Topology::MultiNode,
        Some((&hosts[0], left)),
    );
    let node_b = builder_b.run_joined(
        udp_b,
        stop.clone(),
        second_service,
        Topology::MultiNode,
        Some((&hosts[1], right)),
    );
    let a = agent(&first, "alice").await?;
    let b = agent(&second, "bob").await?;
    let c = agent(&second, "carol").await?;
    drop(reservations);
    let leaf_id = Id(NonZeroU64::try_from(2_u64)?);
    let low = || hosts[0].router(Id(NonZeroU64::MIN)).context("origin");
    let high = || hosts[1].router(leaf_id).context("leaf");
    let scenario = async {
        let (left, right) = pulsebeam_runtime::try_join!(control_a, control_b)?;
        while !matches!(left.ownership_ready().await, Ok(true))
            || !matches!(right.ownership_ready().await, Ok(true))
        {
            pulsebeam_runtime::time::sleep(Duration::from_millis(10)).await;
        }
        ensure!(paths[0].join("operator/ownership.sock").exists());
        ensure!(!paths[1].join("operator/ownership.sock").exists());
        pulsebeam_runtime::try_join!(a.connect(), b.connect(), c.connect())?;
        a.join(ROOM.into())?;
        b.join(ROOM.into())?;
        c.join(ROOM.into())?;
        let (pair_a, pair_b, _) = pulsebeam_runtime::try_join!(
            ready(&a, addr_a, None, Protocol::Udp),
            ready(&b, addr_b, None, Protocol::Udp),
            ready(&c, addr_b, None, Protocol::Udp)
        )?;
        let sender_a = a.snapshot().participant_id.context("missing A")?;
        let sender_b = b.snapshot().participant_id.context("missing B")?;
        let observer = b.room(ROOM.into())?.watch(Default::default())?;
        let discovered = |sender: &str| {
            observer.state().page.is_some_and(|page| {
                page.participants().iter().any(|participant| {
                    participant.id == sender
                        && participant
                            .publications
                            .iter()
                            .filter(|p| p.track_id == TOPIC)
                            .count()
                            == 1
                })
            })
        };
        while observer.state().page.is_none() {
            pulsebeam_runtime::time::sleep(Duration::from_millis(10)).await;
        }
        ensure!(!discovered(&sender_a));
        let mut data_a = DataLeg::open(&a, &sender_b, TOPIC, DataDelivery::Latest)?;
        while !discovered(&sender_a) {
            pulsebeam_runtime::time::sleep(Duration::from_millis(10)).await;
        }
        let id = observed(&*high()?, 1).context("SDK watch without a declaration")?;
        ensure!(
            high()?.demands().upstream(id).is_none() && low()?.demands().upstream(id).is_none()
        );
        // A has no watch. Its pending Subscribe must already reach B before
        // B publishes, without selecting any packets or inventing a UUID.
        let future = crate::cluster::fabric::Declare {
            namespace_id: format!("{}/{ROOM}", *DEVELOPMENT_PROJECT_ID),
            key: format!("{sender_b}/data/{TOPIC}"),
            ..Default::default()
        };
        while !high()?.interests().matching_owners(&future).contains(&1) {
            pulsebeam_runtime::time::sleep(Duration::from_millis(10)).await;
        }
        ensure!(observed(&*low()?, 2).is_none());
        let mut data_b = DataLeg::open(&b, &sender_a, TOPIC, DataDelivery::Latest)?;
        pulsebeam_runtime::try_join!(data_a.ready(), data_b.ready())?;
        let data = DualStackData {
            pair_a,
            pair_b,
            sender_a,
            sender_b,
            data_a,
            data_b,
        };
        // Local receiver installation need not wait for the reverse Declare.
        // Send only after Demand reaches both publishers: pre-join packets
        // are not replayed.
        let reverse = loop {
            if let Some(reverse) = observed(&*low()?, 2)
                && low()?.demands().upstream(id).is_some()
                && high()?.demands().upstream(reverse).is_some()
            {
                break reverse;
            }
            pulsebeam_runtime::time::sleep(Duration::from_millis(10)).await;
        };
        data.exchange().await?;
        let idle =
            || {
                let a = low()?;
                let b = high()?;
                anyhow::Ok([id, reverse].into_iter().all(|p| {
                    a.demands().upstream(p).is_none() && b.demands().upstream(p).is_none()
                }))
            };
        let active = || {
            high()
                .ok()?
                .demands()
                .upstream(id)
                .and_then(|(_, request)| {
                    request
                        .binding
                        .map(|b| (request.declaration_id, b.primary, b.repair))
                })
        };
        let binding = active().context("missing binding")?;
        let fanout = c
            .room(ROOM.into())?
            .participant(data.sender_a.clone())?
            .data(TOPIC.into())?
            .subscribe()?;
        receiver_ready(&fanout).await?;
        ensure!(active() == Some(binding));
        const BOTH: &[u8] = b"one upstream copy, two local receivers";
        data.data_a.sender.send(BOTH.to_vec()).await?;
        pulsebeam_runtime::try_join!(
            received(&fanout, &data.sender_a, &data.data_b.publication, BOTH),
            data.data_b.received(&data.sender_a, BOTH)
        )?;
        data.data_b.receiver.close().await?;
        let operator = left.fabric().context("missing trusted Fabric control")?;
        ensure!(operator.status(1, 2).await?.connected);
        ensure!(operator.status(2, 1).await.is_err());
        for round in 0..2 {
            let old = low()?
                .region()
                .session(2)
                .context("missing Fabric session")?;
            let ticket = operator.disable(1, 2).await?;
            let down = operator.status(1, 2).await?;
            ensure!(down.authorized && !down.connected && down.withdrawal == Some(ticket));
            while high()?.region().session(1).is_some() {
                pulsebeam_runtime::task::yield_now().await;
            }
            ensure!(idle()?);
            ensure!(
                matches!(left.ownership_ready().await, Ok(true))
                    && matches!(right.ownership_ready().await, Ok(true))
            );
            if round == 0 {
                // Ownership still knows this publisher. It must not make a
                // disconnected declaration appear in the next local view.
                while discovered(&data.sender_a) {
                    pulsebeam_runtime::time::sleep(Duration::from_millis(10)).await;
                }
            }
            ensure!(operator.restore(ticket, 1232, 1231).await.is_err());
            operator.costs(1, &[(2, 13)]).await?;
            operator.restore(ticket, 1232, 1232).await?;
            ensure!(operator.restore(ticket, 1232, 1232).await.is_err());
            while low()?.demands().upstream(id).is_none() {
                pulsebeam_runtime::task::yield_now().await;
            }
            ensure!(low()?.region().session(2).is_some_and(|key| key != old));
            ensure!(low()?.region().local().cost == [13]);
            let up = operator.status(1, 2).await?;
            ensure!(up.authorized && up.connected && up.withdrawal.is_none());
            let probe = format!("replacement session, continuing output {round}").into_bytes();
            data.data_a.sender.send(probe.clone()).await?;
            received(&fanout, &data.sender_a, &data.data_b.publication, &probe).await?;
        }
        pulsebeam_runtime::try_join!(data.data_a.receiver.close(), fanout.close())?;
        while !idle()? || low()?.declarations().supply(reverse).is_some() {
            pulsebeam_runtime::task::yield_now().await;
        }
        ensure!(high()?.declarations().supply(id).is_some());
        while !discovered(&data.sender_a) {
            pulsebeam_runtime::time::sleep(Duration::from_millis(10)).await;
        }
        ensure!(idle()?);
        observer.close();
        while high()?.declarations().supply(id).is_some() {
            pulsebeam_runtime::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    };
    let nodes = async { pulsebeam_runtime::try_join!(node_a, node_b) };
    pulsebeam_runtime::pin!(nodes);
    let result = pulsebeam_runtime::select! {
        result = &mut nodes => bail!("nodes exited before exchange: {result:?}"),
        result = pulsebeam_runtime::time::timeout(CONNECT, scenario) => result.context("two-member SDK deadline"),
    };
    stop.cancel();
    pulsebeam_runtime::time::timeout(CLEANUP, nodes)
        .await
        .context("node drain deadline")??;
    close_agents(&[a, b, c]).await?;
    result?
}
