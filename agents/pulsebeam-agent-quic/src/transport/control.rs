use std::time::{Duration, Instant};

#[cfg(test)]
use noq_proto::{Connection, Dir, ReadError, Side, StreamId, WriteError};

use crate::{
    frame::{self, Decoder, Direction, Frame, Kind, Phase},
    quiche_driver::{ConnectionDriver, Error as QuicError},
};

const PARTIAL_TIMEOUT: Duration = Duration::from_secs(5);
const READ_STEPS: usize = 3;

/// Ordered control framing and admission bookkeeping, independent of the
/// QUIC engine. The association owner controls phase and admission deadlines.
pub struct ControlFrames {
    outgoing: Direction,
    input: Decoder,
    partial_since: Option<Instant>,
    output: Option<Pending>,
}

struct Pending {
    encoded: Vec<u8>,
    offset: usize,
    kind: Kind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Frame(frame::Error),
    UnexpectedStream,
    StreamRead,
    StreamWrite,
    PartialTimeout,
    Backpressure,
}

pub enum Read {
    Pending,
    Frame(Frame),
    Finished,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Write {
    Empty,
    Pending,
    /// The whole frame entered the transport send window, not the socket or peer.
    Admitted {
        kind: Kind,
        at: Instant,
    },
}

impl ControlFrames {
    pub fn new(outgoing: Direction) -> Self {
        Self {
            outgoing,
            input: Decoder::default(),
            partial_since: None,
            output: None,
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.partial_since
            .and_then(|at| at.checked_add(PARTIAL_TIMEOUT))
    }

    pub(super) fn has_pending_write(&self) -> bool {
        self.output.is_some()
    }

    fn read_limit(&self, now: Instant) -> Result<usize, Error> {
        if self.deadline().is_some_and(|at| at <= now) {
            return Err(Error::PartialTimeout);
        }
        self.input.read_limit().map_err(Error::Frame)
    }

    fn push(
        &mut self,
        mut bytes: &[u8],
        phase: Phase,
        now: Instant,
    ) -> Result<Option<Frame>, Error> {
        let incoming = match self.outgoing {
            Direction::Client => Direction::Server,
            Direction::Server => Direction::Client,
        };
        self.partial_since.get_or_insert(now);
        let frame = self
            .input
            .push(&mut bytes, incoming, phase)
            .map_err(Error::Frame)?;
        if frame.is_some() {
            self.partial_since = None;
        }
        Ok(frame)
    }

    fn finish(&self) -> Result<Read, Error> {
        self.input.finish().map_err(Error::Frame)?;
        Ok(Read::Finished)
    }

    pub fn offer(&mut self, kind: Kind, body: &[u8], phase: Phase) -> Result<(), Error> {
        if self.output.is_some() {
            return Err(Error::Backpressure);
        }
        let encoded = frame::encode(kind, body, self.outgoing, phase).map_err(Error::Frame)?;
        self.output = Some(Pending {
            encoded,
            offset: 0,
            kind,
        });
        Ok(())
    }

    fn write_with(
        &mut self,
        now: Instant,
        write: impl FnOnce(&[u8]) -> Result<usize, Error>,
    ) -> Result<Write, Error> {
        let Some(pending) = self.output.as_mut() else {
            return Ok(Write::Empty);
        };
        let remaining = pending
            .encoded
            .get(pending.offset..)
            .ok_or(Error::StreamWrite)?;
        let count = write(remaining)?;
        if count > remaining.len() {
            return Err(Error::StreamWrite);
        }
        if count == remaining.len() {
            let kind = pending.kind;
            self.output = None;
            Ok(Write::Admitted { kind, at: now })
        } else {
            pending.offset = pending.offset.saturating_add(count);
            Ok(Write::Pending)
        }
    }

    /// At most one frame. If the bounded read turn leaves more input, the
    /// owner checks the connection's control readability before sleeping.
    pub fn read<A>(
        &mut self,
        connection: &mut ConnectionDriver<A>,
        phase: Phase,
        now: Instant,
    ) -> Result<Read, Error> {
        let mut scratch = [0; 2048];
        for _ in 0..READ_STEPS {
            let limit = self.read_limit(now)?.min(scratch.len());
            let out = scratch.get_mut(..limit).ok_or(Error::StreamRead)?;
            match connection.read_control(out) {
                Ok((len, fin)) => {
                    if len != 0 {
                        let bytes = out.get(..len).ok_or(Error::StreamRead)?;
                        if let Some(frame) = self.push(bytes, phase, now)? {
                            return Ok(Read::Frame(frame));
                        }
                    }
                    if fin {
                        return self.finish();
                    }
                    if len == 0 {
                        break;
                    }
                }
                Err(QuicError::Done | QuicError::InvalidStreamState(_)) => break,
                Err(_) => return Err(Error::StreamRead),
            }
        }
        Ok(Read::Pending)
    }

    pub fn write<A>(
        &mut self,
        connection: &mut ConnectionDriver<A>,
        now: Instant,
    ) -> Result<Write, Error> {
        self.write_authorized(connection, now, None)
    }

    pub(crate) fn write_authorized<A>(
        &mut self,
        connection: &mut ConnectionDriver<A>,
        now: Instant,
        authority: Option<A>,
    ) -> Result<Write, Error> {
        self.write_with(now, |remaining| {
            match connection.write_control_authorized(remaining, authority) {
                Ok(count) => Ok(count),
                Err(QuicError::Done | QuicError::StreamLimit) => Ok(0),
                Err(_) => Err(Error::StreamWrite),
            }
        })
    }
}

/// Noq test peer adapter for the production control framing.
#[cfg(test)]
pub struct ControlStream {
    id: StreamId,
    frames: ControlFrames,
}

#[cfg(test)]
impl ControlStream {
    pub fn open(connection: &mut Connection) -> Result<Option<Self>, Error> {
        if connection.side() != Side::Client {
            return Err(Error::UnexpectedStream);
        }
        connection
            .streams()
            .open(Dir::Bi)
            .map(|id| Self::new(id, Direction::Client))
            .transpose()
    }

    /// Only call after validating the transport profile and before redemption.
    pub fn accept(connection: &mut Connection) -> Result<Option<Self>, Error> {
        if connection.side() != Side::Server || connection.streams().accept(Dir::Uni).is_some() {
            return Err(Error::UnexpectedStream);
        }
        connection
            .streams()
            .accept(Dir::Bi)
            .map(|id| Self::new(id, Direction::Server))
            .transpose()
    }

    fn new(id: StreamId, outgoing: Direction) -> Result<Self, Error> {
        if id.initiator() != Side::Client || id.index() != 0 {
            return Err(Error::UnexpectedStream);
        }
        Ok(Self {
            id,
            frames: ControlFrames::new(outgoing),
        })
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.frames.deadline()
    }

    pub fn read(
        &mut self,
        connection: &mut Connection,
        phase: Phase,
        now: Instant,
    ) -> Result<Read, Error> {
        self.frames.read_limit(now)?;
        if connection.streams().accept(Dir::Bi).is_some()
            || connection.streams().accept(Dir::Uni).is_some()
        {
            return Err(Error::UnexpectedStream);
        }
        let mut stream = connection.recv_stream(self.id);
        let mut chunks = stream.read(true).map_err(|_| Error::StreamRead)?;
        let result = (|| {
            for _ in 0..READ_STEPS {
                match chunks.next(self.frames.read_limit(now)?) {
                    Ok(Some(chunk)) => {
                        if let Some(frame) = self.frames.push(&chunk.bytes, phase, now)? {
                            return Ok(Read::Frame(frame));
                        }
                    }
                    Ok(None) => return self.frames.finish(),
                    Err(ReadError::Blocked) => break,
                    Err(ReadError::Reset(_)) => return Err(Error::StreamRead),
                }
            }
            Ok(Read::Pending)
        })();
        let _ = chunks.finalize();
        result
    }

    pub fn offer(&mut self, kind: Kind, body: &[u8], phase: Phase) -> Result<(), Error> {
        self.frames.offer(kind, body, phase)
    }

    pub fn write(&mut self, connection: &mut Connection, now: Instant) -> Result<Write, Error> {
        self.frames.write_with(now, |remaining| {
            match connection.send_stream(self.id).write(remaining) {
                Ok(count) => Ok(count),
                Err(WriteError::Blocked) => Ok(0),
                Err(_) => Err(Error::StreamWrite),
            }
        })
    }
}
