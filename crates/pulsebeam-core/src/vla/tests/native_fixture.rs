use super::{
    ResolutionAndFramerate, SimulcastStreamAllocation, SpatialLayerAllocation,
    TemporalLayerAllocation, VideoLayersAllocation,
};

pub(super) fn from_native(value: &str0m::rtp::vla::VideoLayersAllocation) -> VideoLayersAllocation {
    VideoLayersAllocation {
        current_simulcast_stream_index: value.current_simulcast_stream_index,
        simulcast_streams: value
            .simulcast_streams
            .iter()
            .map(|stream| SimulcastStreamAllocation {
                spatial_layers: stream
                    .spatial_layers
                    .iter()
                    .map(|spatial| SpatialLayerAllocation {
                        temporal_layers: spatial
                            .temporal_layers
                            .iter()
                            .map(|temporal| TemporalLayerAllocation {
                                cumulative_kbps: temporal.cumulative_kbps,
                            })
                            .collect(),
                        resolution_and_framerate: spatial.resolution_and_framerate.as_ref().map(
                            |size| ResolutionAndFramerate {
                                width: u32::from(size.width),
                                height: u32::from(size.height),
                                framerate: size.framerate,
                            },
                        ),
                    })
                    .collect(),
            })
            .collect(),
    }
}
