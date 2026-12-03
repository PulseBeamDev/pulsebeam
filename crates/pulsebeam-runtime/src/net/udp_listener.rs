use std::{io, net::SocketAddr, sync::atomic::Ordering};

use pulsebeam_udp::{ReceivedDatagram, RecvBatch, UdpSocket};

use super::UdpMode;

/// The incarnation of a bound listener, independent of which worker polls it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UdpBinding(u64);

impl UdpBinding {
    #[allow(
        clippy::disallowed_types,
        reason = "listener identity is allocated only at setup"
    )]
    pub(super) fn allocate() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        #[allow(
            clippy::expect_used,
            reason = "exhausted listener identities must never be reused"
        )]
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("UDP listener identities exhausted");
        Self(id)
    }
}

/// Physical socket ownership. Classification observes receive bytes without
/// borrowing a runnable's state; only dispatch decides which owner to drive.
pub struct UdpListener {
    binding: UdpBinding,
    local: SocketAddr,
    mode: UdpMode,
    socket: UdpSocket,
}

impl UdpListener {
    pub fn new(socket: UdpSocket) -> Self {
        let mode = if socket.capabilities().max_batch_messages > 1 {
            UdpMode::Batch
        } else {
            UdpMode::Scalar
        };
        Self {
            binding: UdpBinding::allocate(),
            local: socket.local_addr(),
            mode,
            socket,
        }
    }

    pub fn binding(&self) -> UdpBinding {
        self.binding
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    pub fn try_receive(&mut self) -> io::Result<ListenerReceive<'_>> {
        let mode = self.mode;
        let binding = self.binding;
        self.socket().try_recv_batch().map(|batch| ListenerReceive {
            mode,
            binding,
            batch,
        })
    }

    /// Access for pinned service code that does not yet use the packet path.
    pub fn socket(&mut self) -> &mut UdpSocket {
        &mut self.socket
    }
}

pub struct ListenerReceive<'a> {
    mode: UdpMode,
    binding: UdpBinding,
    batch: RecvBatch<'a>,
}

impl ListenerReceive<'_> {
    pub fn mode(&self) -> UdpMode {
        self.mode
    }

    pub fn binding(&self) -> UdpBinding {
        self.binding
    }

    pub fn classify<T>(
        &self,
        mut classify: impl FnMut(&[u8]) -> Option<T>,
    ) -> impl Iterator<Item = (T, ReceivedDatagram<'_>)> {
        self.batch
            .iter()
            .filter_map(move |datagram| classify(datagram.payload).map(|class| (class, datagram)))
    }
}
