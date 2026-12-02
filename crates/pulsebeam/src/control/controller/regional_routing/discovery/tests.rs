use std::num::{NonZeroU64, NonZeroUsize};

use pulsebeam_link::StreamControl;
use pulsebeam_runtime::time::sleep;

use crate::{
    clock::reference::{ClockService, Source},
    cluster::{REGIONAL_FRAME_BYTES, admission::fixture, boot_announcement::VALID_FOR_MS},
    id::ShardId,
    shard::recorder::ShardRecorder,
};

use super::{super::Border, *};

const EPOCH: [u8; 16] = [11; 16];
const UNIX_NS: i64 = 1_700_000_000_000_000_000;

struct Node {
    discovery: Discovery,
    clocks: pulsebeam_queue::Sender<Snapshot>,
    journal: fixture::Journal,
    tree: RegionTree,
    borders: BTreeMap<Member, Border>,
    epoch: Instant,
}

impl Node {
    fn new(
        tree: &RegionTree,
        journal: fixture::Journal,
        port: DiscoveryPort,
        local: Member,
        key: ApiSigningKey,
        direct: &[NodeId],
        clock: Snapshot,
    ) -> anyhow::Result<Self> {
        let (clock_updates, clocks) = pulsebeam_queue::bounded(NonZeroUsize::MIN);
        let mut tree = tree.clone();
        tree.begin_boot_admission(local)?;
        Ok(Self {
            discovery: Discovery::new(
                local,
                Scope {
                    epoch: EPOCH,
                    roster: *tree.fingerprint(),
                },
                key,
                direct.iter().copied().collect(),
                clock,
                clocks,
                port,
            ),
            clocks: clock_updates,
            journal,
            tree,
            borders: BTreeMap::new(),
            epoch: Instant::now(),
        })
    }

    fn replace_lane(&mut self, peer: Member) -> StreamControl {
        self.borders.retain(|member, _| member.node != peer.node);
        assert!(self.tree.admit_boot(peer));
        let (control, stream) = StreamControl::new_authenticated(
            const { NonZeroUsize::new(REGIONAL_FRAME_BYTES).unwrap() },
        );
        let mut border = Border::default();
        border.install_lane(control);
        self.borders.insert(peer, border);
        stream
    }

    fn drive(&mut self) -> anyhow::Result<()> {
        let now = Instant::now();
        let mut inbox = VecDeque::new();
        for (&member, border) in &mut self.borders {
            if let Some((stream, lane)) = &mut border.lane {
                while let Some(bytes) = lane.try_recv() {
                    inbox.push_back((
                        Link {
                            member,
                            stream: *stream,
                        },
                        bytes,
                    ));
                }
            }
        }
        let links = Connected {
            epoch: self.epoch,
            now,
            mesh: None,
            peers: &[],
            borders: &self.borders,
        };
        for change in self.discovery.drive(&self.tree, &links, &mut inbox, now) {
            match change {
                Change::Admit(member) => assert!(self.tree.admit_boot(member)),
                Change::Withdraw(member) => self.tree.withdraw_boot(member),
            }
        }
        self.journal.drive()
    }

    fn check_report(&mut self, qualified: bool, routed: bool) -> anyhow::Result<()> {
        let recorder = ShardRecorder::new();
        metrics::with_local_recorder(&recorder, || self.drive())?;
        let report = recorder.snapshot(ShardId::new(0));
        let schema = report
            .schema
            .ok_or_else(|| anyhow::anyhow!("missing discovery metric schema"))?;
        let gauge = |name, labels: &[(&str, &str)]| {
            schema
                .gauges
                .iter()
                .zip(&report.gauges)
                .find_map(|(series, value)| {
                    (series.name == name
                        && series
                            .labels
                            .iter()
                            .map(|(k, v)| (k.as_str(), v.as_str()))
                            .eq(labels.iter().copied()))
                    .then_some(*value)
                })
        };
        assert_eq!(
            gauge("regional_boot_discovery_clock_qualified", &[]),
            Some(f64::from(u8::from(qualified)))
        );
        for (kind, available) in [("direct", true), ("routed", routed)] {
            for (state, expect) in [("available", available), ("unavailable", !available)] {
                let labels = [("kind", kind), ("state", state)];
                assert_eq!(
                    gauge("regional_control_boot_slots", &labels),
                    Some(f64::from(u8::from(expect))),
                    "{labels:?}"
                );
            }
        }
        Ok(())
    }
}

async fn snapshot<const UNIX_NANOS: i64>() -> anyhow::Result<Snapshot> {
    Ok(ClockService::start(Source::Virtual {
        unix_nanos: || UNIX_NANOS,
    })
    .await?
    .snapshot())
}

async fn send_announcements(lane: &mut StreamControl, frames: &[[u8; FRAME_BYTES]]) {
    let mut batch = TAG.to_vec();
    for frame in frames {
        batch.extend_from_slice(frame);
    }
    assert!(
        lane.directions()
            .1
            .send(batch.into_boxed_slice())
            .await
            .is_ok()
    );
}

async fn cross(from: &mut StreamControl, to: &mut StreamControl) {
    while let Some(Some((frame, _))) =
        futures_lite::future::poll_once(from.directions().0.recv()).await
    {
        assert!(to.directions().1.send(frame).await.is_ok());
    }
}

async fn step(
    nodes: [&mut Node; 3],
    lines: [&mut (StreamControl, StreamControl); 2],
) -> anyhow::Result<()> {
    for node in nodes {
        node.drive()?;
    }
    for (a, b) in lines {
        cross(a, b).await;
        cross(b, a).await;
    }
    sleep(Duration::from_millis(30)).await;
    Ok(())
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn learns_a_non_neighbor_through_borders_and_fences_its_prior_boot() -> anyhow::Result<()> {
    let clock = snapshot::<UNIX_NS>().await?;
    let states = [
        fixture::State::new()?,
        fixture::State::new()?,
        fixture::State::new()?,
    ];
    let [west, hub, east] = states.each_ref().map(fixture::State::node);
    let keys = [12, 13, 14].map(|seed| ApiSigningKey::from_seed([seed; 32]));
    let member = |node| Member {
        node,
        generation: NonZeroU64::MIN,
    };
    let entry = |node, key: &ApiSigningKey, catalog: bool| {
        serde_json::json!({
            "node": node, "generation": 1, "role": "gateway", "boot_key": key.public_key(), "catalog": catalog,
        })
    };
    let policy: RegionTree = serde_json::from_value(serde_json::json!({
        "regions": [
            {"name":"hub", "members":[entry(hub, &keys[1], false)]},
            {"name":"west", "parent":"hub", "members":[entry(west, &keys[0], false)]},
            {"name":"east", "parent":"hub", "members":[entry(east, &keys[2], true)]}
        ],
        "borders": [{"child":west, "parent":hub}, {"child":east, "parent":hub}]
    }))
    .unwrap();
    let build = |index: usize, local, direct: &[NodeId], discovered: &[NodeId]| {
        let (journal, port) = states[index].discovery(EPOCH, direct, discovered)?;
        Node::new(
            &policy,
            journal,
            port,
            member(local),
            keys[index].clone(),
            direct,
            clock.clone(),
        )
    };
    let mut a = build(0, west, &[hub], &[east])?;
    let mut b = build(1, hub, &[west, east], &[])?;
    let mut c = build(2, east, &[hub], &[west])?;
    let mut ab = (a.replace_lane(member(hub)), b.replace_lane(member(west)));
    let mut bc = (b.replace_lane(member(east)), c.replace_lane(member(hub)));
    assert_eq!(a.tree.catalog_members().count(), 0);
    assert_eq!(
        a.tree.catalog_coverage_members().collect::<Vec<_>>(),
        [member(east)]
    );
    for _ in 0..10 {
        step([&mut a, &mut b, &mut c], [&mut ab, &mut bc]).await?;
    }
    assert_eq!(a.tree.catalog_members().collect::<Vec<_>>(), [member(east)]);
    assert!(
        a.tree.media_key(member(east)).is_none(),
        "discovery alone grants no media key"
    );
    assert_eq!(
        a.borders.len(),
        1,
        "discovery never installs a WAN association"
    );
    let delayed = c.discovery.records[&east].frame;
    // Reconnect the same physical slot with a higher, independently signed boot.
    let reboot = Member {
        generation: NonZeroU64::new(2).unwrap(),
        ..member(east)
    };
    let Discovery { port, .. } = c.discovery;
    c = Node::new(
        &policy,
        c.journal,
        port,
        reboot,
        keys[2].clone(),
        &[hub],
        clock.clone(),
    )?;
    bc = (b.replace_lane(reboot), c.replace_lane(member(hub)));
    for _ in 0..10 {
        step([&mut a, &mut b, &mut c], [&mut ab, &mut bc]).await?;
    }
    assert_eq!(a.tree.catalog_members().collect::<Vec<_>>(), [reboot]);
    assert_eq!(a.tree.region(member(east)), None);
    assert_eq!(a.tree.region(member(hub)), Some("hub"));

    let newer = a.discovery.current[&east];
    // Snapshot freshness, not the signed announcement lifetime, runs out first.
    sleep(Duration::from_secs(4)).await;
    let now = Instant::now();
    assert!(now < newer.deadline);
    assert!(
        clock
            .at(now)
            .is_none_or(|estimate| estimate.uncertainty_ns.is_none())
    );
    a.check_report(false, false)?;
    assert_eq!(a.tree.catalog_members().count(), 0);
    assert_eq!(a.tree.catalog_coverage_members().count(), 1);
    assert_eq!(a.tree.region(member(hub)), Some("hub"));

    // A fresh clock alone does not reinstate a withdrawn observation.
    sleep(REPORT).await;
    let recovered = snapshot::<{ UNIX_NS + 6_000_000_000 }>().await?;
    assert!(a.clocks.try_send(recovered).is_ok());
    a.check_report(true, false)?;
    assert_eq!(a.tree.current_member(east), None);
    let wall = a.discovery.time_floor_ms;
    assert!(wall < newer.expires_ms);
    let scope = a.discovery.scope;
    let previous = Announcement::decode(&delayed)
        .unwrap()
        .verify(scope, keys[2].public_key(), wall)
        .expect("the delayed lower generation is still correctly signed and fresh");
    let wrong_epoch = Announcement::encode(
        Scope {
            epoch: [12; 16],
            ..scope
        },
        reboot,
        wall,
        &keys[2],
    );
    let wrong_roster = Announcement::encode(
        Scope {
            roster: [0; 32],
            ..scope
        },
        reboot,
        wall,
        &keys[2],
    );
    let direct = Announcement::encode(scope, member(hub), wall, &keys[1]);
    send_announcements(&mut ab.0, &[delayed, wrong_epoch, wrong_roster, direct]).await;
    a.drive()?;
    a.drive()?;
    assert_eq!(a.tree.current_member(east), None);
    assert!(!a.discovery.current.contains_key(&hub));
    assert_eq!(a.discovery.records[&east].expires_ms, newer.expires_ms);

    // Independently exercise the same journal's floor without the volatile
    // stamp filter. A clock outage must not reset the durable generation.
    assert!(a.discovery.port.candidates.try_send(previous).is_ok());
    a.journal.drive()?;
    assert!(a.discovery.port.admitted.try_recv().is_err());

    let fresh = Announcement::encode(scope, reboot, wall, &keys[2]);
    send_announcements(&mut ab.0, &[fresh]).await;
    a.drive()?;
    sleep(REPORT).await;
    a.check_report(true, true)?;
    assert_eq!(a.tree.catalog_members().collect::<Vec<_>>(), [reboot]);

    // A newer qualified snapshot does not extend the signed lifetime either.
    sleep(Duration::from_millis(VALID_FOR_MS)).await;
    let expired = snapshot::<{ UNIX_NS + 19_000_000_000 }>().await?;
    assert!(a.clocks.try_send(expired).is_ok());
    a.check_report(true, false)?;
    assert_eq!(a.tree.current_member(east), None);
    assert_eq!(a.tree.region(member(hub)), Some("hub"));
    Ok(())
}
