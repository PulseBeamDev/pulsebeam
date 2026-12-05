use std::num::NonZeroU32;

use pulsebeam_core::fabric::{Profile, WireError, wan::Window};
use pulsebeam_fabric::wan::{
    NetworkPacket, OwnedPacket,
    service::{SocketHooks, SocketObserver, SocketPath},
};
use pulsebeam_link::wan::{Ecn, Purpose};

use crate::sim_metrics::{self, wan_repair};

pub(super) const HOOKS: SocketHooks = SocketHooks {
    observer: Some(&Observer),
    opus_rejected: Some(opus_rejected),
    routing_counter: Some(sim_metrics::record_routing_counter),
};

fn opus_rejected(packet: &OwnedPacket, error: &WireError) {
    sim_metrics::record_routing_counter("fabric_wan_opus_encode_rejected");
    tracing::debug!(?error, source_bytes = ?packet.source_protected_bytes(), plaintext_bytes = packet.wan_plaintext_len(), "WAN Opus encoding rejected");
}

struct Observer;

impl SocketObserver for Observer {
    fn filter_datagram(
        &self,
        path: SocketPath,
        bytes: Box<[u8]>,
        ecn: Option<Ecn>,
        route: &dyn Fn(NonZeroU32) -> Option<(Window, Purpose)>,
    ) -> Option<Box<[u8]>> {
        let SocketPath {
            association,
            local,
            peer,
        } = path;
        let edge = (peer.ip(), local.ip());
        let media_probe = wan_repair::active(peer, local);
        let protected_probe = wan_repair::protected_edge(peer, local);
        if !media_probe && !protected_probe && !sim_metrics::wan_data_loss_armed(edge) {
            return Some(bytes);
        }
        let [0x80 | 0x90, pt, hi, lo, t0, t1, t2, t3, a, b, c, d, ..] = bytes.as_ref() else {
            return Some(bytes);
        };
        if !(96..=103).contains(&(pt & 0x7f)) {
            return Some(bytes);
        }
        let Some(label) = NonZeroU32::new(u32::from_be_bytes([*a, *b, *c, *d])) else {
            return Some(bytes);
        };
        let Some((window, purpose)) = route(label) else {
            return Some(bytes);
        };
        let Ok(position) = window.position(u16::from_be_bytes([*hi, *lo])) else {
            return Some(bytes);
        };
        let repair = matches!(purpose, Purpose::Repair { .. });
        match window.profile() {
            Profile::Opus | Profile::Vp9 if media_probe => {
                let timestamp = u32::from_be_bytes([*t0, *t1, *t2, *t3]);
                wan_repair::filter(association, bytes, ecn, window, position, timestamp, repair)
            }
            Profile::H264
                if protected_probe
                    && wan_repair::protected_loss((peer, local), association, position, repair) =>
            {
                None
            }
            Profile::Data if !repair && sim_metrics::drop_wan_live_data(edge, position) => None,
            _ => Some(bytes),
        }
    }

    fn release_datagram(&self, path: SocketPath) -> Option<(Box<[u8]>, Option<Ecn>)> {
        if wan_repair::active(path.peer, path.local) {
            wan_repair::release_original(path.association)
        } else {
            None
        }
    }

    fn authenticated(
        &self,
        path: SocketPath,
        purpose: Purpose,
        window: Window,
        position: u64,
        packet: &OwnedPacket,
    ) {
        if window.profile() == Profile::Data && matches!(purpose, Purpose::Repair { .. }) {
            sim_metrics::record_wan_data_repair((path.peer.ip(), path.local.ip()), position);
        }
        if wan_repair::active(path.peer, path.local) {
            wan_repair::authenticated(path.association, window, position, packet);
        }
    }

    fn live_received(&self, path: SocketPath, packet: &NetworkPacket) {
        if packet.window.profile() == Profile::Data {
            sim_metrics::record_wan_live_data(
                path.peer.ip(),
                path.local.ip(),
                packet.position,
                packet.packet.header().timestamp,
            );
        }
    }
}
