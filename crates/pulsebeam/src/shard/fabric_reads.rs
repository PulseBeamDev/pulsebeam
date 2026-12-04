use std::num::NonZeroUsize;

use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{sync::oneshot, time::Instant};

use crate::{
    route::fabric::{LiveNetworkChild, target_demand::Observation},
    shard_update::{PublisherAnchor, PublisherPosition},
};

use super::core::ShardCore;

const CAPACITY: NonZeroUsize = const { NonZeroUsize::new(256).unwrap() };
const BUDGET: usize = 32;

pub(crate) struct FabricReadSender(mailbox::Sender<Request>);

pub(crate) struct FabricReadReceiver {
    mailbox: mailbox::Receiver<Request>,
    waiting: Option<Request>,
}

struct Request {
    after: u64,
    read: Read,
}

enum Read {
    Anchor {
        publisher: PublisherAnchor,
        result: oneshot::Sender<Option<PublisherPosition>>,
    },
    Viewer {
        child: LiveNetworkChild,
        expires: Instant,
        result: oneshot::Sender<Observation>,
    },
}

pub(crate) fn channel() -> (FabricReadSender, FabricReadReceiver) {
    let (sender, mailbox) = mailbox::bounded(CAPACITY);
    (
        FabricReadSender(sender),
        FabricReadReceiver {
            mailbox,
            waiting: None,
        },
    )
}

impl FabricReadSender {
    pub(crate) fn publisher_anchor(
        &self,
        after: u64,
        publisher: PublisherAnchor,
    ) -> oneshot::Receiver<Option<PublisherPosition>> {
        let (result, receipt) = oneshot::channel();
        let _ = self.0.try_send(Request {
            after,
            read: Read::Anchor { publisher, result },
        });
        receipt
    }

    pub(crate) fn viewer_projection(
        &self,
        after: u64,
        child: LiveNetworkChild,
        expires: Instant,
    ) -> oneshot::Receiver<Observation> {
        let (result, receipt) = oneshot::channel();
        let _ = self.0.try_send(Request {
            after,
            read: Read::Viewer {
                child,
                expires,
                result,
            },
        });
        receipt
    }
}

impl FabricReadReceiver {
    pub(super) async fn readable(&mut self) -> bool {
        if self.waiting.is_some() {
            std::future::pending().await
        } else {
            self.mailbox.readable().await
        }
    }

    pub(super) fn drain(&mut self, core: &mut ShardCore) -> bool {
        for _ in 0..BUDGET {
            let Some(request) = self.waiting.take().or_else(|| self.mailbox.try_recv().ok()) else {
                return false;
            };
            if core.applied_update_generation() < request.after {
                self.waiting = Some(request);
                return false;
            }
            match request.read {
                Read::Anchor { publisher, result } => {
                    let _ = result.send(core.read_publisher_anchor(publisher));
                }
                Read::Viewer {
                    child,
                    expires,
                    result,
                } => {
                    if let Some(observation) = core.read_viewer_projection(child, expires) {
                        let _ = result.send(observation);
                    }
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        clock::WallAnchor,
        entity::{ConnectionId, TrackKind},
        id::ShardId,
        route::fabric::DataPublisher,
        shard::worker::SHARD_RECEIVER_UPDATE_BUDGET,
        shard_update::{PublicationSource, ReceiverChange, ReceiverUpdate, new_shard_update},
    };
    use std::{num::NonZeroU64, time::SystemTime};

    #[test]
    fn owner_reads_do_not_overtake_partially_applied_updates() {
        let shard = ShardId::new(0);
        let (mut writer, updates) = new_shard_update(shard);
        let now = Instant::now();
        let mut core = ShardCore::new(
            shard,
            1,
            1,
            WallAnchor::new(SystemTime::UNIX_EPOCH, now),
            updates,
        );
        let (sender, mut reads) = channel();
        let connection = ConnectionId::new();
        let publication = connection.fixture_publication(TrackKind::Data, "anchor");
        let publisher = DataPublisher {
            publication,
            connection,
            incarnation: NonZeroU64::MIN,
        };
        writer.stage_receiver_updates(
            1,
            (0..=SHARD_RECEIVER_UPDATE_BUDGET)
                .map(|_| ReceiverUpdate {
                    source: PublicationSource {
                        publication,
                        publisher: connection,
                    },
                    receiver_changes: vec![ReceiverChange::Withdraw(connection)],
                    remote_demand_change: None,
                })
                .collect(),
        );
        writer.publish().unwrap();
        let mut receipt = sender.publisher_anchor(writer.published_through(), publisher.into());

        assert_eq!(core.apply_updates(1), 0);
        reads.drain(&mut core);
        assert!(receipt.try_recv().is_err());
        assert_eq!(core.apply_updates(1), 1);
        reads.drain(&mut core);
        assert!(receipt.try_recv().unwrap().is_none());
    }
}
