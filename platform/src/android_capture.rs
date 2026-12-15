//! User-consented device display capture. Distinct from app-window readback.
//!
//! The permission result owns a foreground MediaProjection service. Frames are
//! top-down RGBA8 in one replaceable slot: a slow consumer never queues display
//! images or blocks the Android capture callback. Stop on logout/owner shutdown.
use crate::{cx::Cx, cx_api::CxOsOp};
use std::sync::{atomic::{AtomicBool, AtomicU64, Ordering}, Mutex, OnceLock};

const MAX_EDGE: u32 = 1920;
static ACTIVE: AtomicU64 = AtomicU64::new(0);
static LAST_REQUEST: AtomicU64 = AtomicU64::new(0);
static STOPPING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DeviceScreenOptions {
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
}
impl Default for DeviceScreenOptions {
    fn default() -> Self { Self { max_width: 1280, max_height: 1280, max_fps: 15 } }
}

#[derive(Debug)]
pub struct DeviceScreenFrame {
    pub request_id: u64,
    pub width: u32,
    pub height: u32,
    /// Android monotonic image timestamp; never simulation UTC.
    pub time_ns: u64,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceScreenState { Started, Stopped, Denied, Failed(String) }

#[derive(Clone, Debug)]
pub struct DeviceScreenStatus {
    pub request_id: u64,
    pub state: DeviceScreenState,
}

fn frames() -> &'static Mutex<Option<DeviceScreenFrame>> {
    static SLOT: OnceLock<Mutex<Option<DeviceScreenFrame>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Nonblocking latest-frame drain. No frame is delivered after stopping.
pub fn take_device_screen_frame(request_id: u64) -> Option<DeviceScreenFrame> {
    if ACTIVE.load(Ordering::Acquire) != request_id || STOPPING.load(Ordering::Acquire) { return None; }
    let mut slot = frames().try_lock().ok()?;
    let frame = slot.take()?;
    (frame.request_id == request_id).then_some(frame)
}

impl Cx {
    /// Call only for an explicit user action. Request IDs must increase during
    /// this process, so a late callback can never be mistaken for a new grant.
    pub fn request_device_screen_capture(&mut self, request_id: u64, options: DeviceScreenOptions) -> Result<(), String> {
        if request_id == 0 || request_id > i64::MAX as u64 || options.max_width == 0 || options.max_height == 0
            || options.max_width > MAX_EDGE || options.max_height > MAX_EDGE || !(1..=30).contains(&options.max_fps) {
            return Err("Invalid device-screen capture options (1..1920 pixels, 1..30 fps)".into());
        }
        ACTIVE.compare_exchange(0, request_id, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "A device-screen capture request is already active".to_string())?;
        if LAST_REQUEST.fetch_max(request_id, Ordering::AcqRel) >= request_id {
            ACTIVE.store(0, Ordering::Release);
            return Err("Device-screen request IDs must increase".into());
        }
        STOPPING.store(false, Ordering::Release);
        self.platform_ops.push_back(CxOsOp::AndroidScreenCapture { request_id, options: Some(options) });
        Ok(())
    }

    pub fn stop_device_screen_capture(&mut self, request_id: u64) {
        if ACTIVE.load(Ordering::Acquire) == request_id && !STOPPING.swap(true, Ordering::AcqRel) {
            self.platform_ops.push_back(CxOsOp::AndroidScreenCapture { request_id, options: None });
        }
    }
}

pub(crate) fn status(request_id: u64, state: DeviceScreenState) {
    if ACTIVE.load(Ordering::Acquire) != request_id { return; }
    if state == DeviceScreenState::Started && STOPPING.load(Ordering::Acquire) { return; }
    if state != DeviceScreenState::Started {
        STOPPING.store(true, Ordering::Release);
        if let Ok(mut slot) = frames().try_lock() { slot.take(); }
        let _ = ACTIVE.compare_exchange(request_id, 0, Ordering::AcqRel, Ordering::Acquire);
    }
    Cx::post_action(DeviceScreenStatus { request_id, state });
}

pub(crate) fn accepts_frame(request_id: u64) -> bool {
    ACTIVE.load(Ordering::Acquire) == request_id && !STOPPING.load(Ordering::Acquire)
}

pub(crate) fn receive_frame(frame: DeviceScreenFrame) {
    if !accepts_frame(frame.request_id) { return; }
    if let Ok(mut slot) = frames().try_lock() {
        if accepts_frame(frame.request_id) { *slot = Some(frame); }
    }
}
