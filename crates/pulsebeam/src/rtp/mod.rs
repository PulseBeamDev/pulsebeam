pub(crate) mod import;
pub(crate) use pulsebeam_endpoint::client::monitor;
pub(crate) mod publisher_clock;

#[cfg(test)]
pub(crate) mod h264;

#[cfg(test)]
pub(crate) fn dd_extension() -> str0m::rtp::Extension {
    use str0m::rtp::{Extension, dependency_descriptor};
    Extension::with_serializer(
        dependency_descriptor::URI,
        dependency_descriptor::Serializer,
    )
}
