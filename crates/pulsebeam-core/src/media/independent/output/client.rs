//! A single negotiated client target, independent of the three fabric slots.
use crate::dd::{
    DecodeTargetIndication::{Required, Switch},
    DependencyDescriptor, DependencyDescriptorWriter, FrameDependencyTemplate, MAX_DD_LEN,
    TemplateDependencyStructure,
};
use bytes::Bytes;
use std::sync::LazyLock;

#[derive(Debug, PartialEq, Eq)]
pub struct ClientPacket {
    pub payload: Bytes,
    pub marker: bool,
    pub descriptor: Option<Bytes>,
}

static STRUCTURE: LazyLock<TemplateDependencyStructure> = LazyLock::new(|| {
    let mut structure = TemplateDependencyStructure {
        decode_target_count: 1,
        ..Default::default()
    };
    let mut entry = FrameDependencyTemplate::default();
    entry.dtis.push(Switch);
    structure.templates.push(entry);
    let mut continuation = FrameDependencyTemplate::default();
    continuation.dtis.push(Required);
    continuation.frame_diffs.push(1);
    structure.templates.push(continuation);
    structure
});

pub(super) struct Layout {
    pub first: Bytes,
    descriptor: DependencyDescriptor,
}

fn encode(descriptor: &DependencyDescriptor) -> Option<Bytes> {
    let mut bytes = [0; MAX_DD_LEN];
    let len = DependencyDescriptorWriter::encode_using(descriptor, &STRUCTURE, &mut bytes).ok()?;
    Some(Bytes::copy_from_slice(bytes.get(..len)?))
}

impl Layout {
    pub(super) fn new(frame_number: u16, entry: bool) -> Option<Self> {
        let template_id = u8::from(!entry);
        let descriptor = DependencyDescriptor {
            start_of_frame: true,
            frame_number,
            template_id,
            frame_dependencies: STRUCTURE.template(template_id)?.clone(),
            attached_structure: entry.then(|| Box::new(STRUCTURE.clone())),
            ..Default::default()
        };
        Some(Self {
            first: encode(&descriptor)?,
            descriptor,
        })
    }
}

pub(super) fn packets(
    payloads: Vec<Bytes>,
    mut layout: Option<Layout>,
) -> Option<Vec<ClientPacket>> {
    let last = payloads.len().checked_sub(1)?;
    let mut packets = Vec::with_capacity(payloads.len());
    let mut middle = None;
    for (index, payload) in payloads.into_iter().enumerate() {
        let marker = index == last;
        let descriptor = if let Some(layout) = &mut layout {
            let dd = &mut layout.descriptor;
            dd.end_of_frame = marker;
            let bytes = if marker {
                encode(dd)?
            } else if index == 0 {
                layout.first.clone()
            } else {
                if middle.is_none() {
                    middle = Some(encode(dd)?);
                }
                middle.clone()?
            };
            dd.start_of_frame = false;
            dd.attached_structure = None;
            Some(bytes)
        } else {
            None
        };
        packets.push(ClientPacket {
            payload,
            marker,
            descriptor,
        });
    }
    Some(packets)
}
