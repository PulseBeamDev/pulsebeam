use super::{
    Sender, media_extension_id, repair_header_extensions, retains_repair_extension,
    sender_extension_form,
};
use crate::RtpWrite;
pub(super) use pulsebeam_core::rtp_wire::PacketLayout;

pub(super) fn original(sender: &Sender, media: &RtpWrite, emit_mid: bool) -> Option<PacketLayout> {
    use pulsebeam_core::rtp_wire::{ABS_CAPTURE_TIME_URI, valid_absolute_capture_time};
    for (index, value) in media.extensions.iter().enumerate() {
        if media_extension_id(sender, &value.uri).is_none()
            || media
                .extensions
                .iter()
                .take(index)
                .any(|other| other.uri == value.uri)
            || value.uri.as_ref() == ABS_CAPTURE_TIME_URI
                && !valid_absolute_capture_time(&value.value)
            || value.uri.as_ref() == crate::negotiation::PLAYOUT_DELAY_URI && value.value.len() != 3
        {
            return None;
        }
    }
    let forwarded = media.extensions.iter().filter_map(|value| {
        media_extension_id(sender, &value.uri).map(|id| (id, value.value.len()))
    });
    let mid = sender
        .facts
        .mid_extension_id
        .filter(|_| emit_mid)
        .map(|id| (id, sender.facts.mid.len()));
    let rid_id = if sender.ssrc == sender.rtx_ssrc {
        sender.repaired_rid_extension_id
    } else {
        sender.rid_extension_id
    };
    let rid = rid_id
        .zip(sender.rid.as_ref())
        .map(|(id, rid)| (id, rid.len()));
    let twcc = sender.facts.twcc_extension_id.map(|id| (id, 2));
    PacketLayout::new(
        media.payload.len(),
        forwarded.chain(mid).chain(rid).chain(twcc),
        sender_extension_form(sender),
    )
}

pub(super) fn repair(sender: &Sender, media: &RtpWrite, emit_mid: bool) -> Option<PacketLayout> {
    let forwarded = media.extensions.iter().filter_map(|value| {
        let id = media_extension_id(sender, &value.uri)?;
        retains_repair_extension(sender, id).then_some((id, value.value.len()))
    });
    PacketLayout::new(
        media.payload.len().checked_add(2)?,
        forwarded.chain(repair_header_extensions(sender, emit_mid)),
        sender_extension_form(sender),
    )
}
