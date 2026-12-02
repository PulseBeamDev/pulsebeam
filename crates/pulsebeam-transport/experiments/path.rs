//! Drive certificate-pinned DTLS/UDP with the simulated host's clock.
use pulsebeam_transport::{
    Credential, Error, NetworkClass, Peer, PeerRole, ReceiveTime, SendOutcome, Time, Transport,
};
use std::{net::SocketAddr, time::Instant};

pub(super) const POLL_BUDGET: usize = 256;

pub(super) fn dtls_sessions(origin: Instant, addresses: [SocketAddr; 2]) -> [Session; 2] {
    let credentials = [
        Credential::generate().unwrap(),
        Credential::generate().unwrap(),
    ];
    std::array::from_fn(|who| {
        let mut transport = Transport::new(Peer {
            endpoint: addresses[1 - who],
            credential: credentials[who].clone(),
            expected_peer: credentials[1 - who].fingerprint(),
            role: if who == 0 {
                PeerRole::Initiator
            } else {
                PeerRole::Responder
            },
            class: NetworkClass::Wan,
        })
        .unwrap();
        transport.start(Time(0), origin).unwrap();
        Session(transport)
    })
}

pub(super) struct Session(Transport);
impl Session {
    pub(super) fn ready(&self) -> bool {
        self.0.health().ready
    }

    pub(super) fn input_ready(&self) -> bool {
        self.0.input_ready()
    }

    pub(super) fn needs_progress(&self) -> bool {
        self.0.needs_progress()
    }

    pub(super) fn receive(&mut self, source: SocketAddr, bytes: &[u8], at: u64) {
        self.0
            .receive(
                source,
                bytes,
                ReceiveTime {
                    monotonic: Time(at * 1_000_000),
                    wall: None,
                },
            )
            .unwrap();
    }

    pub(super) fn submit(&mut self, bytes: &[u8]) -> Result<(), Error> {
        // The decode deadline measures delivery, not permission to expire queued media.
        self.0.try_submit([0; 4], bytes, Time(u64::MAX))
    }

    pub(super) fn encoder_target_bps(&self) -> u64 {
        self.0.health().encoder_target_bps
    }

    #[cfg(test)]
    pub(super) fn expired(&self) -> u64 {
        self.0.health().expired
    }

    pub(super) fn demand(&mut self, value: bool) {
        self.0.set_demand(value);
    }

    pub(super) fn poll(
        &mut self,
        at: u64,
        budget: usize,
        output: &mut Vec<Vec<u8>>,
        received: &mut Vec<Vec<u8>>,
    ) -> Result<(), Error> {
        self.0
            .poll(
                Time(at * 1_000_000),
                budget,
                |datagram| {
                    output.push(datagram.payload.to_vec());
                    SendOutcome::Accepted {
                        bytes: datagram.payload.len(),
                    }
                },
                |application| received.push(application.payload.to_vec()),
            )
            .map(|_| ())
    }
}
