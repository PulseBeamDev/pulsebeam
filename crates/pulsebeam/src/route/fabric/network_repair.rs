use pulsebeam_core::fabric::Profile;
use pulsebeam_runtime::time::Duration;

pub(crate) const MAX_REPAIR_LIFETIME: Duration = Duration::from_secs(2);

pub(crate) const fn supports_media_refresh(profile: Profile) -> bool {
    matches!(profile, Profile::H264 | Profile::Vp9)
}
