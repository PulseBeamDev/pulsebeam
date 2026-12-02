#[cfg(not(feature = "sim"))]
mod quiche_interop;

#[cfg(feature = "sim")]
mod quiche_sim;
#[cfg(feature = "sim")]
#[path = "../../../crates/pulsebeam-simulator/src/sim_clock.rs"]
mod sim_clock;

#[test]
fn webrtc_and_quiche_can_use_their_tls_libraries_in_one_process() {
    use pulsebeam_webrtc_sys::{Certificate, CertificateKeyParams};

    let _config = quiche::Config::new(quiche::PROTOCOL_VERSION).expect("quiche TLS context");
    let _certificate = Certificate::generate(CertificateKeyParams::default(), None)
        .expect("libwebrtc TLS certificate alongside quiche");
}
