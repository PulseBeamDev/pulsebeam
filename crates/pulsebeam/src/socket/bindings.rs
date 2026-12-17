#[cfg(test)]
use super::events::{EndpointEvent, PipelineSinkRef};
use crate::entity::ConnectionId;
#[cfg(test)]
use crate::participant::batcher::{Handoff, TcpFrame};
use pulsebeam_queue as mailbox;
use pulsebeam_runtime::net;
use pulsebeam_runtime::sync::{FuturesUnordered, oneshot};
#[cfg(test)]
use pulsebeam_runtime::time::Instant;
use std::collections::HashMap;
use std::task::Context;

use crate::SocketBinding;
#[cfg(test)]
use crate::fabric::Emission;
use crate::{
    participant::{ConnectionConfig, batcher::UdpWork},
    socket::participants::{Closing, ParticipantRegistry},
};

use super::demux::Demuxer;
use super::driver::{ClassifiedBatch, SocketCommand};
#[cfg(test)]
use super::participants::{EndpointChange, WriterFence};

pub(crate) struct Bindings {
    pub(crate) socket_id: crate::SocketId,
    socket: Demuxer,
    registry: ParticipantRegistry,
    shed: metrics::Counter,
    retiring: HashMap<ConnectionId, Vec<oneshot::Sender<()>>>,
    drains: FuturesUnordered<Closing>,
    #[cfg(test)]
    events: std::collections::VecDeque<EndpointEvent>,
    udp_tx: pulsebeam_queue::Sender<UdpWork>,
    udp_rx: pulsebeam_queue::Receiver<UdpWork>,
}

impl Bindings {
    pub(crate) fn apply_commands(
        &mut self,
        commands: &mut mailbox::Receiver<SocketCommand>,
        budget: usize,
        cx: &mut Context<'_>,
    ) -> usize {
        let mut applied: usize = 0;
        for _ in 0..budget {
            let Ok(command) = commands.try_recv() else {
                break;
            };
            self.on_command(command);
            applied = applied.saturating_add(1);
        }
        self.poll_retirements(cx);
        applied
    }

    pub(super) async fn wait_for_work(&mut self) {
        std::future::poll_fn(|cx| self.poll_other_inputs(cx)).await;
    }

    pub(super) fn classify_udp(&mut self, batch: net::RecvPacketBatch) -> Option<ClassifiedBatch> {
        let address = self.socket.demux(&batch)?;
        Some(ClassifiedBatch {
            address,
            batch,
            source_socket: self.socket_id,
        })
    }

    pub(crate) fn adopt_tcp(&mut self, adoption: crate::ice_tcp::Adoption) {
        let route = adoption.flow.route;
        if route.address.socket == self.socket_id
            && let Some(port) = self.socket.delivery(route.address)
        {
            port.offer(pulsebeam_runtime::rt::EndpointInput::Tcp(
                crate::ice_tcp::TcpInput::Adopt(Box::new(adoption)),
            ));
        }
    }

    #[cfg(test)]
    pub(super) fn events(&mut self) -> &mut std::collections::VecDeque<EndpointEvent> {
        &mut self.events
    }

    pub(super) fn next_udp(&mut self) -> Option<UdpWork> {
        self.udp_rx.try_recv().ok()
    }

    #[cfg(test)]
    pub(crate) fn fixture(socket_id: crate::SocketId, count: u16) -> Self {
        Self::new(socket_id, count, super::participants::Endpoints::Capture)
    }

    pub(super) fn new(
        socket_id: crate::SocketId,
        socket_count: u16,
        endpoints: super::participants::Endpoints,
    ) -> Self {
        let (udp_tx, udp_rx) = pulsebeam_queue::bounded(
            const { std::num::NonZeroUsize::new(super::driver::UDP_WRITE_BUDGET).unwrap() },
        );
        Self {
            udp_tx,
            udp_rx,
            socket_id,
            registry: ParticipantRegistry::new(socket_id, endpoints),
            shed: metrics::counter!("participant_ingress_shed"),
            socket: Demuxer::for_node(0, 0, socket_count),
            retiring: HashMap::new(),
            drains: FuturesUnordered::new(),
            #[cfg(test)]
            events: std::collections::VecDeque::new(),
        }
    }

    #[cfg(test)]
    fn bind_tcp_flow(&mut self, key: ConnectionId, flow: crate::ice_tcp::TcpFlow) -> bool {
        self.registry
            .resolve_mut(key)
            .is_some_and(|participant| participant.bind_tcp_flow(flow))
    }

    fn poll_other_inputs(&mut self, cx: &mut Context<'_>) -> std::task::Poll<()> {
        use std::future::Future;
        if self.poll_retirements(cx) || std::pin::pin!(self.udp_rx.readable()).poll(cx).is_ready() {
            return std::task::Poll::Ready(());
        }
        std::task::Poll::Pending
    }

    fn poll_retirements(&mut self, cx: &mut Context<'_>) -> bool {
        use futures_lite::Stream;
        let mut progressed = false;
        for _ in 0..super::driver::SOCKET_COMMAND_BUDGET {
            let std::task::Poll::Ready(Some(connection)) =
                std::pin::Pin::new(&mut self.drains).poll_next(cx)
            else {
                break;
            };
            let Some(waiters) = self.retiring.remove(&connection) else {
                pulsebeam_runtime::fatal!("unexpected endpoint drain receipt");
            };
            for ack in waiters {
                let _ = ack.send(());
            }
            progressed = true;
        }
        progressed
    }

    #[cfg(test)]
    fn fence_writer(&mut self, connection: ConnectionId, fence: WriterFence) {
        assert!(
            self.registry
                .change(connection, EndpointChange::Fence(fence), &mut self.events)
        );
    }

    #[cfg(test)]
    pub(super) fn apply_participant_effect(
        &mut self,
        connection: crate::entity::ConnectionId,
        effect: crate::participant::ParticipantEffect,
        lifetime: crate::keys::PublicationLifetime,
    ) -> bool {
        self.registry.change(
            connection,
            EndpointChange::Effect(effect, lifetime),
            #[cfg(test)]
            &mut self.events,
        )
    }

    pub(super) fn deliver_udp(&mut self, frame: ClassifiedBatch) {
        let ClassifiedBatch {
            batch,
            address,
            source_socket,
        } = frame;
        if address.socket != self.socket_id {
            return;
        }
        let Some(input) = self.socket.delivery(address) else {
            return;
        };
        let flow = (&batch).into();
        if !input.offer(pulsebeam_runtime::rt::EndpointInput::Udp((
            batch,
            source_socket,
        ))) {
            self.shed.increment(1);
            return;
        }
        if source_socket != self.socket_id {
            self.socket.learn(flow, address);
        }
    }

    pub(crate) fn on_command(&mut self, cmd: SocketCommand) {
        match cmd {
            SocketCommand::MaterializeParticipant {
                transport,
                config,
                inbox,
                ack,
            } => {
                if transport.socket != self.socket_id {
                    return;
                }
                let candidate = config.connection_id;
                let participant = config.participant_id;
                let carrier = match config.profile {
                    crate::control::controller::SignalingProtocol::State
                        if config.rtc.sdp.is_none() =>
                    {
                        "lite"
                    }
                    crate::control::controller::SignalingProtocol::State => "native-rtc",
                    _ => "rtc",
                };
                let accepted = self.add_participant(transport, *config, inbox);
                tracing::trace!(target: crate::log::ADMISSION_REFINEMENT,
            event = "socket_install", %candidate, socket = self.socket_id.index(),
            %transport, carrier, accepted);
                if accepted {
                    let _ = ack.send(crate::control::controller::ownership::Incarnation {
                        connection: candidate,
                        participant,
                        transport,
                    });
                }
            }
            SocketCommand::Retire {
                connection,
                address,
            } => {
                if address.socket != self.socket_id {
                    self.socket.retire_transport(address);
                } else if let Some(removed) = self.registry.remove(connection, address) {
                    self.socket.retire_transport(address);
                    self.retiring.insert(connection, Vec::new());
                    self.drains.push(removed);
                }
            }
            SocketCommand::FenceSocket { address, ack } => {
                if address.socket == self.socket_id && self.socket.delivery(address).is_none() {
                    let _ = ack.send(());
                }
            }
            SocketCommand::FenceEndpoint { connection, ack } => {
                if let Some(waiters) = self.retiring.get_mut(&connection) {
                    waiters.push(ack);
                } else if !self.registry.contains(connection) {
                    let _ = ack.send(());
                }
            }
            SocketCommand::AuthenticateTransport { flow, address } => {
                self.socket.authenticate(flow, address);
                metrics::counter!("demux_flow_authenticated").increment(1);
            }
        }
    }

    fn add_participant(
        &mut self,
        transport: SocketBinding,
        cfg: ConnectionConfig,
        inbox: super::endpoint::Inbox,
    ) -> bool {
        debug_assert_eq!(transport.socket, self.socket_id);
        if self.retiring.contains_key(&cfg.connection_id)
            || self.socket.delivery(transport).is_some()
        {
            return false;
        }
        let Some(input) = self.registry.insert(cfg, transport, inbox, &self.udp_tx) else {
            return false;
        };
        self.socket.install_transport(transport, input);
        true
    }

    #[cfg(test)]
    pub(crate) fn participant_count(&self) -> usize {
        self.registry.len()
    }

    #[cfg(test)]
    fn poll_rtc(&mut self, key: ConnectionId, now: Instant) -> Option<Instant> {
        super::endpoint::turn(
            self.registry.resolve_mut(key)?,
            now,
            &mut self.events,
            &self.udp_tx,
        )
    }
}

#[cfg(test)]
mod fabric_tests;
#[cfg(test)]
pub(crate) use fabric_tests::{DirectRtpFixture, DirectRtpOrigin, FabricRtpFixture};

#[cfg(test)]
mod wrong_owner_tests {
    use super::*;
    use crate::SocketId;
    use pulsebeam_runtime::net::{RecvPacketBatch, Transport, UdpMode};

    const MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
    const BINDING_REQUEST: [u8; 2] = [0x00, 0x01];
    const USERNAME_TYPE: [u8; 2] = [0x00, 0x06];

    fn stun_binding_request(server_ufrag: &str) -> Vec<u8> {
        let username = format!("{server_ufrag}:client");
        let value = username.as_bytes();
        let padded = value.len().next_multiple_of(4);
        let attr_total = 4 + padded;

        let mut buf = Vec::with_capacity(20 + attr_total);
        buf.extend_from_slice(&BINDING_REQUEST);
        buf.extend_from_slice(&u16::try_from(attr_total).unwrap().to_be_bytes());
        buf.extend_from_slice(&MAGIC_COOKIE);
        buf.extend_from_slice(&[0u8; 12]);
        buf.extend_from_slice(&USERNAME_TYPE);
        buf.extend_from_slice(&u16::try_from(value.len()).unwrap().to_be_bytes());
        buf.extend_from_slice(value);
        buf.resize(buf.len() + (padded - value.len()), 0);
        buf
    }

    #[test]
    fn forwarded_flow_is_classified_once_and_reports_the_registered_owner() {
        let host_ip = pulsebeam_runtime::testing::test_host_ip("192.168.250.13");
        pulsebeam_runtime::testing::run_local(host_ip, async move {
            #[cfg(not(feature = "sim"))]
            pulsebeam_runtime::time::pause();

            let owner = SocketId::new(2);
            let mut core = Bindings::fixture(owner, 3);
            let participant_id = crate::entity::fixture_participant_id();
            let connection_id = crate::entity::ConnectionId::new();
            let room_id = crate::entity::RoomId::new("connected-flow").unwrap();
            let address = SocketBinding::new(owner, 51);
            let handoffs = std::cell::RefCell::new(Vec::new());
            let materialize = |core: &mut Bindings, connection_id| {
                let mut resources = crate::control::NegotiatedResources::empty_for_test();
                handoffs
                    .borrow_mut()
                    .push(crate::control::native::fixture::execution_handoff(
                        &mut resources,
                        connection_id,
                    ));
                let (ack, received) = pulsebeam_runtime::sync::oneshot::channel();
                core.on_command(SocketCommand::MaterializeParticipant {
                    transport: address,
                    inbox: crate::socket::endpoint::Control::pair().1,
                    config: Box::new(ConnectionConfig {
                        scope: crate::entity::ProjectRoomKey::fixture(room_id).into(),
                        participant_id,
                        connection_id,
                        profile: crate::control::controller::SignalingProtocol::State,
                        authorization_expiry: crate::entity::fixture_authorization_expiry(),
                        rtc: crate::control::application_only_test_connection().into(),
                        resources,
                    }),
                    ack,
                });
                received
            };
            assert_eq!(
                materialize(&mut core, connection_id)
                    .await
                    .unwrap()
                    .connection,
                connection_id
            );
            let rejected = crate::entity::ConnectionId::new();
            assert!(materialize(&mut core, rejected).await.is_err());
            assert_eq!(core.participant_count(), 1);
            assert!(!core.registry.contains(rejected));
            let handle = connection_id;
            assert!(core.socket.delivery(address).is_some());
            let source = "203.0.113.7:40000".parse().unwrap();
            let destination = "198.51.100.1:3478".parse().unwrap();
            let ingress = SocketId::new(0);
            let flow = crate::socket::demux::UdpFlow {
                source,
                destination,
            };
            let mut sibling = Bindings::fixture(ingress, 3);
            let data =
                stun_binding_request(&crate::control::ufrag::credentials(0, 0, address).ufrag);
            let packet = RecvPacketBatch {
                src: source,
                dst: destination,
                stride: data.len(),
                len: data.len(),
                buf: data,
                transport: Transport::Udp(UdpMode::Scalar),
                received_at: net::ReceiveTime::now(),
                ecn: Some(net::Ecn::Ce),
                offset: 0,
            };
            let frame = sibling.classify_udp(packet).unwrap();
            assert_eq!(sibling.participant_count(), 0);
            assert_eq!(frame.address, address);
            assert_eq!(frame.source_socket, ingress);
            assert_eq!(sibling.socket.stun_parses(), 1);
            let mut stale = frame.clone();
            stale.address.serial += 1;
            core.deliver_udp(stale);
            assert!(!core.registry.wake_for(handle).take());
            core.deliver_udp(frame);
            assert!(core.registry.wake_for(handle).take());
            assert!(!core.registry.wake_for(handle).take());
            assert_eq!(core.socket.stun_parses(), 0);
            assert_eq!(core.socket.cached(flow), Some(address));
            let participant = core.registry.resolve_mut(handle).unwrap();
            PipelineSinkRef::new(&mut core.events, participant).connected(
                source,
                destination,
                ingress,
            );
            assert!(matches!(
                core.events().pop_front(),
                Some(EndpointEvent::TransportAuthenticated {
                    flow: actual_flow,
                    source_socket,
                }) if actual_flow == flow && source_socket == ingress
            ));
            assert!(core.events().is_empty());

            sibling.on_command(SocketCommand::AuthenticateTransport { flow, address });
            assert_eq!(sibling.socket.cached(flow), Some(address));
            let retire = || SocketCommand::Retire {
                connection: connection_id,
                address,
            };
            sibling.on_command(retire());
            assert_eq!(sibling.socket.cached(flow), None);
            let replacement = SocketBinding::new(owner, 52);
            sibling.socket.learn(flow, replacement);
            sibling.on_command(retire());
            assert_eq!(sibling.socket.cached(flow), Some(replacement));
        });
    }

    #[test]
    fn prepared_transport_is_independent_of_the_retiring_writer() {
        use crate::SocketBinding;
        use std::io::{Read, Seek};
        use std::time::Duration;
        use tracing_subscriber::fmt::format::FmtSpan;

        const ROOM: &str = "RoomTraceSentinel";
        const PARTICIPANT: &str = "ParticipantTraceSentinel";

        let host_ip = pulsebeam_runtime::testing::test_host_ip("192.168.250.12");
        pulsebeam_runtime::testing::run_local(host_ip, async move {
            #[cfg(not(feature = "sim"))]
            pulsebeam_runtime::time::pause();

            let socket = SocketId::new(0);
            let mut core = Bindings::fixture(socket, 1);
            let participant = crate::entity::ParticipantId::new(PARTICIPANT).unwrap();
            let old_address = SocketBinding::new(socket, 51);
            let new_address = SocketBinding::new(socket, 52);
            let handoffs = std::cell::RefCell::new(Vec::new());
            let config = || {
                let connection_id = crate::entity::ConnectionId::new();
                let mut resources = crate::control::NegotiatedResources::empty_for_test();
                handoffs
                    .borrow_mut()
                    .push(crate::control::native::fixture::execution_handoff(
                        &mut resources,
                        connection_id,
                    ));
                ConnectionConfig {
                    scope: crate::entity::ProjectRoomKey::fixture(
                        crate::entity::RoomId::new(ROOM).unwrap(),
                    )
                    .into(),
                    participant_id: participant,
                    connection_id,
                    profile: crate::control::controller::SignalingProtocol::State,
                    authorization_expiry: crate::entity::fixture_authorization_expiry(),
                    rtc: crate::control::application_only_test_connection().into(),
                    resources,
                }
            };
            let materialize = |core: &mut Bindings, address, config| {
                let (ack, received) = pulsebeam_runtime::sync::oneshot::channel();
                core.on_command(SocketCommand::MaterializeParticipant {
                    transport: address,
                    inbox: crate::socket::endpoint::Control::pair().1,
                    config: Box::new(config),
                    ack,
                });
                received
            };
            let old = config();
            let old_id = old.connection_id;
            let mut trace = tempfile::tempfile().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_span_events(FmtSpan::NEW)
                .with_writer(trace.try_clone().unwrap())
                .finish();
            let installed = tracing::subscriber::with_default(subscriber, || {
                materialize(&mut core, old_address, old)
            });
            assert_eq!(installed.await.unwrap().connection, old_id);
            trace.rewind().unwrap();
            let mut output = String::new();
            trace.read_to_string(&mut output).unwrap();
            assert!(output.contains("endpoint attached to socket"));
            assert!(output.contains(&format!("connection_id={old_id}")));
            assert!(!output.contains(ROOM));
            assert!(!output.contains(PARTICIPANT));
            let old_handle = old_id;
            let late_wake = core.registry.resolve_mut(old_handle).unwrap().wake.clone();
            let local = "127.0.0.1:6000".parse().unwrap();
            let remote = "127.0.0.1:5000".parse().unwrap();
            let (old_flow, _outgoing, old_drained) =
                crate::ice_tcp::fixture_with_drain(old_address, local, remote);
            let (live_flow, _outgoing, live_drained) =
                crate::ice_tcp::fixture_with_drain(old_address, local, remote);
            let live_cancel = live_flow.cancellation();
            let live_id = live_flow.route.id;
            for flow in [old_flow, live_flow] {
                assert!(core.bind_tcp_flow(old_handle, flow));
            }
            let (mut submitted, completion) = pulsebeam_runtime::rt::FrameReceipt::channel();
            assert!(
                core.registry
                    .resolve_mut(old_handle)
                    .unwrap()
                    .writes()
                    .track_flow_frame(
                        live_id,
                        TcpFrame {
                            handoff: Handoff {
                                scope: pulsebeam_rtc::MediaScope::new(std::num::NonZeroU128::MIN),
                                id: 1,
                            },
                            grant: None,
                        },
                        completion,
                    )
            );
            // A rejected candidate and its successor arrive before retirement.
            let rejected_address = SocketBinding::new(socket, 53);
            let rejected = config();
            let rejected_id = rejected.connection_id;
            let rejected_install = materialize(&mut core, rejected_address, rejected);
            let replacement = config();
            let mut bare_rtc = crate::control::application_only_test_connection().connection;
            let replacement_id = replacement.connection_id;
            let installed = materialize(&mut core, new_address, replacement);
            use pulsebeam_runtime::sync::oneshot::{self, error::TryRecvError};
            for (actual, connection, transport) in [
                (
                    rejected_install.await.unwrap(),
                    rejected_id,
                    rejected_address,
                ),
                (installed.await.unwrap(), replacement_id, new_address),
            ] {
                assert_eq!(
                    actual,
                    crate::control::controller::ownership::Incarnation {
                        connection,
                        participant,
                        transport
                    }
                );
            }
            assert!(core.registry.contains(old_id));
            assert!(core.socket.delivery(new_address).is_some());

            let (tx, mut rx) = mailbox::bounded(std::num::NonZeroUsize::new(6).unwrap());
            for (connection, address) in [(rejected_id, rejected_address), (old_id, old_address)] {
                tx.try_send(SocketCommand::Retire {
                    connection,
                    address,
                })
                .unwrap();
            }
            let [mut retired, mut still_live] = [old_address, new_address].map(|address| {
                let (ack, receipt) = oneshot::channel();
                tx.try_send(SocketCommand::FenceSocket { address, ack })
                    .unwrap();
                receipt
            });
            let [mut cutoff, mut unrelated_cutoff] = [old_id, rejected_id].map(|connection| {
                let (ack, receipt) = oneshot::channel();
                tx.try_send(SocketCommand::FenceEndpoint { connection, ack })
                    .unwrap();
                receipt
            });
            let turn_started = Instant::now();
            pulsebeam_runtime::time::sleep(Duration::from_millis(50)).await;
            let mut cx = Context::from_waker(std::task::Waker::noop());
            assert_eq!(core.apply_commands(&mut rx, 6, &mut cx), 6);
            assert!(!core.registry.contains(rejected_id));
            assert!(live_cancel.is_cancelled());
            assert!(
                submitted
                    .poll_cancelled(&mut Context::from_waker(std::task::Waker::noop()))
                    .is_ready()
            );
            drop(submitted);
            assert!(core.socket.delivery(old_address).is_none());
            assert!(unrelated_cutoff.try_recv().is_ok());
            assert!(retired.try_recv().is_ok());
            assert!(matches!(still_live.try_recv(), Err(TryRecvError::Closed)));
            assert!(matches!(cutoff.try_recv(), Err(TryRecvError::Empty)));
            assert!(core.registry.contains(replacement_id));

            old_drained.send(()).unwrap();
            core.poll_retirements(&mut cx);
            let Some(Closing::Draining(id, drain)) = core.drains.iter_mut().next() else {
                panic!("old endpoint must still be draining")
            };
            assert_eq!(*id, old_id);
            assert!(drain.writes().frame_pending());
            assert!(matches!(cutoff.try_recv(), Err(TryRecvError::Empty)));
            live_drained.send(()).unwrap();
            assert!(core.poll_retirements(&mut cx));
            assert!(cutoff.try_recv().is_ok());
            let new_handle = replacement_id;
            assert!(!core.registry.contains(old_id));
            assert!(core.socket.delivery(rejected_address).is_none());
            assert!(core.socket.delivery(new_address).is_some());
            assert!(core.registry.resolve_mut(old_handle).is_none());

            let wall_now = Instant::now();
            assert!(wall_now > turn_started + Duration::from_millis(1));
            let mut deadline = None;
            for _ in 0..4 {
                deadline = core.poll_rtc(new_handle, wall_now);
                assert!(core.next_udp().is_none());
                if !core.registry.wake_for(new_handle).take() {
                    break;
                }
            }
            let deadline = deadline.expect("replacement must park without advancing time");
            assert!(deadline > wall_now);
            let rtc_deadline = (0..4).find_map(|_| match bare_rtc.poll(wall_now.into()) {
                pulsebeam_rtc::Output::Idle { next_wakeup } => {
                    next_wakeup.filter(|at| *at > wall_now.into_std())
                }
                pulsebeam_rtc::Output::Event(_) => None,
                _ => panic!("unexpected output before ICE binding"),
            });
            assert_eq!(Some(deadline.into_std()), rtc_deadline);
            late_wake.wake();
            assert!(!core.registry.wake_for(new_handle).take());

            core.on_command(SocketCommand::Retire {
                connection: old_id,
                address: new_address,
            });
            assert!(core.registry.contains(replacement_id));
            assert!(core.socket.delivery(new_address).is_some());
            assert!(!core.registry.wake_for(new_handle).take());

            let mut other = config();
            other.scope.project = crate::entity::ProjectId::new();
            let other_connection = other.connection_id;
            let other_address = SocketBinding::new(socket, 54);
            assert_eq!(
                materialize(&mut core, other_address, other)
                    .await
                    .unwrap()
                    .connection,
                other_connection
            );
            assert!(core.registry.contains(other_connection));
            assert!(core.registry.contains(replacement_id));
        });
    }
}
