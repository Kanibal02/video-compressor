//! The seam between the UI (written once, as a [`UiApp`]) and the two hosts that can put it on
//! screen: eframe + wgpu on a hardware GPU, and [`softhost`] (CPU rasteriser + GDI, no GPU API
//! at all) for machines where no GPU works. [`startup`] picks one.

#[cfg(feature = "cpu-host")]
mod soft;
#[cfg(feature = "cpu-host")]
pub mod softhost;
pub mod startup;

use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawWindowHandle};
use std::sync::atomic::{AtomicBool, Ordering};

static GPU_LOST: AtomicBool = AtomicBool::new(false);

/// The GPU device was lost or reported an error after start-up (driver update, reset). The
/// GPU host can't switch renderers in place; the app restarts itself on the CPU host.
pub fn gpu_lost() -> bool {
    GPU_LOST.load(Ordering::SeqCst)
}

/// Called by wgpu's error and device-lost handlers (any thread): wgpu's default handler
/// would panic instead.
fn report_gpu_lost(ctx: &egui::Context, what: std::fmt::Arguments<'_>) {
    log::error!("gpu: {what}");
    if !GPU_LOST.swap(true, Ordering::SeqCst) {
        ctx.request_repaint();
    }
}

/// Anything native dialogs can be parented to (an eframe `Frame` or a winit `Window`).
pub trait WindowParent: HasWindowHandle + HasDisplayHandle {}
impl<T: HasWindowHandle + HasDisplayHandle + ?Sized> WindowParent for T {}

/// Which host draws the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Renderer {
    Gpu,
    #[cfg_attr(not(feature = "cpu-host"), allow(dead_code))]
    Cpu,
}

impl Renderer {
    pub fn label(self) -> &'static str {
        match self {
            Renderer::Gpu => "gpu",
            Renderer::Cpu => "cpu",
        }
    }
}

/// What a host tells the UI about itself each frame.
pub struct HostFrame<'a> {
    pub parent: &'a dyn WindowParent,
}

impl HostFrame<'_> {
    /// The Win32 window handle as an integer (for vidcomp-shell's `bring_to_front`).
    pub fn hwnd(&self) -> Option<isize> {
        match self.parent.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
            _ => None,
        }
    }
}

/// The app's UI, independent of how it is put on screen.
pub trait UiApp {
    /// Everything that does not draw: picking up work finished elsewhere, timers, close
    /// requests. Hosts call it before every [`UiApp::ui`] and also on its own whenever a
    /// repaint is requested while no UI pass runs (the window is minimised), so the app keeps
    /// reacting to the outside world. It must not show any UI; `ctx.input` holds the window's
    /// current viewport info but otherwise the input of the last shown frame.
    fn logic(&mut self, ctx: &egui::Context, frame: &HostFrame<'_>);

    fn ui(&mut self, ui: &mut egui::Ui, frame: &HostFrame<'_>);

    /// Lets the app edit input before egui sees it (the self-test injects events here).
    fn raw_input_hook(&mut self, _ctx: &egui::Context, _raw: &mut egui::RawInput) {}

    /// Window background; the CPU renderer clears damaged areas to it, so it must match
    /// what the UI paints behind everything.
    fn clear_color(&self) -> egui::Color32;

    /// The window is closing for good (after the UI accepted the close request).
    fn on_exit(&mut self) {}
}

/// Adapts a [`UiApp`] to eframe.
pub struct EframeApp<A>(pub A);

impl<A: UiApp> eframe::App for EframeApp<A> {
    // eframe calls this before every `ui`, and alone (`PassMode::LogicOnly`) while the
    // window is minimised; a close request there is answered from here too.
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let host = HostFrame { parent: &*frame };
        self.0.logic(ctx, &host);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let host = HostFrame { parent: &*frame };
        self.0.ui(ui, &host);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        // eframe runs this for logic-only passes too, but their input is kept for the next
        // shown frame; like the CPU host, only edit input that a UI pass will see.
        if !minimised(raw) {
            self.0.raw_input_hook(ctx, raw);
        }
    }

    fn clear_color(&self, _v: &egui::Visuals) -> [f32; 4] {
        self.0.clear_color().to_normalized_gamma_f32()
    }

    fn on_exit(&mut self) {
        self.0.on_exit();
    }
}

fn minimised(raw: &egui::RawInput) -> bool {
    raw.viewports
        .get(&egui::ViewportId::ROOT)
        .and_then(|v| v.minimized)
        == Some(true)
}
