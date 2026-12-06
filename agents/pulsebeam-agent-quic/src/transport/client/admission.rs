use std::{mem, time::Instant};

use pulsebeam_core::fabric::Profile;

use crate::{
    data_bindings::FabricOffer,
    frame::{self, Direction, Kind, Phase},
    quiche_driver::ConnectionDriver,
    records::{Admit, Denial, decode_admit_result},
    transport::{
        APPLICATION_DATAGRAM_BYTES, Readiness,
        control::{self, ControlFrames, Read, Write},
    },
};

#[derive(Debug, PartialEq, Eq)]
pub struct Admission {
    pub connection: [u8; 16],
    pub participant: String,
    pub room: Option<String>,
    pub capabilities: Vec<u8>,
    pub fabric: FabricOffer,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AdmissionError {
    Expired,
    Transport(Readiness),
    Control(control::Error),
    Record(frame::Error),
    Denied(Denial),
    UnexpectedResult,
    Finished,
}

enum Stage {
    Handshake(Vec<u8>),
    Writing(ControlFrames),
    Reading(ControlFrames),
    Finished,
}

/// One admission attempt bound to one association. The deadline includes TLS and
/// the full application response; application I/O is unavailable before Accept.
pub struct ClientAdmission {
    stage: Stage,
    deadline: Instant,
    room: Option<String>,
    fabric: FabricOffer,
    expected_fabric: Option<FabricOffer>,
    request_kind: Kind,
}

impl ClientAdmission {
    pub fn new(admit: &Admit<'_>, deadline: Instant) -> Result<Self, AdmissionError> {
        Ok(Self {
            stage: Stage::Handshake(admit.encode().map_err(AdmissionError::Record)?),
            deadline,
            room: admit.room.map(str::to_owned),
            fabric: admit.fabric,
            expected_fabric: None,
            request_kind: Kind::Admit,
        })
    }

    pub fn attach(
        ticket: [u8; 32],
        room: Option<String>,
        fabric: FabricOffer,
        deadline: Instant,
    ) -> Self {
        Self {
            stage: Stage::Handshake(ticket.to_vec()),
            deadline,
            room,
            fabric,
            expected_fabric: Some(fabric),
            request_kind: Kind::Attach,
        }
    }

    pub fn has_buffered_control<A>(&self, connection: &ConnectionDriver<A>) -> bool {
        matches!(self.stage, Stage::Reading(_)) && connection.control_readable()
    }

    pub fn deadline(&self) -> Instant {
        match &self.stage {
            Stage::Reading(control) => control
                .deadline()
                .map_or(self.deadline, |at| at.min(self.deadline)),
            _ => self.deadline,
        }
    }

    pub fn poll<A>(
        &mut self,
        connection: &mut ConnectionDriver<A>,
        now: Instant,
    ) -> Result<Option<(Admission, ControlFrames)>, AdmissionError> {
        let mut stage = mem::replace(&mut self.stage, Stage::Finished);
        if now >= self.deadline {
            return Err(AdmissionError::Expired);
        }
        if connection.is_closing() {
            return Err(AdmissionError::Transport(Readiness::Closed));
        }
        if let Stage::Handshake(body) = &stage
            && connection.is_established()
        {
            if connection.datagram_capacity() != Some(APPLICATION_DATAGRAM_BYTES) {
                return Err(AdmissionError::Transport(
                    Readiness::InsufficientDatagramBudget,
                ));
            }
            let mut control = ControlFrames::new(Direction::Client);
            control
                .offer(self.request_kind, body, Phase::Bootstrap)
                .map_err(AdmissionError::Control)?;
            stage = Stage::Writing(control);
        }
        if let Stage::Writing(mut control) = stage {
            stage = match control
                .write(connection, now)
                .map_err(AdmissionError::Control)?
            {
                Write::Admitted { kind, .. } if kind == self.request_kind => {
                    Stage::Reading(control)
                }
                Write::Pending => Stage::Writing(control),
                _ => return Err(AdmissionError::UnexpectedResult),
            };
        }
        if let Stage::Reading(mut control) = stage {
            match control
                .read(connection, Phase::Bootstrap, now)
                .map_err(AdmissionError::Control)?
            {
                Read::Pending => stage = Stage::Reading(control),
                Read::Frame(frame) if frame.kind == Kind::AdmitResult => {
                    let accepted = decode_admit_result(&frame.body)
                        .map_err(AdmissionError::Record)?
                        .map_err(AdmissionError::Denied)?;
                    if accepted.room != self.room.as_deref()
                        || self
                            .expected_fabric
                            .is_some_and(|fabric| fabric != accepted.fabric)
                        || self.fabric.bind(accepted.fabric, Profile::Data, 0).is_err()
                    {
                        return Err(AdmissionError::UnexpectedResult);
                    }
                    return Ok(Some((
                        Admission {
                            connection: accepted.connection,
                            participant: accepted.participant.to_owned(),
                            room: accepted.room.map(str::to_owned),
                            capabilities: accepted.capabilities.to_vec(),
                            fabric: accepted.fabric,
                        },
                        control,
                    )));
                }
                _ => return Err(AdmissionError::UnexpectedResult),
            }
        }
        if matches!(stage, Stage::Finished) {
            return Err(AdmissionError::Finished);
        }
        self.stage = stage;
        Ok(None)
    }
}
