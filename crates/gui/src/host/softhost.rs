//! A GPU-free host for a [`UiApp`]: winit window + egui-winit input/IME/clipboard/cursors +
//! the CPU renderer in `soft` + softbuffer (a GDI DIB section blitted with `BitBlt`).
//!
//! Repaints are reactive exactly like eframe: nothing runs until input arrives or something
//! (any thread) calls `Context::request_repaint`. Only damaged rectangles are rasterised and
//! copied to the window. Close requests go through the UI first, with eframe's semantics:
//! the UI sees `close_requested()` and can answer with `ViewportCommand::CancelClose`.
//!
//! While the window is minimised nothing is drawn, but a requested repaint still runs a
//! logic-only pass ([`UiApp::logic`] through `Context::run_logic`, as eframe does), so work
//! finished elsewhere, timers and close requests are handled without waiting for a restore.
//! Those passes are driven from the event loop itself, not from `WM_PAINT`.

use super::soft::SoftRenderer;
use super::{HostFrame, UiApp};
use eframe::UserEvent;
use egui::{ViewportBuilder, ViewportCommand, ViewportEvent, ViewportId, ViewportInfo};
use egui_winit::winit;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::event::{StartCause, WindowEvent};
use winit::event_loop::{
    ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy, OwnedDisplayHandle,
};
use winit::platform::run_on_demand::EventLoopExtRunOnDemand as _;
use winit::window::{Window, WindowId};

/// Runs the app until its window closes. Fails if winit or softbuffer cannot create a window or
/// surface; at that point there is nothing left to fall back to.
pub fn run<A: UiApp, F: FnOnce(&egui::Context) -> A>(
    event_loop: &mut EventLoop<UserEvent>,
    viewport: ViewportBuilder,
    make_app: F,
) -> Result<(), String> {
    let ctx = egui::Context::default();
    // One native window only: any egui viewport the UI opens becomes an in-window egui window.
    ctx.set_embed_viewports(true);
    // Same pass budget as eframe, so `request_discard` behaves identically on both hosts.
    ctx.options_mut(|o| o.max_passes = std::num::NonZeroUsize::MIN.saturating_add(1));
    // eframe installs this too (system_fonts feature): glyphs Segoe UI lacks (emoji, CJK in
    // file names) come from the fonts Windows itself would use.
    ctx.add_font_provider(Arc::new(
        egui_system_font_provider::SystemFontProvider::new(),
    ));
    let proxy = event_loop.create_proxy();
    let repaint_proxy = proxy.clone();
    ctx.set_request_repaint_callback(move |info| {
        // Called from any thread; the event loop wakes up and schedules the redraw.
        let _ = repaint_proxy.send_event(UserEvent::RequestRepaint {
            viewport_id: info.viewport_id,
            when: Instant::now() + info.delay,
            cumulative_pass_nr: info.current_cumulative_pass_nr,
        });
    });
    let softbuffer_ctx = softbuffer::Context::new(event_loop.owned_display_handle())
        .map_err(|e| format!("softbuffer context: {e}"))?;
    let mut host = Host {
        ctx,
        viewport,
        make_app: Some(make_app),
        proxy,
        softbuffer_ctx,
        win: None,
        next_repaint: None,
        error: None,
    };
    event_loop
        .run_app_on_demand(&mut host)
        .map_err(|e| format!("event loop: {e}"))?;
    match host.error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

struct Running<A> {
    window: Arc<Window>,
    surface: softbuffer::Surface<OwnedDisplayHandle, Arc<Window>>,
    state: egui_winit::State,
    renderer: SoftRenderer,
    app: A,
    info: ViewportInfo,
    shown: bool,
    /// Next frame must redraw every pixel (resize, DPI change, restored from minimised...).
    full_redraw: bool,
    /// We asked winit for this redraw; otherwise it is Windows asking for a repaint (WM_PAINT),
    /// which needs the whole buffer copied to the window even when nothing changed.
    redraw_requested: bool,
    /// A close (title bar, Alt+F4 or `ViewportCommand::Close`) waits for the UI's answer.
    close_pending: bool,
    last_paint: Option<Instant>,
    frame_interval: Duration,
    /// Minimised and a repaint was requested: run a logic-only pass when the loop is idle.
    logic_due: bool,
}

struct Host<A, F> {
    ctx: egui::Context,
    viewport: ViewportBuilder,
    make_app: Option<F>,
    proxy: EventLoopProxy<UserEvent>,
    softbuffer_ctx: softbuffer::Context<OwnedDisplayHandle>,
    win: Option<Running<A>>,
    next_repaint: Option<Instant>,
    error: Option<String>,
}

impl<A: UiApp, F: FnOnce(&egui::Context) -> A> Host<A, F> {
    fn fail(&mut self, el: &ActiveEventLoop, e: String) {
        log::error!("cpu host: {e}");
        self.error.get_or_insert(e);
        self.shutdown(el);
    }

    fn create(&mut self, el: &ActiveEventLoop) -> Result<(), String> {
        let Some(make_app) = self.make_app.take() else {
            return Ok(());
        };
        // Hidden until the first frame is in the buffer, so it never flashes white.
        let vb = self.viewport.clone().with_visible(false);
        let window = Arc::new(
            egui_winit::create_window(&self.ctx, el, &vb)
                .map_err(|e| format!("create window: {e}"))?,
        );
        let mut state = egui_winit::State::new(
            self.ctx.clone(),
            ViewportId::ROOT,
            el,
            Some(window.scale_factor() as f32),
            el.system_theme(),
            None,
        );
        state.init_accesskit(el, &window, self.proxy.clone());
        let surface = softbuffer::Surface::new(&self.softbuffer_ctx, Arc::clone(&window))
            .map_err(|e| format!("softbuffer surface: {e}"))?;
        let app = make_app(&self.ctx);
        let mut info = ViewportInfo::default();
        egui_winit::update_viewport_info(&mut info, &self.ctx, &window, true);
        let renderer = SoftRenderer::new(app.clear_color());
        let interval = frame_interval(&window);
        log::info!("cpu host: window created, frame interval {interval:?}");
        window.request_redraw();
        self.win = Some(Running {
            window,
            surface,
            state,
            renderer,
            app,
            info,
            shown: false,
            full_redraw: true,
            redraw_requested: true,
            close_pending: false,
            last_paint: None,
            frame_interval: interval,
            logic_due: false,
        });
        Ok(())
    }

    /// Redraws are paced to the monitor's refresh rate: without vsync a continuously animating
    /// UI (or a 1000 Hz mouse) would otherwise render as fast as the CPU allows.
    fn request_redraw(&mut self) {
        let Some(w) = &mut self.win else {
            return;
        };
        let due = w
            .last_paint
            .map_or(Instant::now(), |t| t + w.frame_interval);
        if due <= Instant::now() {
            if w.window.is_minimized() == Some(true) {
                w.logic_due = true;
            } else {
                w.redraw_requested = true;
                w.window.request_redraw();
            }
        } else {
            self.schedule(due);
        }
    }

    fn schedule(&mut self, when: Instant) {
        self.next_repaint = Some(self.next_repaint.map_or(when, |t| t.min(when)));
    }

    fn paint(&mut self, el: &ActiveEventLoop) -> Result<(), String> {
        let Some(w) = &mut self.win else {
            return Ok(());
        };
        let t0 = Instant::now();
        w.last_paint = Some(t0);
        let os_paint = !std::mem::take(&mut w.redraw_requested);
        let size = w.window.inner_size();
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            // Minimised: nothing to draw, but the app's logic still runs.
            self.logic_pass(el);
            return Ok(());
        };

        egui_winit::update_viewport_info(&mut w.info, &self.ctx, &w.window, false);
        let close_asked = std::mem::take(&mut w.close_pending);
        if close_asked {
            w.info.events.push(ViewportEvent::Close);
        }
        let mut raw = w.state.take_egui_input(&w.window);
        raw.viewports = std::iter::once((ViewportId::ROOT, w.info.clone())).collect();
        w.info.events.clear();
        w.app.raw_input_hook(&self.ctx, &mut raw);
        let frame = HostFrame { parent: &*w.window };
        let app = &mut w.app;
        let out = self.ctx.run_ui(raw, |ui| {
            app.logic(ui.ctx(), &frame);
            app.ui(ui, &frame);
        });

        w.state
            .handle_platform_output_with_event_loop(&w.window, el, out.platform_output);
        let mut close = false;
        let mut close_again = false;
        for (id, vo) in out.viewport_output {
            if id != ViewportId::ROOT {
                continue; // embedded viewports only: there are no other native windows
            }
            let cancelled = vo.commands.contains(&ViewportCommand::CancelClose);
            close |= close_asked && !cancelled;
            let mut actions = Vec::new();
            egui_winit::process_viewport_commands(
                &self.ctx,
                &mut w.info,
                vo.commands,
                &w.window,
                &mut actions,
            );
            // `ViewportCommand::Close` from the UI lands here; like eframe, the UI is asked
            // about it on the next frame.
            close_again |= w
                .info
                .events
                .iter()
                .any(|e| matches!(e, ViewportEvent::Close));
            w.info.events.clear();
            if vo.repaint_delay < Duration::MAX {
                let when = Instant::now() + vo.repaint_delay;
                self.next_repaint = Some(self.next_repaint.map_or(when, |t| t.min(when)));
            }
        }

        let prims = self.ctx.tessellate(out.shapes, out.pixels_per_point);
        // Texture updates are handed to the renderer below; this marks them as handled
        // whichever way this function returns (epaint asserts that in debug builds).
        let textures = HandledTextures(out.textures_delta);
        w.surface
            .resize(width, height)
            .map_err(|e| format!("surface resize: {e}"))?;
        let mut buf = w
            .surface
            .buffer_mut()
            .map_err(|e| format!("surface buffer: {e}"))?;
        let full = w.full_redraw || buf.age() == 0;
        let (damage, stats) = w.renderer.render(
            &mut buf,
            [width.get() as usize, height.get() as usize],
            &prims,
            &textures.0,
            out.pixels_per_point,
            full,
        );
        if os_paint || stats.full {
            buf.present().map_err(|e| format!("present: {e}"))?;
        } else if !damage.is_empty() {
            let rects: Vec<softbuffer::Rect> = damage
                .iter()
                .filter_map(|r| {
                    Some(softbuffer::Rect {
                        x: u32::try_from(r.x0).ok()?,
                        y: u32::try_from(r.y0).ok()?,
                        width: NonZeroU32::new(u32::try_from(r.width()).ok()?)?,
                        height: NonZeroU32::new(u32::try_from(r.height()).ok()?)?,
                    })
                })
                .collect();
            buf.present_with_damage(&rects)
                .map_err(|e| format!("present: {e}"))?;
        }
        w.full_redraw = false;
        if !w.shown {
            w.shown = true;
            w.window.set_visible(true);
            log::info!(
                "cpu host: first frame presented after {:.1} ms",
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
        if close {
            self.shutdown(el);
        } else if close_again {
            w.close_pending = true;
            w.redraw_requested = true;
            w.window.request_redraw();
        }
        Ok(())
    }

    /// eframe's `update_logic_only`: no UI pass and no input consumed (egui-winit keeps
    /// collecting it for the next shown frame); only the window info, so the app sees the
    /// minimised state and a close request.
    fn logic_pass(&mut self, el: &ActiveEventLoop) {
        let Some(w) = &mut self.win else {
            return;
        };
        w.logic_due = false;
        w.last_paint = Some(Instant::now());
        egui_winit::update_viewport_info(&mut w.info, &self.ctx, &w.window, false);
        let close_asked = std::mem::take(&mut w.close_pending);
        if close_asked {
            w.info.events.push(ViewportEvent::Close);
        }
        let raw = egui::RawInput {
            viewport_id: ViewportId::ROOT,
            viewports: std::iter::once((ViewportId::ROOT, w.info.clone())).collect(),
            focused: w.window.has_focus(),
            ..Default::default()
        };
        w.info.events.clear();
        let frame = HostFrame { parent: &*w.window };
        let app = &mut w.app;
        let out = self.ctx.run_logic(&raw, |ctx| app.logic(ctx, &frame));
        w.state
            .handle_platform_output_with_event_loop(&w.window, el, out.platform_output);
        let mut cancelled = false;
        let mut close_again = false;
        for (id, commands) in out.viewport_commands {
            if id != ViewportId::ROOT {
                continue;
            }
            cancelled |= commands.contains(&ViewportCommand::CancelClose);
            let mut actions = Vec::new();
            egui_winit::process_viewport_commands(
                &self.ctx,
                &mut w.info,
                commands,
                &w.window,
                &mut actions,
            );
            close_again |= w
                .info
                .events
                .iter()
                .any(|e| matches!(e, ViewportEvent::Close));
            w.info.events.clear();
        }
        if close_asked && !cancelled {
            self.shutdown(el);
        } else if close_again {
            // The app asked to close: like eframe, it is asked about it in the next pass.
            w.close_pending = true;
            self.schedule(Instant::now());
        }
    }

    fn shutdown(&mut self, el: &ActiveEventLoop) {
        if let Some(mut w) = self.win.take() {
            w.window.set_visible(false);
            w.app.on_exit();
            // Surface (and its DC) before the window it draws into.
            drop(w.surface);
        }
        el.exit();
    }
}

impl<A: UiApp, F: FnOnce(&egui::Context) -> A> ApplicationHandler<UserEvent> for Host<A, F> {
    fn new_events(&mut self, _el: &ActiveEventLoop, cause: StartCause) {
        if let StartCause::ResumeTimeReached { .. } = cause
            && self.next_repaint.is_some_and(|t| t <= Instant::now())
        {
            self.next_repaint = None;
            self.request_redraw();
        }
    }

    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.win.is_none() && self.error.is_none() {
            // A hidden window gets no WM_PAINT, so the first frame is painted right away.
            if let Err(e) = self.create(el).and_then(|()| self.paint(el)) {
                self.fail(el, e);
            }
        }
    }

    fn user_event(&mut self, _el: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::RequestRepaint {
                viewport_id,
                when,
                cumulative_pass_nr,
            } => {
                // Stale if more than one pass already ran since it was requested.
                let current = self.ctx.cumulative_pass_nr_for(viewport_id);
                if current == cumulative_pass_nr || current == cumulative_pass_nr + 1 {
                    if when <= Instant::now() {
                        self.request_redraw();
                    } else {
                        self.schedule(when);
                    }
                }
            }
            UserEvent::AccessKitActionRequest(req) => {
                use egui_winit::accesskit_winit::WindowEvent as Ak;
                match req.window_event {
                    Ak::InitialTreeRequested => self.ctx.enable_accesskit(),
                    Ak::ActionRequested(request) => {
                        if let Some(w) = &mut self.win {
                            w.state.on_accesskit_action_request(request);
                        }
                    }
                    Ak::AccessibilityDeactivated => self.ctx.disable_accesskit(),
                }
                self.request_redraw();
            }
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(w) = &mut self.win else {
            return;
        };
        if w.window.id() != id {
            return;
        }
        match &event {
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.paint(el) {
                    self.fail(el, e);
                }
                return;
            }
            WindowEvent::CloseRequested => {
                // Asked right away, not paced: the answer may be "quit now".
                w.close_pending = true;
                if w.window.is_minimized() == Some(true) {
                    w.logic_due = true;
                } else {
                    w.redraw_requested = true;
                    w.window.request_redraw();
                }
                return;
            }
            WindowEvent::Resized(_)
            | WindowEvent::ScaleFactorChanged { .. }
            | WindowEvent::Occluded(false) => {
                w.full_redraw = true;
                w.frame_interval = frame_interval(&w.window);
            }
            WindowEvent::Moved(_) => {
                w.frame_interval = frame_interval(&w.window);
            }
            _ => {}
        }
        let resp = w.state.on_window_event(&w.window, &event);
        if resp.repaint || w.full_redraw {
            self.request_redraw();
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        if self.next_repaint.is_some_and(|t| t <= Instant::now()) {
            self.next_repaint = None;
            self.request_redraw();
        }
        if self.win.as_ref().is_some_and(|w| w.logic_due) {
            self.logic_pass(el);
        }
        // `request_redraw` may have pushed the repaint back to the next frame slot; waiting
        // without a deadline then would lose it until the next input event.
        el.set_control_flow(match self.next_repaint {
            Some(t) => ControlFlow::WaitUntil(t),
            None => ControlFlow::Wait,
        });
    }
}

struct HandledTextures(egui::TexturesDelta);

impl Drop for HandledTextures {
    fn drop(&mut self) {
        self.0.clear();
    }
}

/// One refresh period of the monitor the window is on, but never faster than 60 Hz: the CPU
/// path exists for weak machines, where 144 fps animations would only burn cores.
fn frame_interval(window: &Window) -> Duration {
    let mhz = window
        .current_monitor()
        .and_then(|m| m.refresh_rate_millihertz())
        .unwrap_or(60_000);
    Duration::from_secs_f64(1000.0 / f64::from(mhz.clamp(24_000, 60_000)))
}
