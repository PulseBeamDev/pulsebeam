use super::*;
use crate::cluster::fabric::{
    edge::{Change, Grant},
    interest::Selector,
    provision::{Event, Id},
    routing::{Input, Output},
    session::fixture::loopback_pair,
};
use pulsebeam_agent_native::agent_core::message;
use pulsebeam_core::{
    auth::{
        DEVELOPMENT_API_KEY_ID, DEVELOPMENT_API_PUBLIC_KEY, DEVELOPMENT_PROJECT_ID,
        KeyRegistryEntry,
    },
    fabric::Profile,
    identity::ConnectionId,
};
use std::num::{NonZeroU64, NonZeroUsize};

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn node_registers_silent_sdk_publication_and_fences_it_on_shutdown() -> Result<()> {
    pulsebeam_runtime::task::LocalSet::new()
        .run_until(exercise())
        .await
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
    let http = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", http.local_addr()?);
    let builder = NodeBuilder::new()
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
    let sockets = bind_udp_sockets("[::]:0".parse()?, None, 1, builder.udp_mode).await?;
    let remote = Family::V4.address(sockets.first().context("UDP listener")?.local_addr().port());
    let stop = CancellationToken::new();
    let node = builder.run_bound(
        sockets,
        vec![remote],
        stop.clone(),
        crate::control::controller::OwnershipMode::Standalone,
        None,
        Some(&origin),
    );
    let agent = Agent::spawn(
        config(&endpoint, "member-publisher")?,
        Host::new(Box::new(reqwest::Client::new())).with_loopback_interfaces(),
    )
    .await?;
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
