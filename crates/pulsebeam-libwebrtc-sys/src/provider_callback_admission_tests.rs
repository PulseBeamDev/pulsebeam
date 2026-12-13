//! Dispatcher admission checks only. These invoke real standalone native
//! adapters, not an installed media consumer or an SDK codec-queue origin.
use crate::*;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Probe(Arc<Mutex<Vec<(&'static str, bool)>>>);
impl Probe {
    fn record(&self, label: &'static str) {
        self.0
            .lock()
            .unwrap()
            .push((label, crate::provider_panic::callback_active()));
    }
}
struct Decoded(Probe);
impl DecodedImageCallbackProvider for Decoded {
    fn decoded(&self, _: &mut RawVideoFrame) -> i32 {
        self.0.record("decoded");
        0
    }
}
impl Drop for Decoded {
    fn drop(&mut self) {
        self.0.record("decoded-drop");
    }
}
#[test]
fn standalone_decoder_scopes_callbacks_and_provider_destruction() {
    let probe = Probe::default();
    let decoded = DecodedImageCallbackSink::new(Decoded(probe.clone()));
    let mut pixels = WritableI420Buffer::new(2, 2).unwrap();
    pixels.set_black();
    let mut frame = RawVideoFrame::from_buffer(&pixels.freeze().unwrap());
    assert_eq!(decoded.decoded(&mut frame), 0);
    assert_eq!(decoded.decoded_with_time(&mut frame, 0), 0);
    decoded.decoded_with_metadata(&mut frame, None, None);
    assert_eq!(decoded.failure_observer().callback_panics(), 0);
    drop(decoded);

    let seen = probe.0.lock().unwrap();
    let labels: Vec<_> = seen.iter().map(|(label, _)| *label).collect();
    assert_eq!(labels, ["decoded", "decoded", "decoded", "decoded-drop",]);
    assert!(seen.iter().all(|(_, active)| *active));
    assert!(!crate::provider_panic::callback_active());
}

// Metadata-only probe. No codec output, parsing or concealment is exercised or
