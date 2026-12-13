//! Physical capture is opt-in, including under managed execution.
use super::*;
use crate::{CameraCaptureStatus, ScreenCaptureStatus, ffi};

pub(super) enum Capture {
    Camera(cxx::UniquePtr<ffi::NativeCamera>),
    Screen(cxx::UniquePtr<ffi::NativeScreenCapture>),
}

impl Capture {
    pub(super) fn stop(&self, source: &mut crate::VideoSource) -> Result<(), PeerError> {
        let stopped = match self {
            Self::Camera(camera) => ffi::close_camera(camera),
            Self::Screen(screen) => ffi::close_screen(screen),
        };
        source.close().map_err(codec_error)?;
        stopped
            .then_some(())
            .ok_or_else(|| error(PeerErrorKind::Operation, "failed to stop capture"))
    }
}

fn unavailable(message: String) -> PeerError {
    PeerError {
        kind: PeerErrorKind::UnsupportedOperation,
        message,
    }
}

fn status(screen: &ffi::NativeScreenCapture) -> ScreenCaptureStatus {
    match ffi::screen_capture_status(screen) {
        0 => ScreenCaptureStatus::PendingSelection,
        1 => ScreenCaptureStatus::Selected,
        2 => ScreenCaptureStatus::Streaming,
        3 => ScreenCaptureStatus::CancelledOrDenied,
        4 => ScreenCaptureStatus::Failed,
        6 => ScreenCaptureStatus::PortalSessionClosed,
        _ => ScreenCaptureStatus::Closed,
    }
}

fn check_screen(screen: &ffi::NativeScreenCapture) -> Result<(), PeerError> {
    let message = match status(screen) {
        ScreenCaptureStatus::Closed => {
            return Err(error(PeerErrorKind::Closed, "desktop capture is closed"));
        }
        ScreenCaptureStatus::CancelledOrDenied => "desktop selection was cancelled or denied",
        ScreenCaptureStatus::Failed => "desktop capture failed",
        ScreenCaptureStatus::PortalSessionClosed => "desktop portal session closed",
        _ => return Ok(()),
    };
    Err(error(PeerErrorKind::Operation, message))
}

impl<R: SessionRuntime> Session<R> {
    fn require_native_capture(&self) -> Result<(), PeerError> {
        self.check_open()?;
        self.factory.check_control_call()
    }

    /// Enumerate displays on supported native artifacts. No display server is
    /// required by CI, and an empty list is valid on a headless host.
    pub fn screen_sources(&self) -> Result<Vec<crate::ScreenSource>, PeerError> {
        self.desktop_sources(false)
    }

    /// Enumerate windows on X11 or ask the system portal to select a target
    /// on Wayland. Portal placeholder IDs are not unrestricted window lists.
    pub fn window_sources(&self) -> Result<Vec<crate::ScreenSource>, PeerError> {
        self.desktop_sources(true)
    }

    fn desktop_sources(&self, window: bool) -> Result<Vec<crate::ScreenSource>, PeerError> {
        self.require_native_capture()?;
        let mut screens = Vec::new();
        let mut error = String::new();
        if !ffi::screen_sources(window, &mut screens, &mut error) {
            return Err(unavailable(error));
        }
        Ok(screens
            .into_iter()
            .map(|screen| crate::ScreenSource {
                id: screen.id,
                name: screen.name,
                display_id: screen.display_id,
            })
            .collect())
    }

    /// Select a display for caller-paced capture into a regular video track.
    pub fn open_screen(&mut self, screen_id: i64) -> Result<SessionSourceId, PeerError> {
        self.open_desktop(screen_id, false)
    }

    /// Select a window for caller-paced capture into a regular video track.
    /// The system portal owns the consent UI on Wayland.
    pub fn open_window(&mut self, window_id: i64) -> Result<SessionSourceId, PeerError> {
        self.open_desktop(window_id, true)
    }

    fn open_desktop(&mut self, id: i64, window: bool) -> Result<SessionSourceId, PeerError> {
        self.require_native_capture()?;
        let key = SessionSourceId(next_id()?);
        let source = self.factory.create_video_source()?;
        let mut error = String::new();
        let native = ffi::open_screen(source.native(), id, window, &mut error);
        if native.is_null() {
            return Err(unavailable(error));
        }
        self.sources
            .insert(key, Source::Capture(Capture::Screen(native), source));
        Ok(key)
    }

    /// List physical cameras on supported native artifacts. Empty is valid
    /// and does not indicate an error on a headless host.
    pub fn camera_devices(&self) -> Result<Vec<crate::CameraDevice>, PeerError> {
        self.require_native_capture()?;
        let mut devices = Vec::new();
        let mut error = String::new();
        if !ffi::camera_devices(&mut devices, &mut error) {
            return Err(unavailable(error));
        }
        Ok(devices
            .into_iter()
            .map(|device| crate::CameraDevice {
                name: device.name,
                id: device.id,
                product_id: device.product_id,
            })
            .collect())
    }

    /// Enumerate formats advertised by a camera. Refresh after device changes.
    pub fn camera_formats(&self, device_id: &str) -> Result<Vec<crate::CameraFormat>, PeerError> {
        self.require_native_capture()?;
        if device_id.is_empty() || device_id.contains('\0') {
            return Err(PeerError {
                kind: PeerErrorKind::InvalidParameter,
                message: "invalid camera device identifier".into(),
            });
        }
        let mut formats = Vec::new();
        let mut error = String::new();
        if !ffi::camera_formats(device_id, &mut formats, &mut error) {
            return Err(unavailable(error));
        }
        Ok(formats
            .into_iter()
            .map(|format| crate::CameraFormat {
                width: format.width,
                height: format.height,
                max_fps: format.max_fps,
                pixel_format: crate::CameraPixelFormat::from_native(format.pixel_format),
            })
            .collect())
    }

    /// Open a selected camera into a regular local video source. Camera
    /// start/stop are explicit; no physical camera is required for CI.
    pub fn open_camera(
        &mut self,
        device_id: &str,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<SessionSourceId, PeerError> {
        self.require_native_capture()?;
        if device_id.is_empty()
            || device_id.as_bytes().contains(&0)
            || width == 0
            || width > 4096
            || height == 0
            || height > 4096
            || fps == 0
            || fps > 120
        {
            return Err(PeerError {
                kind: PeerErrorKind::InvalidParameter,
                message: "invalid camera device id or capture settings".into(),
            });
        }
        let key = SessionSourceId(next_id()?);
        let source = self.factory.create_video_source()?;
        let mut error = String::new();
        let native = ffi::open_camera(source.native(), device_id, width, height, fps, &mut error);
        if native.is_null() {
            return Err(unavailable(error));
        }
        self.sources
            .insert(key, Source::Capture(Capture::Camera(native), source));
        Ok(key)
    }

    fn screen(&self, source: SessionSourceId) -> Result<&ffi::NativeScreenCapture, PeerError> {
        self.require_native_capture()?;
        match self.sources.get(&source) {
            Some(Source::Capture(Capture::Screen(screen), _)) => Ok(screen),
            _ => Err(missing()),
        }
    }

    /// Request exactly one native desktop frame. There is no binding timer.
    pub fn capture_next_frame(&mut self, source: SessionSourceId) -> Result<(), PeerError> {
        let screen = self.screen(source)?;
        check_screen(screen)?;
        if !ffi::screen_capture_next_frame(screen) {
            return Err(error(PeerErrorKind::Closed, "desktop capture is closed"));
        }
        check_screen(screen)
    }

    pub fn screen_capture_status(
        &self,
        source: SessionSourceId,
    ) -> Result<ScreenCaptureStatus, PeerError> {
        self.screen(source).map(status)
    }

    pub fn screen_capture_failed_frames(&self, source: SessionSourceId) -> Result<u64, PeerError> {
        self.screen(source).map(ffi::screen_capture_failed_frames)
    }

    pub fn camera_capture_status(
        &self,
        source: SessionSourceId,
        stale_after: std::time::Duration,
    ) -> Result<CameraCaptureStatus, PeerError> {
        self.require_native_capture()?;
        let Some(Source::Capture(Capture::Camera(camera), _)) = self.sources.get(&source) else {
            return Err(missing());
        };
        let millis = stale_after.as_millis().min(u128::from(u64::MAX)) as u64;
        Ok(match ffi::camera_capture_status(camera, millis) {
            0 => CameraCaptureStatus::Starting,
            1 => CameraCaptureStatus::Streaming,
            2 => CameraCaptureStatus::Stalled,
            3 => CameraCaptureStatus::Closed,
            _ => CameraCaptureStatus::Failed,
        })
    }
}
