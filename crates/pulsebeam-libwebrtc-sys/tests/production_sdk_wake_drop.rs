#[path = "support/retirement.rs"]
mod retirement;
use native_test_support::{CallbackFlag, CallbackState, Shared};
use pulsebeam_webrtc_sys::*;
use std::{
    sync::{Weak, atomic::Ordering},
    task::{Context, Wake, Waker},
    time::{Duration, Instant},
};
struct Marker(Shared<CallbackFlag>);
impl Drop for Marker {
    fn drop(&mut self) {
        self.0.set(true, Ordering::SeqCst);
    }
}
struct Capture(Shared<Marker>);
impl Capture {
    fn tracked() -> (Self, Shared<CallbackFlag>, Weak<Marker>) {
        let released = Shared::<CallbackFlag>::default();
        let marker = Shared::new(Marker(released.clone()));
        #[allow(
            clippy::disallowed_types,
            reason = "observe the retained fixture identity without keeping the SDK environment alive"
        )]
        let weak = std::sync::Arc::downgrade(&marker.clone().into_arc());
        (Self(marker), released, weak)
    }
}
impl RtcEventLogger for Marker {
    fn log(&self, _: RtcEvent) {}
}
impl RtcEventLogFactory for Capture {
    fn create(&self, _: EventLogEnvironment) -> Box<dyn RtcEventLogger> {
        Box::new(self.0.clone().into_arc())
    }
}
struct DropOwner {
    owner: Shared<CallbackState<Option<Session>>>,
    fence: Shared<retirement::Fence>,
}
impl Wake for DropOwner {
    #[allow(clippy::disallowed_types, reason = "Wake requires an Arc receiver")]
    fn wake(self: std::sync::Arc<Self>) {
        if let Some(owner) = self.owner.update(Option::take) {
            drop(owner);
            self.fence.hold_callback();
        }
    }
}

// SDK roles cannot be synchronously retired by their own callback. Exercise
// an actual native signaling fence, not a caller-thread notification.
#[test]
fn final_session_owner_can_drop_from_the_actual_sdk_readiness_callback() {
    let (capture, released, weak) = Capture::tracked();
    let mut session = Session::builder(Default::default())
        .pcm_audio()
        .event_log_factory(capture)
        .build()
        .unwrap();
    let peer = session.create_peer(Default::default()).unwrap();
    // Leave live media on the graph transferred by the SDK callback.
    let pcm = session.create_pcm_source().unwrap();
    session
        .publish_pcm(
            peer,
            pcm,
            "retiring-audio",
            RtpTransceiverDirection::SendOnly,
        )
        .unwrap();
    let raw = session.create_raw_video_source().unwrap();
    session
        .publish_video(
            peer,
            raw,
            "retiring-video",
            RtpTransceiverDirection::SendOnly,
            &[],
        )
        .unwrap();
    // Drain setup before arming the final-owner waker for the SDK stats callback.
    let warmup = session.request_stats(peer).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if matches!(session.try_peer_event(peer).unwrap(),Some(SessionEvent::Stats(value)) if value.operation_id == warmup)
        {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    while session.try_peer_event(peer).unwrap().is_some() {}
    let owner = Shared::new(CallbackState::default());
    owner.update(|slot| *slot = Some(session));
    let fence = Shared::new(retirement::Fence::new());
    let waker = Waker::from(
        Shared::new(DropOwner {
            owner: owner.clone(),
            fence: fence.clone(),
        })
        .into_arc(),
    );
    owner.update(|slot| {
        let session = slot.as_mut().unwrap();
        while session
            .poll_ready(&mut Context::from_waker(&waker))
            .is_ready()
        {}
        session.request_stats(peer).unwrap();
    });
    fence.verify();
    assert!(released.get(Ordering::SeqCst));
    assert!(owner.read(Option::is_none));
    assert!(weak.upgrade().is_none());
}
