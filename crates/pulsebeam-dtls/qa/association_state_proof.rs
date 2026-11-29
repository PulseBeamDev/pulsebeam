#[path = "association_output.rs"]
mod association_output;

use association_output::{
    AssociationOutput, Delivery, Effect, EngineResult, ExportPolicy, Rejection,
};

// These are opaque local result discriminants and payload labels, not crypto.
#[derive(Clone, Copy, Eq, PartialEq, kani::Arbitrary)]
enum Policy {
    Datagrams,
    Srtp,
    FabricWan,
}

#[derive(Clone, Copy, Eq, PartialEq, kani::Arbitrary)]
enum Op {
    PinMatch,
    PinMismatch,
    Handshake,
    Negotiated { material: bool, aes256: bool },
    Application,
    Datagram,
    Timeout,
    BufferTooSmall,
    CloseNotify,
    Unsupported,
    Discard,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Observed {
    Connected,
    Export(bool, bool),
    Delivered(Op),
    Progress,
    Closed,
    Rejected(Rejection),
}

fn observe(state: &mut AssociationOutput<bool, bool>, op: Op) -> (bool, Observed) {
    let mut consumed = false;
    let effect = state.poll(|| {
        consumed = true;
        Ok(match op {
            Op::PinMatch | Op::PinMismatch => EngineResult::PeerPin {
                matched: op == Op::PinMatch,
            },
            Op::Handshake => EngineResult::HandshakeComplete,
            Op::Negotiated { material, aes256 } => EngineResult::SrtpExport(material, aes256),
            Op::Application => EngineResult::Deliver(Delivery::Application(())),
            Op::Datagram => EngineResult::Deliver(Delivery::Datagram(())),
            Op::Timeout => EngineResult::Deliver(Delivery::Timeout(())),
            Op::BufferTooSmall => EngineResult::Deliver(Delivery::BufferTooSmall { needed: 23 }),
            Op::CloseNotify => EngineResult::CloseNotify,
            Op::Unsupported | Op::Discard => return Err(Rejection::UnsupportedOutput),
        })
    });
    let output = match effect {
        Ok(Effect::Connected) => Observed::Connected,
        Ok(Effect::Export(material, profile)) => Observed::Export(material, profile),
        Ok(Effect::Deliver(delivery)) => Observed::Delivered(match delivery {
            Delivery::Application(()) => Op::Application,
            Delivery::Datagram(()) => Op::Datagram,
            Delivery::Timeout(()) => Op::Timeout,
            Delivery::BufferTooSmall { needed: 23 } => Op::BufferTooSmall,
            Delivery::BufferTooSmall { .. } => Op::Unsupported,
        }),
        Ok(Effect::Progress) => Observed::Progress,
        Ok(Effect::Closed) => Observed::Closed,
        Err(rejection) => Observed::Rejected(rejection),
    };
    (consumed, output)
}

#[kani::proof]
fn association_poll_authority() {
    let policy: Policy = kani::any();
    let mut shipped = AssociationOutput::new(match policy {
        Policy::Datagrams => ExportPolicy::Disabled,
        Policy::Srtp => ExportPolicy::Negotiated,
        Policy::FabricWan => ExportPolicy::Exact(true),
    });
    // Contract facts are derived from consumed results, never from the shipping fold.
    let mut pin = false;
    let mut handshake = false;
    let mut offer = None;
    let mut exported = false;
    let mut terminal = false;
    let mut seen_connected = false;
    let mut seen_export = false;
    let mut consistent = !shipped.is_connected() && shipped.negotiated_srtp_profile().is_none();
    let mut early_offer_exported = false;
    let mut mismatch_with_offer = false;
    let mut mismatch_stays_closed = false;
    let mut close_with_offer = false;
    let mut discard_before_export = false;
    let mut duplicate_profile = false;
    let mut rejected_wan_profile = false;
    let mut premature_application = false;
    let mut duplicate_handshake = false;
    let mut early_offer = false;

    for _ in 0..6 {
        let op: Op = kani::any();
        let ready =
            !terminal && pin && handshake && (policy == Policy::Datagrams || offer.is_some());
        let waiting = offer.is_some() && !exported;
        let mut expected_consumed = false;
        let (consumed, actual) = if op == Op::Discard {
            // The same discard primitive backs immediate close and protocol errors.
            shipped.close();
            observe(&mut shipped, Op::Handshake)
        } else {
            observe(&mut shipped, op)
        };
        mismatch_stays_closed |=
            mismatch_with_offer && op != Op::Discard && !consumed && actual == Observed::Closed;
        let expected = if op == Op::Discard || terminal {
            discard_before_export |=
                op == Op::Discard && ready && waiting && actual == Observed::Closed;
            terminal = true;
            Observed::Closed
        } else if let Some((material, profile)) = offer.filter(|_| ready && waiting) {
            exported = true;
            early_offer_exported |= early_offer && actual == Observed::Export(material, profile);
            Observed::Export(material, profile)
        } else {
            expected_consumed = true;
            let rejection = match op {
                Op::PinMismatch => Some(Rejection::PeerMismatch),
                Op::Application if !ready => Some(Rejection::NotConnected),
                Op::Unsupported => Some(Rejection::UnsupportedOutput),
                Op::Negotiated { aes256: false, .. } if policy == Policy::FabricWan => {
                    Some(Rejection::WrongSrtpProfile)
                }
                Op::Negotiated { .. } if offer.is_some() => Some(Rejection::UnsupportedOutput),
                _ => None,
            };
            if let Some(rejection) = rejection {
                terminal = true;
                if actual == Observed::Rejected(rejection) {
                    mismatch_with_offer |= op == Op::PinMismatch && waiting;
                    duplicate_profile |= matches!(op, Op::Negotiated { .. })
                        && rejection == Rejection::UnsupportedOutput;
                    rejected_wan_profile |= rejection == Rejection::WrongSrtpProfile;
                    premature_application |= rejection == Rejection::NotConnected;
                }
                Observed::Rejected(rejection)
            } else {
                match op {
                    Op::CloseNotify => {
                        terminal = true;
                        close_with_offer |= waiting && actual == Observed::Closed;
                        Observed::Closed
                    }
                    Op::Application | Op::Datagram | Op::Timeout | Op::BufferTooSmall => {
                        Observed::Delivered(op)
                    }
                    _ => {
                        if let Op::Negotiated { material, aes256 } = op
                            && policy != Policy::Datagrams
                        {
                            offer = Some((material, aes256));
                            early_offer = !pin && !handshake && actual == Observed::Progress;
                        }
                        duplicate_handshake |=
                            op == Op::Handshake && ready && actual == Observed::Progress;
                        pin |= op == Op::PinMatch;
                        handshake |= op == Op::Handshake;
                        if !ready
                            && pin
                            && handshake
                            && (policy == Policy::Datagrams || offer.is_some())
                        {
                            Observed::Connected
                        } else {
                            Observed::Progress
                        }
                    }
                }
            }
        };
        if actual == Observed::Connected {
            consistent &= !seen_connected;
            seen_connected = true;
        }
        if matches!(actual, Observed::Export(..)) {
            consistent &= seen_connected && !seen_export;
            seen_export = true;
        }
        let ready =
            !terminal && pin && handshake && (policy == Policy::Datagrams || offer.is_some());
        let profile = offer.filter(|_| ready).map(|(_, profile)| profile);
        consistent &= consumed == expected_consumed
            && actual == expected
            && shipped.is_connected() == ready
            && shipped.negotiated_srtp_profile() == profile;
    }

    kani::cover!(early_offer_exported, "pre-auth offer later exported");
    kani::cover!(
        mismatch_stays_closed,
        "pin mismatch discards pending offer and stays closed"
    );
    kani::cover!(close_with_offer, "peer close with pending offer");
    kani::cover!(
        discard_before_export,
        "local discard after Connected before export"
    );
    kani::cover!(duplicate_profile, "repeated negotiation fails closed");
    kani::cover!(rejected_wan_profile, "wrong WAN profile fails closed");
    kani::cover!(premature_application, "premature application fails closed");
    kani::cover!(duplicate_handshake, "repeated handshake after Connected");
    kani::assert(
        consistent,
        "Association poll agrees with the authority contract",
    );
}
