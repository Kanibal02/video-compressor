//! Picks the host: eframe + wgpu on a hardware adapter if any backend can give one, otherwise
//! the CPU host, all on one winit event loop (winit allows one per process).
//!
//! Order: DX12, Vulkan, GL, each with an adapter selector that refuses software adapters
//! (WARP, llvmpipe: they cost ~10x the CPU of the CPU host). When wgpu cannot initialise,
//! eframe never constructs the app and returns, and the next backend is tried; after the
//! last one the CPU host runs on the same loop.
//!
//! `VIDCOMP_GUI_FORCE_RENDERER=gpu|cpu|auto` (default auto): `cpu` runs the CPU host only;
//! `gpu` runs the GPU chain only, with WARP allowed as a last resort (debugging).
//! `VIDCOMP_FAKE_NO_GPU=1` makes every adapter look unusable, to test the fallback on a
//! machine that has a GPU.

use super::{EframeApp, Renderer, UiApp};
use eframe::{egui_wgpu, wgpu};
use egui_winit::winit;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use winit::event_loop::EventLoop;
use winit::platform::run_on_demand::EventLoopExtRunOnDemand as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Force {
    Auto,
    Gpu,
    Cpu,
}

fn forced() -> Force {
    match std::env::var("VIDCOMP_GUI_FORCE_RENDERER")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "gpu" => Force::Gpu,
        "cpu" | "soft" => Force::Cpu,
        _ => Force::Auto,
    }
}

/// Runs the app until its window is closed. `viewport` is called once the event loop exists
/// (creating it makes the process per-monitor DPI aware, which monitor geometry needs);
/// `make_app` is called once, by whichever host gets a window up.
pub fn run<A, F>(
    app_name: &str,
    viewport: impl FnOnce() -> egui::ViewportBuilder,
    make_app: F,
) -> Result<(), String>
where
    A: UiApp + 'static,
    F: FnOnce(&egui::Context, Renderer) -> A + 'static,
{
    let mut event_loop = EventLoop::<eframe::UserEvent>::with_user_event()
        .build()
        .map_err(|e| format!("no event loop: {e}"))?;
    let viewport = viewport();
    let force = forced();
    let fake_no_gpu = std::env::var_os("VIDCOMP_FAKE_NO_GPU").is_some_and(|v| v != "0");
    let maker = Rc::new(RefCell::new(Some(make_app)));

    if force != Force::Cpu {
        let mut chain = vec![
            ("dx12", wgpu::Backends::DX12, false),
            ("vulkan", wgpu::Backends::VULKAN, false),
            ("gl", wgpu::Backends::GL, false),
        ];
        if force == Force::Gpu {
            chain.push(("dx12-warp", wgpu::Backends::DX12, true));
        }
        // Set when any backend lists a hardware adapter. Every Windows GPU with a Vulkan
        // driver also has a DX12 one, so when DX12 saw only WARP the Vulkan probe (up to
        // 1.6 s of loader time) is skipped; GL is still tried for DX11-class GPUs and VM
        // display drivers.
        let saw_hardware = Arc::new(AtomicBool::new(false));
        for (name, backends, allow_cpu) in chain {
            if name == "vulkan" && force == Force::Auto && !saw_hardware.load(Ordering::SeqCst) {
                log::info!("renderer: skipping vulkan, dx12 saw no hardware adapter");
                continue;
            }
            log::info!("renderer: trying {name}");
            let selector = adapter_selector(allow_cpu, fake_no_gpu, Arc::clone(&saw_hardware));
            let opts = options(viewport.clone(), backends, selector);
            match run_gpu(&mut event_loop, app_name, opts, &maker) {
                GpuOutcome::Ran => return Ok(()),
                GpuOutcome::Failed => log::warn!("renderer: {name} unavailable"),
                GpuOutcome::Error(e) => return Err(e),
            }
        }
        if force == Force::Gpu {
            return Err("no GPU backend could be initialised".into());
        }
    }
    run_cpu(&mut event_loop, viewport, &maker)
}

enum GpuOutcome {
    /// The window was shown and has been closed.
    Ran,
    /// wgpu could not be initialised; nothing was shown.
    Failed,
    /// The app ran but the event loop reported an error.
    Error(String),
}

fn run_gpu<A, F>(
    event_loop: &mut EventLoop<eframe::UserEvent>,
    app_name: &str,
    opts: eframe::NativeOptions,
    maker: &Rc<RefCell<Option<F>>>,
) -> GpuOutcome
where
    A: UiApp + 'static,
    F: FnOnce(&egui::Context, Renderer) -> A + 'static,
{
    let created = Rc::new(std::cell::Cell::new(false));
    let flag = Rc::clone(&created);
    let maker = Rc::clone(maker);
    let mut app = eframe::create_native(
        app_name,
        opts,
        Box::new(move |cc| {
            if let Some(rs) = &cc.wgpu_render_state {
                let i = rs.adapter.get_info();
                log::info!(
                    "renderer: gpu, adapter '{}' backend {:?} type {:?} driver '{}'",
                    i.name,
                    i.backend,
                    i.device_type,
                    i.driver_info
                );
                watch_device(&rs.device, &cc.egui_ctx);
            }
            let make = maker
                .borrow_mut()
                .take()
                .ok_or("the app was already created by another host")?;
            flag.set(true);
            Ok(Box::new(EframeApp(make(&cc.egui_ctx, Renderer::Gpu))))
        }),
        event_loop,
    );
    let result = event_loop.run_app_on_demand(&mut app);
    drop(app);
    match (created.get(), result) {
        (false, _) => GpuOutcome::Failed,
        (true, Ok(())) => GpuOutcome::Ran,
        (true, Err(e)) => GpuOutcome::Error(format!("event loop: {e}")),
    }
}

/// The GPU the window draws with, for the self-test's simulated device loss.
#[cfg(feature = "selftest")]
pub static TEST_DEVICE: std::sync::OnceLock<wgpu::Device> = std::sync::OnceLock::new();

/// Replaces wgpu's default error handling (log, then panic: the window would vanish and the
/// last settings edits would be lost) with a report the app acts on.
fn watch_device(device: &wgpu::Device, ctx: &egui::Context) {
    let c = ctx.clone();
    device.on_uncaptured_error(Arc::new(move |e: wgpu::Error| {
        super::report_gpu_lost(&c, format_args!("uncaptured error: {e}"));
    }));
    let c = ctx.clone();
    device.set_device_lost_callback(move |reason, message| {
        super::report_gpu_lost(&c, format_args!("device lost ({reason:?}): {message}"));
    });
    #[cfg(feature = "selftest")]
    let _ = TEST_DEVICE.set(device.clone());
}

#[cfg(feature = "cpu-host")]
fn run_cpu<A, F>(
    event_loop: &mut EventLoop<eframe::UserEvent>,
    viewport: egui::ViewportBuilder,
    maker: &Rc<RefCell<Option<F>>>,
) -> Result<(), String>
where
    A: UiApp + 'static,
    F: FnOnce(&egui::Context, Renderer) -> A + 'static,
{
    log::info!("renderer: cpu host");
    let make = maker
        .borrow_mut()
        .take()
        .ok_or("the app was already created by another host")?;
    super::softhost::run(event_loop, viewport, |ctx| make(ctx, Renderer::Cpu))
}

#[cfg(not(feature = "cpu-host"))]
fn run_cpu<A, F>(
    _event_loop: &mut EventLoop<eframe::UserEvent>,
    _viewport: egui::ViewportBuilder,
    _maker: &Rc<RefCell<Option<F>>>,
) -> Result<(), String>
where
    A: UiApp + 'static,
    F: FnOnce(&egui::Context, Renderer) -> A + 'static,
{
    Err("no GPU backend could be initialised (built without the CPU host)".into())
}

fn adapter_selector(
    allow_cpu: bool,
    fake_no_gpu: bool,
    saw_hardware: Arc<AtomicBool>,
) -> egui_wgpu::NativeAdapterSelectorMethod {
    Arc::new(
        move |adapters: &[wgpu::Adapter], surface: Option<&wgpu::Surface<'_>>| {
            for a in adapters {
                let i = a.get_info();
                log::info!(
                    "renderer: adapter '{}' [{:?} {:?}]",
                    i.name,
                    i.backend,
                    i.device_type
                );
            }
            if fake_no_gpu {
                return Err("VIDCOMP_FAKE_NO_GPU: pretending no hardware adapter exists".into());
            }
            let is_cpu = |a: &wgpu::Adapter| a.get_info().device_type == wgpu::DeviceType::Cpu;
            if adapters.iter().any(|a| !is_cpu(a)) {
                saw_hardware.store(true, Ordering::SeqCst);
            }
            let rank = |t: wgpu::DeviceType| match t {
                // Integrated first: enough for a 2D UI and leaves the discrete GPU (and its
                // power state) to the encoder.
                wgpu::DeviceType::IntegratedGpu => 0,
                wgpu::DeviceType::DiscreteGpu => 1,
                wgpu::DeviceType::Other => 2,
                wgpu::DeviceType::VirtualGpu => 3,
                wgpu::DeviceType::Cpu => 4,
            };
            adapters
                .iter()
                .filter(|a| surface.is_none_or(|s| a.is_surface_supported(s)))
                .filter(|a| allow_cpu == is_cpu(a))
                .min_by_key(|a| rank(a.get_info().device_type))
                .cloned()
                .ok_or_else(|| "no hardware adapter".to_owned())
        },
    )
}

/// eframe tuned for low memory, as measured in the renderer gate (not eframe's defaults).
fn options(
    viewport: egui::ViewportBuilder,
    backends: wgpu::Backends,
    selector: egui_wgpu::NativeAdapterSelectorMethod,
) -> eframe::NativeOptions {
    let centered = viewport.position.is_none();
    let mut wgpu_options = egui_wgpu::WgpuConfiguration {
        // One frame in flight: lowest latency and fewest swapchain buffers.
        surface: egui_wgpu::SurfaceConfig::LOW_LATENCY,
        ..Default::default()
    };
    if let egui_wgpu::WgpuSetup::CreateNew(cn) = &mut wgpu_options.wgpu_setup {
        cn.instance_descriptor.backends = backends;
        // FXC (d3dcompiler_47.dll ships with Windows): no dxcompiler.dll lookup on PATH.
        cn.instance_descriptor.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
        cn.native_adapter_selector = Some(selector);
        // egui only needs WebGL2-level limits; asking for less lets weak/old adapters in.
        cn.device_descriptor = Arc::new(|_adapter| wgpu::DeviceDescriptor {
            label: Some("video compressor ui"),
            required_limits: wgpu::Limits {
                max_texture_dimension_2d: 8192,
                ..wgpu::Limits::downlevel_webgl2_defaults()
            },
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        });
    }
    eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Wgpu,
        multisampling: 0,
        depth_buffer: 0,
        stencil_buffer: 0,
        dithering: false,
        run_and_return: true,
        persist_window: false,
        centered,
        wgpu_options,
        ..Default::default()
    }
}
