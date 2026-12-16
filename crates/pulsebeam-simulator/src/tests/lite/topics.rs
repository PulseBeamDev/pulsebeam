use super::*;
use pulsebeam_agent_core::{DataEvent, PacketEvent, TopicSubscriber, ffi::PublicationExecution};

#[test]
fn mixed_topic_lifetimes() {
    crate::tests::lite_media::run_topics();
}

pub(in crate::tests) async fn exchange(
    address: SocketAddr,
    host: std::net::IpAddr,
    token: &str,
    native_token: &str,
) -> Result<()> {
    let mut intent = DesiredState {
        revision: 2,
        connected: true,
        ..Default::default()
    };
    let rtc = native(address, host, native_token)?;
    let alice = rtc.room("stage".into())?.participant("alice".into())?;
    let mut pairs = Vec::new();
    for (name, mode) in [
        ("ordered", DataDelivery::Reliable),
        ("lossy", DataDelivery::Unreliable),
        ("latest", DataDelivery::Latest),
    ] {
        intent.topics.publishers.push(TopicPublisher {
            topic: name.into(),
            mode,
        });
        intent.topics.subscribers.push(TopicSubscriber {
            room: "stage".into(),
            participant_id: "bob".into(),
            topic: name.into(),
            mode,
        });
        let receiver = alice.data(name.into())?.subscribe()?;
        let publisher = rtc.data(name.into())?.publish(Some(
            pulsebeam_agent_core::ffi::DataPublishOptions {
                delivery: Some(mode),
            },
        ))?;
        pairs.push((name, mode, receiver, publisher));
    }
    let mut client = join(address, token, intent.clone()).await?;
    rtc.join("stage".into())?;
    for (name, mode, receiver, publisher) in pairs {
        let source = LiteResource::DataPublication(name.into());
        let (scope, id, _) = installed(&mut client, &source).await?;
        let sink = LiteResource::DataSubscription(TrackSelector {
            room: "stage".into(),
            participant_id: "bob".into(),
            track_id: name.into(),
        });
        let (reverse, _, _) = installed(&mut client, &sink).await?;
        let updates = receiver.updates()?;
        timeout(Duration::from_secs(2), async {
            loop {
                let state = updates.next().await?.context("SCTP subscription closed")?;
                ensure!(
                    state.terminal_error.is_none() && state.execution_error.is_none(),
                    "{state:?}"
                );
                if state.execution == PublicationExecution::Installed {
                    ensure!(
                        state.source_track_id.as_deref() == Some(&id)
                            && state.delivery == Some(mode)
                    );
                    return anyhow::Ok(());
                }
            }
        })
        .await
        .context("SCTP subscription did not install")??;
        let mut sender = message::Sender::default();
        // The prompt reader proves each record reached Core while the second
        // reader is stalled. Only Latest may collapse these pending records.
        let slow = alice.data(name.into())?.subscribe()?;
        let packets = alice.data(name.into())?.subscribe_packets(None)?;
        ensure!(matches!(packets.next().await?, Some(PacketEvent::Ready {
            publication_id, ..
        }) if publication_id == id));
        let payload = |sequence| format!("Lite to SCTP: {name}/{sequence}").into_bytes();
        let check = |event: Option<DataEvent>, expected: u64| {
            ensure!(
                matches!(&event, Some(DataEvent::Message { participant_id, track_id, publication_id, sequence, data, delivery })
                if participant_id == "alice" && track_id == name && publication_id == &id
                    && *sequence == expected && data == &payload(expected) && *delivery == mode),
                "{name}/{expected}: {event:?}"
            );
            anyhow::Ok(())
        };
        for sequence in 0..3 {
            send_message(&mut client, scope, &mut sender, payload(sequence)).await?;
            pulsebeam_runtime::select! {
                result = receiver.next() => check(result?, sequence)?,
                result = drive(&mut client) => return result,
            }
        }
        let first = if mode == DataDelivery::Latest { 2 } else { 0 };
        for expected in first..3 {
            check(slow.next().await?, expected)?;
        }
        slow.close().await?;
        for sequence in 0..3 {
            let event = packets.next().await?;
            ensure!(
                matches!(&event, Some(PacketEvent::Primary { packet, .. })
                if packet.marker && packet.payload.ends_with(&payload(sequence))),
                "missing packet alongside {name}/{sequence}: {event:?}"
            );
        }
        packets.close().await?;

        // Cancel after the first fragment. Later RTP positions remain contiguous,
        // so only message framing can prove the loss of the short tail.
        start_fragmented(&mut client, scope, &mut sender, vec![0x73; 1100])?;
        sender.discard();
        send_message(&mut client, scope, &mut sender, vec![]).await?;
        let continuity = async {
            let event = receiver.next().await;
            match mode {
                DataDelivery::Reliable => ensure!(
                    matches!(&event, Err(pulsebeam_agent_native::ffi::NativeError::Operation { info }) if info.code == pulsebeam_agent_core::ffi::ErrorCode::ContinuityLost),
                    "{event:?}"
                ),
                DataDelivery::Unreliable | DataDelivery::Latest => {
                    let event = event?;
                    let next = if mode == DataDelivery::Unreliable {
                        ensure!(
                            matches!(&event, Some(DataEvent::Gap { from: 3, to: 4, publication_id, participant_id }) if publication_id == &id && participant_id == "alice"),
                            "{event:?}"
                        );
                        receiver.next().await?
                    } else {
                        event
                    };
                    ensure!(
                        matches!(&next, Some(DataEvent::Message { sequence: 4, data, publication_id, participant_id, track_id, delivery }) if data.is_empty() && publication_id == &id && participant_id == "alice" && track_id == name && *delivery == mode),
                        "{next:?}"
                    );
                }
            }
            anyhow::Ok(())
        };
        pulsebeam_runtime::select! {
            result = continuity => result?,
            result = drive(&mut client) => return result,
        }
        ensure!(slow.next().await?.is_none() && packets.next().await?.is_none());
        let mut payload = vec![0xf5; 1100];
        payload.extend_from_slice(name.as_bytes());
        publisher.send(payload.clone()).await?;
        let mut rx = client
            .bindings()?
            .live_target(&sink)
            .and_then(|(_, live)| {
                live.message_receiver(
                    jitter::Limits::for_rtp(Duration::from_millis(60), 64, 64, 80_000)?,
                    Duration::from_secs(1),
                )
            })
            .context("missing Lite topic receiver")?;
        loop {
            ensure!(client.bindings()?.authorizes(reverse));
            let elapsed = client.control_time(Instant::now());
            match rx
                .poll(elapsed)
                .map_err(|_| anyhow::anyhow!("receiver clock went backwards"))?
            {
                message::Step::Failed => anyhow::bail!("lost return message"),
                message::Step::Progress(assembly) => {
                    ensure!(assembly.gap.is_none());
                    if let Some(record) = assembly.record {
                        ensure!(record.sequence == 0 && record.bytes == payload);
                        break;
                    }
                    continue;
                }
                message::Step::Pending => (),
            }
            let event = match rx.deadline() {
                Some(at) => match timeout_at(client.clock_origin + at, next(&mut client)).await {
                    Ok(event) => event?,
                    Err(_) => continue,
                },
                None => next(&mut client).await?,
            };
            if let Some(primary) = client.bindings()?.primary(&event) {
                ensure!(primary.scope == reverse);
                let packet = primary.packet;
                rx.push_primary(
                    client.control_time(Instant::now()),
                    client.control_time(packet.arrival.into()),
                    packet.position,
                    packet.header,
                    &packet.payload,
                )
                .map_err(|e| anyhow::anyhow!("Lite topic fragment: {e:?}"))?;
            }
        }
        intent.topics.publishers.retain(|p| p.topic != name);
        replace(&mut client, &mut intent).await?;
        while client.bindings()?.authorizes(scope) {
            next(&mut client).await?;
        }
        ensure!(client.bindings()?.authorizes(reverse));
        if mode == DataDelivery::Latest {
            intent.topics.publishers.push(TopicPublisher {
                topic: name.into(),
                mode,
            });
            replace(&mut client, &mut intent).await?;
            let (fresh, publication, _) = installed(&mut client, &source).await?;
            ensure!(fresh != scope && publication != id);
            ensure!(
                client
                    .bindings_mut()?
                    .sender(scope)
                    .payload_budget(&[])
                    .is_none()
            );
            loop {
                let state = updates.next().await?.context("replacement subscription")?;
                ensure!(
                    state.terminal_error.is_none() && state.execution_error.is_none(),
                    "{state:?}"
                );
                if state.execution == PublicationExecution::Installed
                    && state.source_track_id.as_deref() == Some(&publication)
                {
                    break;
                }
            }
            send_message(
                &mut client,
                fresh,
                &mut message::Sender::default(),
                vec![0xfb],
            )
            .await?;
            let replaced = async {
                let transition = receiver.next().await?;
                ensure!(
                    matches!(&transition, Some(DataEvent::Discontinuity { previous_publication_id, publication_id, .. })
                    if previous_publication_id == &id && publication_id == &publication),
                    "{transition:?}"
                );
                let message = receiver.next().await?;
                ensure!(
                    matches!(&message, Some(DataEvent::Message { sequence: 0, publication_id, data, .. })
                    if publication_id == &publication && data == &[0xfb]),
                    "{message:?}"
                );
                anyhow::Ok(())
            };
            pulsebeam_runtime::select! {
                result = replaced => result?,
                result = drive(&mut client) => return result,
            }
        }
        println!("[simulation-premise] regional-path mixed-topic-{name}");
    }
    ensure!(pulsebeam::sim_metrics::routing_counter("direct_match_split_owners") > 0);
    rtc.close().await?;
    client.leave(&Placement).await
}
