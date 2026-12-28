//! wgpu wallpaper renderer on the wlr-layer-shell background layer.
//!
//! One thread drives every monitor: frames are gated by the compositor's frame
//! callbacks (so hidden surfaces cost nothing) and by a per-output deadline.

use std::os::fd::{AsFd, AsRawFd};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use smithay_client_toolkit::compositor::{
    CompositorHandler, CompositorState, FrameCallbackData, Region,
};
use smithay_client_toolkit::dispatch2::Dispatch2;
use smithay_client_toolkit::output::{OutputHandler, OutputInfo, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_surface};
use wayland_client::{Connection, Proxy, QueueHandle};
use wayland_protocols::wp::viewporter::client::wp_viewport::{self, WpViewport};
use wayland_protocols::wp::viewporter::client::wp_viewporter::{self, WpViewporter};

use crate::ambilight::{LedState, LedThread, Signals};
use crate::audio_shm::{AudioFrame, AudioProcessor, ShmReader};
use crate::shaders::{self, HotReload, Palette, Uniforms};
use crate::telemetry::{normalize_temp, Monitorer, Snapshot};

pub struct Options {
    pub shader: String,
    pub monitor: String,
    pub fps: u32,
    pub render_scale: f32,
    pub ambilight: bool,
}

/// Calm low-power cinema drift when idle (24 fps), responsive when audio plays,
/// and throttled down cleanly while local AI inference is active so Qwen/Ollama keeps the GPU.
pub fn target_fps(cap: u32, refresh: u32, audio_live: bool, ai_active: bool) -> u32 {
    let mut fps = cap.min(refresh.max(1));
    if !audio_live {
        fps = fps.min(24);
    }
    if ai_active {
        fps = fps.min(15);
    }
    fps.max(1)
}

fn instance() -> wgpu::Instance {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::VULKAN;
    wgpu::Instance::new(desc)
}

/// Device-level state shared by every output.
pub struct Gpu {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    bind_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
}

impl Gpu {
    pub fn new(adapter: &wgpu::Adapter) -> Result<Self> {
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .context("requesting GPU device")?;
        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("uniforms"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("prism"),
            bind_group_layouts: &[Some(&bind_layout)],
            immediate_size: 0,
        });
        Ok(Self {
            device,
            queue,
            bind_layout,
            pipeline_layout,
        })
    }

    /// Validates with naga first, then traps any driver-side rejection, so a bad
    /// shader is an error rather than a panic.
    pub fn pipeline(
        &self,
        wgsl: &str,
        format: wgpu::TextureFormat,
    ) -> Result<wgpu::RenderPipeline> {
        shaders::validate(wgsl)?;
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = self
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: None,
                source: wgpu::ShaderSource::Wgsl(wgsl.into()),
            });
        let pipeline = self
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: None,
                layout: Some(&self.pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(format.into())],
                }),
                multiview_mask: None,
                cache: None,
            });
        match pollster::block_on(scope.pop()) {
            Some(e) => Err(anyhow!("pipeline rejected: {e}")),
            None => Ok(pipeline),
        }
    }

    pub fn uniform_binding(&self) -> (wgpu::Buffer, wgpu::BindGroup) {
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("uniforms"),
            size: std::mem::size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("uniforms"),
            layout: &self.bind_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: buffer.as_entire_binding(),
            }],
        });
        (buffer, bind)
    }

    pub fn encode(
        &self,
        pipeline: &wgpu::RenderPipeline,
        bind: &wgpu::BindGroup,
        view: &wgpu::TextureView,
    ) -> wgpu::CommandEncoder {
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, bind, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        encoder
    }
}

// Field order matters: the wgpu surface must drop before the wl_surface.
struct Out {
    surface: wgpu::Surface<'static>,
    pipeline: Option<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
    uniforms: wgpu::Buffer,
    bind: wgpu::BindGroup,
    config: Option<wgpu::SurfaceConfiguration>,
    viewport: Option<WpViewport>,
    layer: LayerSurface,
    output: wl_output::WlOutput,
    name: String,
    /// Native pixel size of the monitor, after rotation.
    native: Option<(u32, u32)>,
    /// Surface size in logical pixels from the last layer configure.
    logical: (u32, u32),
    refresh: u32,
    callback_pending: bool,
    next_due: Instant,
    frames: u64,
}

impl Drop for Out {
    fn drop(&mut self) {
        if let Some(v) = &self.viewport {
            v.destroy();
        }
    }
}

struct NoEvents;

impl Dispatch2<WpViewporter, App> for NoEvents {
    fn event(
        &self,
        _: &mut App,
        _: &WpViewporter,
        _: wp_viewporter::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch2<WpViewport, App> for NoEvents {
    fn event(
        &self,
        _: &mut App,
        _: &WpViewport,
        _: wp_viewport::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

struct App {
    registry: RegistryState,
    output_state: OutputState,
    instance: wgpu::Instance,
    adapter: Option<wgpu::Adapter>,
    gpu: Option<Gpu>,
    outs: Vec<Out>,
    outputs_dirty: bool,
    monitor: String,
    render_scale: f32,
    wgsl: String,
}

fn mode_of(info: &OutputInfo) -> (Option<(u32, u32)>, u32) {
    let Some(mode) = info.modes.iter().find(|m| m.current) else {
        return (None, 60);
    };
    let (w, h) = (
        mode.dimensions.0.max(1) as u32,
        mode.dimensions.1.max(1) as u32,
    );
    use wl_output::Transform as T;
    let rotated = matches!(
        info.transform,
        T::_90 | T::_270 | T::Flipped90 | T::Flipped270
    );
    let size = if rotated { (h, w) } else { (w, h) };
    (
        Some(size),
        ((mode.refresh_rate as f32 / 1000.0).round() as u32).max(1),
    )
}

impl App {
    /// Creates surfaces for matching outputs that do not have one yet.
    fn sync_outputs(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        compositor: &CompositorState,
        layer_shell: &LayerShell,
        viewporter: Option<&WpViewporter>,
    ) -> Result<()> {
        self.outputs_dirty = false;
        let outputs: Vec<_> = self.output_state.outputs().collect();
        for output in outputs {
            let Some(info) = self.output_state.info(&output) else {
                continue;
            };
            let Some(name) = info.name.clone() else {
                continue;
            };
            if self.monitor == "all"
                && (name.starts_with("ghost-") || name.starts_with("HEADLESS-"))
            {
                continue;
            }
            if self.monitor != "all" && self.monitor != name {
                continue;
            }
            let (native, refresh) = mode_of(&info);
            if let Some(i) = self.outs.iter().position(|o| o.output == output) {
                let out = &mut self.outs[i];
                out.refresh = refresh;
                // A mode change need not alter the logical size, so no layer
                // configure may follow.
                if out.native != native {
                    out.native = native;
                    if out.config.is_some() {
                        let logical = out.logical;
                        self.configure_out(i, logical)?;
                    }
                }
                continue;
            }

            let wl = compositor.create_surface(qh);
            let layer = layer_shell.create_layer_surface(
                qh,
                wl,
                Layer::Background,
                Some("prism-desk"),
                Some(&output),
            );
            layer.set_anchor(Anchor::all());
            layer.set_size(0, 0);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            // Empty input region: clicks fall through to the desktop.
            let region = Region::new(compositor).context("creating input region")?;
            layer
                .wl_surface()
                .set_input_region(Some(region.wl_region()));
            let viewport = viewporter.map(|v| v.get_viewport(layer.wl_surface(), qh, NoEvents));
            layer.commit();

            let display =
                NonNull::new(conn.backend().display_ptr().cast()).context("null wl_display")?;
            let window =
                NonNull::new(layer.wl_surface().id().as_ptr().cast()).context("null wl_surface")?;
            // SAFETY: the display outlives the app, and `Out` drops the wgpu
            // surface before the layer that owns the wl_surface.
            let surface = unsafe {
                self.instance
                    .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                        raw_display_handle: Some(RawDisplayHandle::Wayland(
                            WaylandDisplayHandle::new(display),
                        )),
                        raw_window_handle: RawWindowHandle::Wayland(WaylandWindowHandle::new(
                            window,
                        )),
                    })
            }
            .context("creating GPU surface")?;

            if self.gpu.is_none() {
                let adapter = pollster::block_on(self.instance.request_adapter(
                    &wgpu::RequestAdapterOptions {
                        compatible_surface: Some(&surface),
                        ..Default::default()
                    },
                ))
                .context("no Vulkan adapter can present to this compositor")?;
                log::info!("GPU: {}", adapter.get_info().name);
                self.gpu = Some(Gpu::new(&adapter)?);
                self.adapter = Some(adapter);
            }
            let (uniforms, bind) = self
                .gpu
                .as_ref()
                .expect("initialised above")
                .uniform_binding();
            log::info!("wallpaper on {name} ({refresh} Hz)");
            self.outs.push(Out {
                surface,
                pipeline: None,
                uniforms,
                bind,
                config: None,
                viewport,
                layer,
                output,
                name,
                native,
                logical: (0, 0),
                refresh,
                callback_pending: false,
                next_due: Instant::now(),
                frames: 0,
            });
        }
        Ok(())
    }

    fn configure_out(&mut self, index: usize, logical: (u32, u32)) -> Result<()> {
        let (Some(gpu), Some(adapter)) = (&self.gpu, &self.adapter) else {
            return Ok(());
        };
        let out = &mut self.outs[index];
        out.logical = logical;
        let (lw, lh) = (logical.0.max(1), logical.1.max(1));
        // With a viewport, render at native pixels and let the compositor map
        // that onto the logical size (this covers fractional scaling).
        let (w, h) = match (&out.viewport, out.native) {
            (Some(v), Some((nw, nh))) => {
                v.set_destination(lw as i32, lh as i32);
                (
                    ((nw as f32 * self.render_scale) as u32).max(1),
                    ((nh as f32 * self.render_scale) as u32).max(1),
                )
            }
            _ => (lw, lh),
        };
        let caps = out.surface.get_capabilities(adapter);
        let mut config = out
            .surface
            .get_default_config(adapter, w, h)
            .context("surface is not supported by the adapter")?;
        // Prefer 10-bit non-sRGB unorm (native on DP-2 10-bit displays), then 8-bit non-sRGB.
        config.format = *caps
            .formats
            .iter()
            .find(|f| **f == wgpu::TextureFormat::Rgb10a2Unorm)
            .or_else(|| {
                caps.formats
                    .iter()
                    .find(|f| f.remove_srgb_suffix() == **f)
            })
            .or(caps.formats.first())
            .context("no surface format")?;
        config.present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
            wgpu::PresentMode::Fifo
        } else {
            caps.present_modes[0]
        };
        if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) {
            config.alpha_mode = wgpu::CompositeAlphaMode::Opaque;
        }
        out.surface.configure(&gpu.device, &config);
        if out
            .pipeline
            .as_ref()
            .is_none_or(|(f, _)| *f != config.format)
        {
            out.pipeline = Some((config.format, gpu.pipeline(&self.wgsl, config.format)?));
        }
        log::debug!("{}: {}x{} logical {}x{}", out.name, w, h, lw, lh);
        out.config = Some(config);
        out.next_due = Instant::now();
        Ok(())
    }

    /// Replaces every pipeline, or none if the new source is rejected.
    fn swap_shader(&mut self, wgsl: String) -> Result<Palette> {
        let info = shaders::validate(&wgsl)?;
        if let Some(gpu) = &self.gpu {
            let built = self
                .outs
                .iter()
                .map(|o| {
                    o.config
                        .as_ref()
                        .map(|c| Ok((c.format, gpu.pipeline(&wgsl, c.format)?)))
                        .transpose()
                })
                .collect::<Result<Vec<_>>>()?;
            for (out, pipeline) in self.outs.iter_mut().zip(built) {
                out.pipeline = pipeline;
            }
        }
        self.wgsl = wgsl;
        Ok(info.palette)
    }

    /// Returns false when the surface must be recreated.
    fn draw(gpu: &Gpu, out: &mut Out, mut uniforms: Uniforms, qh: &QueueHandle<Self>) -> bool {
        let (Some(config), Some((_, pipeline))) = (&out.config, &out.pipeline) else {
            return true;
        };
        use wgpu::CurrentSurfaceTexture as Current;
        let frame = match out.surface.get_current_texture() {
            Current::Success(f) | Current::Suboptimal(f) => f,
            Current::Outdated => {
                out.surface.configure(&gpu.device, config);
                return true;
            }
            Current::Lost => return false,
            _ => return true,
        };
        uniforms.resolution = [config.width as f32, config.height as f32];
        gpu.queue
            .write_buffer(&out.uniforms, 0, bytemuck::bytes_of(&uniforms));
        let view = frame.texture.create_view(&Default::default());
        let encoder = gpu.encode(pipeline, &out.bind, &view);
        gpu.queue.submit([encoder.finish()]);
        let wl = out.layer.wl_surface();
        // Requested only once a commit is certain to follow.
        wl.frame(qh, FrameCallbackData(wl.clone()));
        out.callback_pending = true;
        out.frames += 1;
        gpu.queue.present(frame);
        true
    }
}

fn uniforms_from(time: f32, audio: AudioFrame, sys: &Snapshot) -> Uniforms {
    let gpu = sys.gpu.unwrap_or_default();
    Uniforms {
        time,
        audio_rms: audio.rms,
        audio_peak: audio.peak,
        stereo_width: audio.stereo_width,
        beat: audio.beat,
        gpu_temp_norm: normalize_temp(gpu.temp_c),
        gpu_util: gpu.util_percent.unwrap_or(0) as f32 / 100.0,
        ai_active: if sys.ai.active { 1.0 } else { 0.0 },
        ..Default::default()
    }
}

/// Waits for compositor events or the deadline, whichever comes first.
fn wait(
    queue: &mut wayland_client::EventQueue<App>,
    app: &mut App,
    timeout: Duration,
) -> Result<()> {
    queue.flush()?;
    if let Some(guard) = queue.prepare_read() {
        let mut fd = libc::pollfd {
            fd: guard.connection_fd().as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // Round up so we do not spin just before a deadline.
        let ms = timeout.as_micros().div_ceil(1000) as libc::c_int;
        // SAFETY: one valid pollfd.
        let n = unsafe { libc::poll(&mut fd, 1, ms) };
        if n > 0 {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e).context("lost the Wayland connection"),
            }
        }
    }
    queue.dispatch_pending(app)?;
    Ok(())
}

pub fn run(opts: Options) -> Result<()> {
    let source = shaders::load(&opts.shader)?;
    let mut palette = shaders::validate(&source.wgsl)?.palette;

    let conn = Connection::connect_to_env().context("no Wayland session")?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor missing")?;
    let layer_shell = LayerShell::bind(&globals, &qh)
        .context("compositor lacks wlr-layer-shell (needs Hyprland, Sway or similar)")?;
    let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, NoEvents).ok();

    let mut app = App {
        registry: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        instance: instance(),
        adapter: None,
        gpu: None,
        outs: Vec::new(),
        outputs_dirty: true,
        monitor: opts.monitor.clone(),
        render_scale: opts.render_scale,
        wgsl: source.wgsl,
    };
    // Two roundtrips: one to bind the outputs, one to receive their details.
    queue.roundtrip(&mut app)?;
    queue.roundtrip(&mut app)?;
    app.sync_outputs(&conn, &qh, &compositor, &layer_shell, viewporter.as_ref())?;
    if app.outs.is_empty() {
        let names: Vec<String> = app
            .output_state
            .outputs()
            .filter_map(|o| app.output_state.info(&o)?.name)
            .collect();
        bail!(
            "no monitor named `{}` (found: {})",
            opts.monitor,
            names.join(", ")
        );
    }

    let quit = Arc::new(AtomicBool::new(false));
    for sig in [
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
    ] {
        signal_hook::flag::register(sig, quit.clone())?;
    }
    let reload = HotReload::watch(&shaders::custom_dir())
        .map_err(|e| log::warn!("hot reload disabled: {e:#}"))
        .ok();
    let system = Monitorer::spawn(Duration::from_millis(500));
    let leds = opts
        .ambilight
        .then(|| {
            LedThread::spawn(LedState {
                palette,
                ..Default::default()
            })
        })
        .transpose()
        .map_err(|e| log::warn!("ambilight disabled: {e:#}"))
        .ok()
        .flatten();

    let mut shm = ShmReader::new();
    let mut audio = AudioProcessor::default();
    let start = Instant::now();
    let mut last = start;
    let mut paused_before = false;

    while !quit.load(Ordering::Relaxed) {
        if app.outputs_dirty {
            app.sync_outputs(&conn, &qh, &compositor, &layer_shell, viewporter.as_ref())?;
        }
        if reload.as_ref().is_some_and(HotReload::changed) {
            match shaders::load(&opts.shader).and_then(|s| {
                if s.wgsl == app.wgsl {
                    Ok(None)
                } else {
                    app.swap_shader(s.wgsl).map(Some)
                }
            }) {
                Ok(Some(p)) => {
                    palette = p;
                    log::info!("reloaded {}", opts.shader);
                }
                Ok(None) => {}
                Err(e) => log::warn!("keeping previous shader: {e:#}"),
            }
        }

        let now = Instant::now();
        let sys = system.latest();
        let frame = audio.process(shm.read(), (now - last).as_secs_f32());
        last = now;
        // Wraps hourly to keep f32 precision.
        let time = (start.elapsed().as_secs_f64() % 3600.0) as f32;
        let uniforms = uniforms_from(time, frame, &sys);

        if let Some(leds) = &leds {
            leds.publish(LedState {
                palette,
                signals: Signals {
                    time,
                    level: frame.rms,
                    beat: frame.beat,
                    stereo_width: frame.stereo_width,
                    gpu_temp_norm: uniforms.gpu_temp_norm,
                },
                dark: sys.locked,
            });
        }

        let mut timeout = Duration::from_millis(if leds.is_some() { 20 } else { 100 });
        let mut paused = 0;
        let mut lost = Vec::new();
        for (i, out) in app.outs.iter_mut().enumerate() {
            if sys.locked || sys.fullscreen.covers(&out.name) {
                paused += 1;
                continue;
            }
            if out.config.is_none() || out.callback_pending {
                continue;
            }
            let fps = target_fps(opts.fps, out.refresh, audio.is_live(), sys.ai.active);
            let period = Duration::from_secs_f64(1.0 / f64::from(fps));
            // Callbacks jitter around vsync; a little slack avoids skipping one.
            if now + Duration::from_millis(1) >= out.next_due {
                if let Some(gpu) = &app.gpu {
                    if !App::draw(gpu, out, uniforms, &qh) {
                        lost.push(i);
                    }
                }
                out.next_due = (out.next_due + period).max(now);
            }
            if !out.callback_pending {
                // Acquisition failed; retry shortly.
                timeout = timeout.min(
                    out.next_due
                        .saturating_duration_since(now)
                        .max(Duration::from_millis(4)),
                );
            }
        }
        for i in lost.into_iter().rev() {
            app.outs.remove(i);
            app.outputs_dirty = true;
        }
        let all_paused = paused > 0 && paused == app.outs.len();
        if all_paused != paused_before {
            log::info!(
                "{}",
                if all_paused {
                    "paused (fullscreen or locked)"
                } else {
                    "resumed"
                }
            );
            paused_before = all_paused;
        }
        // A surface whose callback arrived early sleeps until it is due.
        for out in app
            .outs
            .iter()
            .filter(|o| o.config.is_some() && !o.callback_pending)
        {
            let due = out.next_due.saturating_duration_since(Instant::now());
            if !due.is_zero() {
                timeout = timeout.min(due);
            }
        }
        wait(&mut queue, &mut app, timeout)?;
    }

    for out in &app.outs {
        let secs = start.elapsed().as_secs_f64();
        log::info!(
            "{}: {} frames, {:.1} fps average",
            out.name,
            out.frames,
            out.frames as f64 / secs
        );
    }
    Ok(())
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        if let Some(out) = self
            .outs
            .iter_mut()
            .find(|o| o.layer.wl_surface() == surface)
        {
            out.callback_pending = false;
        }
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.outputs_dirty = true;
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.outputs_dirty = true;
    }
    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.outs.retain(|o| o.output != output);
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        self.outs.retain(|o| &o.layer != layer);
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        if let Some(i) = self.outs.iter().position(|o| &o.layer == layer) {
            if let Err(e) = self.configure_out(i, configure.new_size) {
                log::error!("{}: {e:#}", self.outs[i].name);
                self.outs.remove(i);
            }
        }
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState];
}

delegate_registry!(App);
smithay_client_toolkit::delegate_dispatch2!(App);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shaders::BUILTIN;

    #[test]
    fn adaptive_pacing() {
        assert_eq!(target_fps(144, 144, true, false), 144);
        assert_eq!(target_fps(144, 75, true, false), 75);
        assert_eq!(target_fps(144, 144, false, false), 24);
        assert_eq!(target_fps(144, 144, true, true), 15);
        assert_eq!(target_fps(18, 144, true, false), 18);
    }

    fn render(gpu: &Gpu, wgsl: &str, size: (u32, u32), mut u: Uniforms) -> Vec<u8> {
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let pipeline = gpu.pipeline(wgsl, format).unwrap();
        let (buffer, bind) = gpu.uniform_binding();
        u.resolution = [size.0 as f32, size.1 as f32];
        gpu.queue.write_buffer(&buffer, 0, bytemuck::bytes_of(&u));
        let extent = wgpu::Extent3d {
            width: size.0,
            height: size.1,
            depth_or_array_layers: 1,
        };
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let mut encoder = gpu.encode(&pipeline, &bind, &texture.create_view(&Default::default()));
        // Widths used here keep rows 256-byte aligned.
        let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(size.0 * size.1 * 4),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(size.0 * 4),
                    rows_per_image: None,
                },
            },
            extent,
        );
        gpu.queue.submit([encoder.finish()]);
        readback.map_async(wgpu::MapMode::Read, .., |r| r.unwrap());
        gpu.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .unwrap();
        readback.get_mapped_range(..).unwrap().to_vec()
    }

    /// Runs every shader on the real GPU, offscreen. Skips without Vulkan.
    /// Set `PRISM_SNAPSHOT_DIR` to keep the frames as PPM images.
    #[test]
    fn builtin_shaders_render_offscreen() {
        let adapter = pollster::block_on(instance().request_adapter(&Default::default()));
        let Ok(adapter) = adapter else {
            eprintln!("skipped: no Vulkan adapter");
            return;
        };
        let gpu = Gpu::new(&adapter).unwrap();
        let size = (960, 540);
        let base = Uniforms {
            time: 12.0,
            audio_rms: 0.55,
            audio_peak: 0.7,
            stereo_width: 0.5,
            gpu_temp_norm: 0.45,
            gpu_util: 0.4,
            ..Default::default()
        };
        let mut frames: Vec<Vec<u8>> = Vec::new();
        for b in &BUILTIN {
            let quiet = render(&gpu, b.wgsl, size, base);
            let loud = render(&gpu, b.wgsl, size, Uniforms { beat: 1.0, ..base });
            assert_ne!(quiet, loud, "{}: beat has no visible effect", b.name);
            let first = &quiet[..4];
            assert!(
                quiet.chunks(4).any(|p| p != first),
                "{}: flat frame",
                b.name
            );
            assert!(
                !frames.contains(&quiet),
                "{}: identical to another shader",
                b.name
            );
            if let Some(dir) = std::env::var_os("PRISM_SNAPSHOT_DIR") {
                let mut ppm = format!("P6\n{} {}\n255\n", size.0, size.1).into_bytes();
                ppm.extend(quiet.chunks(4).flat_map(|p| &p[..3]));
                std::fs::write(
                    std::path::Path::new(&dir).join(format!("{}.ppm", b.name)),
                    ppm,
                )
                .unwrap();
            }
            frames.push(quiet);
        }
    }
}
