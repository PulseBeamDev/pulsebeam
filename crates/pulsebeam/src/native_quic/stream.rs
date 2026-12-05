use std::{num::NonZeroU64, time::Instant};

use pulsebeam_agent_quic::{
    data_bindings::FabricOffer,
    frame::Kind,
    records::{Denial, Renew, RenewResult, encode_admit_result},
    transport::{
        control::{Read, Write},
        server::ServerAssociation,
    },
};
use pulsebeam_proto::state::{NativeDataControl, codec::decode_data_control_frame};

use crate::control::api::creation::Delivery;

pub(crate) enum Input {
    State(Vec<u8>),
    Data(NativeDataControl),
    Renew { revision: NonZeroU64, token: String },
}

pub(crate) enum Record {
    Admit(Delivery),
    Renew(RenewResult),
    State(Vec<u8>),
    Data(Vec<u8>),
}

pub(crate) enum Progress {
    Idle,
    Opened(FabricOffer),
    State,
    Renew,
    Data,
}

#[derive(Default)]
pub(crate) struct Stream {
    denying: bool,
}

impl Stream {
    pub(crate) fn read<A: Copy + Eq>(
        &mut self,
        association: &mut ServerAssociation<A>,
        now: Instant,
    ) -> Result<Option<Input>, ()> {
        if !association.is_admitted() || !association.application_ready() {
            return Ok(None);
        }
        let frame = match association.read_control(now).map_err(|_| ())? {
            Read::Pending => return Ok(None),
            Read::Frame(frame) => frame,
            Read::Finished => return Err(()),
        };
        let input = match frame.kind {
            Kind::ClientState => Input::State(frame.body),
            Kind::DataControl => Input::Data(
                decode_data_control_frame(&frame.body)
                    .ok_or(())?
                    .map_err(|_| ())?,
            ),
            Kind::Renew => {
                let renew = Renew::decode(&frame.body).map_err(|_| ())?;
                Input::Renew {
                    revision: renew.revision,
                    token: renew.token.to_owned(),
                }
            }
            _ => return Err(()),
        };
        Ok(Some(input))
    }

    pub(crate) fn deny<A: Copy + Eq>(
        &mut self,
        association: &mut ServerAssociation<A>,
        denial: Denial,
    ) -> Result<(), ()> {
        let bytes = encode_admit_result(Err(denial)).map_err(|_| ())?;
        association
            .offer_control_authorized(Kind::AdmitResult, &bytes, None)
            .map_err(|_| ())?;
        self.denying = true;
        Ok(())
    }

    pub(crate) fn offer<A: Copy + Eq>(
        &mut self,
        association: &mut ServerAssociation<A>,
        record: Record,
        authority: A,
    ) -> Result<(), ()> {
        let (kind, bytes): (Kind, &[u8]);
        let renewal;
        match &record {
            Record::Admit(reply) => (kind, bytes) = (Kind::AdmitResult, reply.as_ref()),
            Record::Renew(result) => {
                renewal = result.encode();
                (kind, bytes) = (Kind::RenewResult, &renewal);
            }
            Record::State(body) => (kind, bytes) = (Kind::ServerState, body),
            Record::Data(body) => (kind, bytes) = (Kind::DataControl, body),
        }
        association
            .offer_control_authorized(kind, bytes, Some(authority))
            .map_err(|_| ())
    }

    pub(crate) fn flush<A: Copy + Eq>(
        &mut self,
        association: &mut ServerAssociation<A>,
        now: Instant,
    ) -> Result<Progress, ()> {
        match association.write_control(now).map_err(|_| ())? {
            Write::Pending | Write::Empty => Ok(Progress::Idle),
            Write::Admitted {
                kind: Kind::AdmitResult,
                ..
            } if self.denying => Ok(Progress::Idle),
            Write::Admitted {
                kind: Kind::AdmitResult,
                ..
            } => {
                if !association.finish_admission() {
                    return Err(());
                }
                association.peer_fabric().map(Progress::Opened).ok_or(())
            }
            Write::Admitted {
                kind: Kind::ServerState,
                ..
            } => Ok(Progress::State),
            Write::Admitted {
                kind: Kind::RenewResult,
                ..
            } => Ok(Progress::Renew),
            Write::Admitted {
                kind: Kind::DataControl,
                ..
            } => Ok(Progress::Data),
            _ => Err(()),
        }
    }
}
