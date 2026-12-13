use crate::ffi;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FieldTrialsError;
impl std::fmt::Display for FieldTrialsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid WebRTC field trials")
    }
}
impl std::error::Error for FieldTrialsError {}

/// Immutable native settings or a snapshot of the effective SDK view.
pub struct FieldTrials {
    pub(crate) native: cxx::UniquePtr<ffi::NativeFieldTrials>,
}

// SAFETY: SDK views own their dependencies and support concurrent const lookups.
unsafe impl Send for FieldTrials {}
unsafe impl Sync for FieldTrials {}

impl std::fmt::Debug for FieldTrials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FieldTrials").finish_non_exhaustive()
    }
}

impl Clone for FieldTrials {
    fn clone(&self) -> Self {
        Self::from_native(ffi::field_trials_copy(&self.native))
    }
}
impl FieldTrials {
    pub fn parse(configuration: &str) -> Result<Self, FieldTrialsError> {
        let native = ffi::parse_field_trials(configuration);
        if native.is_null() {
            return Err(FieldTrialsError);
        }
        Ok(Self::from_native(native))
    }
    pub(crate) fn from_native(native: cxx::UniquePtr<ffi::NativeFieldTrials>) -> Self {
        Self { native }
    }
    pub(crate) fn into_native(selection: Option<Self>) -> cxx::UniquePtr<ffi::NativeFieldTrials> {
        selection.map_or_else(cxx::UniquePtr::null, |view| view.native)
    }
    pub fn with_h264_parameter_sets(self) -> Self {
        Self::from_native(ffi::h264_receiver_trials(self.native))
    }
    pub fn lookup(&self, key: &str) -> String {
        ffi::field_trials_lookup(&self.native, key)
    }
    pub fn is_enabled(&self, key: &str) -> bool {
        ffi::field_trials_is_enabled(&self.native, key)
    }
}
