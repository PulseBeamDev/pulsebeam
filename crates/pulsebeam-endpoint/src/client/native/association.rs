use crate::client::{EndpointRtc, NegotiatorError, TransportSetup};
use pulsebeam_proto::native::{AssociationRole, ControlBinding, UdpAssociation};

use pulsebeam_rtc::{
    AcceptError, ConnectionEntropy, LocalCandidate, LocalIceCredentials, UdpRtpBootstrap,
    UdpRtpControl, UdpRtpParameters, UdpRtpRole,
};
pub fn answer(
    setup: TransportSetup<'_>,
    offer: UdpAssociation,
    capabilities: pulsebeam_rtc::RtpCapabilities,
    mut next_ssrc: impl FnMut() -> u32,
) -> Result<(EndpointRtc, UdpAssociation, ControlBinding), NegotiatorError> {
    let TransportSetup {
        credentials: creds,
        candidates: local,
        at,
        seed,
    } = setup;
    if offer.role() != AssociationRole::Client {
        return Err(NegotiatorError::InvalidOffer("invalid Native role".into()));
    }
    let (ufrag, password, fingerprint, candidates) = offer.into_parameters();
    let peer = UdpRtpParameters {
        ice: LocalIceCredentials::new(ufrag, password)
            .map_err(|_| NegotiatorError::InvalidOffer("invalid Native ICE credentials".into()))?,
        candidates,
        fingerprint,
    };
    let local_credentials = LocalIceCredentials::new(creds.ufrag, creds.pass)
        .map_err(NegotiatorError::Initialization)?;
    let local_candidates = local
        .iter()
        .filter_map(|candidate| match *candidate {
            LocalCandidate::Udp(addr) => Some(addr),
            LocalCandidate::TcpPassive(_) => None,
        })
        .collect();
    let bootstrap = UdpRtpBootstrap::prepare(
        local_candidates,
        Some(local_credentials),
        Default::default(),
        ConnectionEntropy::new(seed),
    )
    .map_err(NegotiatorError::Initialization)?;
    let local = bootstrap.parameters();
    let answer = UdpAssociation::new(
        AssociationRole::Edge,
        local.ice.ufrag().to_owned(),
        local.ice.password().to_owned(),
        local.fingerprint,
        local.candidates.clone(),
    )
    .map_err(|_| NegotiatorError::InvalidResources)?;
    let mut ssrcs = [0; 4];
    let mut used = std::collections::BTreeSet::new();
    for ssrc in &mut ssrcs {
        *ssrc = (0..8)
            .map(|_| next_ssrc())
            .find(|value| *value != 0 && used.insert(*value))
            .ok_or(NegotiatorError::InvalidResources)?;
    }
    let [client_primary, client_repair, edge_primary, edge_repair] = ssrcs;
    let control = ControlBinding {
        client: [client_primary, client_repair],
        edge: [edge_primary, edge_repair],
        payload_type: ControlBinding::PRIMARY_PT,
        repair_payload_type: ControlBinding::REPAIR_PT,
        mid_extension_id: super::rtp::MID_EXTENSION_ID,
    };
    let connection = bootstrap
        .connect_with_control(
            peer,
            UdpRtpRole::Edge,
            capabilities,
            UdpRtpControl {
                client: control.client,
                edge: control.edge,
                payload_type: control.payload_type,
                repair_payload_type: control.repair_payload_type,
                mid_extension_id: control.mid_extension_id,
            },
            at,
        )
        .map_err(|error| match error {
            AcceptError::InvalidConfiguration => {
                NegotiatorError::InvalidOffer("invalid Native association".into())
            }
            other => NegotiatorError::from_accept(other),
        })?;

    Ok((connection.into(), answer, control))
}
