use super::{Sender, media_extension_id, sender_extension_form};
use crate::{RtpBinding, RtpExtension, RtpExtensionForm, RtpWrite};
pub(super) use pulsebeam_core::rtp_wire::PacketLayout;
use pulsebeam_core::rtp_wire::{ABS_CAPTURE_TIME_URI, valid_absolute_capture_time};

/// The generated elements are the same for admission and serialization.
#[derive(Clone, Copy)]
pub(super) struct Header<'a> {
    mid: Option<(u8, &'a [u8])>,
    rid: Option<(u8, &'a [u8])>,
    twcc: Option<u8>,
    form: RtpExtensionForm,
}

impl<'a> Header<'a> {
    pub(super) fn sender(sender: &'a Sender, repair: bool, emit_mid: bool) -> Self {
        let facts = &sender.facts;
        let rid = if repair {
            sender.repaired_rid_extension_id
        } else {
            sender.rid_extension_id
        };
        Self {
            mid: facts
                .mid_extension_id
                .filter(|_| emit_mid)
                .map(|id| (id, facts.mid.as_bytes())),
            rid: rid.zip(sender.rid.as_deref().map(str::as_bytes)),
            twcc: facts.twcc_extension_id,
            form: sender_extension_form(sender),
        }
    }

    pub(super) fn elements(
        self,
        twcc: Option<&'a [u8; 2]>,
    ) -> impl Iterator<Item = (u8, &'a [u8])> + Clone {
        self.mid.into_iter().chain(self.rid).chain(
            self.twcc
                .zip(twcc)
                .map(|(id, value)| (id, value.as_slice())),
        )
    }

    pub(super) fn layout(
        self,
        payload: usize,
        forwarded: impl Iterator<Item = (u8, usize)> + Clone,
    ) -> Option<PacketLayout> {
        let generated = self
            .elements(Some(&[0; 2]))
            .map(|(id, value)| (id, value.len()));
        PacketLayout::new(payload, forwarded.chain(generated), self.form)
    }

    fn media(
        self,
        payload: usize,
        repair: bool,
        extensions: &[RtpExtension],
        id: impl Fn(&str) -> Option<u8> + Clone,
    ) -> Option<PacketLayout> {
        for (index, value) in extensions.iter().enumerate() {
            id(&value.uri)?;
            if extensions
                .iter()
                .take(index)
                .any(|other| other.uri == value.uri)
                || value.uri.as_ref() == ABS_CAPTURE_TIME_URI
                    && !valid_absolute_capture_time(&value.value)
                || value.uri.as_ref() == crate::negotiation::PLAYOUT_DELAY_URI
                    && value.value.len() != 3
            {
                return None;
            }
        }
        self.layout(
            payload.checked_add(if repair { size_of::<u16>() } else { 0 })?,
            extensions
                .iter()
                .filter_map(|value| id(&value.uri).map(|id| (id, value.value.len()))),
        )
    }
}

pub(super) fn original(sender: &Sender, media: &RtpWrite, emit_mid: bool) -> Option<PacketLayout> {
    Header::sender(sender, false, emit_mid).media(
        media.payload.len(),
        false,
        &media.extensions,
        |uri| media_extension_id(sender, uri),
    )
}

pub(super) fn repair(sender: &Sender, media: &RtpWrite, emit_mid: bool) -> Option<PacketLayout> {
    Header::sender(sender, true, emit_mid).media(
        media.payload.len(),
        true,
        &media.extensions,
        |uri| media_extension_id(sender, uri),
    )
}

impl RtpBinding {
    /// Payload safe for both primary and RTX on a proposed managed UDP binding,
    /// including MID and the full GCM tag before keys are available. The live
    /// writer also checks the selected path and negotiated protection.
    pub fn udp_payload_budget(
        &self,
        primary: u32,
        extensions: &[RtpExtension],
        max_udp_bytes: usize,
    ) -> Option<usize> {
        use pulsebeam_core::fabric::{MAX_UDP_PAYLOAD_BYTES, SRTP_GCM_TAG_BYTES};
        let encoding = self
            .encodings
            .iter()
            .find(|encoding| encoding.primary == primary)?;
        let id = |uri: &str| {
            self.extensions
                .iter()
                .find(|item| item.uri == uri)
                .map(|item| item.id)
        };
        let form = RtpExtensionForm::negotiated(
            self.extmap_allow_mixed.unwrap_or(false),
            &self.mid,
            encoding.rid.as_deref(),
            self.extensions.iter().map(|item| item.id),
        );
        let mid = id(crate::MID_EXTENSION)?;
        let measure = |repair| {
            let rid_uri = if repair {
                crate::REPAIRED_RID_EXTENSION
            } else {
                crate::RID_EXTENSION
            };
            let header = Header {
                form,
                mid: Some((mid, self.mid.as_bytes())),
                rid: match &encoding.rid {
                    Some(rid) => Some((id(rid_uri)?, rid.as_bytes())),
                    None => None,
                },
                twcc: crate::negotiation::TWCC_URIS.into_iter().find_map(id),
            };
            header
                .media(0, repair, extensions, |uri| {
                    id(uri).filter(|_| crate::negotiation::forward_extension(uri))
                })
                .map(PacketLayout::wire_bytes)
        };
        let mut overhead = measure(false)?;
        if self.codec.repair_payload_type.is_some() {
            overhead = overhead.max(measure(true)?);
        }
        max_udp_bytes
            .min(usize::from(MAX_UDP_PAYLOAD_BYTES))
            .checked_sub(SRTP_GCM_TAG_BYTES)?
            .checked_sub(overhead)
    }
}
