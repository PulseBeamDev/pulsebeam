//! Ordered Fabric v0 control records, independent of TLS read boundaries.

use std::num::{NonZeroU16, NonZeroU64};

use prost::Message;
use pulsebeam_core::{fabric::canonical::Budget, identity::PublicationId};

pub mod declaration;
pub mod demand;
pub mod edge;
pub mod interest;
pub mod provision;
pub mod routing;
pub mod session;
pub mod topology;

mod wire {
    tonic::include_proto!("pulsebeam.fabric.v0");
}

pub use wire::{Alive, Declare, Demand, Hello, Interest, Links, envelope::Body};

const MAX_BODY: usize = 65_536;
pub const MAX_FRAME: usize = 4 + MAX_BODY;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Length,
    Protobuf,
    MissingBody,
    InvalidHello,
    InvalidLinks,
    InvalidInterest,
    InvalidDeclare,
    InvalidDemand,
}

fn publication_id(bytes: &[u8]) -> Option<PublicationId> {
    PublicationId::try_from_bytes(bytes.try_into().ok()?).ok()
}

impl Declare {
    fn validate(&self) -> Result<PublicationId, Error> {
        if self.declaration_id == 0
            || self.origin == 0
            || !(96..=127).contains(&self.primary_pt)
            || !valid_name(&self.namespace_id, &self.key, false)
        {
            return Err(Error::InvalidDeclare);
        }
        publication_id(&self.publication_id).ok_or(Error::InvalidDeclare)
    }
}

fn ordered(ids: &[u64]) -> bool {
    !ids.contains(&0) && ids.iter().is_sorted_by(|a, b| a < b)
}

impl Links {
    fn validate(&self) -> Result<(), Error> {
        (self.owner != 0
            && self.incarnation != 0
            && self.serial != 0
            && ordered(&self.neighbor)
            && !self.neighbor.contains(&self.owner)
            && ordered(&self.attachment)
            && !self.attachment.contains(&self.owner)
            && (self.cost.is_empty() || self.cost.len() == self.neighbor.len())
            && self.cost.iter().all(|&c| u16::try_from(c).is_ok()))
        .then_some(())
        .ok_or(Error::InvalidLinks)
    }
}

fn valid_namespace(namespace: &str) -> bool {
    (1..=128).contains(&namespace.len()) && !namespace.contains('\0')
}

fn valid_name(namespace: &str, key: &str, expression: bool) -> bool {
    valid_namespace(namespace)
        && (1..=1024).contains(&key.len())
        && !key.contains('\0')
        && key.split('/').all(|part| {
            !part.is_empty()
                && if expression {
                    part == "**" || !part.contains("**")
                } else {
                    !part.contains('*')
                }
        })
}

// Only record-local constraints belong here. The session owner checks the
// roster, freshness, live declarations and SSRC allocation in stream order.
fn validate(body: &Body) -> Result<(), Error> {
    match body {
        Body::Hello(h) => {
            let limit = u16::try_from(h.receive_limit).map_err(|_| Error::InvalidHello)?;
            if h.version != 0
                || h.node == 0
                || !(1..=65535).contains(&h.udp_port)
                || Budget::new(limit).is_err()
            {
                return Err(Error::InvalidHello);
            }
            Ok(())
        }
        Body::Alive(_) => Ok(()),
        Body::Links(l) => l.validate(),
        Body::Interest(i) => (i.owner != 0
            && (i.publication_id.is_empty() || publication_id(&i.publication_id).is_some())
            && valid_name(&i.namespace_id, &i.expression, i.publication_id.is_empty()))
        .then_some(())
        .ok_or(Error::InvalidInterest),
        Body::Declare(d) => d.validate().map(|_| ()),
        Body::Demand(d) => (d.declaration_id != 0)
            .then_some(())
            .ok_or(Error::InvalidDemand),
    }
}

pub fn encode(body: Body) -> Result<Vec<u8>, Error> {
    validate(&body)?;
    let message = wire::Envelope { body: Some(body) };
    let len = message.encoded_len();
    if len > MAX_BODY {
        return Err(Error::Length);
    }
    let mut frame = Vec::with_capacity(len.checked_add(4).ok_or(Error::Length)?);
    frame.extend_from_slice(&u32::try_from(len).map_err(|_| Error::Length)?.to_be_bytes());
    message.encode(&mut frame).map_err(|_| Error::Protobuf)?;
    Ok(frame)
}

/// One ordered input stream. Construct with the identity verified by TLS,
/// the provisioned peer port and the common fabric ceiling.
pub struct Inbound {
    expected: Option<(NonZeroU64, NonZeroU16, Budget)>,
}

impl Inbound {
    pub fn new(peer: NonZeroU64, port: NonZeroU16, ceiling: Budget) -> Self {
        Self {
            expected: Some((peer, port, ceiling)),
        }
    }

    /// Consume exactly one complete record. On `None` retain the input and append
    /// more bytes, up to `MAX_FRAME`. Any error is terminal for this stream.
    pub fn receive(&mut self, input: &mut &[u8]) -> Result<Option<Body>, Error> {
        let Some(body) = decode(input)? else {
            return Ok(None);
        };
        self.accept(body).map(Some)
    }

    fn accept(&mut self, body: Body) -> Result<Body, Error> {
        match (self.expected, &body) {
            (Some((peer, port, ceiling)), Body::Hello(hello))
                if hello.node == peer.get()
                    && hello.udp_port == u32::from(port.get())
                    && usize::try_from(hello.receive_limit)
                        .is_ok_and(|limit| limit >= ceiling.bytes()) =>
            {
                self.expected = None;
            }
            (Some(_), _) | (None, Body::Hello(_)) => return Err(Error::InvalidHello),
            (None, _) => {}
        }
        Ok(body)
    }
}

fn decode(input: &mut &[u8]) -> Result<Option<Body>, Error> {
    let Some((prefix, rest)) = input.split_first_chunk::<4>() else {
        return Ok(None);
    };
    let len = usize::try_from(u32::from_be_bytes(*prefix)).map_err(|_| Error::Length)?;
    if !(1..=MAX_BODY).contains(&len) {
        return Err(Error::Length);
    }
    let Some((bytes, tail)) = rest.split_at_checked(len) else {
        return Ok(None);
    };
    let body = decode_body(bytes)?;
    *input = tail;
    Ok(Some(body))
}

fn decode_body(bytes: &[u8]) -> Result<Body, Error> {
    let body = wire::Envelope::decode(bytes)
        .map_err(|_| Error::Protobuf)?
        .body
        .ok_or(Error::MissingBody)?;
    validate(&body)?;
    Ok(body)
}

#[cfg(test)]
mod tests;
