//! Display-server-free Makepad rendering on a real Linux Vulkan device.
//!
//! Own this context on one worker. Construct normal widgets and a root
//! DrawPass with a RenderBGRAu8 attachment, draw them in Event::Draw, and pass
//! that attachment to render_rgba. The widget tree, focus, timers, pipelines and
//! staging buffer persist between calls. This is not a simulated rasterizer.
use crate::{cx::{Cx, GpuBackend, LinuxWindowParams, OsType}, cx_api::{CxOsApi, CxOsOp},
    event::Event, makepad_live_id::LiveId, texture::Texture, thread::SignalToUI,
    os::{linux::vulkan::{CxVulkan, NativeOffscreenReadback}, shared_framebuf::PollTimer}};

pub struct OffscreenFrame {
    pub width: u32,
    pub height: u32,
    /// Tightly packed, top-down RGBA8; attachment alpha is preserved.
    pub rgba: Vec<u8>,
}

pub struct NativeOffscreen {
    cx: Cx,
    readback: NativeOffscreenReadback,
    host_requests: Vec<CxOsOp>,
    closed: bool,
    shutdown_sent: bool,
}

impl NativeOffscreen {
    pub fn new(handler: Box<dyn FnMut(&mut Cx, &Event)>) -> Result<Self, String> {
        let gpu = CxVulkan::new_offscreen()?;
        if !gpu.offscreen_is_hardware() { return Err("Native offscreen rendering requires a hardware Vulkan device".into()); }
        let readback = NativeOffscreenReadback::new(&gpu)?;
        let mut cx = Cx::new(handler);
        cx.init_cx_os();
        cx.os_type = OsType::LinuxWindow(LinuxWindowParams { custom_window_chrome: false });
        cx.os.gpu_backend = Some(GpuBackend::Vulkan);
        cx.os.vulkan = Some(gpu);
        cx.set_physical_keyboard_state(true);
        Ok(Self { cx, readback, host_requests: Vec::new(), closed: false, shutdown_sent: false })
    }

    /// Register script modules, construct widgets and allocate passes/textures
    /// here before dispatching Startup. Never share this Cx with another thread.
    pub fn context(&mut self) -> &mut Cx { &mut self.cx }

    /// Input coordinates are panel-local layout points, with the same WindowId
    /// consistently used by the host. No OS focus or global input is changed.
    pub fn dispatch(&mut self, event: Event) -> Result<(), String> {
        if self.closed { return Err("Offscreen context is closed".into()); }
        match &event {
            Event::Startup => self.cx.redraw_all(),
            Event::TouchUpdate(e) => self.cx.fingers.process_touch_update_start(e.time, &e.touches),
            Event::MouseDown(e) => {
                self.cx.fingers.process_tap_count(e.abs, e.time);
                self.cx.fingers.mouse_down(e.button, e.window_id);
            }
            Event::KeyDown(e) => self.cx.keyboard.process_key_down(e.clone()),
            Event::KeyUp(e) => self.cx.keyboard.process_key_up(e.clone()),
            _ => {}
        }
        self.cx.call_event_handler(&event);
        match &event {
            Event::TouchUpdate(e) => self.cx.fingers.process_touch_update_end(&e.touches),
            Event::MouseMove(_) => {
                self.cx.fingers.cycle_hover_area(LiveId::from_str("mouse").into());
                self.cx.fingers.switch_captures();
            }
            Event::MouseUp(e) => {
                self.cx.fingers.mouse_up(e.button);
                self.cx.fingers.cycle_hover_area(LiveId::from_str("mouse").into());
            }
            Event::Shutdown => { self.closed = true; self.shutdown_sent = true; },
            _ => {}
        }
        self.cx.handle_actions();
        self.collect_platform_ops()
    }

    /// Host-owned operations (clipboard, IME, cursor, etc.) are surfaced rather
    /// than executed against a nonexistent desktop. Drain them after dispatch
    /// and frames; the bounded queue fails explicitly if the host neglects it.
    pub fn take_platform_requests(&mut self) -> Vec<CxOsOp> { std::mem::take(&mut self.host_requests) }

    pub fn render_rgba(&mut self, texture: &Texture) -> Result<OffscreenFrame, String> {
        if self.closed { return Err("Offscreen context is closed".into()); }
        self.collect_platform_ops()?;
        if self.closed { return Err("Offscreen context was closed by the application".into()); }
        for timer in self.cx.os.stdin_timers.get_dispatch() {
            self.cx.call_event_handler(&Event::Timer(timer));
        }
        let internal_signal = SignalToUI::check_and_clear_internal_signal();
        let ui_signal = SignalToUI::check_and_clear_ui_signal();
        if internal_signal || ui_signal {
            self.cx.handle_media_signals();
            self.cx.handle_script_signals();
        }
        if ui_signal { self.cx.call_event_handler(&Event::Signal); }
        if SignalToUI::check_and_clear_action_signal() { self.cx.handle_action_receiver(); }
        self.cx.handle_actions();
        self.cx.handle_networking_events();
        let time = self.cx.os.stdin_timers.time_now();
        if !self.cx.new_next_frames.is_empty() { self.cx.call_next_frame_event(time); }
        if self.cx.need_redrawing() { self.cx.call_draw_event(time); }
        let mut passes = Vec::new();
        self.cx.compute_pass_repaint_order(&mut passes);
        self.cx.repaint_id += 1;
        let mut gpu = self.cx.os.vulkan.take().ok_or("Offscreen Vulkan device is unavailable")?;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for pass in passes {
                if self.cx.passes[pass].color_textures.is_empty() { continue; }
                let generation = self.cx.next_uniform_gen();
                self.cx.passes[pass].set_time(time as f32, generation);
                gpu.draw_pass_to_texture(&mut self.cx, pass)?;
            }
            self.readback.read(&mut gpu, texture.texture_id())
        }));
        self.cx.os.vulkan = Some(gpu);
        let result = match result { Ok(result) => result, Err(panic) => std::panic::resume_unwind(panic) };
        self.collect_platform_ops()?;
        result
    }

    fn collect_platform_ops(&mut self) -> Result<(), String> {
        while let Some(op) = self.cx.platform_ops.pop_front() {
            match op {
                CxOsOp::StartTimer { timer_id, interval, repeats } => {
                    if interval.is_finite() && interval > 0.0 {
                        self.cx.os.stdin_timers.timers.insert(timer_id, PollTimer::new(interval, repeats));
                    }
                }
                CxOsOp::StopTimer(id) => { self.cx.os.stdin_timers.timers.remove(&id); }
                CxOsOp::Quit => { self.closed = true; }
                CxOsOp::CreateWindow(_) | CxOsOp::CreatePopupWindow { .. } => {
                    return Err("Use a root DrawPass and View, not a Window, in native offscreen rendering".into());
                }
                op => {
                    if self.host_requests.len() >= 256 {
                        self.cx.platform_ops.push_front(op);
                        return Err("Drain offscreen host platform requests before rendering more frames".into());
                    }
                    self.host_requests.push(op);
                }
            }
        }
        Ok(())
    }
}

impl Drop for NativeOffscreen {
    fn drop(&mut self) {
        if !self.shutdown_sent { self.cx.call_event_handler(&Event::Shutdown); }
        // Free capture resources before the device/context they were made on.
        self.readback.release();
        drop(self.cx.os.vulkan.take());
    }
}
