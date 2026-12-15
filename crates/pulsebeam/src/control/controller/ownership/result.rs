use std::fmt;

use pulsebeam_runtime::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

use super::{Error, Image, MAX_RESULT_BYTES};

pub(super) mod credit;

pub(super) struct CachedResult {
    pub bytes: ResultBytes,
    pub deadline: Instant,
}

// Include the allocation's fields and Arc counters, not allocator rounding.
// A delivery alias keeps this entire charge alive after cache eviction.
pub(in crate::control) const MAX_IMAGE_BYTES: usize = MAX_RESULT_BYTES - FIXED_BYTES;
pub(super) const FIXED_BYTES: usize = size_of::<Allocation>() + 2 * size_of::<usize>();

struct Allocation {
    image: Image,
    credit: OwnedSemaphorePermit,
}

#[derive(Clone)]
#[allow(
    clippy::disallowed_types,
    reason = "immutable HTTP replay storage is shared only between control and HTTP delivery, never on the worker packet path"
)]
pub(crate) struct ResultBytes(std::sync::Arc<Allocation>);

impl ResultBytes {
    pub(in crate::control) fn image(&self) -> &Image {
        &self.0.image
    }

    pub(super) fn charge(&self) -> usize {
        self.0.credit.num_permits()
    }

    #[cfg(test)]
    #[allow(
        clippy::disallowed_types,
        reason = "the test byte owner retains allocation credit until the final cached or delivered byte reference drops"
    )]
    pub(crate) fn into_bytes(self) -> bytes::Bytes {
        bytes::Bytes::from_owner(self)
    }
}

impl AsRef<[u8]> for ResultBytes {
    fn as_ref(&self) -> &[u8] {
        self.0.image.as_ref()
    }
}

impl fmt::Debug for ResultBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ResultBytes([REDACTED])")
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "control-only result allocation quota spans cache eviction and HTTP delivery lifetime, not media packets"
)]
pub(super) struct ResultBudget(std::sync::Arc<Semaphore>);

impl ResultBudget {
    #[allow(
        clippy::disallowed_types,
        reason = "create one control/HTTP allocation quota per authority, with no worker packet-path access"
    )]
    pub fn new(limit: usize) -> Self {
        Self(std::sync::Arc::new(Semaphore::new(limit)))
    }

    pub fn available_permits(&self) -> usize {
        self.0.available_permits()
    }

    #[allow(
        clippy::disallowed_types,
        reason = "a pending HTTP allocation owns its quota independently of the accepted image"
    )]
    pub fn reserve(&self) -> Result<ResultReservation, Error> {
        let permits = u32::try_from(MAX_RESULT_BYTES).map_err(|_| Error::Capacity)?;
        let credit = self
            .0
            .clone()
            .try_acquire_many_owned(permits)
            .map_err(|_| Error::Capacity)?;
        Ok(ResultReservation(credit))
    }
}

#[derive(Debug)]
pub(super) struct ResultReservation(OwnedSemaphorePermit);

impl ResultReservation {
    pub(super) fn capacity(&self) -> usize {
        self.0.num_permits()
    }

    #[allow(
        clippy::disallowed_types,
        reason = "publish one immutable HTTP result allocation whose credit follows cache and delivery references, never media packets"
    )]
    pub fn finish(mut self, image: Image) -> ResultBytes {
        let charge = FIXED_BYTES.saturating_add(image.as_ref().len());
        let Some(unused) = credit::split_credit(self.0.num_permits(), charge) else {
            pulsebeam_runtime::fatal!("HTTP result exceeds its reserved allocation credit");
        };
        let released = self.0.split(unused).unwrap_or_else(|| {
            pulsebeam_runtime::fatal!("HTTP result allocation credit changed during commit")
        });
        drop(released);
        ResultBytes(std::sync::Arc::new(Allocation {
            image,
            credit: self.0,
        }))
    }
}
