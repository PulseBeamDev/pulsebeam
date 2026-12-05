use std::{
    cell::RefCell,
    io,
    num::NonZeroUsize,
    task::{Context, Poll},
};

use pulsebeam_runtime::{
    rt::{
        DataExecutor, ExecutionConfig, IngressRead, IngressScope, ManagedIo, ManagedService,
        Service,
    },
    sync::CancellationToken,
};

use crate::socket_ingress::{SocketAddress, SocketInput};

use super::TcpIngress;

pub(crate) struct Inbox {
    pub receiver: Reader,
    _executor: DataExecutor,
}

pub(crate) struct Reader(IngressScope<SocketInput>);

impl Reader {
    pub fn try_recv(&mut self) -> Result<TcpIngress, ()> {
        loop {
            match self.0.try_take() {
                IngressRead::Ready(recipient, SocketInput::Tcp(event)) => {
                    assert_eq!(event.route().recipient, Some(recipient));
                    return Ok(event);
                }
                IngressRead::Empty => return Err(()),
                IngressRead::Revoked => continue,
                IngressRead::Ready(..) => panic!("unexpected non-TCP input"),
            }
        }
    }

    pub async fn recv(&mut self) -> Option<TcpIngress> {
        while self.0.readable().await {
            if let Ok(event) = self.try_recv() {
                return Some(event);
            }
        }
        None
    }
}

impl Inbox {
    pub async fn attach(capacity: usize, ports: Vec<SocketAddress>) -> Self {
        // Current-runtime startup creates the non-Send receive scope on this
        // thread. The test then drives it directly so no forwarding queue can
        // return ingress credit before the assertion consumes the input.
        thread_local! {
            static ATTACHED: RefCell<Option<IngressScope<SocketInput>>> = const { RefCell::new(None) };
        }
        struct Idle;
        impl Service for Idle {
            fn poll_service(
                &mut self,
                _: &mut ManagedIo,
                _: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Poll::Pending
            }
        }
        let mut executor = DataExecutor::new(
            ExecutionConfig::on_current_runtime(NonZeroUsize::MIN, NonZeroUsize::MIN),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        executor
            .spawn_on(0, 0, move |startup| {
                let scope = IngressScope::attach(startup, NonZeroUsize::new(capacity).unwrap())?;
                for port in &ports {
                    scope.install(port)?;
                }
                ATTACHED.with(|slot| {
                    assert!(slot.replace(Some(scope)).is_none());
                });
                Ok(ManagedService::new(Idle))
            })
            .await
            .unwrap();
        let receiver = Reader(ATTACHED.with(|slot| slot.take().unwrap()));
        Self {
            receiver,
            _executor: executor,
        }
    }
}
