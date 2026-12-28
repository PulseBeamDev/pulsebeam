#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum LayerQuality {
    Low = 1,
    Medium = 2,
    High = 3,
}

impl std::fmt::Debug for LayerQuality {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let txt = match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        };
        f.write_str(txt)
    }
}

impl LayerQuality {
    pub const RANKS: [Self; 3] = [Self::Low, Self::Medium, Self::High];

    pub fn seed_bitrate_bps(self) -> u64 {
        match self {
            LayerQuality::High => 1_250_000,
            LayerQuality::Medium => 400_000,
            LayerQuality::Low => 150_000,
        }
    }

    pub fn fallback_height(self) -> u32 {
        match self {
            LayerQuality::High => 720,
            LayerQuality::Medium => 360,
            LayerQuality::Low => 180,
        }
    }
}
