use native_test_support::pause_for_native_callback;
use pulsebeam_webrtc_sys::{
    ManualClock, PeerConnection, PeerConnectionEvent, SessionDescription, SimulatedNetwork,
};
use std::time::Duration;

#[path = "gathered_sdp.rs"]
mod gathered_sdp;
use gathered_sdp::gathered_local_description_with_progress;

/// Wait for native ICE gathering, then send the *gathered* SDP rather than
/// forwarding per-candidate events. Preserve unrelated events for the caller.
pub fn gathered_local_description(
    peer: &PeerConnection,
    clock: &ManualClock,
    network: &SimulatedNetwork,
    events: &mut Vec<PeerConnectionEvent>,
) -> SessionDescription {
    gathered_local_description_with_progress(peer, events, || {
        while let Some(packet) = network.next_packet() {
            network.deliver(packet.id).unwrap();
        }
        clock.advance(Duration::from_millis(1)).unwrap();
        pause_for_native_callback();
    })
}
