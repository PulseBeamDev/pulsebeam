use super::*;
use crate::{
    cluster::fabric::{
        edge::{Change, Grant},
        interest::Selector,
        provision::{Event, Id},
        routing::{Input, Output},
        session::fixture::loopback_pair,
    },
    fabric::{Control, Import, Packet, subscriber::Subscriber},
};
use pulsebeam_core::fabric::{FabricPacket, Header, Profile};
use pulsebeam_runtime::{
    rt::ManagedService,
    sync::{CancellationToken, Notify},
    time::{Instant, timeout},
};
use std::{
    cell::Cell,
    num::{NonZeroU16, NonZeroU64},
    time::Duration,
};

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn committed_audio_reaches_two_subscribers_over_one_protected_hop() {
    let (mut lifecycle, registry) = setup(&[(1, 1, 0)]);
    let mut meta = track(TrackKind::Audio, 1, 1, "audio").meta().clone();
    meta.connection_id = registry.get_endpoint(endpoint(1, 1)).unwrap().connection_id;
    lifecycle
        .publish(Track::audio(meta.clone()), &registry)
        .unwrap();
    let emission = Emission::new(Profile::Opus, &[]).unwrap();
    let (_publisher_control, actor, _publisher_driver) = Control::fixture(meta.id);
    let audio = actor.publisher(emission, None).unwrap();
    lifecycle
        .set_local_rtp_source_ready(
            &meta,
            RtpSourceEncoding {
                primary: 1_u32.into(),
                rid: None,
                payload_type: 96_u8.into(),
            },
            audio.source(),
            &registry,
        )
        .unwrap();
    let track = lifecycle
        .network_source(meta.room, meta.id, &registry)
        .unwrap();
    let source = lifecycle.local_network_source(track).unwrap().clone();
    let namespace = meta.room.fabric_namespace();
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let [origin, leaf] = loopback_pair(
        dirs.each_ref().map(tempfile::TempDir::path),
        namespace.clone(),
    )
    .await
    .unwrap();
    let observer = NonZeroU64::MIN;
    let low = Id(NonZeroU64::MIN);
    let high = Id(NonZeroU64::new(2).unwrap());
    let id = meta.id.publication_id();
    let mut control = Control::new();
    let mut launched = control.capture_publication_actor();
    let imported = Import::new(&control, meta.id, emission, NonZeroU64::MIN, None).unwrap();
    let mut driver = launched.try_recv().unwrap();
    let connections = [ConnectionId::new(), ConnectionId::new()];
    let [(a, mut first), (b, mut second)] =
        connections.map(|connection| control.subscriber(connection, None).unwrap());
    let visible = Cell::new(false);
    let mask = Cell::new(0);
    let copies = Cell::new(0);
    let progress = Notify::new();
    let emit = |owner, event: Event<'_>| {
        match event {
            Event::Control(Output::Publisher(p, m)) => {
                assert_eq!((owner, p), (1, id));
                mask.set(m);
            }
            Event::Control(Output::Observed(_, items)) => copies.set(copies.get() + items.len()),
            Event::Control(Output::Local(change)) => match change {
                Change::Available(ticket) if ticket.handle == observer => {
                    let router = leaf.router(high).unwrap();
                    let published = router.edge().resolve(ticket).unwrap();
                    assert_eq!(published.id, id);
                    assert_eq!(published.key, "participant-1/audio/audio");
                    visible.set(true);
                }
                Change::Unavailable(ticket) if ticket.handle == observer => visible.set(false),
                Change::Install(d) => {
                    let cutoff = leaf.router(high).unwrap().edge().cutoff(d).unwrap();
                    let grant = Subscriber::for_output(TrackKind::Audio, cutoff);
                    let sink = if d.target.connection == connections[0] {
                        &a
                    } else {
                        &b
                    };
                    control
                        .try_install(imported.publisher().origin(), sink, grant)
                        .unwrap();
                }
                Change::Incomplete(_) => panic!("unexpected incomplete view"),
                _ => {}
            },
            other => panic!("unexpected member output: {other:?}"),
        }
        progress.notify_one();
    };
    let select = || {
        Selector::new(
            namespace.clone(),
            "participant-1/audio/audio".into(),
            Some(id),
        )
        .unwrap()
    };
    let send = |n: u32| {
        let image = FabricPacket::new(
            Header {
                position: n.into(),
                profile: Profile::Opus,
                marker: true,
                timestamp: n,
            },
            &[],
            b"voice".as_slice(),
        )
        .unwrap()
        .copy_payload();
        audio.publish_rtp(Packet::local(image, n.into(), Instant::now()).into(), 1);
    };
    let scenario = async {
        let _port = origin.publish(low, source, emit).unwrap();
        leaf.submit(
            2,
            Input::Acquire(observer, Grant::observe(select(), |_| true)),
            emit,
        )
        .unwrap();
        while !visible.get() {
            progress.notified().await;
        }
        assert_eq!(mask.get(), 0);
        assert!(leaf.router(high).unwrap().demands().upstream(id).is_none());
        send(1);
        let handles = [NonZeroU64::new(2).unwrap(), NonZeroU64::new(3).unwrap()];
        for (handle, connection) in handles.into_iter().zip(connections) {
            leaf.submit(
                2,
                Input::Acquire(
                    handle,
                    Grant::subscribe(select(), connection.into(), 1, |_| true),
                ),
                emit,
            )
            .unwrap();
        }
        while mask.get() != 1 {
            progress.notified().await;
        }
        let initial = leaf.router(high).unwrap().region().session(1).unwrap();
        send(2);
        driver.wait_import().await;
        let mut service = ManagedService::without_socket(driver);
        crate::fabric::turn(&mut service);
        let receive = |inbox: &mut crate::fabric::Subscriber, n: u64| {
            let delivery = inbox.try_receive().unwrap();
            assert!(delivery.authority.is_live());
            assert_eq!(delivery.packet.position, n);
            assert_eq!(delivery.packet.image.payload(), b"voice");
            assert!(delivery.packet.image.wan_received_bytes().is_some());
            assert!(inbox.try_receive().is_none());
            delivery.authority
        };
        let held = receive(&mut first, 2);
        receive(&mut second, 2);
        while copies.get() == 0 {
            progress.notified().await;
        }
        assert_eq!(copies.get(), 1);
        let ticket = leaf.disable(2, 1, emit).unwrap();
        assert!(!held.is_live() && !visible.get());
        while mask.get() != 0 {
            progress.notified().await;
        }
        let dial = origin.disable(1, 2, emit).unwrap();
        leaf.restore(ticket, 1232, 1232, emit).unwrap();
        origin.restore(dial, 1232, 1232, emit).unwrap();
        while mask.get() != 1 {
            progress.notified().await;
        }
        assert_ne!(
            leaf.router(high).unwrap().region().session(1).unwrap(),
            initial
        );
        send(2);
        send(3);
        pulsebeam_runtime::select! {
            result=&mut service=>panic!("subscriber worker stopped: {result:?}"),
            ready=first.readable()=>assert!(ready),
        }
        let one = receive(&mut first, 3);
        let two = receive(&mut second, 3);
        leaf.submit(2, Input::Release(handles[0]), emit).unwrap();
        assert!(!one.is_live() && two.is_live());
        leaf.submit(2, Input::Release(handles[1]), emit).unwrap();
        while mask.get() != 0 {
            progress.notified().await;
        }
        assert!(!two.is_live() && visible.get());
        assert!(leaf.router(high).unwrap().demands().upstream(id).is_none());
        leaf.submit(2, Input::Release(observer), emit).unwrap();
        while leaf
            .router(high)
            .unwrap()
            .declarations()
            .supply(id)
            .is_some()
        {
            progress.notified().await;
        }
    };
    let stop = CancellationToken::new();
    // Reconnect must queue Links and replay the retained Interest together.
    let limit = NonZeroU16::new(8).unwrap();
    timeout(Duration::from_secs(8), async {
        pulsebeam_runtime::select! {
            result=origin.run(limit,stop.clone(),emit)=>panic!("origin stopped: {result:?}"),
            result=leaf.run(limit,stop.clone(),emit)=>panic!("leaf stopped: {result:?}"),
            ()=scenario=>{}
        }
    })
    .await
    .unwrap();
}
