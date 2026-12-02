//! The DTLS datagram association behind the paced Link service.

use crate::{Error, PeerConfig};
use std::time::Instant;

pub(crate) use pulsebeam_dtls::Output;

pub(crate) struct Engine(Box<pulsebeam_dtls::Association>);

impl Engine {
    pub(crate) fn new(peer: &PeerConfig, now: Instant, limit: Option<u64>) -> Result<Self, Error> {
        let association = match peer {
            PeerConfig::Dtls(peer) => {
                #[cfg(any(test, feature = "test-utils"))]
                if let Some(limit) = limit {
                    return peer
                        .association_with_test_key_limit(now, limit)
                        .map(|engine| Self(Box::new(engine)));
                }
                peer.association(now)
            }
            PeerConfig::Fabric(peer) => peer.association(now, limit),
        }?;
        Ok(Self(Box::new(association)))
    }

    pub(crate) fn handle_packet(&mut self, packet: &[u8]) -> Result<(), Error> {
        self.0.handle_packet(packet).map_err(|_| Error::Security)
    }

    pub(crate) fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        self.0.handle_timeout(now).map_err(|_| Error::Security)
    }

    pub(crate) fn send_application_data(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.0
            .send_application_data(bytes)
            .map_err(|_| Error::Security)
    }

    pub(crate) fn poll_output<'a>(&mut self, buffer: &'a mut [u8]) -> Result<Output<'a>, Error> {
        self.0.poll_output(buffer).map_err(|_| Error::Security)
    }

    pub(crate) fn last_output_application_records(&self) -> usize {
        self.0.last_output_application_records()
    }

    pub(crate) fn close(&mut self) {
        self.0.close();
    }
}
