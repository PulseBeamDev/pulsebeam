use pulsebeam_webrtc_sys::{
    IceGatheringState, PeerConnection, PeerConnectionEvent, SessionDescription,
};

/// Forward the gathered SDP rather than individual ICE candidates while preserving
/// unrelated events for the caller. The caller drives its selected native runtime.
pub fn gathered_local_description_with_progress(
    peer: &PeerConnection,
    events: &mut Vec<PeerConnectionEvent>,
    mut progress: impl FnMut(),
) -> SessionDescription {
    let mut complete = events.iter().any(|event| {
        matches!(
            event,
            PeerConnectionEvent::IceGatheringStateChanged(IceGatheringState::Complete)
        )
    });
    for _ in 0..10_000 {
        while let Some(event) = peer.try_next_event() {
            complete |= matches!(
                event,
                PeerConnectionEvent::IceGatheringStateChanged(IceGatheringState::Complete)
            );
            if !matches!(event, PeerConnectionEvent::IceCandidate(_)) {
                events.push(event);
            }
        }
        if complete {
            let descriptions = peer.descriptions().unwrap();
            let description = descriptions
                .pending_local
                .or(descriptions.current_local)
                .expect("gathering completed without a local description");
            assert!(
                description.sdp.contains("a=candidate:"),
                "gathered SDP must carry the candidates used for non-trickle signaling"
            );
            return description;
        }
        progress();
    }
    panic!(
        "ICE gathering did not complete under the virtual clock: events={events:#?}, descriptions={:?}",
        peer.descriptions()
    );
}
