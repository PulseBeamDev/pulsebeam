//! Explicit opt-in physical capture inside the actor's captive graph.
use super::*;

impl<R: SessionRuntime> Session<R> {
    pub fn camera_devices(&mut self) -> Result<Vec<crate::CameraDevice>, PeerError> {
        self.check_open()?;
        self.factory.camera_devices()
    }
    pub fn camera_formats(
        &mut self,
        device_id: &str,
    ) -> Result<Vec<crate::CameraFormat>, PeerError> {
        self.check_open()?;
        self.factory.camera_formats(device_id)
    }
    pub fn screen_sources(&mut self) -> Result<Vec<crate::ScreenSource>, PeerError> {
        self.check_open()?;
        self.factory.screen_sources()
    }
    pub fn window_sources(&mut self) -> Result<Vec<crate::WindowSource>, PeerError> {
        self.check_open()?;
        self.factory.window_sources()
    }
    /// Open a native camera in this graph. Publish or replace it using the same
    /// SessionSourceId video operations; no local handle leaves the actor.
    pub fn open_camera(
        &mut self,
        device_id: &str,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<SessionSourceId, PeerError> {
        self.check_open()?;
        let id = SessionSourceId(next_id()?);
        let capture = self.factory.open_camera(device_id, width, height, fps)?;
        self.sources.insert(id, Source::Camera(capture));
        Ok(id)
    }
    pub fn open_screen(&mut self, screen_id: i64) -> Result<SessionSourceId, PeerError> {
        self.check_open()?;
        let id = SessionSourceId(next_id()?);
        let capture = self.factory.open_screen(screen_id)?;
        self.sources.insert(id, Source::Desktop(capture));
        Ok(id)
    }
    pub fn open_window(&mut self, window_id: i64) -> Result<SessionSourceId, PeerError> {
        self.check_open()?;
        let id = SessionSourceId(next_id()?);
        let capture = self.factory.open_window(window_id)?;
        self.sources.insert(id, Source::Desktop(capture));
        Ok(id)
    }
    /// Request exactly one native desktop frame. There is no binding timer.
    pub fn capture_next_frame(&mut self, source: SessionSourceId) -> Result<(), PeerError> {
        self.check_open()?;
        self.factory.check_control_call()?;
        match self.sources.get(&source) {
            Some(Source::Desktop(capture)) => capture.capture_next_frame(),
            _ => Err(missing()),
        }
    }
    pub fn screen_capture_status(
        &mut self,
        source: SessionSourceId,
    ) -> Result<crate::ScreenCaptureStatus, PeerError> {
        self.check_open()?;
        match self.sources.get(&source) {
            Some(Source::Desktop(capture)) => Ok(capture.status()),
            _ => Err(missing()),
        }
    }
    pub fn screen_capture_failed_frames(
        &mut self,
        source: SessionSourceId,
    ) -> Result<u64, PeerError> {
        self.check_open()?;
        self.factory.check_control_call()?;
        match self.sources.get(&source) {
            Some(Source::Desktop(capture)) => Ok(capture.failed_frames()),
            _ => Err(missing()),
        }
    }
    pub fn camera_capture_status(
        &mut self,
        source: SessionSourceId,
        stale_after: std::time::Duration,
    ) -> Result<crate::CameraCaptureStatus, PeerError> {
        self.check_open()?;
        self.factory.check_control_call()?;
        match self.sources.get(&source) {
            Some(Source::Camera(capture)) => Ok(capture.status(stale_after)),
            _ => Err(missing()),
        }
    }
}
