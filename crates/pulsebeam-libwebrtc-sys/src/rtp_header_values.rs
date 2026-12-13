use crate::ffi;
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HdrChromaticity {
    pub x: f32,
    pub y: f32,
}
impl HdrChromaticity {
    pub fn validate(self) -> bool {
        self.x >= 0.0 && self.x <= 1.0 && self.y >= 0.0 && self.y <= 1.0
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HdrMasteringMetadata {
    pub primary_r: HdrChromaticity,
    pub primary_g: HdrChromaticity,
    pub primary_b: HdrChromaticity,
    pub white_point: HdrChromaticity,
    pub luminance_max: f32,
    pub luminance_min: f32,
}
impl HdrMasteringMetadata {
    pub fn validate(self) -> bool {
        self.luminance_max >= 0.0
            && self.luminance_max <= 20_000.0
            && self.luminance_min >= 0.0
            && self.luminance_min <= 5.0
            && self.primary_r.validate()
            && self.primary_g.validate()
            && self.primary_b.validate()
            && self.white_point.validate()
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HdrMetadata {
    pub mastering_metadata: HdrMasteringMetadata,
    pub max_content_light_level: i32,
    pub max_frame_average_light_level: i32,
}
impl HdrMetadata {
    pub fn validate(self) -> bool {
        ffi::media_hdr_validate(&self.to_native())
    }
    fn to_native(self) -> ffi::FfiMediaHdrMetadata {
        let m = self.mastering_metadata;
        ffi::FfiMediaHdrMetadata {
            primary_r_x: m.primary_r.x,
            primary_r_y: m.primary_r.y,
            primary_g_x: m.primary_g.x,
            primary_g_y: m.primary_g.y,
            primary_b_x: m.primary_b.x,
            primary_b_y: m.primary_b.y,
            white_point_x: m.white_point.x,
            white_point_y: m.white_point.y,
            luminance_max: m.luminance_max,
            luminance_min: m.luminance_min,
            max_content_light_level: self.max_content_light_level,
            max_frame_average_light_level: self.max_frame_average_light_level,
        }
    }
    fn from_native(v: ffi::FfiMediaHdrMetadata) -> Self {
        Self {
            mastering_metadata: HdrMasteringMetadata {
                primary_r: HdrChromaticity {
                    x: v.primary_r_x,
                    y: v.primary_r_y,
                },
                primary_g: HdrChromaticity {
                    x: v.primary_g_x,
                    y: v.primary_g_y,
                },
                primary_b: HdrChromaticity {
                    x: v.primary_b_x,
                    y: v.primary_b_y,
                },
                white_point: HdrChromaticity {
                    x: v.white_point_x,
                    y: v.white_point_y,
                },
                luminance_max: v.luminance_max,
                luminance_min: v.luminance_min,
            },
            max_content_light_level: v.max_content_light_level,
            max_frame_average_light_level: v.max_frame_average_light_level,
        }
    }
}
/// Complete ColorSpace ownership. Identifier widths follow the native enum
/// underlying types, including int-width range and chroma siting. Raw constructor
/// values and invalid HDR are retained; validated uint8 setters remain separate.
#[derive(Clone, Debug, PartialEq)]
pub struct ColorSpace {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
    pub range: i32,
    pub chroma_siting_horizontal: i32,
    pub chroma_siting_vertical: i32,
    pub hdr_metadata: Option<HdrMetadata>,
}
impl Default for ColorSpace {
    fn default() -> Self {
        Self {
            primaries: 2,
            transfer: 2,
            matrix: 2,
            range: 0,
            chroma_siting_horizontal: 0,
            chroma_siting_vertical: 0,
            hdr_metadata: None,
        }
    }
}
impl ColorSpace {
    pub fn as_string(&self) -> String {
        ffi::media_color_space_string(&self.to_native())
    }
    fn set_from_uint8(&mut self, field: u8, candidate: u8) -> bool {
        let mut value = self.to_native();
        if !ffi::media_color_space_set(&mut value, field, candidate) {
            return false;
        }
        *self = Self::from_native(value);
        true
    }
    pub fn set_primaries_from_uint8(&mut self, candidate: u8) -> bool {
        self.set_from_uint8(0, candidate)
    }
    pub fn set_transfer_from_uint8(&mut self, candidate: u8) -> bool {
        self.set_from_uint8(1, candidate)
    }
    pub fn set_matrix_from_uint8(&mut self, candidate: u8) -> bool {
        self.set_from_uint8(2, candidate)
    }
    pub fn set_range_from_uint8(&mut self, candidate: u8) -> bool {
        self.set_from_uint8(3, candidate)
    }
    pub fn set_chroma_siting_horizontal_from_uint8(&mut self, candidate: u8) -> bool {
        self.set_from_uint8(4, candidate)
    }
    pub fn set_chroma_siting_vertical_from_uint8(&mut self, candidate: u8) -> bool {
        self.set_from_uint8(5, candidate)
    }
    pub(crate) fn to_native(&self) -> ffi::FfiMediaColorSpace {
        ffi::FfiMediaColorSpace {
            primaries: self.primaries,
            transfer: self.transfer,
            matrix: self.matrix,
            range: self.range,
            chroma_siting_horizontal: self.chroma_siting_horizontal,
            chroma_siting_vertical: self.chroma_siting_vertical,
            has_hdr_metadata: self.hdr_metadata.is_some(),
            hdr_metadata: self.hdr_metadata.unwrap_or_default().to_native(),
        }
    }
    pub(crate) fn from_native(v: ffi::FfiMediaColorSpace) -> Self {
        Self {
            primaries: v.primaries,
            transfer: v.transfer,
            matrix: v.matrix,
            range: v.range,
            chroma_siting_horizontal: v.chroma_siting_horizontal,
            chroma_siting_vertical: v.chroma_siting_vertical,
            hdr_metadata: v
                .has_hdr_metadata
                .then(|| HdrMetadata::from_native(v.hdr_metadata)),
        }
    }
}
