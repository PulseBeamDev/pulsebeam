use std::{collections::BTreeMap, num::NonZeroUsize};

use pulsebeam_link::StreamControl;
use pulsebeam_runtime::time::timeout;

use super::*;

fn lane() -> (PeerControl, StreamControl) {
    StreamControl::new_authenticated(NonZeroUsize::new(32 * 1024).unwrap())
}

async fn take(stream: &mut StreamControl) -> Option<(Box<[u8]>, LinkTime)> {
    timeout(Duration::ZERO, stream.directions().0.recv())
        .await
        .ok()
        .flatten()
}

fn revision(frame: &[u8]) -> u64 {
    let reports: serde_json::Value = serde_json::from_slice(&frame[2..]).unwrap();
    let [report] = reports.as_array().unwrap().as_slice() else {
        panic!("expected exactly one report: {reports}");
    };
    report["revision"].as_u64().unwrap()
}

fn row(fixture: u8, label: &str, value: u64) {
    println!("MESH_ADAPTER [{fixture},\"{label}\",{value}]");
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn regional_mesh_adapter_edges() {
    let now = Instant::now();
    let deadline = LinkTime::from_nanos(900);
    let roles = (Role::Router, Role::Router);
    let [a, b, c] = [1, 2, 3].map(|id| mesh::Member {
        node: NodeId::from_bytes([id, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 0]),
        generation: NonZeroU64::MIN,
    });
    let network = pulsebeam_link::LinkControl::<()>::new(|| LinkTime::from_nanos(0))
        .unwrap()
        .reserve_network_id()
        .unwrap();
    let (old, mut retired) = lane();
    let mut assoc = Association::new(network, old, None, now, now);
    let mut local = mesh::Exchange::new(a, roles.0, now);
    let links = BTreeMap::from([(b, NonZeroU16::MIN)]);
    local.reconcile(links.clone(), now);

    let mut remote = mesh::Exchange::new(b, roles.1, now);
    let mut to_local = mesh::Outbound::new(a, roles.0);
    remote.reconcile(BTreeMap::from([(a, NonZeroU16::MIN)]), now);
    let (remote_lane, mut remote_stream) = lane();
    remote.flush(&mut to_local, now, |frame| {
        remote_lane.try_send(frame, deadline).is_ok()
    });
    let delayed = take(&mut remote_stream).await.unwrap().0;

    // The WAN-only association neither consumes mesh frames nor sends any.
    assert!(!assoc.receive_mesh(Some(&mut local), &delayed, now));
    assoc.flush_mesh(Some(&local), deadline, now);
    assert!(take(&mut retired).await.is_none());
    assoc.mesh_outbound = Some(mesh::Outbound::new(b, roles.1));

    assoc.flush_mesh(Some(&local), deadline, now);
    let (first, sent_deadline) = take(&mut retired).await.unwrap();
    assert_eq!(sent_deadline, deadline);
    row(0, "Flush", revision(&first));
    assoc.flush_mesh(Some(&local), deadline, now);
    assert!(take(&mut retired).await.is_none());
    row(1, "Stutter", 0);

    // Force backpressure with unrelated frames, without assuming a queue size.
    let sentinel = [0];
    let mut filled = 0;
    loop {
        match assoc.lane.try_send(Box::from(sentinel), deadline) {
            Ok(()) => filled += 1,
            Err(pulsebeam_link::SendErrorKind::Full) => break,
            Err(error) => panic!("unexpected queue outcome: {error:?}"),
        }
    }
    assert!(filled > 0);
    let renewal = now + Duration::from_secs(2);
    local.reconcile(links, renewal);
    assoc.flush_mesh(Some(&local), deadline, renewal);
    for _ in 0..filled {
        let (queued, sent_deadline) = take(&mut retired).await.unwrap();
        assert_eq!(&*queued, &sentinel);
        assert_eq!(sent_deadline, deadline);
    }
    assert!(take(&mut retired).await.is_none());
    row(2, "Stutter", 0);
    assoc.flush_mesh(Some(&local), deadline, renewal);
    let (retried, sent_deadline) = take(&mut retired).await.unwrap();
    assert_eq!(sent_deadline, deadline);
    row(3, "Flush", revision(&retried));

    retired.directions().1.send(delayed.clone()).await.unwrap();
    let (replacement, mut active) = lane();
    let stream = NonZeroU64::new(2).unwrap();
    assoc.reconnect_regional(replacement, roles, b, stream, renewal);
    assert_eq!(assoc.stream, stream);
    assert!(assoc.lane.try_recv().is_none());
    assoc.flush_mesh(Some(&local), deadline, renewal);
    let (replayed, sent_deadline) = take(&mut active).await.unwrap();
    assert_eq!(sent_deadline, deadline);
    assert_eq!(replayed, retried);
    row(4, "OpenLane", revision(&replayed));

    remote.reconcile(BTreeMap::from([(a, NonZeroU16::MIN)]), renewal);
    remote.flush(&mut to_local, renewal, |frame| {
        remote_lane.try_send(frame, deadline).is_ok()
    });
    let fresh = take(&mut remote_stream).await.unwrap().0;
    active.directions().1.send(fresh).await.unwrap();
    let received = assoc.lane.try_recv().unwrap();
    assert!(assoc.receive_mesh(Some(&mut local), &received, renewal));

    // A late completion is refused by the retired mailbox, not by presenting
    // it as a report authenticated on the new stream.
    assert_eq!(
        retired.directions().1.send(delayed).await,
        Err(pulsebeam_link::SendErrorKind::Closed)
    );
    assert!(assoc.lane.try_recv().is_none());
    let (observer, mut observer_stream) = lane();
    local.flush(
        &mut mesh::Outbound::new(c, Role::Router),
        renewal,
        |frame| observer.try_send(frame, deadline).is_ok(),
    );
    let observed = take(&mut observer_stream).await.unwrap().0;
    let reports: serde_json::Value = serde_json::from_slice(&observed[2..]).unwrap();
    let [_, enrolled] = reports.as_array().unwrap().as_slice() else {
        panic!("expected local and enrolled reports: {reports}");
    };
    row(5, "RefuseRetired", enrolled["revision"].as_u64().unwrap());
}
