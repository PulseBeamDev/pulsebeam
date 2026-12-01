use agent_core::SlotBinding;
use web_sys::{MediaStreamTrack, RtcPeerConnectionState, RtcRtpReceiver};

use super::{RuntimeInner, input_is_live, same_js_object};

#[derive(PartialEq)]
pub(super) struct LiveReceiver {
    pub(super) track: MediaStreamTrack,
    receiver: RtcRtpReceiver,
}

impl RuntimeInner {
    pub(super) fn live_receiver(
        &self,
        generation: u64,
        binding: &SlotBinding,
    ) -> Option<LiveReceiver> {
        let (connection, track, transceivers) = {
            let peers = self.peers.borrow();
            let peer = peers.get(&generation)?;
            if peer.receiver_mids.get(&binding.media_index)? != &binding.mid {
                return None;
            }
            let track = Clone::clone(&peer.remote_tracks.get(&binding.mid)?.track);
            let transceivers: Vec<_> = peer
                .transceivers
                .iter()
                .filter(|(slot, _)| slot == &binding.slot)
                .map(|(_, transceiver)| transceiver.clone())
                .collect();
            (peer.connection.clone(), track, transceivers)
        };
        if matches!(
            connection.connection_state(),
            RtcPeerConnectionState::Closed | RtcPeerConnectionState::Failed
        ) || !input_is_live(&track)
        {
            return None;
        }
        let transceiver = transceivers
            .into_iter()
            .find(|transceiver| transceiver.mid().as_deref() == Some(binding.mid.as_str()))?;
        let receiver = transceiver.receiver();
        if !same_js_object(&receiver.track(), &track) {
            return None;
        }
        let peers = self.peers.borrow();
        let peer = peers.get(&generation)?;
        if peer.receiver_mids.get(&binding.media_index)? != &binding.mid
            || !same_js_object(&connection, &peer.connection)
            || !same_js_object(&track, &peer.remote_tracks.get(&binding.mid)?.track)
            || !peer.transceivers.iter().any(|(slot, current)| {
                slot == &binding.slot && same_js_object(current, &transceiver)
            })
        {
            return None;
        }
        Some(LiveReceiver { track, receiver })
    }

    #[cfg(feature = "uniffi")]
    pub(super) fn reconcile_receiver_preferences(&self) {
        let Ok(actor) = self.intent_actor() else {
            return;
        };
        let intents = self
            .receiver_intents
            .borrow()
            .iter()
            .filter_map(|(&owner, &ms)| {
                let target = actor.exact_subscription_receiver(owner)?;
                Some((target.generation.get(), target.binding, ms))
            })
            .collect::<Vec<_>>();
        let mut preferences = self.receiver_preferences.take();
        preferences.reconcile(
            intents,
            |generation, binding| self.live_receiver(generation, binding),
            LiveReceiver::set_target,
        );
        if !self.is_closed() {
            self.receiver_preferences.replace(preferences);
        }
    }
}

#[cfg(feature = "uniffi")]
impl LiveReceiver {
    fn set_target(&self, milliseconds: Option<f64>) -> bool {
        use js_sys::Reflect;
        use wasm_bindgen::JsValue;

        let key = JsValue::from_str("jitterBufferTarget");
        let receiver = self.receiver.as_ref();
        if Reflect::has(receiver, &key) != Ok(true) {
            return false;
        }
        let value = milliseconds.map_or(JsValue::NULL, JsValue::from_f64);
        Reflect::set(receiver, &key, &value) == Ok(true)
    }
}
