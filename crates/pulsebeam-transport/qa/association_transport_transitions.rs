//! Finite transport contract at the typed `Association::Output` boundary.
//! Path admission and authentic engine output are premises. The engine emits
//! Connected, then the SRTP exporter, then zero or more application outputs;
//! close or failure may cut any prefix. No records are injected into an engine.

use super::tests::{address, certificate, config};
use super::*;
use pulsebeam_dtls::{KeyingMaterial, Output, SrtpProfile};

const DATA: &[u8] = b"authenticated application output";

#[derive(Clone, Copy, Debug)]
enum Start {
    Nominated,
    AdmittedDtls,
}

#[derive(Clone, Copy, Debug)]
enum End {
    Live,
    PeerClose,
    LocalClose,
    Abort,
    Failure,
}

#[derive(Debug, PartialEq, Eq)]
enum Signal {
    Connected,
    Data,
    Closed,
    Failed,
}

fn signals(transport: &mut Transport) -> Vec<Signal> {
    std::iter::from_fn(|| transport.poll_event())
        .filter_map(|event| match event {
            TransportEvent::StateChanged(TransportState::Connected) => Some(Signal::Connected),
            TransportEvent::StateChanged(TransportState::Failed) => Some(Signal::Failed),
            TransportEvent::Closed => Some(Signal::Closed),
            TransportEvent::Data(bytes) => {
                assert_eq!(bytes, DATA);
                Some(Signal::Data)
            }
            _ => None,
        })
        .collect()
}

fn exporter() -> Output<'static> {
    Output::KeyingMaterial(
        KeyingMaterial::new(&[1; 56]), // Two 16-byte keys and two 12-byte salts.
        SrtpProfile::AEAD_AES_128_GCM,
    )
}

fn drive_output(transport: &mut Transport, output: Output<'_>, ends_poll: bool) {
    assert_eq!(
        transport
            .dtls
            .as_mut()
            .expect("associated")
            .apply_output(output)
            .expect("typed engine output")
            .is_break(),
        ends_poll
    );
}

struct Fixture {
    transport: Transport,
    path: SelectedPath,
    now: Instant,
}

impl Fixture {
    fn new(config: TransportConfig, now: Instant) -> Self {
        let mut transport = Transport::new(config, now).expect("configured peer");
        assert_eq!(transport.state(), TransportState::Checking);
        assert!(transport.dtls.is_none());
        assert!(transport.srtp.is_none());
        assert!(!transport.can_send_user_data());
        assert!(signals(&mut transport).is_empty());
        let path = transport
            .path_for_tuple(is::Protocol::Udp, address(42000), address(42001))
            .expect("configured tuple");
        Self {
            transport,
            path,
            now,
        }
    }

    fn start(&mut self, start: Start) -> Result<(), TransportError> {
        let provider = str0m::crypto::from_feature_flags();
        match start {
            Start::Nominated => {
                self.transport
                    .nominate_dtls_path(self.now, self.path.clone(), &provider)
            }
            Start::AdmittedDtls => {
                self.transport
                    .associate_admitted_dtls(self.now, self.path.clone(), &provider)
            }
        }
    }

    fn drain(&mut self) {
        self.transport
            .drain_dtls(DatagramKind::Dtls)
            .expect("drain typed engine output");
    }

    fn finish_poll(&mut self, consumed: usize, seen: &mut Vec<Signal>) {
        let at = self
            .now
            .checked_add(std::time::Duration::from_secs(1))
            .expect("fixture deadline fits on the monotonic clock");
        drive_output(&mut self.transport, Output::Timeout(at), true);
        self.drain();
        assert_eq!(
            self.transport
                .dtls
                .as_ref()
                .and_then(dtls::DtlsLayer::next_deadline),
            (consumed == 0).then_some(at)
        );
        self.assert_live(consumed, seen);
    }

    fn assert_live(&mut self, consumed: usize, seen: &mut Vec<Signal>) {
        let ready = consumed >= 2;
        let transport = &mut self.transport;
        assert_eq!(
            transport.state(),
            if ready {
                TransportState::Connected
            } else {
                TransportState::Connecting
            }
        );
        assert_eq!(transport.srtp.is_some(), ready);
        assert_eq!(transport.can_send_user_data(), ready);
        assert_eq!(transport.authenticated_rtp_epoch().is_some(), ready);
        assert!(transport.certificate.is_none());
        assert_eq!(
            transport
                .dtls
                .as_ref()
                .expect("association retained")
                .connected(),
            consumed >= 1
        );
        assert_eq!(
            transport.next_deadline(),
            transport
                .ice
                .next_deadline()
                .into_iter()
                .chain(
                    transport
                        .dtls
                        .as_ref()
                        .and_then(dtls::DtlsLayer::next_deadline)
                )
                .min()
        );
        seen.extend(signals(transport));
        let expected_by_prefix: [&[Signal]; 4] = [
            &[],
            &[],
            &[Signal::Connected],
            &[Signal::Connected, Signal::Data],
        ];
        assert_eq!(
            seen.as_slice(),
            *expected_by_prefix
                .get(consumed)
                .expect("fixture prefix length")
        );
    }

    fn assert_terminal(&mut self, state: TransportState, expected: &[Signal]) {
        self.drain();
        for start in [Start::Nominated, Start::AdmittedDtls] {
            assert_eq!(self.start(start), Err(TransportError::Closed));
        }
        let transport = &mut self.transport;
        assert_eq!(transport.state(), state);
        assert!(transport.dtls.is_none());
        assert!(transport.srtp.is_none());
        assert!(transport.certificate.is_none());
        assert_eq!(transport.next_deadline, None);
        assert_eq!(transport.authenticated_rtp_epoch(), None);
        assert!(!transport.can_send_user_data());
        assert_eq!(transport.pending_dtls.retained_bytes(), 0);
        assert_eq!(transport.events.len(), expected.len());
        assert_eq!(signals(transport), expected);
        assert!(transport.poll_prepared().is_none());
        assert_eq!(
            transport.handle_timeout(self.now),
            Err(TransportError::Closed)
        );
        assert_eq!(transport.close(self.now), Err(TransportError::Closed));
    }
}

#[test]
fn typed_epoch_prefixes_and_drain_partitions() {
    let local = certificate();
    let peer = certificate();
    let now = Instant::now();
    let configure = |active| config(address(42000), address(42001), local.clone(), &peer, active);
    let mut packet_source = Fixture::new(configure(true), now);
    packet_source
        .start(Start::Nominated)
        .expect("configured active peer");
    let hello = std::iter::from_fn(|| packet_source.transport.poll_transmit())
        .find(|packet| packet.kind == DatagramKind::Dtls)
        .expect("real initial DTLS datagram");
    let mut traces = 0;
    for active in [false, true] {
        for start in [Start::Nominated, Start::AdmittedDtls] {
            // Progress is stuttering, and all boundaries between the other output
            // types are checked, including termination before the final drain.
            for prefix in 0..=3 {
                for drains in 0..(1 << prefix) {
                    for end in [
                        End::Live,
                        End::PeerClose,
                        End::LocalClose,
                        End::Abort,
                        End::Failure,
                    ] {
                        let mut fixture = Fixture::new(configure(active), now);
                        // Only retain the real datagram in the local queue; never feed it to DTLS.
                        assert!(
                            fixture
                                .transport
                                .pending_dtls
                                .try_push(fixture.path.clone(), &hello.bytes)
                        );
                        fixture.start(start).expect("start association");
                        let mut seen = Vec::new();
                        fixture.assert_live(0, &mut seen);

                        let outputs =
                            [Output::Connected, exporter(), Output::ApplicationData(DATA)];
                        for (index, output) in outputs.into_iter().take(prefix).enumerate() {
                            drive_output(&mut fixture.transport, Output::Progress, false);
                            drive_output(&mut fixture.transport, output, false);
                            if drains & (1 << index) != 0 {
                                fixture.finish_poll(index + 1, &mut seen);
                            }
                        }

                        match end {
                            End::Live => {
                                fixture.finish_poll(prefix, &mut seen);
                                fixture.start(start).expect("repeated path admission");
                                fixture.drain();
                                fixture.assert_live(prefix, &mut seen);
                            }
                            End::PeerClose => {
                                drive_output(&mut fixture.transport, Output::Closed, true);
                                fixture.assert_terminal(TransportState::Closed, &[Signal::Closed]);
                            }
                            End::LocalClose => {
                                // With no real handshake in this fixture, shutdown only
                                // retires the engine. The real-close witness checks the alert.
                                fixture.transport.close(now).expect("local close");
                                fixture.assert_terminal(TransportState::Closed, &[Signal::Closed]);
                            }
                            End::Abort => {
                                fixture.transport.abort();
                                fixture.assert_terminal(TransportState::Closed, &[]);
                            }
                            End::Failure => {
                                assert_eq!(
                                    fixture.transport.fail(TransportError::Timeout),
                                    Err(TransportError::Timeout)
                                );
                                fixture.assert_terminal(TransportState::Failed, &[Signal::Failed]);
                            }
                        }
                        traces += 1;
                    }
                }
            }
        }
    }
    println!("checked {traces} role/admission/prefix/drain/terminal traces");
}

#[test]
fn event_backpressure_retires_unread_dtls_outputs() {
    let mut fixture = Fixture::new(
        config(
            address(42000),
            address(42001),
            certificate(),
            &certificate(),
            true,
        ),
        Instant::now(),
    );
    fixture.start(Start::Nominated).expect("start association");
    assert!(signals(&mut fixture.transport).is_empty());
    fixture.transport.max_events = 1;
    drive_output(&mut fixture.transport, Output::Connected, false);
    drive_output(&mut fixture.transport, exporter(), false);
    drive_output(&mut fixture.transport, Output::ApplicationData(DATA), false);
    assert_eq!(
        fixture.transport.drain_dtls(DatagramKind::Dtls),
        Err(TransportError::QueueFull)
    );
    fixture.assert_terminal(TransportState::Failed, &[Signal::Failed]);
}

#[test]
fn refused_srtp_install_does_not_publish_connected() {
    let mut fixture = Fixture::new(
        config(
            address(42000),
            address(42001),
            certificate(),
            &certificate(),
            true,
        ),
        Instant::now(),
    );
    fixture.start(Start::Nominated).expect("start association");
    fixture.transport.reserved_inbound_ssrcs = usize::MAX;
    drive_output(&mut fixture.transport, Output::Connected, false);
    drive_output(&mut fixture.transport, exporter(), false);
    assert_eq!(
        fixture.transport.drain_dtls(DatagramKind::Dtls),
        Err(TransportError::Crypto)
    );
    fixture.assert_terminal(TransportState::Failed, &[Signal::Failed]);
}
