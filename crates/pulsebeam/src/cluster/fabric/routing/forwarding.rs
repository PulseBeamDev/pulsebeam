//! A publication has one admission history here, independent of its ingress.
//! Forward to peer bindings immediately. Local and gateway work carries only
//! the recipients authorized at admission, never a fresh search at delivery.
use super::super::demand::forwarding::{Context, Destination};
use super::{
    Arrival, Error, HandoffKey, Output, Port, PublicationId, Routing, Updates, edge::Delivery,
};
use pulsebeam_core::fabric::canonical::{Dependencies, Original, Priority};

#[derive(Clone, Copy, Debug)]
pub enum Recipient {
    Local(Delivery),
    Handoff {
        key: HandoffKey,
        declaration_id: u64,
    },
}

#[derive(Debug)]
pub struct Media {
    pub(in crate::cluster::fabric) arrival: Arrival,
    recipients: Vec<Recipient>,
}
impl Media {
    pub fn publication(&self) -> PublicationId {
        self.arrival.id
    }

    pub fn deliver(self, router: &Routing, mut submit: impl FnMut(Recipient, Original<'_>)) {
        let id = self.arrival.id;
        if let Some(packet) = self.arrival.current(&router.demands, router.budget) {
            for recipient in self.recipients {
                if recipient.current(router, id, packet.dd) {
                    submit(recipient, packet);
                }
            }
        }
    }

    pub(in crate::cluster::fabric) fn into_current(
        self,
        router: &Routing,
    ) -> Option<(pulsebeam_core::fabric::OwnedPacket, Vec<Recipient>)> {
        let packet = self.arrival.into_image(&router.demands, router.budget)?;
        Some((packet, self.recipients))
    }
}

impl Recipient {
    pub(in crate::cluster::fabric) fn current(
        self,
        router: &Routing,
        id: PublicationId,
        dd: Dependencies<'_>,
    ) -> bool {
        match self {
            Recipient::Local(delivery) => router.edge.current(delivery),
            Recipient::Handoff {
                key,
                declaration_id,
            } => {
                router.handoff(key.remote) == Some(key)
                    && router
                        .demands
                        .child(id, Port::Handoff(key.remote))
                        .is_some_and(|child| {
                            child.declaration_id == declaration_id
                                && dd
                                    .select(child.selection)
                                    .is_some_and(|d| d.priority != Priority::Prune)
                        })
            }
        }
    }
}

enum Ingress<'a> {
    Publisher(Original<'a>),
    Peer(&'a Arrival),
    Handoff(HandoffKey, u64, Original<'a>),
}

impl Routing {
    pub fn originate(
        &mut self,
        publisher: &super::declaration::PublisherCutoff,
        packet: Original<'_>,
        submit: impl FnMut(Recipient, Original<'_>),
    ) -> Result<Updates, Error> {
        self.originate_at(u64::MAX, publisher, packet, submit)
    }
    pub(in crate::cluster::fabric) fn originate_at(
        &mut self,
        frontier: u64,
        publisher: &super::declaration::PublisherCutoff,
        packet: Original<'_>,
        submit: impl FnMut(Recipient, Original<'_>),
    ) -> Result<Updates, Error> {
        if !self.declarations.owns(publisher) {
            return Ok(Updates::default());
        }
        let id = publisher.publication();
        self.budget
            .packet_len(packet, false)
            .map_err(Error::InvalidPacket)?;
        let mut updates = Updates::default();
        self.forward(
            frontier,
            id,
            Ingress::Publisher(packet),
            submit,
            &mut updates,
        );
        self.dispatch(updates)
    }
    pub fn import(
        &mut self,
        id: PublicationId,
        key: HandoffKey,
        declaration_id: u64,
        packet: Original<'_>,
        submit: impl FnMut(Recipient, Original<'_>),
    ) -> Result<Updates, Error> {
        self.import_at(u64::MAX, id, key, declaration_id, packet, submit)
    }
    pub(in crate::cluster::fabric) fn import_at(
        &mut self,
        frontier: u64,
        id: PublicationId,
        key: HandoffKey,
        declaration_id: u64,
        packet: Original<'_>,
        submit: impl FnMut(Recipient, Original<'_>),
    ) -> Result<Updates, Error> {
        let mut updates = Updates::default();
        if self.handoff(key.remote) == Some(key) {
            self.forward(
                frontier,
                id,
                Ingress::Handoff(key, declaration_id, packet),
                submit,
                &mut updates,
            );
        }
        self.dispatch(updates)
    }
    pub(super) fn relay(&mut self, arrival: Arrival, updates: &mut Updates) {
        let mut recipients = Vec::new();
        self.forward(
            u64::MAX,
            arrival.id,
            Ingress::Peer(&arrival),
            |recipient, _| recipients.push(recipient),
            updates,
        );
        if !recipients.is_empty() {
            updates.0.push(Output::Media(Media {
                arrival,
                recipients,
            }));
        }
    }
    fn forward(
        &mut self,
        frontier: u64,
        id: PublicationId,
        input: Ingress<'_>,
        mut submit: impl FnMut(Recipient, Original<'_>),
        updates: &mut Updates,
    ) {
        if self.demands.upstream(id).is_none()
            && !(matches!(input, Ingress::Publisher(_))
                && self.declarations.registration(id).is_some())
        {
            return;
        }
        let context = self.admission.entry(id).or_insert_with(|| Context::new(id));
        let dispatch = match input {
            Ingress::Publisher(packet) => {
                context.local(&self.declarations, &self.demands, packet, self.budget)
            }
            Ingress::Peer(arrival) => {
                context.network(&self.declarations, &self.demands, arrival, self.budget)
            }
            Ingress::Handoff(key, serial, packet) => context.handoff(
                &self.declarations,
                &self.demands,
                key.remote,
                serial,
                packet,
                self.budget,
            ),
        };
        let Some(dispatch) = dispatch else { return };
        let mut peers = Vec::new();
        dispatch.visit_at(frontier, |destination, packet, _| match destination {
            Destination::Local => self.edge.deliver_at(frontier, id, packet, |delivery| {
                submit(Recipient::Local(delivery), packet);
            }),
            Destination::Handoff {
                remote,
                declaration_id,
            } => {
                if let Some(key) = self.handoff(remote) {
                    submit(
                        Recipient::Handoff {
                            key,
                            declaration_id,
                        },
                        packet,
                    );
                }
            }
            Destination::Peer(work) => peers.push(work),
        });
        for work in peers {
            let key = work.key();
            match self.send(work) {
                Err(Error::Demand(error)) => updates.0.push(Output::Fence(error)),
                Ok(None) => self.collect_stops(key, updates),
                _ => {}
            }
        }
    }
}
