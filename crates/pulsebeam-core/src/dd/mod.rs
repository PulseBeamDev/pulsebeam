pub mod bits;
pub mod evidence;
pub mod fixed;
pub mod model;
pub mod output;
pub mod publication;
pub mod read;
pub mod write;

#[cfg(test)]
pub(crate) mod test_utils;
#[cfg(test)]
mod tests;

pub use model::*;
pub use read::{DdReadError, DependencyDescriptorReader, read_mandatory};
pub use write::{DdWriteError, DependencyDescriptorWriter};

pub const URI: &str =
    "https://aomediacodec.github.io/av1-rtp-spec/#dependency-descriptor-rtp-header-extension";
pub const WEBRTC_URI: &str =
    "http://www.webrtc.org/experiments/rtp-hdrext/video-dependency-descriptor";
pub const URIS: [&str; 2] = [URI, WEBRTC_URI];
