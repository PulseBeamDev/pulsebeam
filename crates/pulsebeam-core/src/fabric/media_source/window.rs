pub(super) const MAX_POSITIONS: u16 = 4096;

pub(super) enum PositionError {
    Stale,
    Epoch,
}

#[derive(Clone, Copy)]
pub(super) struct Window {
    pub(super) high: Option<u64>,
    pub(super) resume_floor: u64,
}

impl Window {
    pub(super) fn oldest(self, span: u64) -> u64 {
        self.high
            .unwrap_or_default()
            .saturating_sub(span.saturating_sub(1))
            .max(self.resume_floor)
    }

    pub(super) fn prepare(
        self,
        span: u64,
        sequence: u64,
        idle: bool,
        media: bool,
    ) -> Result<Self, PositionError> {
        if idle && (self.high.is_none_or(|high| sequence <= high) || !media) {
            return Err(PositionError::Epoch);
        }
        if sequence < self.oldest(span) {
            return Err(PositionError::Stale);
        }
        if let Some(high) = self.high {
            if sequence.saturating_sub(high) > u64::from(MAX_POSITIONS) {
                return Err(PositionError::Epoch);
            }
            if sequence <= high {
                return Ok(self);
            }
        }
        Ok(Self {
            high: Some(sequence),
            resume_floor: if idle { sequence } else { self.resume_floor },
        })
    }
}
