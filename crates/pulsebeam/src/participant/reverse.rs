use crate::{media::KeyframeRequestKind, track::SourceEncoding};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReversePacket {
    pub(crate) encoding: SourceEncoding,
    pub(crate) kind: KeyframeRequestKind,
}

impl ReversePacket {
    pub(crate) fn keyframe(encoding: impl Into<SourceEncoding>, kind: KeyframeRequestKind) -> Self {
        Self {
            encoding: encoding.into(),
            kind,
        }
    }
}
