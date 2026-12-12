pub mod bits;
pub mod evidence;
pub mod model;
pub mod output;
pub mod read;
pub mod temporal;
pub mod write;

#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils;
#[cfg(test)]
mod tests;

pub use model::*;
pub use read::{DdReadError, DependencyDescriptorReader, read_mandatory};
pub use write::{DdWriteError, DependencyDescriptorWriter};

use arrayvec::ArrayVec;

pub const URI: &str =
    "https://aomediacodec.github.io/av1-rtp-spec/#dependency-descriptor-rtp-header-extension";
pub const WEBRTC_URI: &str =
    "http://www.webrtc.org/experiments/rtp-hdrext/video-dependency-descriptor";
pub const URIS: [&str; 2] = [URI, WEBRTC_URI];

/// The descriptor exactly as it arrived. Parsing needs the sending stream's
/// template structure, which a stateless serializer has no way to reach, so the
/// bytes are carried through to per-stream ingress handling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawDependencyDescriptor(pub ArrayVec<u8, MAX_DD_LEN>);
